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

#[cfg(test)]
mod tests {
    use super::*;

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
    }

    #[test]
    fn join_matches_go() {
        assert_eq!(join(&["a", "", "b"]), "a/b");
        assert_eq!(join(&["", ""]), "");
        assert_eq!(join(&["/a/b//sub", "*.tf*"]), "/a/b/sub/*.tf*");
        assert_eq!(join(&["/a/b", "../c"]), "/a/c");
    }
}
