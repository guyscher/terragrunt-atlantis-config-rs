//! Reads a terragrunt configuration file (HCL or JSON syntax) into the
//! pieces the generator cares about, with every expression pre-compiled.

use crate::ast::{self, Expr, VarRef};
use crate::hclparse::{self, Block, Body};
use crate::paths;
use crate::value::Res;
use std::collections::BTreeSet;

#[derive(Debug, Default)]
pub struct IncludeBlock {
    pub name: String,
    pub path: Option<Expr>,
    pub expose: Option<Expr>,
    pub merge_strategy: Option<Expr>,
}

#[derive(Debug)]
pub struct LocalAttr {
    pub name: String,
    pub expr: Expr,
    pub refs: Vec<VarRef>,
}

#[derive(Debug, Default)]
pub struct AttrBlock {
    pub labels: Vec<String>,
    pub attrs: Vec<(String, Expr)>,
    pub blocks: Vec<(String, AttrBlock)>,
}

impl AttrBlock {
    pub fn attr(&self, name: &str) -> Option<&Expr> {
        self.attrs.iter().find(|(k, _)| k == name).map(|(_, e)| e)
    }
}

/// Which attributes of an exposed include a file reads.
#[derive(Debug, Clone, PartialEq)]
pub enum FieldNeed {
    All,
    Some(BTreeSet<String>),
}

#[derive(Debug, Default)]
pub struct ParsedFile {
    pub path: String,
    pub includes: Vec<IncludeBlock>,
    pub locals: Option<Vec<LocalAttr>>,
    pub dependency_blocks: Vec<AttrBlock>,
    pub dependencies: Option<AttrBlock>,
    pub terraform: Option<AttrBlock>,
    pub features: Vec<AttrBlock>,
    pub inputs: Option<Expr>,
    pub top_attrs: Vec<(String, Expr)>,
    pub other_blocks: Vec<(String, AttrBlock)>,
    /// Every reference to the `include` variable anywhere in the file.
    pub include_refs: Vec<Vec<String>>,
}

impl ParsedFile {
    /// Fields of the include named `name` that this file reads. `bare` is
    /// true when the file has a single unlabelled include, in which case
    /// `include.locals` addresses the include directly.
    pub fn include_need(&self, name: &str, bare: bool) -> FieldNeed {
        let mut set = BTreeSet::new();
        for path in &self.include_refs {
            if bare {
                match path.first() {
                    Some(f) => {
                        set.insert(f.clone());
                    }
                    None => return FieldNeed::All,
                }
            } else {
                match path.first() {
                    None => return FieldNeed::All,
                    Some(n) if n == name => match path.get(1) {
                        Some(f) => {
                            set.insert(f.clone());
                        }
                        None => return FieldNeed::All,
                    },
                    Some(_) => {}
                }
            }
        }
        FieldNeed::Some(set)
    }
}

pub fn parse_file(path: &str) -> Res<ParsedFile> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("open {path}: {e}"))?;
    parse_str(path, &text)
}

pub fn parse_str(path: &str, text: &str) -> Res<ParsedFile> {
    let mut file = if paths::ext(path) == ".json" {
        crate::json_cfg::parse(path, text)?
    } else {
        let body = hclparse::parse(text).map_err(|e| format!("{path}: {e}"))?;
        lower(path, body)?
    };
    file.path = path.to_string();
    finish(&mut file);
    Ok(file)
}

fn lower_block(b: Block) -> AttrBlock {
    AttrBlock {
        labels: b.labels,
        attrs: b.body.attrs,
        blocks: b
            .body
            .blocks
            .into_iter()
            .map(|nb| (nb.kind.clone(), lower_block(nb)))
            .collect(),
    }
}

fn lower(path: &str, body: Body) -> Res<ParsedFile> {
    let mut f = ParsedFile::default();
    let mut locals_blocks = 0;
    let mut bare_includes = 0;
    for (key, e) in body.attrs {
        if key == "inputs" {
            f.inputs = Some(e);
        } else {
            f.top_attrs.push((key, e));
        }
    }
    for b in body.blocks {
        let kind = b.kind.clone();
        let blk = lower_block(b);
        match kind.as_str() {
            "include" => {
                if blk.labels.is_empty() {
                    bare_includes += 1;
                    if bare_includes > 1 {
                        return Err(format!(
                            "{path}: Multiple bare include blocks (include blocks without label) is not supported."
                        ));
                    }
                }
                f.includes.push(include_from(blk));
            }
            "locals" => {
                locals_blocks += 1;
                if locals_blocks > 1 {
                    return Err(format!(
                        "{path}: Multiple locals block: only one locals block is allowed"
                    ));
                }
                f.locals = Some(locals_from(blk));
            }
            "dependency" => f.dependency_blocks.push(blk),
            "dependencies" => f.dependencies = Some(blk),
            "terraform" => f.terraform = Some(blk),
            "feature" => f.features.push(blk),
            _ => f.other_blocks.push((kind, blk)),
        }
    }
    Ok(f)
}

pub fn include_from(mut blk: AttrBlock) -> IncludeBlock {
    let mut inc = IncludeBlock {
        name: blk.labels.first().cloned().unwrap_or_default(),
        ..Default::default()
    };
    for (k, e) in blk.attrs.drain(..) {
        match k.as_str() {
            "path" => inc.path = Some(e),
            "expose" => inc.expose = Some(e),
            "merge_strategy" => inc.merge_strategy = Some(e),
            _ => {}
        }
    }
    inc
}

pub fn locals_from(blk: AttrBlock) -> Vec<LocalAttr> {
    blk.attrs
        .into_iter()
        .map(|(name, expr)| {
            let mut refs = Vec::new();
            ast::collect_vars(&expr, &mut Vec::new(), &mut refs);
            LocalAttr { name, expr, refs }
        })
        .collect()
}

fn collect_block(b: &AttrBlock, out: &mut Vec<VarRef>) {
    for (_, e) in &b.attrs {
        ast::collect_vars(e, &mut Vec::new(), out);
    }
    for (_, nb) in &b.blocks {
        collect_block(nb, out);
    }
}

fn finish(f: &mut ParsedFile) {
    let mut refs: Vec<VarRef> = Vec::new();
    if let Some(locals) = &f.locals {
        for l in locals {
            refs.extend(l.refs.iter().cloned());
        }
    }
    for b in &f.dependency_blocks {
        collect_block(b, &mut refs);
    }
    for b in f.dependencies.iter().chain(f.terraform.iter()) {
        collect_block(b, &mut refs);
    }
    for (_, b) in &f.other_blocks {
        collect_block(b, &mut refs);
    }
    if let Some(e) = &f.inputs {
        ast::collect_vars(e, &mut Vec::new(), &mut refs);
    }
    for (_, e) in &f.top_attrs {
        ast::collect_vars(e, &mut Vec::new(), &mut refs);
    }
    f.include_refs = refs
        .into_iter()
        .filter(|r| r.root == "include")
        .map(|r| r.path)
        .collect();
}
