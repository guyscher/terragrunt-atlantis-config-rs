//! Expression evaluator.

use crate::ast::{BinOp, Expr, ForExpr, Tpl, TplEl, TravOp, UnOp};
use crate::funcs;
use crate::value::{Res, Value, fmt_num};
use std::collections::BTreeMap;

/// Supplies the functions that depend on where evaluation happens
/// (terragrunt helpers such as `find_in_parent_folders`).
pub trait Host {
    /// Returns `None` when `name` is not a host function.
    fn call(&self, name: &str, args: &[Value]) -> Option<Res<Value>>;
    /// Directory that relative paths in filesystem functions resolve against.
    fn base_dir(&self) -> &str;
}

pub struct Eval<'a> {
    roots: &'a BTreeMap<String, Value>,
    stack: Vec<(String, Value)>,
    host: &'a dyn Host,
}

impl<'a> Eval<'a> {
    pub fn new(roots: &'a BTreeMap<String, Value>, host: &'a dyn Host) -> Self {
        Eval {
            roots,
            stack: Vec::new(),
            host,
        }
    }

    fn lookup(&self, name: &str) -> Res<Value> {
        for (k, v) in self.stack.iter().rev() {
            if k == name {
                return Ok(v.clone());
            }
        }
        self.roots
            .get(name)
            .cloned()
            .ok_or_else(|| format!("Unknown variable: there is no variable named \"{name}\""))
    }

    pub fn eval(&mut self, e: &Expr) -> Res<Value> {
        match e {
            Expr::Lit(v) => Ok(v.clone()),
            Expr::Array(items) => {
                let mut out = Vec::with_capacity(items.len());
                for i in items {
                    out.push(self.eval(i)?);
                }
                Ok(Value::list(out))
            }
            Expr::Object(items) => {
                let mut out = BTreeMap::new();
                for (k, v) in items {
                    let key = self.eval(k)?;
                    let key = key
                        .to_string_lossy()
                        .map_err(|e| format!("invalid object key: {e}"))?;
                    out.insert(key, self.eval(v)?);
                }
                Ok(Value::map(out))
            }
            Expr::Template(t) => self.eval_template(t),
            Expr::Var(name) => self.lookup(name),
            Expr::Traversal(base, ops) => {
                let v = self.eval(base)?;
                self.traverse(v, ops)
            }
            Expr::Call { name, args, expand } => self.call(name, args, *expand),
            Expr::Cond(c, t, f) => {
                let cond = self.eval(c)?;
                if matches!(cond, Value::Null) {
                    return Err("Null condition: the condition value is null".into());
                }
                if cond
                    .to_bool()
                    .map_err(|e| format!("Incorrect condition type: {e}"))?
                {
                    self.eval(t)
                } else {
                    self.eval(f)
                }
            }
            Expr::Unary(op, x) => {
                let v = self.eval(x)?;
                match op {
                    UnOp::Neg => Ok(Value::Num(-v.to_num()?)),
                    UnOp::Not => Ok(Value::Bool(!v.to_bool()?)),
                }
            }
            Expr::Binary(l, op, r) => {
                let lv = self.eval(l)?;
                let rv = self.eval(r)?;
                binary(&lv, *op, &rv)
            }
            Expr::For(f) => self.eval_for(f),
        }
    }

    fn traverse(&mut self, mut v: Value, ops: &[TravOp]) -> Res<Value> {
        for (i, op) in ops.iter().enumerate() {
            match op {
                TravOp::Attr(name) => v = get_attr(&v, name)?,
                TravOp::Index(ie) => {
                    let idx = self.eval(ie)?;
                    v = get_index(&v, &idx)?;
                }
                TravOp::Splat => {
                    let rest = &ops[i + 1..];
                    let items: Vec<Value> = match &v {
                        Value::Null => vec![],
                        Value::List(l) => l.to_vec(),
                        other => vec![other.clone()],
                    };
                    let mut out = Vec::with_capacity(items.len());
                    for item in items {
                        out.push(self.traverse(item, rest)?);
                    }
                    return Ok(Value::list(out));
                }
            }
        }
        Ok(v)
    }

    fn eval_template(&mut self, t: &Tpl) -> Res<Value> {
        // A template that is exactly one interpolation yields the value
        // itself, keeping its type.
        if t.0.len() == 1
            && let TplEl::Interp(e) = &t.0[0]
        {
            return self.eval(e);
        }
        let mut out = String::new();
        self.render(t, &mut out)?;
        Ok(Value::str(out))
    }

    fn render(&mut self, t: &Tpl, out: &mut String) -> Res<()> {
        for el in &t.0 {
            match el {
                TplEl::Lit(s) => out.push_str(s),
                TplEl::Interp(e) => {
                    let v = self.eval(e)?;
                    match &v {
                        Value::Str(s) => out.push_str(s),
                        Value::Num(n) => out.push_str(&fmt_num(*n)),
                        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
                        Value::Null => {
                            return Err("Invalid template interpolation value: \
                                        the expression result is null"
                                .into());
                        }
                        other => {
                            return Err(format!(
                                "Invalid template interpolation value: cannot include \
                                 the given value in a string template: string required, got {}",
                                other.type_name()
                            ));
                        }
                    }
                }
                TplEl::If {
                    cond,
                    then,
                    otherwise,
                } => {
                    if self.eval(cond)?.to_bool()? {
                        self.render(then, out)?;
                    } else if let Some(o) = otherwise {
                        self.render(o, out)?;
                    }
                }
                TplEl::For {
                    key_var,
                    value_var,
                    collection,
                    body,
                } => {
                    let coll = self.eval(collection)?;
                    for (k, v) in iterate(&coll)? {
                        let depth = self.stack.len();
                        if let Some(kv) = key_var {
                            self.stack.push((kv.clone(), k));
                        }
                        self.stack.push((value_var.clone(), v));
                        let r = self.render(body, out);
                        self.stack.truncate(depth);
                        r?;
                    }
                }
            }
        }
        Ok(())
    }

    fn eval_for(&mut self, f: &ForExpr) -> Res<Value> {
        let coll = self.eval(&f.collection)?;
        let mut list_out: Vec<Value> = Vec::new();
        let mut map_out: BTreeMap<String, Value> = BTreeMap::new();
        let mut groups: BTreeMap<String, Vec<Value>> = BTreeMap::new();
        for (k, v) in iterate(&coll)? {
            let depth = self.stack.len();
            if let Some(kv) = &f.key_var {
                self.stack.push((kv.clone(), k));
            }
            self.stack.push((f.value_var.clone(), v));
            let r = (|| -> Res<()> {
                if let Some(c) = &f.cond
                    && !self.eval(c)?.to_bool()?
                {
                    return Ok(());
                }
                match &f.key_expr {
                    Some(ke) => {
                        let key = self.eval(ke)?.to_string_lossy()?;
                        let val = self.eval(&f.value_expr)?;
                        if f.grouping {
                            groups.entry(key).or_default().push(val);
                        } else {
                            if map_out.contains_key(&key) {
                                return Err(format!(
                                    "Duplicate object key: two different items produced \
                                     the key \"{key}\" in this 'for' expression"
                                ));
                            }
                            map_out.insert(key, val);
                        }
                    }
                    None => list_out.push(self.eval(&f.value_expr)?),
                }
                Ok(())
            })();
            self.stack.truncate(depth);
            r?;
        }
        if f.key_expr.is_some() {
            if f.grouping {
                Ok(Value::map(
                    groups
                        .into_iter()
                        .map(|(k, v)| (k, Value::list(v)))
                        .collect(),
                ))
            } else {
                Ok(Value::map(map_out))
            }
        } else {
            Ok(Value::list(list_out))
        }
    }

    fn call(&mut self, name: &str, arg_exprs: &[Expr], expand: bool) -> Res<Value> {
        // `try` and `can` evaluate their arguments lazily: an error in one
        // argument is the signal to move on to the next.
        match name {
            "try" => {
                let mut last_err = String::from("no arguments");
                for a in arg_exprs {
                    match self.eval(a) {
                        Ok(v) => return Ok(v),
                        Err(e) => last_err = e,
                    }
                }
                return Err(format!(
                    "Error in function call: call to function \"try\" failed: \
                     no expression succeeded: {last_err}"
                ));
            }
            "can" => {
                if arg_exprs.len() != 1 {
                    return Err("can() takes exactly one argument".into());
                }
                return Ok(Value::Bool(self.eval(&arg_exprs[0]).is_ok()));
            }
            _ => {}
        }

        let mut args = Vec::with_capacity(arg_exprs.len());
        for (i, a) in arg_exprs.iter().enumerate() {
            let v = self.eval(a)?;
            if expand && i == arg_exprs.len() - 1 {
                match v {
                    Value::List(l) => args.extend(l.iter().cloned()),
                    Value::Null => {}
                    other => {
                        return Err(format!(
                            "Invalid expanding argument value: must be a list, got {}",
                            other.type_name()
                        ));
                    }
                }
            } else {
                args.push(v);
            }
        }

        if name == "templatefile" {
            return self.templatefile(&args).map_err(|e| {
                format!("Error in function call: call to function \"templatefile\" failed: {e}")
            });
        }

        if let Some(r) = self.host.call(name, &args) {
            return r.map_err(|e| {
                format!("Error in function call: call to function \"{name}\" failed: {e}")
            });
        }
        funcs::call(name, &args, self.host.base_dir())
            .map_err(|e| format!("Error in function call: call to function \"{name}\" failed: {e}"))
    }

    fn templatefile(&mut self, args: &[Value]) -> Res<Value> {
        if args.len() != 2 {
            return Err("templatefile() takes exactly two arguments".into());
        }
        let path = args[0].to_string_lossy()?;
        let vars = args[1].as_map()?;
        let full = funcs::resolve_path(&path, self.host.base_dir());
        let compiled = crate::tg::template_cache(&full)?;
        let roots: BTreeMap<String, Value> = vars.clone();
        let mut sub = Eval::new(&roots, self.host);
        let v = sub.eval(&compiled)?;
        // templatefile always renders to a string.
        match v {
            Value::Str(_) => Ok(v),
            other => Ok(Value::str(other.to_string_lossy()?)),
        }
    }
}

fn iterate(coll: &Value) -> Res<Vec<(Value, Value)>> {
    match coll {
        Value::List(l) => Ok(l
            .iter()
            .enumerate()
            .map(|(i, v)| (Value::Num(i as f64), v.clone()))
            .collect()),
        Value::Map(m) => Ok(m.iter().map(|(k, v)| (Value::str(k), v.clone())).collect()),
        Value::Null => Err("Iteration over null value".into()),
        other => Err(format!(
            "Iteration over non-iterable value: a value of type {} cannot be used in a for expression",
            other.type_name()
        )),
    }
}

pub fn get_attr(v: &Value, name: &str) -> Res<Value> {
    match v {
        Value::Map(m) => m.get(name).cloned().ok_or_else(|| {
            format!(
                "Unsupported attribute: this object does not have an attribute named \"{name}\""
            )
        }),
        Value::Null => Err(format!(
            "Attempt to get attribute from null value: this value is null, so it does not have any attributes (attribute \"{name}\")"
        )),
        other => Err(format!(
            "Unsupported attribute: can't access attribute \"{name}\" on a value of type {}",
            other.type_name()
        )),
    }
}

pub fn get_index(v: &Value, idx: &Value) -> Res<Value> {
    match v {
        Value::Map(m) => {
            let key = idx.to_string_lossy()?;
            m.get(&key).cloned().ok_or_else(|| {
                format!("Invalid index: the given key does not identify an element in this collection value (\"{key}\")")
            })
        }
        Value::List(l) => {
            let n = idx.to_num().map_err(|e| format!("Invalid index: {e}"))?;
            if n < 0.0 || n.fract() != 0.0 || (n as usize) >= l.len() {
                return Err(format!(
                    "Invalid index: the given key does not identify an element in this collection value ({})",
                    fmt_num(n)
                ));
            }
            Ok(l[n as usize].clone())
        }
        Value::Null => Err("Attempt to index null value".into()),
        other => Err(format!(
            "Invalid index: this value does not have any indices (type {})",
            other.type_name()
        )),
    }
}

fn binary(l: &Value, op: BinOp, r: &Value) -> Res<Value> {
    use BinOp::*;
    Ok(match op {
        Eq => Value::Bool(l == r),
        NotEq => Value::Bool(l != r),
        And => Value::Bool(l.to_bool()? && r.to_bool()?),
        Or => Value::Bool(l.to_bool()? || r.to_bool()?),
        Less => Value::Bool(l.to_num()? < r.to_num()?),
        LessEq => Value::Bool(l.to_num()? <= r.to_num()?),
        Greater => Value::Bool(l.to_num()? > r.to_num()?),
        GreaterEq => Value::Bool(l.to_num()? >= r.to_num()?),
        Plus => Value::Num(l.to_num()? + r.to_num()?),
        Minus => Value::Num(l.to_num()? - r.to_num()?),
        Mul => Value::Num(l.to_num()? * r.to_num()?),
        Div => {
            let d = r.to_num()?;
            if d == 0.0 {
                return Err("Division by zero".into());
            }
            Value::Num(l.to_num()? / d)
        }
        Mod => {
            let d = r.to_num()?;
            if d == 0.0 {
                return Err("Division by zero".into());
            }
            Value::Num(l.to_num()? % d)
        }
    })
}
