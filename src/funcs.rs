//! The Terraform/HCL standard functions that terragrunt makes available in
//! configuration files.

use crate::paths;
use crate::value::{Res, Value, fmt_num};
use base64::Engine;
use regex::Regex;
use std::collections::BTreeMap;

pub fn resolve_path(p: &str, base_dir: &str) -> String {
    let expanded = expand_home(p);
    if paths::is_abs(&expanded) {
        paths::clean(&expanded)
    } else {
        paths::join2(base_dir, &expanded)
    }
}

fn expand_home(p: &str) -> String {
    if (p == "~" || p.starts_with("~/"))
        && let Ok(home) = std::env::var("HOME")
    {
        return format!("{home}{}", &p[1..]);
    }
    p.to_string()
}

fn arity(name: &str, args: &[Value], min: usize, max: usize) -> Res<()> {
    if args.len() < min || args.len() > max {
        return Err(format!(
            "wrong number of arguments for {name}(): got {}",
            args.len()
        ));
    }
    Ok(())
}

fn s(v: &Value) -> Res<String> {
    v.to_string_lossy()
}

fn truthy_len(v: &Value) -> Res<usize> {
    match v {
        Value::Str(x) => Ok(x.chars().count()),
        Value::List(l) => Ok(l.len()),
        Value::Map(m) => Ok(m.len()),
        other => Err(format!(
            "argument must be a string, a collection type, or a structural type, got {}",
            other.type_name()
        )),
    }
}

fn int(v: &Value) -> Res<i64> {
    let n = v.to_num()?;
    if n.fract() != 0.0 {
        return Err(format!("a whole number is required, got {}", fmt_num(n)));
    }
    Ok(n as i64)
}

fn sort_key(v: &Value) -> String {
    match v {
        Value::Str(x) => x.to_string(),
        other => to_json(other),
    }
}

fn dedupe(items: impl IntoIterator<Item = Value>) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    for i in items {
        if !out.contains(&i) {
            out.push(i);
        }
    }
    out
}

fn to_set(items: impl IntoIterator<Item = Value>) -> Vec<Value> {
    let mut out = dedupe(items);
    out.sort_by_key(sort_key);
    out
}

fn flatten(v: &Value, out: &mut Vec<Value>) {
    match v {
        Value::List(l) => l.iter().for_each(|i| flatten(i, out)),
        other => out.push(other.clone()),
    }
}

fn go_regex(pattern: &str) -> Res<Regex> {
    Regex::new(pattern).map_err(|e| format!("invalid regexp pattern: {e}"))
}

fn regex_result(re: &Regex, caps: &regex::Captures) -> Value {
    if re.captures_len() == 1 {
        return Value::str(caps.get(0).map(|m| m.as_str()).unwrap_or(""));
    }
    let names: Vec<Option<&str>> = re.capture_names().collect();
    if names.iter().skip(1).any(|n| n.is_some()) {
        let mut m = BTreeMap::new();
        for name in names.iter().skip(1).flatten() {
            let v = caps
                .name(name)
                .map(|x| Value::str(x.as_str()))
                .unwrap_or(Value::Null);
            m.insert(name.to_string(), v);
        }
        Value::map(m)
    } else {
        Value::list(
            (1..re.captures_len())
                .map(|i| {
                    caps.get(i)
                        .map(|x| Value::str(x.as_str()))
                        .unwrap_or(Value::Null)
                })
                .collect(),
        )
    }
}

pub fn call(name: &str, args: &[Value], base_dir: &str) -> Res<Value> {
    Ok(match name {
        // ---- paths and files ----
        "basename" => {
            arity(name, args, 1, 1)?;
            Value::str(paths::base(&s(&args[0])?))
        }
        "dirname" => {
            arity(name, args, 1, 1)?;
            Value::str(paths::dir(&s(&args[0])?))
        }
        "abspath" => {
            arity(name, args, 1, 1)?;
            Value::str(paths::abs(&s(&args[0])?))
        }
        "pathexpand" => {
            arity(name, args, 1, 1)?;
            Value::str(expand_home(&s(&args[0])?))
        }
        "file" => {
            arity(name, args, 1, 1)?;
            let p = resolve_path(&s(&args[0])?, base_dir);
            let bytes = std::fs::read(&p).map_err(|e| format!("failed to read file {p}: {e}"))?;
            let text = String::from_utf8(bytes)
                .map_err(|_| format!("contents of {p} are not valid UTF-8"))?;
            Value::str(text)
        }
        "fileexists" => {
            arity(name, args, 1, 1)?;
            let p = resolve_path(&s(&args[0])?, base_dir);
            Value::Bool(std::fs::metadata(&p).map(|m| m.is_file()).unwrap_or(false))
        }
        "fileset" => {
            arity(name, args, 2, 2)?;
            let root = resolve_path(&s(&args[0])?, base_dir);
            let pattern = s(&args[1])?;
            let full = format!("{}/{}", glob::Pattern::escape(&root), pattern);
            let mut found: Vec<String> = Vec::new();
            for entry in glob::glob(&full).map_err(|e| format!("invalid glob pattern: {e}"))? {
                let Ok(path) = entry else { continue };
                if !path.is_file() {
                    continue;
                }
                let p = path.to_string_lossy();
                if let Ok(r) = paths::rel(&root, &p) {
                    found.push(r);
                }
            }
            found.sort();
            found.dedup();
            Value::list(found.into_iter().map(Value::str).collect())
        }
        "filebase64" => {
            arity(name, args, 1, 1)?;
            let p = resolve_path(&s(&args[0])?, base_dir);
            let bytes = std::fs::read(&p).map_err(|e| format!("failed to read file {p}: {e}"))?;
            Value::str(base64::engine::general_purpose::STANDARD.encode(bytes))
        }

        // ---- strings ----
        "upper" => Value::str(s(one(name, args)?)?.to_uppercase()),
        "lower" => Value::str(s(one(name, args)?)?.to_lowercase()),
        "title" => {
            let input = s(one(name, args)?)?;
            let mut out = String::with_capacity(input.len());
            let mut start = true;
            for c in input.chars() {
                if start && c.is_alphabetic() {
                    out.extend(c.to_uppercase());
                } else {
                    out.push(c);
                }
                start = !(c.is_alphanumeric() || c == '\'' || c == '_');
            }
            Value::str(out)
        }
        "trimspace" => Value::str(s(one(name, args)?)?.trim()),
        "chomp" => Value::str(s(one(name, args)?)?.trim_end_matches(['\n', '\r'])),
        "strrev" => Value::str(s(one(name, args)?)?.chars().rev().collect::<String>()),
        "trim" => {
            arity(name, args, 2, 2)?;
            let cut: Vec<char> = s(&args[1])?.chars().collect();
            Value::str(s(&args[0])?.trim_matches(|c| cut.contains(&c)))
        }
        "trimprefix" => {
            arity(name, args, 2, 2)?;
            let (a, b) = (s(&args[0])?, s(&args[1])?);
            Value::str(a.strip_prefix(b.as_str()).unwrap_or(&a))
        }
        "trimsuffix" => {
            arity(name, args, 2, 2)?;
            let (a, b) = (s(&args[0])?, s(&args[1])?);
            Value::str(a.strip_suffix(b.as_str()).unwrap_or(&a))
        }
        "startswith" => {
            arity(name, args, 2, 2)?;
            Value::Bool(s(&args[0])?.starts_with(s(&args[1])?.as_str()))
        }
        "endswith" => {
            arity(name, args, 2, 2)?;
            Value::Bool(s(&args[0])?.ends_with(s(&args[1])?.as_str()))
        }
        "strcontains" => {
            arity(name, args, 2, 2)?;
            Value::Bool(s(&args[0])?.contains(s(&args[1])?.as_str()))
        }
        "substr" => {
            arity(name, args, 3, 3)?;
            let chars: Vec<char> = s(&args[0])?.chars().collect();
            let mut offset = int(&args[1])?;
            let mut length = int(&args[2])?;
            let n = chars.len() as i64;
            if offset < 0 {
                offset += n;
            }
            if offset < 0 || offset > n {
                return Err("offset out of range".into());
            }
            if length < 0 || offset + length > n {
                length = n - offset;
            }
            Value::str(
                chars[offset as usize..(offset + length) as usize]
                    .iter()
                    .collect::<String>(),
            )
        }
        "indent" => {
            arity(name, args, 2, 2)?;
            let pad = " ".repeat(int(&args[0])?.max(0) as usize);
            Value::str(s(&args[1])?.replace('\n', &format!("\n{pad}")))
        }
        "join" => {
            if args.is_empty() {
                return Err("join() requires a separator".into());
            }
            let sep = s(&args[0])?;
            let mut parts = Vec::new();
            for a in &args[1..] {
                for item in a.as_list()? {
                    parts.push(s(item)?);
                }
            }
            Value::str(parts.join(&sep))
        }
        "split" => {
            arity(name, args, 2, 2)?;
            let (sep, input) = (s(&args[0])?, s(&args[1])?);
            let parts: Vec<Value> = if sep.is_empty() {
                input.chars().map(|c| Value::str(c.to_string())).collect()
            } else {
                input.split(sep.as_str()).map(Value::str).collect()
            };
            Value::list(parts)
        }
        "replace" => {
            arity(name, args, 3, 3)?;
            let (input, search, repl) = (s(&args[0])?, s(&args[1])?, s(&args[2])?);
            if search.len() > 1 && search.starts_with('/') && search.ends_with('/') {
                let re = go_regex(&search[1..search.len() - 1])?;
                Value::str(re.replace_all(&input, go_replacement(&repl).as_str()))
            } else {
                Value::str(input.replace(search.as_str(), &repl))
            }
        }
        "regex" => {
            arity(name, args, 2, 2)?;
            let re = go_regex(&s(&args[0])?)?;
            let input = s(&args[1])?;
            match re.captures(&input) {
                Some(caps) => regex_result(&re, &caps),
                None => return Err("pattern did not match any part of the given string".into()),
            }
        }
        "regexall" => {
            arity(name, args, 2, 2)?;
            let re = go_regex(&s(&args[0])?)?;
            let input = s(&args[1])?;
            Value::list(
                re.captures_iter(&input)
                    .map(|c| regex_result(&re, &c))
                    .collect(),
            )
        }
        "format" => {
            if args.is_empty() {
                return Err("format() requires a format string".into());
            }
            Value::str(format_str(&s(&args[0])?, &args[1..])?)
        }
        "formatlist" => {
            if args.is_empty() {
                return Err("formatlist() requires a format string".into());
            }
            let fmt = s(&args[0])?;
            let mut n: Option<usize> = None;
            for a in &args[1..] {
                if let Value::List(l) = a {
                    match n {
                        Some(existing) if existing != l.len() => {
                            return Err("list arguments must all be the same length".into());
                        }
                        _ => n = Some(l.len()),
                    }
                }
            }
            let mut out = Vec::new();
            for i in 0..n.unwrap_or(1) {
                let row: Vec<Value> = args[1..]
                    .iter()
                    .map(|a| match a {
                        Value::List(l) => l[i].clone(),
                        other => other.clone(),
                    })
                    .collect();
                out.push(Value::str(format_str(&fmt, &row)?));
            }
            Value::list(out)
        }

        // ---- collections ----
        "length" => Value::Num(truthy_len(one(name, args)?)? as f64),
        "concat" => {
            let mut out = Vec::new();
            for a in args {
                out.extend(a.as_list()?.iter().cloned());
            }
            Value::list(out)
        }
        "flatten" => {
            let mut out = Vec::new();
            flatten(one(name, args)?, &mut out);
            Value::list(out)
        }
        "merge" => {
            let mut out = BTreeMap::new();
            for a in args {
                match a {
                    Value::Null => {}
                    Value::Map(m) => {
                        for (k, v) in m.iter() {
                            out.insert(k.clone(), v.clone());
                        }
                    }
                    other => {
                        return Err(format!(
                            "arguments must be maps or objects, got {}",
                            other.type_name()
                        ));
                    }
                }
            }
            Value::map(out)
        }
        "keys" => Value::list(one(name, args)?.as_map()?.keys().map(Value::str).collect()),
        "values" => Value::list(one(name, args)?.as_map()?.values().cloned().collect()),
        "lookup" => {
            arity(name, args, 2, 3)?;
            let key = s(&args[1])?;
            match args[0].as_map()?.get(&key) {
                Some(v) => v.clone(),
                None => match args.get(2) {
                    Some(d) => d.clone(),
                    None => {
                        return Err(format!("lookup failed to find key \"{key}\""));
                    }
                },
            }
        }
        "element" => {
            arity(name, args, 2, 2)?;
            let l = args[0].as_list()?;
            if l.is_empty() {
                return Err("cannot use element function with an empty list".into());
            }
            let i = int(&args[1])?;
            if i < 0 {
                return Err("cannot use element function with a negative index".into());
            }
            l[(i as usize) % l.len()].clone()
        }
        "index" => {
            arity(name, args, 2, 2)?;
            match args[0].as_list()?.iter().position(|v| v == &args[1]) {
                Some(i) => Value::Num(i as f64),
                None => return Err("item not found".into()),
            }
        }
        "slice" => {
            arity(name, args, 3, 3)?;
            let l = args[0].as_list()?;
            let (a, b) = (int(&args[1])?, int(&args[2])?);
            if a < 0 || b < a || b as usize > l.len() {
                return Err("slice indices out of range".into());
            }
            Value::list(l[a as usize..b as usize].to_vec())
        }
        "contains" => {
            arity(name, args, 2, 2)?;
            Value::Bool(
                args[0]
                    .as_list()?
                    .iter()
                    .any(|v| loosely_equal(v, &args[1])),
            )
        }
        "distinct" => Value::list(dedupe(one(name, args)?.as_list()?.iter().cloned())),
        "compact" => Value::list(
            one(name, args)?
                .as_list()?
                .iter()
                .filter(|v| !matches!(v, Value::Null) && v.as_str() != Some(""))
                .cloned()
                .collect(),
        ),
        "sort" => {
            let mut items: Vec<String> = one(name, args)?
                .as_list()?
                .iter()
                .map(s)
                .collect::<Res<_>>()?;
            items.sort();
            Value::list(items.into_iter().map(Value::str).collect())
        }
        "reverse" => {
            let mut items = one(name, args)?.as_list()?.to_vec();
            items.reverse();
            Value::list(items)
        }
        "tolist" => match one(name, args)? {
            Value::List(l) => Value::List(l.clone()),
            other => return Err(format!("cannot convert {} to list", other.type_name())),
        },
        "toset" => Value::list(to_set(one(name, args)?.as_list()?.iter().cloned())),
        "tomap" => match one(name, args)? {
            Value::Map(m) => Value::Map(m.clone()),
            other => return Err(format!("cannot convert {} to map", other.type_name())),
        },
        "tostring" => match one(name, args)? {
            Value::Null => Value::Null,
            other => Value::str(s(other)?),
        },
        "tonumber" => match one(name, args)? {
            Value::Null => Value::Null,
            other => Value::Num(other.to_num()?),
        },
        "tobool" => match one(name, args)? {
            Value::Null => Value::Null,
            other => Value::Bool(other.to_bool()?),
        },
        "setunion" => {
            let mut all = Vec::new();
            for a in args {
                all.extend(a.as_list()?.iter().cloned());
            }
            Value::list(to_set(all))
        }
        "setintersection" => {
            if args.is_empty() {
                return Err("setintersection() requires at least one argument".into());
            }
            let mut acc = args[0].as_list()?.to_vec();
            for a in &args[1..] {
                let other = a.as_list()?;
                acc.retain(|v| other.contains(v));
            }
            Value::list(to_set(acc))
        }
        "setsubtract" => {
            arity(name, args, 2, 2)?;
            let other = args[1].as_list()?;
            Value::list(to_set(
                args[0]
                    .as_list()?
                    .iter()
                    .filter(|v| !other.contains(v))
                    .cloned(),
            ))
        }
        "zipmap" => {
            arity(name, args, 2, 2)?;
            let (k, v) = (args[0].as_list()?, args[1].as_list()?);
            if k.len() != v.len() {
                return Err("number of keys does not match number of values".into());
            }
            let mut out = BTreeMap::new();
            for (key, val) in k.iter().zip(v.iter()) {
                out.insert(s(key)?, val.clone());
            }
            Value::map(out)
        }
        "chunklist" => {
            arity(name, args, 2, 2)?;
            let size = int(&args[1])?;
            if size < 0 {
                return Err("the size argument must be positive".into());
            }
            let l = args[0].as_list()?;
            if size == 0 {
                Value::list(vec![Value::list(l.to_vec())])
            } else {
                Value::list(
                    l.chunks(size as usize)
                        .map(|c| Value::list(c.to_vec()))
                        .collect(),
                )
            }
        }
        "one" => match one(name, args)? {
            Value::Null => Value::Null,
            Value::List(l) if l.is_empty() => Value::Null,
            Value::List(l) if l.len() == 1 => l[0].clone(),
            _ => {
                return Err(
                    "must be a list, set, or tuple value with either zero or one elements".into(),
                );
            }
        },
        "alltrue" => {
            let mut all = true;
            for v in one(name, args)?.as_list()? {
                all &= v.to_bool()?;
            }
            Value::Bool(all)
        }
        "anytrue" => {
            let mut any = false;
            for v in one(name, args)?.as_list()? {
                any |= v.to_bool()?;
            }
            Value::Bool(any)
        }
        "coalesce" => {
            for a in args {
                match a {
                    Value::Null => continue,
                    Value::Str(x) if x.is_empty() => continue,
                    other => return Ok(other.clone()),
                }
            }
            return Err("no non-null, non-empty-string arguments".into());
        }
        "coalescelist" => {
            for a in args {
                if let Value::List(l) = a
                    && !l.is_empty()
                {
                    return Ok(a.clone());
                }
            }
            return Err("no non-null arguments".into());
        }
        "range" => {
            arity(name, args, 1, 3)?;
            let (start, limit, step) = match args.len() {
                1 => (0.0, args[0].to_num()?, 1.0),
                2 => {
                    let (a, b) = (args[0].to_num()?, args[1].to_num()?);
                    (a, b, if b < a { -1.0 } else { 1.0 })
                }
                _ => (args[0].to_num()?, args[1].to_num()?, args[2].to_num()?),
            };
            if step == 0.0 {
                return Err("step must not be zero".into());
            }
            let mut out = Vec::new();
            let mut x = start;
            while (step > 0.0 && x < limit) || (step < 0.0 && x > limit) {
                if out.len() >= 1024 {
                    return Err("more than 1024 values were generated".into());
                }
                out.push(Value::Num(x));
                x += step;
            }
            Value::list(out)
        }

        // ---- numbers ----
        "min" | "max" => {
            if args.is_empty() {
                return Err(format!("{name}() requires at least one argument"));
            }
            let mut best = args[0].to_num()?;
            for a in &args[1..] {
                let n = a.to_num()?;
                if (name == "min" && n < best) || (name == "max" && n > best) {
                    best = n;
                }
            }
            Value::Num(best)
        }
        "abs" => Value::Num(one(name, args)?.to_num()?.abs()),
        "ceil" => Value::Num(one(name, args)?.to_num()?.ceil()),
        "floor" => Value::Num(one(name, args)?.to_num()?.floor()),
        "signum" => {
            let n = one(name, args)?.to_num()?;
            Value::Num(if n > 0.0 {
                1.0
            } else if n < 0.0 {
                -1.0
            } else {
                0.0
            })
        }
        "pow" => {
            arity(name, args, 2, 2)?;
            Value::Num(args[0].to_num()?.powf(args[1].to_num()?))
        }
        "sum" => {
            let mut total = 0.0;
            for v in one(name, args)?.as_list()? {
                total += v.to_num()?;
            }
            Value::Num(total)
        }
        "parseint" => {
            arity(name, args, 2, 2)?;
            let base = int(&args[1])?;
            if !(2..=62).contains(&base) {
                return Err("base must be a whole number between 2 and 62 inclusive".into());
            }
            let text = s(&args[0])?;
            let n = i64::from_str_radix(&text, base as u32)
                .map_err(|_| format!("cannot parse {text:?} as a base {base} integer"))?;
            Value::Num(n as f64)
        }

        // ---- encoding ----
        "jsonencode" => Value::str(to_json(one(name, args)?)),
        "jsondecode" => {
            let text = s(one(name, args)?)?;
            let parsed: serde_json::Value =
                serde_json::from_str(&text).map_err(|e| format!("invalid JSON: {e}"))?;
            from_json(&parsed)
        }
        "yamldecode" => {
            let text = s(one(name, args)?)?;
            crate::yaml::decode(&text)?
        }
        "base64encode" => Value::str(
            base64::engine::general_purpose::STANDARD.encode(s(one(name, args)?)?.as_bytes()),
        ),
        "base64decode" => {
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(s(one(name, args)?)?.as_bytes())
                .map_err(|e| format!("failed to decode base64 data: {e}"))?;
            Value::str(
                String::from_utf8(bytes)
                    .map_err(|_| "the result of decoding the provided string is not valid UTF-8")?,
            )
        }
        "md5" => {
            use md5::Digest;
            Value::str(hex::encode(md5::Md5::digest(
                s(one(name, args)?)?.as_bytes(),
            )))
        }
        "sha1" => {
            use sha1::Digest;
            Value::str(hex::encode(sha1::Sha1::digest(
                s(one(name, args)?)?.as_bytes(),
            )))
        }
        "sha256" => {
            use sha2::Digest;
            Value::str(hex::encode(sha2::Sha256::digest(
                s(one(name, args)?)?.as_bytes(),
            )))
        }
        "sha512" => {
            use sha2::Digest;
            Value::str(hex::encode(sha2::Sha512::digest(
                s(one(name, args)?)?.as_bytes(),
            )))
        }
        "urlencode" => {
            let input = s(one(name, args)?)?;
            let mut out = String::new();
            for b in input.bytes() {
                match b {
                    b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                        out.push(b as char)
                    }
                    b' ' => out.push('+'),
                    other => out.push_str(&format!("%{other:02X}")),
                }
            }
            Value::str(out)
        }

        // ---- networking ----
        "cidrsubnet" => {
            arity(name, args, 3, 3)?;
            let (addr, bits, total) = parse_cidr(&s(&args[0])?)?;
            let newbits = int(&args[1])?;
            let netnum = int(&args[2])?;
            let new_len = bits as i64 + newbits;
            if newbits < 0 || new_len > total as i64 {
                return Err(format!(
                    "insufficient address space to extend prefix of {bits} by {newbits}"
                ));
            }
            if netnum < 0 || (newbits < 63 && netnum >= (1i64 << newbits)) {
                return Err(format!(
                    "prefix extension of {newbits} does not accommodate a subnet numbered {netnum}"
                ));
            }
            let shifted = (netnum as u128) << (total as i64 - new_len);
            Value::str(format!(
                "{}/{}",
                fmt_ip(mask_ip(addr, bits, total) | shifted, total),
                new_len
            ))
        }
        "cidrhost" => {
            arity(name, args, 2, 2)?;
            let (addr, bits, total) = parse_cidr(&s(&args[0])?)?;
            let hostnum = int(&args[1])?;
            let host_bits = total - bits;
            let network = mask_ip(addr, bits, total);
            let ip = if hostnum >= 0 {
                network | (hostnum as u128)
            } else {
                let span: u128 = if host_bits >= 128 {
                    u128::MAX
                } else {
                    (1u128 << host_bits) - 1
                };
                network | (span - ((-hostnum - 1) as u128))
            };
            Value::str(fmt_ip(ip, total))
        }
        "cidrnetmask" => {
            let (_, bits, total) = parse_cidr(&s(one(name, args)?)?)?;
            if total != 32 {
                return Err("IPv6 addresses cannot have a netmask".into());
            }
            let mask: u128 = if bits == 0 {
                0
            } else {
                (u32::MAX << (32 - bits)) as u128
            };
            Value::str(fmt_ip(mask, 32))
        }

        _ => {
            return Err(format!(
                "there is no function named \"{name}\" (not supported by this tool)"
            ));
        }
    })
}

fn one<'a>(name: &str, args: &'a [Value]) -> Res<&'a Value> {
    arity(name, args, 1, 1)?;
    Ok(&args[0])
}

/// `contains` converts the needle to the element type, so `contains(["1"], 1)`
/// is true.
fn loosely_equal(a: &Value, b: &Value) -> bool {
    if a == b {
        return true;
    }
    match (a, b) {
        (Value::Str(_), Value::Num(_) | Value::Bool(_))
        | (Value::Num(_) | Value::Bool(_), Value::Str(_)) => {
            a.to_string_lossy().ok() == b.to_string_lossy().ok()
        }
        _ => false,
    }
}

/// Go regexp replacement templates use `$1` and `${name}`; the Rust regex
/// crate would read `$1a` as a group named `1a`, so make every reference
/// explicit.
fn go_replacement(repl: &str) -> String {
    let mut out = String::new();
    let chars: Vec<char> = repl.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '$' && i + 1 < chars.len() {
            if chars[i + 1] == '$' {
                out.push_str("$$");
                i += 2;
                continue;
            }
            if chars[i + 1] == '{' {
                out.push('$');
                i += 1;
                continue;
            }
            let mut j = i + 1;
            while j < chars.len() && (chars[j].is_alphanumeric() || chars[j] == '_') {
                j += 1;
            }
            if j > i + 1 {
                out.push_str("${");
                out.extend(&chars[i + 1..j]);
                out.push('}');
                i = j;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn parse_cidr(text: &str) -> Res<(u128, u32, u32)> {
    let (ip, len) = text
        .split_once('/')
        .ok_or_else(|| format!("invalid CIDR expression: {text}"))?;
    let bits: u32 = len
        .parse()
        .map_err(|_| format!("invalid CIDR expression: {text}"))?;
    let addr: std::net::IpAddr = ip
        .parse()
        .map_err(|_| format!("invalid CIDR expression: {text}"))?;
    match addr {
        std::net::IpAddr::V4(v4) if bits <= 32 => Ok((u32::from(v4) as u128, bits, 32)),
        std::net::IpAddr::V6(v6) if bits <= 128 => Ok((u128::from(v6), bits, 128)),
        _ => Err(format!("invalid CIDR expression: {text}")),
    }
}

fn mask_ip(addr: u128, bits: u32, total: u32) -> u128 {
    if bits == 0 {
        0
    } else {
        let host = total - bits;
        if host >= 128 {
            0
        } else {
            (addr >> host) << host
        }
    }
}

fn fmt_ip(addr: u128, total: u32) -> String {
    if total == 32 {
        std::net::Ipv4Addr::from(addr as u32).to_string()
    } else {
        std::net::Ipv6Addr::from(addr).to_string()
    }
}

// ---- JSON ----

pub fn from_json(v: &serde_json::Value) -> Value {
    match v {
        serde_json::Value::Null => Value::Null,
        serde_json::Value::Bool(b) => Value::Bool(*b),
        serde_json::Value::Number(n) => Value::Num(n.as_f64().unwrap_or(0.0)),
        serde_json::Value::String(x) => Value::str(x),
        serde_json::Value::Array(a) => Value::list(a.iter().map(from_json).collect()),
        serde_json::Value::Object(o) => {
            Value::map(o.iter().map(|(k, v)| (k.clone(), from_json(v))).collect())
        }
    }
}

/// Serialise the way Terraform's `jsonencode` does: compact, keys sorted,
/// and with Go's HTML-safe string escaping.
pub fn to_json(v: &Value) -> String {
    let mut out = String::new();
    write_json(v, &mut out);
    out
}

fn write_json(v: &Value, out: &mut String) {
    match v {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Num(n) => out.push_str(&fmt_num(*n)),
        Value::Str(x) => write_json_string(x, out),
        Value::List(l) => {
            out.push('[');
            for (i, item) in l.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_json(item, out);
            }
            out.push(']');
        }
        Value::Map(m) => {
            out.push('{');
            for (i, (k, item)) in m.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_json_string(k, out);
                out.push(':');
                write_json(item, out);
            }
            out.push('}');
        }
    }
}

fn write_json_string(text: &str, out: &mut String) {
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '<' | '>' | '&' | '\u{2028}' | '\u{2029}' => {
                out.push_str(&format!("\\u{:04x}", c as u32))
            }
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

// ---- format() ----

fn format_str(fmt: &str, args: &[Value]) -> Res<String> {
    let chars: Vec<char> = fmt.chars().collect();
    let mut out = String::new();
    let mut next_arg = 0usize;
    let mut i = 0;
    while i < chars.len() {
        if chars[i] != '%' {
            out.push(chars[i]);
            i += 1;
            continue;
        }
        i += 1;
        if i >= chars.len() {
            return Err("unterminated format verb".into());
        }
        if chars[i] == '%' {
            out.push('%');
            i += 1;
            continue;
        }
        let mut left = false;
        let mut zero = false;
        let mut plus = false;
        let mut space = false;
        while i < chars.len() {
            match chars[i] {
                '-' => left = true,
                '0' => zero = true,
                '+' => plus = true,
                ' ' => space = true,
                '#' => {}
                _ => break,
            }
            i += 1;
        }
        if i < chars.len() && chars[i] == '[' {
            let mut j = i + 1;
            let mut num = String::new();
            while j < chars.len() && chars[j].is_ascii_digit() {
                num.push(chars[j]);
                j += 1;
            }
            if j < chars.len() && chars[j] == ']' && !num.is_empty() {
                next_arg = num.parse::<usize>().unwrap_or(1).saturating_sub(1);
                i = j + 1;
            }
        }
        let mut width = String::new();
        while i < chars.len() && chars[i].is_ascii_digit() {
            width.push(chars[i]);
            i += 1;
        }
        let mut precision: Option<usize> = None;
        if i < chars.len() && chars[i] == '.' {
            i += 1;
            let mut p = String::new();
            while i < chars.len() && chars[i].is_ascii_digit() {
                p.push(chars[i]);
                i += 1;
            }
            precision = Some(p.parse().unwrap_or(0));
        }
        if i >= chars.len() {
            return Err("unterminated format verb".into());
        }
        let verb = chars[i];
        i += 1;
        let arg = args
            .get(next_arg)
            .ok_or_else(|| format!("not enough arguments for \"%{verb}\" at {next_arg}"))?;
        next_arg += 1;
        let mut numeric = false;
        let mut body = match verb {
            'v' => match arg {
                Value::Str(x) => x.to_string(),
                Value::Num(n) => {
                    numeric = true;
                    fmt_num(*n)
                }
                Value::Bool(b) => b.to_string(),
                Value::Null => "null".to_string(),
                other => to_json(other),
            },
            's' => {
                let text = s(arg)?;
                match precision {
                    Some(p) => text.chars().take(p).collect(),
                    None => text,
                }
            }
            'q' => to_json(&Value::str(s(arg)?)),
            'd' => {
                numeric = true;
                format!("{}", arg.to_num()?.trunc() as i64)
            }
            'f' => {
                numeric = true;
                format!("{:.*}", precision.unwrap_or(6), arg.to_num()?)
            }
            'e' => {
                numeric = true;
                format!("{:.*e}", precision.unwrap_or(6), arg.to_num()?)
            }
            'g' => {
                numeric = true;
                fmt_num(arg.to_num()?)
            }
            't' => arg.to_bool()?.to_string(),
            'x' => match arg {
                Value::Str(x) => hex::encode(x.as_bytes()),
                other => format!("{:x}", other.to_num()? as i64),
            },
            'X' => match arg {
                Value::Str(x) => hex::encode_upper(x.as_bytes()),
                other => format!("{:X}", other.to_num()? as i64),
            },
            'o' => format!("{:o}", arg.to_num()? as i64),
            'b' => format!("{:b}", arg.to_num()? as i64),
            other => return Err(format!("unsupported format verb %{other}")),
        };
        if numeric && !body.starts_with('-') {
            if plus {
                body.insert(0, '+');
            } else if space {
                body.insert(0, ' ');
            }
        }
        let w: usize = width.parse().unwrap_or(0);
        let len = body.chars().count();
        if len < w {
            let pad = w - len;
            if left {
                body.push_str(&" ".repeat(pad));
            } else if zero && numeric {
                let (sign, digits) = match body.chars().next() {
                    Some(c @ ('-' | '+' | ' ')) => (c.to_string(), body[1..].to_string()),
                    _ => (String::new(), body.clone()),
                };
                body = format!("{sign}{}{digits}", "0".repeat(pad));
            } else {
                body = format!("{}{body}", " ".repeat(pad));
            }
        }
        out.push_str(&body);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn st(x: &str) -> Value {
        Value::str(x)
    }

    #[test]
    fn format_verbs() {
        let r = format_str("%s-%03d-%v", &[st("a"), Value::Num(7.0), Value::Bool(true)]).unwrap();
        assert_eq!(r, "a-007-true");
        assert_eq!(
            format_str("%5s|%-5s|", &[st("x"), st("y")]).unwrap(),
            "    x|y    |"
        );
        assert_eq!(format_str("100%%", &[]).unwrap(), "100%");
    }

    #[test]
    fn json_escapes_like_go() {
        assert_eq!(
            to_json(&st("a<b>&\"\n")),
            "\"a\\u003cb\\u003e\\u0026\\\"\\n\""
        );
    }

    #[test]
    fn cidr() {
        let r = call(
            "cidrsubnet",
            &[st("10.0.0.0/16"), Value::Num(8.0), Value::Num(2.0)],
            "/",
        )
        .unwrap();
        assert_eq!(r, st("10.0.2.0/24"));
        let r = call("cidrhost", &[st("10.0.2.0/24"), Value::Num(5.0)], "/").unwrap();
        assert_eq!(r, st("10.0.2.5"));
    }

    #[test]
    fn replace_regex_and_literal() {
        let r = call("replace", &[st("a-b-c"), st("-"), st("_")], "/").unwrap();
        assert_eq!(r, st("a_b_c"));
        let r = call(
            "replace",
            &[st("abc123"), st("/([a-z]+)([0-9]+)/"), st("$2$1")],
            "/",
        )
        .unwrap();
        assert_eq!(r, st("123abc"));
    }

    #[test]
    fn regex_groups() {
        let r = call("regex", &[st("[a-z]+"), st("12ab34")], "/").unwrap();
        assert_eq!(r, st("ab"));
        let r = call("regex", &[st("([a-z]+)-([0-9]+)"), st("ab-12")], "/").unwrap();
        assert_eq!(r, Value::list(vec![st("ab"), st("12")]));
    }
}
