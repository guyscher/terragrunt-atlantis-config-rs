//! Compiled expression tree.
//!
//! Files are parsed once into this representation, where templates are
//! already split into parts. Evaluating a file many times (once per child
//! that includes it) then never touches the parser again.

use crate::value::Value;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum UnOp {
    Neg,
    Not,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum BinOp {
    Eq,
    NotEq,
    LessEq,
    GreaterEq,
    Less,
    Greater,
    Plus,
    Minus,
    Mul,
    Div,
    Mod,
    And,
    Or,
}

#[derive(Debug, Clone)]
pub enum Expr {
    Lit(Value),
    Array(Vec<Expr>),
    Object(Vec<(Expr, Expr)>),
    Template(Tpl),
    Var(String),
    Traversal(Box<Expr>, Vec<TravOp>),
    Call {
        name: String,
        args: Vec<Expr>,
        expand: bool,
    },
    Cond(Box<Expr>, Box<Expr>, Box<Expr>),
    Unary(UnOp, Box<Expr>),
    Binary(Box<Expr>, BinOp, Box<Expr>),
    For(Box<ForExpr>),
}

#[derive(Debug, Clone)]
pub enum TravOp {
    Attr(String),
    Index(Expr),
    Splat,
}

#[derive(Debug, Clone)]
pub struct ForExpr {
    pub key_var: Option<String>,
    pub value_var: String,
    pub collection: Expr,
    pub key_expr: Option<Expr>,
    pub value_expr: Expr,
    pub grouping: bool,
    pub cond: Option<Expr>,
}

#[derive(Debug, Clone, Default)]
pub struct Tpl(pub Vec<TplEl>);

#[derive(Debug, Clone)]
pub enum TplEl {
    Lit(String),
    Interp(Expr),
    If {
        cond: Expr,
        then: Tpl,
        otherwise: Option<Tpl>,
    },
    For {
        key_var: Option<String>,
        value_var: String,
        collection: Expr,
        body: Tpl,
    },
}

/// A reference to a root variable found in an expression: the root name and
/// the first attribute accessed on it, if any.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct VarRef {
    pub root: String,
    pub path: Vec<String>,
}

/// Collect every free variable reference in `e`, skipping names bound by
/// enclosing `for` expressions. Mirrors `hcl.Expression.Variables()`.
pub fn collect_vars(e: &Expr, bound: &mut Vec<String>, out: &mut Vec<VarRef>) {
    match e {
        Expr::Lit(_) => {}
        Expr::Array(items) => items.iter().for_each(|i| collect_vars(i, bound, out)),
        Expr::Object(items) => {
            for (k, v) in items {
                collect_vars(k, bound, out);
                collect_vars(v, bound, out);
            }
        }
        Expr::Template(t) => collect_tpl_vars(t, bound, out),
        Expr::Var(name) => {
            if !bound.contains(name) {
                out.push(VarRef {
                    root: name.clone(),
                    path: vec![],
                });
            }
        }
        Expr::Traversal(base, ops) => {
            if let Expr::Var(name) = &**base {
                if !bound.contains(name) {
                    let mut path = Vec::new();
                    for op in ops {
                        match op {
                            TravOp::Attr(a) => path.push(a.clone()),
                            TravOp::Index(Expr::Lit(Value::Str(s))) => path.push(s.to_string()),
                            _ => break,
                        }
                    }
                    out.push(VarRef {
                        root: name.clone(),
                        path,
                    });
                }
            } else {
                collect_vars(base, bound, out);
            }
            for op in ops {
                if let TravOp::Index(ie) = op {
                    collect_vars(ie, bound, out);
                }
            }
        }
        Expr::Call { args, .. } => args.iter().for_each(|a| collect_vars(a, bound, out)),
        Expr::Cond(c, t, f) => {
            collect_vars(c, bound, out);
            collect_vars(t, bound, out);
            collect_vars(f, bound, out);
        }
        Expr::Unary(_, x) => collect_vars(x, bound, out),
        Expr::Binary(l, _, r) => {
            collect_vars(l, bound, out);
            collect_vars(r, bound, out);
        }
        Expr::For(f) => {
            collect_vars(&f.collection, bound, out);
            let before = bound.len();
            if let Some(k) = &f.key_var {
                bound.push(k.clone());
            }
            bound.push(f.value_var.clone());
            if let Some(k) = &f.key_expr {
                collect_vars(k, bound, out);
            }
            collect_vars(&f.value_expr, bound, out);
            if let Some(c) = &f.cond {
                collect_vars(c, bound, out);
            }
            bound.truncate(before);
        }
    }
}

/// True when `e` can be evaluated without an evaluation context: it calls
/// no function and reads no variable other than those its own `for`
/// expressions bind.
pub fn is_static(e: &Expr) -> bool {
    let mut vars = Vec::new();
    collect_vars(e, &mut Vec::new(), &mut vars);
    vars.is_empty() && !has_call(e)
}

fn has_call(e: &Expr) -> bool {
    match e {
        Expr::Lit(_) | Expr::Var(_) => false,
        Expr::Call { .. } => true,
        Expr::Array(items) => items.iter().any(has_call),
        Expr::Object(items) => items.iter().any(|(k, v)| has_call(k) || has_call(v)),
        Expr::Template(t) => tpl_has_call(t),
        Expr::Traversal(base, ops) => {
            has_call(base)
                || ops
                    .iter()
                    .any(|op| matches!(op, TravOp::Index(ie) if has_call(ie)))
        }
        Expr::Cond(c, t, f) => has_call(c) || has_call(t) || has_call(f),
        Expr::Unary(_, x) => has_call(x),
        Expr::Binary(l, _, r) => has_call(l) || has_call(r),
        Expr::For(f) => {
            has_call(&f.collection)
                || f.key_expr.as_ref().is_some_and(has_call)
                || has_call(&f.value_expr)
                || f.cond.as_ref().is_some_and(has_call)
        }
    }
}

fn tpl_has_call(t: &Tpl) -> bool {
    t.0.iter().any(|el| match el {
        TplEl::Lit(_) => false,
        TplEl::Interp(e) => has_call(e),
        TplEl::If {
            cond,
            then,
            otherwise,
        } => has_call(cond) || tpl_has_call(then) || otherwise.as_ref().is_some_and(tpl_has_call),
        TplEl::For {
            collection, body, ..
        } => has_call(collection) || tpl_has_call(body),
    })
}

fn collect_tpl_vars(t: &Tpl, bound: &mut Vec<String>, out: &mut Vec<VarRef>) {
    for el in &t.0 {
        match el {
            TplEl::Lit(_) => {}
            TplEl::Interp(e) => collect_vars(e, bound, out),
            TplEl::If {
                cond,
                then,
                otherwise,
            } => {
                collect_vars(cond, bound, out);
                collect_tpl_vars(then, bound, out);
                if let Some(o) = otherwise {
                    collect_tpl_vars(o, bound, out);
                }
            }
            TplEl::For {
                key_var,
                value_var,
                collection,
                body,
            } => {
                collect_vars(collection, bound, out);
                let before = bound.len();
                if let Some(k) = key_var {
                    bound.push(k.clone());
                }
                bound.push(value_var.clone());
                collect_tpl_vars(body, bound, out);
                bound.truncate(before);
            }
        }
    }
}
