//! YAML reading and a writer that reproduces the exact formatting of
//! `gopkg.in/yaml.v2` as used by the original tool (via `ghodss/yaml`):
//! sorted keys, indentless sequences, 80-column folding and the same
//! quoting decisions.

use crate::value::{Res, Value};
use std::collections::BTreeMap;
use yaml_rust2::{Yaml, YamlLoader};

/// A YAML document tree for output.
#[derive(Debug, Clone, PartialEq)]
pub enum Y {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    Seq(Vec<Y>),
    Map(Vec<(String, Y)>),
}

impl Y {
    pub fn get(&self, key: &str) -> Option<&Y> {
        match self {
            Y::Map(entries) => entries.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }
}

pub fn parse(text: &str) -> Res<Y> {
    let docs = YamlLoader::load_from_str(text).map_err(|e| format!("invalid YAML: {e}"))?;
    match docs.into_iter().next() {
        Some(doc) => from_yaml(&doc),
        None => Ok(Y::Null),
    }
}

fn key_string(k: &Yaml) -> Res<String> {
    Ok(match k {
        Yaml::String(s) => s.clone(),
        Yaml::Integer(i) => i.to_string(),
        Yaml::Real(r) => r.clone(),
        Yaml::Boolean(b) => b.to_string(),
        Yaml::Null => "null".to_string(),
        _ => return Err("unsupported YAML mapping key".into()),
    })
}

fn from_yaml(y: &Yaml) -> Res<Y> {
    Ok(match y {
        Yaml::Null => Y::Null,
        Yaml::Boolean(b) => Y::Bool(*b),
        Yaml::Integer(i) => Y::Int(*i),
        Yaml::Real(r) => Y::Float(r.parse::<f64>().map_err(|_| format!("invalid float {r}"))?),
        Yaml::String(s) => Y::Str(s.clone()),
        Yaml::Array(a) => Y::Seq(a.iter().map(from_yaml).collect::<Res<_>>()?),
        Yaml::Hash(h) => {
            let mut out = Vec::with_capacity(h.len());
            for (k, v) in h.iter() {
                out.push((key_string(k)?, from_yaml(v)?));
            }
            Y::Map(out)
        }
        Yaml::Alias(_) | Yaml::BadValue => return Err("unsupported YAML node".into()),
    })
}

/// `yamldecode`
pub fn decode(text: &str) -> Res<Value> {
    fn conv(y: &Y) -> Value {
        match y {
            Y::Null => Value::Null,
            Y::Bool(b) => Value::Bool(*b),
            Y::Int(i) => Value::Num(*i as f64),
            Y::Float(f) => Value::Num(*f),
            Y::Str(s) => Value::str(s),
            Y::Seq(items) => Value::list(items.iter().map(conv).collect()),
            Y::Map(entries) => {
                let mut m = BTreeMap::new();
                for (k, v) in entries {
                    m.insert(k.clone(), conv(v));
                }
                Value::map(m)
            }
        }
    }
    Ok(conv(&parse(text)?))
}

// ---------------------------------------------------------------------------
// Writer
// ---------------------------------------------------------------------------

const BEST_WIDTH: usize = 80;

pub fn emit(doc: &Y) -> String {
    let mut out = String::new();
    match doc {
        Y::Map(entries) if !entries.is_empty() => emit_map(entries, 0, false, &mut out),
        Y::Seq(items) if !items.is_empty() => emit_seq(items, 0, false, &mut out),
        other => {
            let mut col = 0;
            emit_scalar_or_empty(other, 0, &mut col, &mut out);
            out.push('\n');
        }
    }
    out
}

fn pad(n: usize, out: &mut String) {
    for _ in 0..n {
        out.push(' ');
    }
}

/// yaml.v2 orders map keys with a "natural" comparison: digit runs compare
/// numerically and letters sort before other characters.
fn key_less(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let ar: Vec<char> = a.chars().collect();
    let br: Vec<char> = b.chars().collect();
    let mut digits = false;
    let mut i = 0;
    while i < ar.len() && i < br.len() {
        if ar[i] == br[i] {
            digits = ar[i].is_ascii_digit();
            i += 1;
            continue;
        }
        let al = ar[i].is_alphabetic();
        let bl = br[i].is_alphabetic();
        if al && bl {
            return ar[i].cmp(&br[i]);
        }
        if al || bl {
            if digits {
                return if al {
                    Ordering::Less
                } else {
                    Ordering::Greater
                };
            }
            return if bl {
                Ordering::Less
            } else {
                Ordering::Greater
            };
        }
        let mut an: u64 = 0;
        let mut bn: u64 = 0;
        let mut ai = i;
        let mut bi = i;
        if ar[ai] == '0' || br[bi] == '0' {
            let mut j = i;
            let mut nonzero_before = false;
            while j > 0 && ar[j - 1].is_ascii_digit() {
                j -= 1;
                if ar[j] != '0' {
                    nonzero_before = true;
                    break;
                }
            }
            if !nonzero_before {
                while ai < ar.len() && ar[ai] == '0' {
                    ai += 1;
                }
                while bi < br.len() && br[bi] == '0' {
                    bi += 1;
                }
            }
        }
        while ai < ar.len() && ar[ai].is_ascii_digit() {
            an = an.wrapping_mul(10).wrapping_add(ar[ai] as u64 - '0' as u64);
            ai += 1;
        }
        while bi < br.len() && br[bi].is_ascii_digit() {
            bn = bn.wrapping_mul(10).wrapping_add(br[bi] as u64 - '0' as u64);
            bi += 1;
        }
        if an != bn {
            return an.cmp(&bn);
        }
        if ai != bi {
            return ai.cmp(&bi);
        }
        return ar[i].cmp(&br[i]);
    }
    ar.len().cmp(&br.len())
}

fn emit_map(entries: &[(String, Y)], indent: usize, first_inline: bool, out: &mut String) {
    let mut sorted: Vec<&(String, Y)> = entries.iter().collect();
    sorted.sort_by(|a, b| key_less(&a.0, &b.0));
    for (i, (k, v)) in sorted.into_iter().enumerate() {
        if !(first_inline && i == 0) {
            pad(indent, out);
        }
        let mut col = indent;
        write_string(k, indent, &mut col, true, out);
        out.push(':');
        col += 1;
        match v {
            Y::Map(m) if !m.is_empty() => {
                out.push('\n');
                emit_map(m, indent + 2, false, out);
            }
            Y::Seq(s) if !s.is_empty() => {
                out.push('\n');
                emit_seq(s, indent, false, out);
            }
            other => {
                out.push(' ');
                col += 1;
                emit_scalar_or_empty(other, indent, &mut col, out);
                out.push('\n');
            }
        }
    }
}

fn emit_seq(items: &[Y], indent: usize, first_inline: bool, out: &mut String) {
    for (i, item) in items.iter().enumerate() {
        if !(first_inline && i == 0) {
            pad(indent, out);
        }
        out.push_str("- ");
        match item {
            Y::Map(m) if !m.is_empty() => emit_map(m, indent + 2, true, out),
            Y::Seq(s) if !s.is_empty() => emit_seq(s, indent + 2, true, out),
            other => {
                let mut col = indent + 2;
                emit_scalar_or_empty(other, indent, &mut col, out);
                out.push('\n');
            }
        }
    }
}

fn emit_scalar_or_empty(v: &Y, indent: usize, col: &mut usize, out: &mut String) {
    match v {
        Y::Null => out.push_str("null"),
        Y::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Y::Int(i) => out.push_str(&i.to_string()),
        Y::Float(f) => out.push_str(&fmt_float(*f)),
        Y::Str(s) => write_string(s, indent, col, false, out),
        Y::Seq(_) => out.push_str("[]"),
        Y::Map(_) => out.push_str("{}"),
    }
}

fn fmt_float(f: f64) -> String {
    if f.is_nan() {
        ".nan".into()
    } else if f.is_infinite() {
        if f > 0.0 {
            ".inf".into()
        } else {
            "-.inf".into()
        }
    } else if f.fract() == 0.0 && f.abs() < 1e21 {
        format!("{}", f as i64)
    } else {
        format!("{f}")
    }
}

/// Would yaml.v2 resolve this plain scalar to something other than a string?
fn resolves_to_non_string(s: &str) -> bool {
    match s {
        "" | "~" | "null" | "Null" | "NULL" => return true,
        "y" | "Y" | "yes" | "Yes" | "YES" | "on" | "On" | "ON" | "n" | "N" | "no" | "No" | "NO"
        | "off" | "Off" | "OFF" | "true" | "True" | "TRUE" | "false" | "False" | "FALSE" => {
            return true;
        }
        ".nan" | ".NaN" | ".NAN" | ".inf" | ".Inf" | ".INF" | "+.inf" | "+.Inf" | "+.INF"
        | "-.inf" | "-.Inf" | "-.INF" | "<<" => return true,
        _ => {}
    }
    let first = s.as_bytes()[0];
    if !(first.is_ascii_digit() || first == b'-' || first == b'+' || first == b'.') {
        return false;
    }
    if looks_like_timestamp(s) {
        return true;
    }
    let plain: String = s.chars().filter(|c| *c != '_').collect();
    if go_parse_int(&plain) {
        return true;
    }
    looks_like_float(&plain)
}

fn go_parse_int(s: &str) -> bool {
    let body = s.strip_prefix(['-', '+']).unwrap_or(s);
    if body.is_empty() {
        return false;
    }
    let lower = body.to_ascii_lowercase();
    if let Some(h) = lower.strip_prefix("0x") {
        return !h.is_empty() && h.len() <= 16 && h.bytes().all(|b| b.is_ascii_hexdigit());
    }
    if let Some(b) = lower.strip_prefix("0b") {
        return !b.is_empty() && b.len() <= 64 && b.bytes().all(|c| c == b'0' || c == b'1');
    }
    if let Some(o) = lower.strip_prefix("0o") {
        return !o.is_empty() && o.len() <= 21 && o.bytes().all(|c| (b'0'..=b'7').contains(&c));
    }
    if body.len() > 1 && body.starts_with('0') {
        return body.len() <= 22 && body.bytes().all(|c| (b'0'..=b'7').contains(&c));
    }
    body.bytes().all(|b| b.is_ascii_digit()) && body.parse::<u64>().is_ok()
}

fn looks_like_float(s: &str) -> bool {
    // ^[-+]?(\.[0-9]+|[0-9]+(\.[0-9]*)?)([eE][-+]?[0-9]+)?$
    let b = s.as_bytes();
    let mut i = 0;
    if i < b.len() && (b[i] == b'-' || b[i] == b'+') {
        i += 1;
    }
    let digits = |i: &mut usize| {
        let start = *i;
        while *i < b.len() && b[*i].is_ascii_digit() {
            *i += 1;
        }
        *i - start
    };
    if i < b.len() && b[i] == b'.' {
        i += 1;
        if digits(&mut i) == 0 {
            return false;
        }
    } else {
        if digits(&mut i) == 0 {
            return false;
        }
        if i < b.len() && b[i] == b'.' {
            i += 1;
            digits(&mut i);
        }
    }
    if i < b.len() && (b[i] == b'e' || b[i] == b'E') {
        i += 1;
        if i < b.len() && (b[i] == b'-' || b[i] == b'+') {
            i += 1;
        }
        if digits(&mut i) == 0 {
            return false;
        }
    }
    i == b.len()
}

fn looks_like_timestamp(s: &str) -> bool {
    // yaml.v2 only tries its date layouts when the value starts with a
    // 4-digit year followed by '-'.
    let b = s.as_bytes();
    if b.len() < 8 || !b[..4].iter().all(|c| c.is_ascii_digit()) || b[4] != b'-' {
        return false;
    }
    let (date, rest) = match s.find(['T', 't', ' ']) {
        Some(i) => (&s[..i], Some(&s[i + 1..])),
        None => (s, None),
    };
    let parts: Vec<&str> = date.split('-').collect();
    if parts.len() != 3 {
        return false;
    }
    let num_ok = |p: &str, max_len: usize, lo: u32, hi: u32| {
        !p.is_empty()
            && p.len() <= max_len
            && p.bytes().all(|c| c.is_ascii_digit())
            && p.parse::<u32>()
                .map(|n| n >= lo && n <= hi)
                .unwrap_or(false)
    };
    if !(num_ok(parts[1], 2, 1, 12) && num_ok(parts[2], 2, 1, 31)) {
        return false;
    }
    let Some(rest) = rest else { return true };
    let (clock, _zone) = match rest.find(['Z', '+', '-']) {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, ""),
    };
    let (hms, frac) = match clock.split_once('.') {
        Some((a, f)) => (a, f),
        None => (clock, "0"),
    };
    let t: Vec<&str> = hms.split(':').collect();
    t.len() == 3
        && num_ok(t[0], 2, 0, 23)
        && num_ok(t[1], 2, 0, 59)
        && num_ok(t[2], 2, 0, 59)
        && frac.bytes().all(|c| c.is_ascii_digit())
}

fn is_base60_float(s: &str) -> bool {
    // ^[-+]?[0-9][0-9_]*(?::[0-5]?[0-9])+(?:\.[0-9_]*)?$
    let body = s.strip_prefix(['-', '+']).unwrap_or(s);
    if !body.contains(':') || !body.starts_with(|c: char| c.is_ascii_digit()) {
        return false;
    }
    let (main, frac) = match body.split_once('.') {
        Some((m, f)) => (m, f),
        None => (body, ""),
    };
    if !frac.bytes().all(|c| c.is_ascii_digit() || c == b'_') {
        return false;
    }
    let mut segs = main.split(':');
    let Some(head) = segs.next() else {
        return false;
    };
    if !head.bytes().all(|c| c.is_ascii_digit() || c == b'_') {
        return false;
    }
    let mut count = 0;
    for seg in segs {
        count += 1;
        let ok = match seg.len() {
            1 => seg.as_bytes()[0].is_ascii_digit(),
            2 => (b'0'..=b'5').contains(&seg.as_bytes()[0]) && seg.as_bytes()[1].is_ascii_digit(),
            _ => false,
        };
        if !ok {
            return false;
        }
    }
    count > 0
}

struct Analysis {
    block_plain_allowed: bool,
    single_quoted_allowed: bool,
}

/// Port of libyaml's `yaml_emitter_analyze_scalar`, reduced to the flags that
/// matter in block context.
fn analyze(s: &str) -> Analysis {
    if s.is_empty() {
        return Analysis {
            block_plain_allowed: false,
            single_quoted_allowed: true,
        };
    }
    let chars: Vec<char> = s.chars().collect();
    let mut block_indicators = false;
    let mut special = false;
    let mut leading_space = false;
    let mut trailing_space = false;
    let mut break_space = false;
    let mut space_break = false;
    let mut line_breaks = false;
    let mut previous_space = false;
    let mut previous_break = false;

    if s.starts_with("---") || s.starts_with("...") {
        block_indicators = true;
    }
    let is_blank_or_end = |i: usize| -> bool {
        match chars.get(i) {
            None => true,
            Some(c) => matches!(c, ' ' | '\t' | '\n' | '\r'),
        }
    };
    let mut preceded_by_whitespace = true;
    for (i, &c) in chars.iter().enumerate() {
        let followed_by_whitespace = is_blank_or_end(i + 1);
        if i == 0 {
            match c {
                '#' | ',' | '[' | ']' | '{' | '}' | '&' | '*' | '!' | '|' | '>' | '\'' | '"'
                | '%' | '@' | '`' => block_indicators = true,
                '?' | ':' => {
                    if followed_by_whitespace {
                        block_indicators = true;
                    }
                }
                '-' if followed_by_whitespace => {
                    block_indicators = true;
                }
                _ => {}
            }
        } else {
            match c {
                ':' => {
                    if followed_by_whitespace {
                        block_indicators = true;
                    }
                }
                '#' if preceded_by_whitespace => {
                    block_indicators = true;
                }
                _ => {}
            }
        }
        let printable = c == '\n'
            || c == '\t'
            || c == '\r'
            || (c >= ' '
                && c != '\u{7f}'
                && c != '\u{feff}'
                && !('\u{80}'..='\u{9f}').contains(&c));
        if !printable {
            special = true;
        }
        if c == ' ' {
            if i == 0 {
                leading_space = true;
            }
            if i == chars.len() - 1 {
                trailing_space = true;
            }
            if previous_break {
                break_space = true;
            }
            previous_space = true;
            previous_break = false;
        } else if c == '\n' || c == '\r' {
            line_breaks = true;
            if previous_space {
                space_break = true;
            }
            previous_space = false;
            previous_break = true;
        } else {
            previous_space = false;
            previous_break = false;
        }
        preceded_by_whitespace = matches!(c, ' ' | '\t' | '\n' | '\r');
    }

    let mut block_plain_allowed = true;
    let mut single_quoted_allowed = true;
    if leading_space || trailing_space {
        block_plain_allowed = false;
    }
    if break_space {
        block_plain_allowed = false;
        single_quoted_allowed = false;
    }
    if space_break || special {
        block_plain_allowed = false;
        single_quoted_allowed = false;
    }
    if line_breaks || block_indicators {
        block_plain_allowed = false;
    }
    Analysis {
        block_plain_allowed,
        single_quoted_allowed,
    }
}

fn write_string(s: &str, indent: usize, col: &mut usize, is_key: bool, out: &mut String) {
    let can_use_plain = !resolves_to_non_string(s) && !is_base60_float(s);
    let multiline = s.contains('\n');
    let a = analyze(s);

    if multiline && !is_key {
        write_literal(s, indent, out);
        return;
    }
    if !multiline && can_use_plain && a.block_plain_allowed {
        write_folded_text(s, indent, col, false, out);
        return;
    }
    if !multiline && can_use_plain && a.single_quoted_allowed {
        out.push('\'');
        *col += 1;
        write_folded_text(&s.replace('\'', "''"), indent, col, true, out);
        out.push('\'');
        *col += 1;
        return;
    }
    write_double_quoted(s, out);
}

/// Plain and single-quoted scalars are folded at a space once the line has
/// passed the 80 column mark, like libyaml does.
fn write_folded_text(s: &str, indent: usize, col: &mut usize, quoted: bool, out: &mut String) {
    let chars: Vec<char> = s.chars().collect();
    let mut spaces = false;
    for (i, &c) in chars.iter().enumerate() {
        if c == ' ' {
            let next_is_space = chars.get(i + 1) == Some(&' ');
            let edge = i == 0 || i == chars.len() - 1;
            let can_break = !spaces && *col > BEST_WIDTH && !next_is_space && !(quoted && edge);
            if can_break {
                out.push('\n');
                // Continuation lines of a scalar sit one level deeper than
                // the node that owns it.
                pad(indent + 2, out);
                *col = indent + 2;
            } else {
                out.push(c);
                *col += 1;
            }
            spaces = true;
        } else {
            out.push(c);
            *col += 1;
            spaces = false;
        }
    }
}

fn write_double_quoted(s: &str, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\0' => out.push_str("\\0"),
            '\u{7}' => out.push_str("\\a"),
            '\u{8}' => out.push_str("\\b"),
            '\u{b}' => out.push_str("\\v"),
            '\u{c}' => out.push_str("\\f"),
            '\u{1b}' => out.push_str("\\e"),
            c if (c as u32) < 0x20 || c == '\u{7f}' => {
                out.push_str(&format!("\\x{:02X}", c as u32))
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn write_literal(s: &str, indent: usize, out: &mut String) {
    let trailing = s.len() - s.trim_end_matches('\n').len();
    out.push('|');
    if s.starts_with(' ') || s.starts_with('\n') {
        out.push('2');
    }
    match trailing {
        0 => out.push('-'),
        1 => {}
        _ => out.push('+'),
    }
    let body = if trailing > 0 { &s[..s.len() - 1] } else { s };
    for line in body.split('\n') {
        out.push('\n');
        if !line.is_empty() {
            pad(indent + 2, out);
            out.push_str(line);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn st(x: &str) -> Y {
        Y::Str(x.to_string())
    }

    #[test]
    fn quoting_matches_go_yaml() {
        let doc = Y::Seq(vec![
            st("*.hcl"),
            st("**/*.tf*"),
            st("../a/b.hcl"),
            st("true"),
            st("123"),
            st(""),
            st("a: b"),
            st("it's"),
            st("- x"),
            st("-x"),
            st("1.2.3"),
            st("2020-01-01"),
        ]);
        assert_eq!(
            emit(&doc),
            "- '*.hcl'\n- '**/*.tf*'\n- ../a/b.hcl\n- \"true\"\n- \"123\"\n- \"\"\n- 'a: b'\n- it's\n- '- x'\n- -x\n- 1.2.3\n- \"2020-01-01\"\n"
        );
    }

    #[test]
    fn structure_matches_go_yaml() {
        let doc = Y::Map(vec![
            ("version".into(), Y::Int(3)),
            ("automerge".into(), Y::Bool(false)),
            (
                "projects".into(),
                Y::Seq(vec![Y::Map(vec![
                    ("dir".into(), st("a/b")),
                    (
                        "autoplan".into(),
                        Y::Map(vec![
                            ("when_modified".into(), Y::Seq(vec![st("*.hcl")])),
                            ("enabled".into(), Y::Bool(true)),
                        ]),
                    ),
                    ("apply_requirements".into(), Y::Seq(vec![])),
                ])]),
            ),
        ]);
        assert_eq!(
            emit(&doc),
            "automerge: false\nprojects:\n- apply_requirements: []\n  autoplan:\n    enabled: true\n    when_modified:\n    - '*.hcl'\n  dir: a/b\nversion: 3\n"
        );
    }
}
