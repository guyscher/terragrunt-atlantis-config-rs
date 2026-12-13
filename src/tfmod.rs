//! Finds local `module` calls in Terraform code, so that a project is
//! re-planned when a module it uses by relative path changes.

use crate::ast::Expr;
use crate::paths;
use crate::value::Res;
use crate::value::Value;
use dashmap::DashMap;
use regex::Regex;
use std::collections::BTreeSet;
use std::sync::LazyLock;

static CALLS: LazyLock<DashMap<String, Res<Vec<String>>>> = LazyLock::new(DashMap::new);

static MODULE_HEADER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?m)^[ \t]*module[ \t]+"[^"\n]+"[ \t]*\{"#).unwrap());
static SOURCE_ATTR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?m)^[ \t]*source[ \t]*=[ \t]*"([^"\n]*)""#).unwrap());

pub fn is_local_source(raw: &str) -> bool {
    ["./", "../", ".\\", "..\\"]
        .iter()
        .any(|p| raw.starts_with(p))
}

fn is_ignored_file(name: &str) -> bool {
    name.starts_with('.') || name.ends_with('~') || (name.starts_with('#') && name.ends_with('#'))
}

fn sources_from_hcl(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    if !text.contains("module") {
        return out;
    }
    match crate::hclparse::parse(text) {
        Ok(body) => {
            for b in &body.blocks {
                if b.kind != "module" {
                    continue;
                }
                for (key, expr) in &b.body.attrs {
                    if key == "source"
                        && let Expr::Lit(Value::Str(src)) = expr
                    {
                        out.push(src.to_string());
                    }
                }
            }
        }
        Err(_) => {
            // Terraform's own loader is more forgiving than a strict HCL
            // parse, so fall back to scanning for module blocks.
            for m in MODULE_HEADER.find_iter(text) {
                let rest = &text[m.end()..];
                let end = rest.find("\n}").unwrap_or(rest.len());
                if let Some(c) = SOURCE_ATTR.captures(&rest[..end]) {
                    out.push(c[1].to_string());
                }
            }
        }
    }
    out
}

fn sources_from_json(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let Ok(doc) = serde_json::from_str::<serde_json::Value>(text) else {
        return out;
    };
    fn walk(v: &serde_json::Value, out: &mut Vec<String>) {
        match v {
            serde_json::Value::Array(items) => items.iter().for_each(|i| walk(i, out)),
            serde_json::Value::Object(o) => {
                if let Some(serde_json::Value::String(s)) = o.get("source") {
                    out.push(s.clone());
                }
            }
            _ => {}
        }
    }
    match doc.get("module") {
        Some(serde_json::Value::Object(mods)) => mods.values().for_each(|m| walk(m, &mut out)),
        Some(serde_json::Value::Array(items)) => {
            for item in items {
                if let serde_json::Value::Object(mods) = item {
                    mods.values().for_each(|m| walk(m, &mut out));
                }
            }
        }
        _ => {}
    }
    out
}

/// The `source` of every module call in the Terraform files of `dir`.
fn module_call_sources(dir: &str) -> Res<Vec<String>> {
    if let Some(v) = CALLS.get(dir) {
        return v.clone();
    }
    let result = (|| {
        let entries = std::fs::read_dir(dir).map_err(|_| {
            format!(
                "Failed to read module directory: Module directory {dir} does not exist or cannot be read."
            )
        })?;
        let mut names: Vec<String> = entries
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().map(|t| !t.is_dir()).unwrap_or(false))
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| (n.ends_with(".tf") || n.ends_with(".tf.json")) && !is_ignored_file(n))
            .collect();
        names.sort();
        let mut out = Vec::new();
        for name in names {
            let Ok(text) = std::fs::read_to_string(paths::join2(dir, &name)) else {
                continue;
            };
            if name.ends_with(".json") {
                out.extend(sources_from_json(&text));
            } else {
                out.extend(sources_from_hcl(&text));
            }
        }
        Ok(out)
    })();
    CALLS.insert(dir.to_string(), result.clone());
    result
}

fn collect(dir: &str, depth: usize, seen: &mut BTreeSet<String>) -> Res<()> {
    if depth > 64 {
        return Err(format!("module nesting too deep at {dir}"));
    }
    let mut local: BTreeSet<String> = BTreeSet::new();
    for source in module_call_sources(dir)? {
        if !is_local_source(&source) {
            continue;
        }
        let module_path = paths::join2(dir, &source);
        let glob = paths::join2(&module_path, "*.tf*");
        if !local.insert(glob.clone()) {
            continue;
        }
        seen.insert(glob);
        collect(&module_path, depth + 1, seen)?;
    }
    Ok(())
}

/// `<module dir>/*.tf*` globs for every module reachable from `dir` through
/// relative `source` paths, sorted.
pub fn local_module_globs(dir: &str) -> Res<Vec<String>> {
    let mut seen = BTreeSet::new();
    collect(dir, 0, &mut seen)?;
    Ok(seen.into_iter().collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_module_sources() {
        let tf = "module \"a\" {\n  source = \"../mod\"\n  x = 1\n}\nmodule \"b\" {\n  source = \"hashicorp/consul/aws\"\n}\n";
        assert_eq!(sources_from_hcl(tf), vec!["../mod", "hashicorp/consul/aws"]);
        assert!(is_local_source("./x"));
        assert!(!is_local_source("git::https://example.com/x"));
    }

    #[test]
    fn json_module_sources() {
        let j = r#"{"module": {"a": {"source": "./m"}, "b": [{"source": "../n"}]}}"#;
        assert_eq!(sources_from_json(j), vec!["./m", "../n"]);
    }
}
