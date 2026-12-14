//! Lexical path helpers with the exact semantics of Go's `path/filepath`
//! on Unix. The generated config is made of paths computed this way, so the
//! port has to reproduce them character for character.

use std::sync::OnceLock;

pub fn is_abs(p: &str) -> bool {
    p.starts_with('/')
}

/// `filepath.Clean`
pub fn clean(p: &str) -> String {
    if p.is_empty() {
        return ".".to_string();
    }
    let rooted = p.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for seg in p.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if let Some(last) = parts.last()
                    && *last != ".."
                {
                    parts.pop();
                    continue;
                }
                if !rooted {
                    parts.push("..");
                }
            }
            s => parts.push(s),
        }
    }
    let joined = parts.join("/");
    if rooted {
        format!("/{joined}")
    } else if joined.is_empty() {
        ".".to_string()
    } else {
        joined
    }
}

/// `filepath.Join`
pub fn join(elems: &[&str]) -> String {
    let non_empty: Vec<&str> = elems.iter().copied().filter(|e| !e.is_empty()).collect();
    if non_empty.is_empty() {
        return String::new();
    }
    clean(&non_empty.join("/"))
}

pub fn join2(a: &str, b: &str) -> String {
    join(&[a, b])
}

/// `filepath.Dir`
pub fn dir(p: &str) -> String {
    match p.rfind('/') {
        Some(i) => clean(&p[..=i]),
        None => ".".to_string(),
    }
}

/// `filepath.Base`
pub fn base(p: &str) -> String {
    if p.is_empty() {
        return ".".to_string();
    }
    let trimmed = p.trim_end_matches('/');
    if trimmed.is_empty() {
        return "/".to_string();
    }
    match trimmed.rfind('/') {
        Some(i) => trimmed[i + 1..].to_string(),
        None => trimmed.to_string(),
    }
}

/// `filepath.Ext`
pub fn ext(p: &str) -> &str {
    let name_start = p.rfind('/').map(|i| i + 1).unwrap_or(0);
    match p[name_start..].rfind('.') {
        Some(i) => &p[name_start + i..],
        None => "",
    }
}

pub fn cwd() -> &'static str {
    static CWD: OnceLock<String> = OnceLock::new();
    CWD.get_or_init(|| {
        std::env::current_dir()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| "/".to_string())
    })
}

/// `filepath.Abs`
pub fn abs(p: &str) -> String {
    if is_abs(p) { clean(p) } else { join2(cwd(), p) }
}

/// `filepath.Rel`
pub fn rel(base_path: &str, target: &str) -> Result<String, String> {
    let base = clean(base_path);
    let targ = clean(target);
    if targ == base {
        return Ok(".".to_string());
    }
    let base = if base == "." { String::new() } else { base };
    let targ = if targ == "." { String::new() } else { targ };
    let base_rooted = base.starts_with('/');
    let targ_rooted = targ.starts_with('/');
    if base_rooted != targ_rooted {
        return Err(format!("Rel: can't make {target} relative to {base_path}"));
    }
    let b: Vec<&str> = base.split('/').filter(|s| !s.is_empty()).collect();
    let t: Vec<&str> = targ.split('/').filter(|s| !s.is_empty()).collect();
    let mut common = 0;
    while common < b.len() && common < t.len() && b[common] == t[common] {
        common += 1;
    }
    if b[common..].contains(&"..") {
        return Err(format!("Rel: can't make {target} relative to {base_path}"));
    }
    let mut out: Vec<&str> = vec![".."; b.len() - common];
    out.extend_from_slice(&t[common..]);
    if out.is_empty() {
        Ok(".".to_string())
    } else {
        Ok(out.join("/"))
    }
}

/// Go's `utf8.DecodeRune`: the character at the start of `s` and its
/// length; U+FFFD and 1 for a byte that starts no character.
fn decode_rune(s: &[u8]) -> (u32, usize) {
    let Some(&lead) = s.first() else {
        return (0xFFFD, 0);
    };
    let need = match lead {
        0x00..=0x7F => return (lead as u32, 1),
        0xC2..=0xDF => 2,
        0xE0..=0xEF => 3,
        0xF0..=0xF4 => 4,
        _ => return (0xFFFD, 1),
    };
    match s
        .get(..need)
        .and_then(|seq| std::str::from_utf8(seq).ok())
        .and_then(|seq| seq.chars().next())
    {
        Some(c) => (c as u32, need),
        None => (0xFFFD, 1),
    }
}

/// `path.Match` (and `filepath.Match` on Unix): `*` and `?` do not cross a
/// `/`, `[...]` is a class (`^` negates it), `\` escapes. `None` is Go's
/// `ErrBadPattern`.
pub fn glob_match(pattern: &str, name: &str) -> Option<bool> {
    let mut pattern = pattern.as_bytes();
    let mut name = name.as_bytes();
    'pattern: while !pattern.is_empty() {
        let (star, chunk, rest) = scan_chunk(pattern);
        pattern = rest;
        if star && chunk.is_empty() {
            // A trailing `*` takes the rest of the name, unless it has a `/`.
            return Some(!name.contains(&b'/'));
        }
        let (t, ok) = match_chunk(chunk, name)?;
        // The last chunk has to use up the name; if it does not, the star
        // may still find a place where it does.
        if ok && (t.is_empty() || !pattern.is_empty()) {
            name = t;
            continue;
        }
        if star {
            let mut i = 0;
            while i < name.len() && name[i] != b'/' {
                let (t, ok) = match_chunk(chunk, &name[i + 1..])?;
                if ok && !(pattern.is_empty() && !t.is_empty()) {
                    name = t;
                    continue 'pattern;
                }
                i += 1;
            }
        }
        // No match. The rest of the pattern still has to be well formed.
        while !pattern.is_empty() {
            let (_, chunk, rest) = scan_chunk(pattern);
            pattern = rest;
            match_chunk(chunk, b"")?;
        }
        return Some(false);
    }
    Some(name.is_empty())
}

/// Splits off the leading stars and the text up to the next star outside a
/// class.
fn scan_chunk(mut pattern: &[u8]) -> (bool, &[u8], &[u8]) {
    let mut star = false;
    while pattern.first() == Some(&b'*') {
        pattern = &pattern[1..];
        star = true;
    }
    let mut in_range = false;
    let mut i = 0;
    while i < pattern.len() {
        match pattern[i] {
            b'\\' if i + 1 < pattern.len() => i += 1,
            b'[' => in_range = true,
            b']' => in_range = false,
            b'*' if !in_range => break,
            _ => {}
        }
        i += 1;
    }
    (star, &pattern[..i], &pattern[i..])
}

/// Matches a chunk without stars at the start of `s`; returns what is left
/// of `s`. After a mismatch the chunk is still read to its end, to find a
/// malformed pattern.
fn match_chunk<'a>(mut chunk: &[u8], mut s: &'a [u8]) -> Option<(&'a [u8], bool)> {
    let mut failed = false;
    while !chunk.is_empty() {
        if !failed && s.is_empty() {
            failed = true;
        }
        match chunk[0] {
            b'[' => {
                let mut r = 0;
                if !failed {
                    let (c, n) = decode_rune(s);
                    r = c;
                    s = &s[n..];
                }
                chunk = &chunk[1..];
                let negated = chunk.first() == Some(&b'^');
                if negated {
                    chunk = &chunk[1..];
                }
                let mut matched = false;
                let mut ranges = 0;
                loop {
                    if chunk.first() == Some(&b']') && ranges > 0 {
                        chunk = &chunk[1..];
                        break;
                    }
                    let (lo, rest) = class_char(chunk)?;
                    chunk = rest;
                    let mut hi = lo;
                    if chunk[0] == b'-' {
                        let (c, rest) = class_char(&chunk[1..])?;
                        hi = c;
                        chunk = rest;
                    }
                    if lo <= r && r <= hi {
                        matched = true;
                    }
                    ranges += 1;
                }
                if matched == negated {
                    failed = true;
                }
            }
            b'?' => {
                if !failed {
                    if s[0] == b'/' {
                        failed = true;
                    }
                    let (_, n) = decode_rune(s);
                    s = &s[n..];
                }
                chunk = &chunk[1..];
            }
            first => {
                if first == b'\\' {
                    chunk = &chunk[1..];
                    if chunk.is_empty() {
                        return None;
                    }
                }
                if !failed {
                    if chunk[0] != s[0] {
                        failed = true;
                    }
                    s = &s[1..];
                }
                chunk = &chunk[1..];
            }
        }
    }
    Some(if failed { (&[], false) } else { (s, true) })
}

/// One character of a class, and what follows it, which cannot be nothing.
fn class_char(mut chunk: &[u8]) -> Option<(u32, &[u8])> {
    if matches!(chunk.first(), None | Some(b'-' | b']')) {
        return None;
    }
    if chunk[0] == b'\\' {
        chunk = &chunk[1..];
        if chunk.is_empty() {
            return None;
        }
    }
    let (r, n) = decode_rune(chunk);
    if (r == 0xFFFD && n == 1) || chunk.len() == n {
        return None;
    }
    Some((r, &chunk[n..]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glob_match_follows_go() {
        for (pattern, name, want) in [
            ("*.hcl", "a.hcl", Some(true)),
            ("*.hcl", "a/b.hcl", Some(false)),
            ("*.tf*", "main.tf.json", Some(true)),
            ("*.tf*", "main.hcl", Some(false)),
            ("*", "", Some(true)),
            ("a*b*c", "axxbyyc", Some(true)),
            ("a**b", "axxb", Some(true)),
            ("a?c", "abc", Some(true)),
            ("a?c", "a/c", Some(false)),
            ("[a-c]x", "bx", Some(true)),
            ("[^a-c]x", "bx", Some(false)),
            ("[^a-c]x", "dx", Some(true)),
            ("[!a]", "!", Some(true)),
            ("a\\*b", "a*b", Some(true)),
            ("a\\*b", "axb", Some(false)),
            ("depender*", "depender_on_depender", Some(true)),
            ("[", "a", None),
            ("[a", "a", None),
            ("a\\", "a", None),
            ("x[", "a", None),
            ("[]a]", "]", None),
            ("\u{e9}?", "\u{e9}\u{e8}", Some(true)),
        ] {
            assert_eq!(glob_match(pattern, name), want, "{pattern} {name}");
        }
    }

    #[test]
    fn clean_matches_go() {
        assert_eq!(clean(""), ".");
        assert_eq!(clean("a//b/./c/.."), "a/b");
        assert_eq!(clean("/../a"), "/a");
        assert_eq!(clean("../../a"), "../../a");
        assert_eq!(clean("a/../.."), "..");
        assert_eq!(clean("/"), "/");
        assert_eq!(clean("a/"), "a");
    }

    #[test]
    fn dir_base_match_go() {
        assert_eq!(dir("/a/b/c.hcl"), "/a/b");
        assert_eq!(dir("c.hcl"), ".");
        assert_eq!(dir("/c.hcl"), "/");
        assert_eq!(dir("/a/b/"), "/a/b");
        assert_eq!(base("/a/b/"), "b");
        assert_eq!(base(""), ".");
        assert_eq!(base("///"), "/");
        assert_eq!(ext("a/b.tf.json"), ".json");
        assert_eq!(ext("a.b/c"), "");
    }

    #[test]
    fn rel_matches_go() {
        assert_eq!(rel("/a/b", "/a/b/c").unwrap(), "c");
        assert_eq!(rel("/a/b", "/a/c/d").unwrap(), "../c/d");
        assert_eq!(rel("/a/b", "/a/b").unwrap(), ".");
        assert_eq!(rel("/a/b/", "/x/*.tf*").unwrap(), "../../x/*.tf*");
        assert!(rel("/a", "b").is_err());
        assert_eq!(rel("a/b", ".").unwrap(), "../..");
        assert_eq!(rel(".", "a/b").unwrap(), "a/b");
        assert_eq!(rel("a", "../b").unwrap(), "../../b");
        assert!(rel("../a", "b").is_err());
    }

    #[test]
    fn join_matches_go() {
        assert_eq!(join(&["a", "", "b"]), "a/b");
        assert_eq!(join(&["", ""]), "");
        assert_eq!(join(&["/a/b//sub", "*.tf*"]), "/a/b/sub/*.tf*");
        assert_eq!(join(&["/a/b", "../c"]), "/a/c");
    }
}
