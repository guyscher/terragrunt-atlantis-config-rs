//! `terragrunt.hcl.json`: the JSON syntax of HCL. Strings are templates,
//! and a block is an object keyed by its labels.

use crate::ast::Expr;
use crate::hclparse::parse_template;
use crate::parse::{AttrBlock, ParsedFile, include_from, locals_from};
use crate::value::{Res, Value};
use serde_json::Value as J;

fn expr(j: &J) -> Res<Expr> {
    Ok(match j {
        J::Null => Expr::Lit(Value::Null),
        J::Bool(b) => Expr::Lit(Value::Bool(*b)),
        J::Number(n) => Expr::Lit(Value::Num(n.as_f64().unwrap_or(0.0))),
        J::String(s) => parse_template(s)?,
        J::Array(a) => Expr::Array(a.iter().map(expr).collect::<Res<_>>()?),
        J::Object(o) => {
            let mut items = Vec::with_capacity(o.len());
            for (k, v) in o {
                items.push((parse_template(k)?, expr(v)?));
            }
            Expr::Object(items)
        }
    })
}

/// Names of nested blocks inside a `terraform` block.
const TERRAFORM_BLOCKS: &[&str] = &["extra_arguments", "before_hook", "after_hook", "error_hook"];

fn block(labels: Vec<String>, j: &J, nested: &[&str]) -> Res<AttrBlock> {
    let J::Object(o) = j else {
        return Err("expected a JSON object for block".into());
    };
    let mut out = AttrBlock {
        labels,
        ..Default::default()
    };
    for (k, v) in o {
        if nested.contains(&k.as_str()) {
            for b in labelled_blocks(v, &[])? {
                out.blocks.push((k.clone(), b));
            }
        } else {
            out.attrs.push((k.clone(), expr(v)?));
        }
    }
    Ok(out)
}

/// `{"label": {...}}`, or an array of such objects.
fn labelled_blocks(j: &J, nested: &[&str]) -> Res<Vec<AttrBlock>> {
    let mut out = Vec::new();
    match j {
        J::Array(items) => {
            for i in items {
                out.extend(labelled_blocks(i, nested)?);
            }
        }
        J::Object(o) => {
            for (label, body) in o {
                match body {
                    J::Array(items) => {
                        for i in items {
                            out.push(block(vec![label.clone()], i, nested)?);
                        }
                    }
                    other => out.push(block(vec![label.clone()], other, nested)?),
                }
            }
        }
        _ => return Err("expected a JSON object for labelled block".into()),
    }
    Ok(out)
}

fn unlabelled_blocks(j: &J, nested: &[&str]) -> Res<Vec<AttrBlock>> {
    match j {
        J::Array(items) => items.iter().map(|i| block(vec![], i, nested)).collect(),
        other => Ok(vec![block(vec![], other, nested)?]),
    }
}

fn is_bare_include(j: &J) -> bool {
    matches!(j, J::Object(o) if matches!(o.get("path"), Some(J::String(_))))
}

pub fn parse(path: &str, text: &str) -> Res<ParsedFile> {
    let doc: J = serde_json::from_str(text).map_err(|e| format!("{path}: {e}"))?;
    let J::Object(top) = doc else {
        return Err(format!("{path}: expected a JSON object at the top level"));
    };
    let mut f = ParsedFile::default();
    for (key, val) in &top {
        match key.as_str() {
            "include" => {
                let bare = match val {
                    J::Array(items) if items.len() == 1 && is_bare_include(&items[0]) => {
                        Some(&items[0])
                    }
                    v if is_bare_include(v) => Some(v),
                    _ => None,
                };
                match bare {
                    Some(b) => f.includes.push(include_from(block(vec![], b, &[])?)),
                    None => {
                        for b in labelled_blocks(val, &[])? {
                            f.includes.push(include_from(b));
                        }
                    }
                }
            }
            "locals" => {
                let mut blocks = unlabelled_blocks(val, &[])?;
                if blocks.len() > 1 {
                    return Err(format!(
                        "{path}: Multiple locals block: only one locals block is allowed"
                    ));
                }
                if let Some(b) = blocks.pop() {
                    f.locals = Some(locals_from(b));
                }
            }
            "dependency" => f.dependency_blocks.extend(labelled_blocks(val, &[])?),
            "dependencies" => f.dependencies = unlabelled_blocks(val, &[])?.pop(),
            "terraform" => f.terraform = unlabelled_blocks(val, TERRAFORM_BLOCKS)?.pop(),
            "feature" => f.features.extend(labelled_blocks(val, &[])?),
            "inputs" => f.inputs = Some(expr(val)?),
            "generate" => {
                for b in labelled_blocks(val, &[])? {
                    f.other_blocks.push((key.clone(), b));
                }
            }
            "remote_state" => {
                for b in unlabelled_blocks(val, &[])? {
                    f.other_blocks.push((key.clone(), b));
                }
            }
            _ => f.top_attrs.push((key.clone(), expr(val)?)),
        }
    }
    Ok(f)
}
