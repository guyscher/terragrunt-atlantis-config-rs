//! A parser for HCL native syntax that produces the compiled expression
//! tree directly.
//!
//! It accepts what HashiCorp's `hclsyntax` accepts for the constructs
//! terragrunt and Terraform files use, including the lenient corners
//! (for example repeated keys in an object constructor, where the last one
//! wins at evaluation time).

use crate::ast::{BinOp, Expr, ForExpr, Tpl, TplEl, TravOp, UnOp};
use crate::value::{Res, Value};

#[derive(Debug, Default)]
pub struct Body {
    pub attrs: Vec<(String, Expr)>,
    pub blocks: Vec<Block>,
}

#[derive(Debug)]
pub struct Block {
    pub kind: String,
    pub labels: Vec<String>,
    pub body: Body,
}

pub fn parse(src: &str) -> Res<Body> {
    let mut p = Parser::new(src);
    p.body(false)
}

/// Parse a bare template, as found in a file read by `templatefile`.
pub fn parse_template(src: &str) -> Res<Expr> {
    let mut p = Parser::new(src);
    let (tpl, stop) = p.template_seq(false)?;
    if stop != Stop::End {
        return Err(p.err("unexpected template directive"));
    }
    Ok(simplify(tpl))
}

fn simplify(tpl: Tpl) -> Expr {
    match tpl.0.as_slice() {
        [] => Expr::Lit(Value::str("")),
        [TplEl::Lit(s)] => Expr::Lit(Value::str(s)),
        _ => Expr::Template(tpl),
    }
}

#[derive(Debug, PartialEq, Clone, Copy)]
enum Stop {
    End,
    Else,
    EndIf,
    EndFor,
}

struct Parser<'a> {
    src: &'a [u8],
    text: &'a str,
    pos: usize,
    /// Set when a template sequence stopped at a directive whose closing
    /// brace carried a strip marker.
    trim_after_stop: bool,
}

fn is_ident_start(c: u8) -> bool {
    c.is_ascii_alphabetic() || c == b'_' || c >= 0x80
}

fn is_ident_char(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c == b'-' || c >= 0x80
}

const BINARY_LEVELS: &[&[(&str, BinOp)]] = &[
    &[("||", BinOp::Or)],
    &[("&&", BinOp::And)],
    &[("==", BinOp::Eq), ("!=", BinOp::NotEq)],
    &[
        ("<=", BinOp::LessEq),
        (">=", BinOp::GreaterEq),
        ("<", BinOp::Less),
        (">", BinOp::Greater),
    ],
    &[("+", BinOp::Plus), ("-", BinOp::Minus)],
    &[("*", BinOp::Mul), ("/", BinOp::Div), ("%", BinOp::Mod)],
];

impl<'a> Parser<'a> {
    fn new(text: &'a str) -> Self {
        Parser {
            src: text.as_bytes(),
            text,
            pos: 0,
            trim_after_stop: false,
        }
    }

    fn err(&self, msg: &str) -> String {
        let upto = &self.src[..self.pos.min(self.src.len())];
        let line = upto.iter().filter(|b| **b == b'\n').count() + 1;
        let col = upto.iter().rev().take_while(|b| **b != b'\n').count() + 1;
        format!("{msg} at line {line}, column {col}")
    }

    fn peek(&self) -> Option<u8> {
        self.src.get(self.pos).copied()
    }

    fn peek_at(&self, offset: usize) -> Option<u8> {
        self.src.get(self.pos + offset).copied()
    }

    fn starts_with(&self, s: &str) -> bool {
        self.src[self.pos..].starts_with(s.as_bytes())
    }

    /// Skip spaces and comments; newlines too when `nl` is set.
    fn ws(&mut self, nl: bool) {
        loop {
            match self.peek() {
                Some(b' ' | b'\t' | b'\r') => self.pos += 1,
                Some(b'\n') if nl => self.pos += 1,
                Some(b'#') => self.skip_line(),
                Some(b'/') if self.peek_at(1) == Some(b'/') => self.skip_line(),
                Some(b'/') if self.peek_at(1) == Some(b'*') => {
                    self.pos += 2;
                    while self.pos < self.src.len() && !self.starts_with("*/") {
                        self.pos += 1;
                    }
                    self.pos = (self.pos + 2).min(self.src.len());
                }
                // A byte order mark at the start of a file.
                Some(0xEF) if self.starts_with("\u{feff}") => self.pos += 3,
                _ => break,
            }
        }
    }

    fn skip_line(&mut self) {
        while let Some(c) = self.peek() {
            if c == b'\n' {
                break;
            }
            self.pos += 1;
        }
    }

    fn ident(&mut self) -> Res<String> {
        let start = self.pos;
        match self.peek() {
            Some(c) if is_ident_start(c) => self.pos += 1,
            _ => return Err(self.err("expected an identifier")),
        }
        while matches!(self.peek(), Some(c) if is_ident_char(c)) {
            self.pos += 1;
        }
        Ok(self.text[start..self.pos].to_string())
    }

    fn expect(&mut self, c: u8) -> Res<()> {
        if self.peek() == Some(c) {
            self.pos += 1;
            Ok(())
        } else {
            Err(self.err(&format!("expected '{}'", c as char)))
        }
    }

    /// True at the `for` that introduces a for expression (as opposed to an
    /// object key that happens to be named `for`).
    fn at_for(&self) -> bool {
        if !self.at_keyword("for") {
            return false;
        }
        let mut i = self.pos + 3;
        while matches!(self.src.get(i), Some(b' ' | b'\t' | b'\r' | b'\n')) {
            i += 1;
        }
        matches!(self.src.get(i), Some(c) if is_ident_start(*c))
    }

    /// True if the keyword `kw` starts here as a whole word.
    fn at_keyword(&self, kw: &str) -> bool {
        self.starts_with(kw) && !matches!(self.peek_at(kw.len()), Some(c) if is_ident_char(c))
    }

    // ---- structure ----

    fn body(&mut self, in_block: bool) -> Res<Body> {
        let mut body = Body::default();
        loop {
            self.ws(true);
            match self.peek() {
                None => {
                    if in_block {
                        return Err(self.err("unclosed block: expected '}'"));
                    }
                    return Ok(body);
                }
                Some(b'}') if in_block => {
                    self.pos += 1;
                    return Ok(body);
                }
                _ => {}
            }
            let name = self.ident()?;
            self.ws(false);
            if self.peek() == Some(b'=') && self.peek_at(1) != Some(b'=') {
                self.pos += 1;
                let e = self.expr(false)?;
                self.ws(false);
                match self.peek() {
                    None | Some(b'\n') => {}
                    Some(b'}') if in_block => {}
                    _ => return Err(self.err("expected a newline after the attribute value")),
                }
                body.attrs.push((name, e));
            } else {
                let mut labels = Vec::new();
                loop {
                    self.ws(false);
                    match self.peek() {
                        Some(b'{') => break,
                        Some(b'"') => labels.push(self.plain_string()?),
                        Some(c) if is_ident_start(c) => labels.push(self.ident()?),
                        _ => return Err(self.err("expected a block label or '{'")),
                    }
                }
                self.pos += 1;
                let inner = self.body(true)?;
                body.blocks.push(Block {
                    kind: name,
                    labels,
                    body: inner,
                });
            }
        }
    }

    /// A quoted string that must not contain template sequences.
    fn plain_string(&mut self) -> Res<String> {
        match self.quoted_template()? {
            Expr::Lit(Value::Str(s)) => Ok(s.to_string()),
            _ => Err(self.err("template sequences are not allowed here")),
        }
    }

    // ---- expressions ----

    /// `nl`: whether newlines are insignificant (inside brackets or parens).
    fn expr(&mut self, nl: bool) -> Res<Expr> {
        let cond = self.binary(nl, 0)?;
        self.ws(nl);
        if self.peek() == Some(b'?') {
            self.pos += 1;
            let t = self.expr(nl)?;
            self.ws(nl);
            self.expect(b':')?;
            let f = self.expr(nl)?;
            return Ok(Expr::Cond(Box::new(cond), Box::new(t), Box::new(f)));
        }
        Ok(cond)
    }

    fn binary_op(&mut self, level: usize) -> Option<BinOp> {
        for (text, op) in BINARY_LEVELS[level] {
            if !self.starts_with(text) {
                continue;
            }
            let next = self.peek_at(text.len());
            let conflict = match *text {
                // `=>` in a for expression, `%{` in a template.
                "<" | ">" => next == Some(b'='),
                "%" => next == Some(b'{'),
                _ => false,
            };
            if conflict {
                continue;
            }
            self.pos += text.len();
            return Some(*op);
        }
        None
    }

    fn binary(&mut self, nl: bool, level: usize) -> Res<Expr> {
        if level == BINARY_LEVELS.len() {
            return self.unary(nl);
        }
        let mut lhs = self.binary(nl, level + 1)?;
        loop {
            self.ws(nl);
            let Some(op) = self.binary_op(level) else {
                return Ok(lhs);
            };
            let rhs = self.binary(nl, level + 1)?;
            lhs = Expr::Binary(Box::new(lhs), op, Box::new(rhs));
        }
    }

    fn unary(&mut self, nl: bool) -> Res<Expr> {
        self.ws(nl);
        match self.peek() {
            Some(b'-') => {
                self.pos += 1;
                Ok(Expr::Unary(UnOp::Neg, Box::new(self.unary(nl)?)))
            }
            Some(b'!') if self.peek_at(1) != Some(b'=') => {
                self.pos += 1;
                Ok(Expr::Unary(UnOp::Not, Box::new(self.unary(nl)?)))
            }
            _ => self.postfix(nl),
        }
    }

    fn postfix(&mut self, nl: bool) -> Res<Expr> {
        let base = self.primary(nl)?;
        let mut ops: Vec<TravOp> = Vec::new();
        loop {
            match self.peek() {
                Some(b'.') => match self.peek_at(1) {
                    Some(b'*') => {
                        self.pos += 2;
                        ops.push(TravOp::Splat);
                    }
                    Some(c) if c.is_ascii_digit() => {
                        self.pos += 1;
                        let start = self.pos;
                        while matches!(self.peek(), Some(c) if c.is_ascii_digit()) {
                            self.pos += 1;
                        }
                        let n: f64 = self.text[start..self.pos].parse().unwrap_or(0.0);
                        ops.push(TravOp::Index(Expr::Lit(Value::Num(n))));
                    }
                    Some(c) if is_ident_start(c) => {
                        self.pos += 1;
                        ops.push(TravOp::Attr(self.ident()?));
                    }
                    _ => break,
                },
                Some(b'[') => {
                    let save = self.pos;
                    self.pos += 1;
                    self.ws(true);
                    if self.peek() == Some(b'*') {
                        self.pos += 1;
                        self.ws(true);
                        if self.peek() == Some(b']') {
                            self.pos += 1;
                            ops.push(TravOp::Splat);
                            continue;
                        }
                        self.pos = save + 1;
                    }
                    let idx = self.expr(true)?;
                    self.ws(true);
                    self.expect(b']')?;
                    ops.push(TravOp::Index(idx));
                }
                _ => break,
            }
        }
        if ops.is_empty() {
            Ok(base)
        } else {
            Ok(Expr::Traversal(Box::new(base), ops))
        }
    }

    fn primary(&mut self, nl: bool) -> Res<Expr> {
        self.ws(nl);
        let Some(c) = self.peek() else {
            return Err(self.err("expected an expression"));
        };
        match c {
            b'0'..=b'9' => self.number(),
            b'"' => self.quoted_template(),
            b'<' if self.peek_at(1) == Some(b'<') => self.heredoc(),
            b'(' => {
                self.pos += 1;
                let e = self.expr(true)?;
                self.ws(true);
                self.expect(b')')?;
                Ok(e)
            }
            b'[' => self.tuple(),
            b'{' => self.object(),
            c if is_ident_start(c) => {
                let mut name = self.ident()?;
                match name.as_str() {
                    "true" => return Ok(Expr::Lit(Value::Bool(true))),
                    "false" => return Ok(Expr::Lit(Value::Bool(false))),
                    "null" => return Ok(Expr::Lit(Value::Null)),
                    _ => {}
                }
                while self.starts_with("::") {
                    self.pos += 2;
                    name.push_str("::");
                    name.push_str(&self.ident()?);
                }
                if self.peek() == Some(b'(') {
                    self.pos += 1;
                    return self.call(name);
                }
                Ok(Expr::Var(name))
            }
            _ => Err(self.err("expected an expression")),
        }
    }

    fn number(&mut self) -> Res<Expr> {
        let start = self.pos;
        while matches!(self.peek(), Some(c) if c.is_ascii_digit()) {
            self.pos += 1;
        }
        if self.peek() == Some(b'.') && matches!(self.peek_at(1), Some(c) if c.is_ascii_digit()) {
            self.pos += 1;
            while matches!(self.peek(), Some(c) if c.is_ascii_digit()) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            let save = self.pos;
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if matches!(self.peek(), Some(c) if c.is_ascii_digit()) {
                while matches!(self.peek(), Some(c) if c.is_ascii_digit()) {
                    self.pos += 1;
                }
            } else {
                self.pos = save;
            }
        }
        self.text[start..self.pos]
            .parse::<f64>()
            .map(|n| Expr::Lit(Value::Num(n)))
            .map_err(|_| self.err("invalid number literal"))
    }

    fn call(&mut self, name: String) -> Res<Expr> {
        let mut args = Vec::new();
        let mut expand = false;
        loop {
            self.ws(true);
            if self.peek() == Some(b')') {
                self.pos += 1;
                break;
            }
            args.push(self.expr(true)?);
            self.ws(true);
            if self.starts_with("...") {
                self.pos += 3;
                expand = true;
                self.ws(true);
            }
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b')') => {
                    self.pos += 1;
                    break;
                }
                _ => return Err(self.err("expected ',' or ')' in function call")),
            }
        }
        Ok(Expr::Call { name, args, expand })
    }

    fn for_intro(&mut self) -> Res<(Option<String>, String, Expr)> {
        self.pos += 3; // "for"
        self.ws(true);
        let first = self.ident()?;
        self.ws(true);
        let (key_var, value_var) = if self.peek() == Some(b',') {
            self.pos += 1;
            self.ws(true);
            let second = self.ident()?;
            (Some(first), second)
        } else {
            (None, first)
        };
        self.ws(true);
        if !self.at_keyword("in") {
            return Err(self.err("expected 'in' in for expression"));
        }
        self.pos += 2;
        let collection = self.expr(true)?;
        self.ws(true);
        self.expect(b':')?;
        Ok((key_var, value_var, collection))
    }

    fn for_cond(&mut self) -> Res<Option<Expr>> {
        self.ws(true);
        if self.at_keyword("if") {
            self.pos += 2;
            return Ok(Some(self.expr(true)?));
        }
        Ok(None)
    }

    fn tuple(&mut self) -> Res<Expr> {
        self.pos += 1;
        self.ws(true);
        if self.at_for() {
            let (key_var, value_var, collection) = self.for_intro()?;
            let value_expr = self.expr(true)?;
            let cond = self.for_cond()?;
            self.ws(true);
            self.expect(b']')?;
            return Ok(Expr::For(Box::new(ForExpr {
                key_var,
                value_var,
                collection,
                key_expr: None,
                value_expr,
                grouping: false,
                cond,
            })));
        }
        let mut items = Vec::new();
        loop {
            self.ws(true);
            if self.peek() == Some(b']') {
                self.pos += 1;
                break;
            }
            items.push(self.expr(true)?);
            self.ws(true);
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    break;
                }
                _ => return Err(self.err("expected ',' or ']' in tuple")),
            }
        }
        Ok(Expr::Array(items))
    }

    fn object(&mut self) -> Res<Expr> {
        self.pos += 1;
        self.ws(true);
        if self.at_for() {
            let (key_var, value_var, collection) = self.for_intro()?;
            let key_expr = self.expr(true)?;
            self.ws(true);
            if !self.starts_with("=>") {
                return Err(self.err("expected '=>' in for expression"));
            }
            self.pos += 2;
            let value_expr = self.expr(true)?;
            self.ws(true);
            let grouping = self.starts_with("...");
            if grouping {
                self.pos += 3;
            }
            let cond = self.for_cond()?;
            self.ws(true);
            self.expect(b'}')?;
            return Ok(Expr::For(Box::new(ForExpr {
                key_var,
                value_var,
                collection,
                key_expr: Some(key_expr),
                value_expr,
                grouping,
                cond,
            })));
        }
        let mut items = Vec::new();
        loop {
            loop {
                self.ws(true);
                if self.peek() == Some(b',') {
                    self.pos += 1;
                } else {
                    break;
                }
            }
            if self.peek() == Some(b'}') {
                self.pos += 1;
                break;
            }
            let parenthesised = self.peek() == Some(b'(');
            let key = match self.expr(false)? {
                // A bare name is a literal key, unless it was parenthesised.
                Expr::Var(name) if !parenthesised => Expr::Lit(Value::str(name)),
                other => other,
            };
            self.ws(false);
            match self.peek() {
                Some(b'=') | Some(b':') => self.pos += 1,
                _ => return Err(self.err("expected '=' or ':' after object key")),
            }
            let value = self.expr(false)?;
            items.push((key, value));
            self.ws(false);
            match self.peek() {
                Some(b',') | Some(b'\n') => self.pos += 1,
                Some(b'}') => {}
                _ => return Err(self.err("expected ',', a newline or '}' after object item")),
            }
        }
        Ok(Expr::Object(items))
    }

    // ---- templates ----

    fn quoted_template(&mut self) -> Res<Expr> {
        self.pos += 1; // opening quote
        let (tpl, stop) = self.template_seq(true)?;
        if stop != Stop::End {
            return Err(self.err("unexpected template directive"));
        }
        self.expect(b'"')?;
        Ok(simplify(tpl))
    }

    fn heredoc(&mut self) -> Res<Expr> {
        self.pos += 2;
        let indent = self.peek() == Some(b'-');
        if indent {
            self.pos += 1;
        }
        let delimiter = self.ident()?;
        // The rest of the introducer line.
        while let Some(c) = self.peek() {
            self.pos += 1;
            if c == b'\n' {
                break;
            }
        }
        let body_start = self.pos;
        let mut body_end = None;
        let mut cursor = self.pos;
        while cursor <= self.src.len() {
            let line_end = self.src[cursor..]
                .iter()
                .position(|b| *b == b'\n')
                .map(|i| cursor + i)
                .unwrap_or(self.src.len());
            let line = self.text[cursor..line_end].trim_matches([' ', '\t', '\r']);
            if line == delimiter {
                body_end = Some(cursor);
                self.pos = cursor + self.text[cursor..line_end].trim_end().len();
                break;
            }
            if line_end == self.src.len() {
                break;
            }
            cursor = line_end + 1;
        }
        let Some(body_end) = body_end else {
            self.pos = body_start;
            return Err(self.err(&format!("unterminated heredoc; expected {delimiter}")));
        };
        let raw = &self.text[body_start..body_end];
        let text = if indent { dedent(raw) } else { raw.to_string() };
        let mut sub = Parser::new(&text);
        let (tpl, stop) = sub
            .template_seq(false)
            .map_err(|e| format!("{e} (inside heredoc)"))?;
        if stop != Stop::End {
            return Err(self.err("unexpected template directive in heredoc"));
        }
        Ok(simplify(tpl))
    }

    fn escape(&mut self, lit: &mut String) -> Res<()> {
        self.pos += 1;
        let Some(c) = self.peek() else {
            return Err(self.err("unterminated string"));
        };
        self.pos += 1;
        match c {
            b'n' => lit.push('\n'),
            b'r' => lit.push('\r'),
            b't' => lit.push('\t'),
            b'"' => lit.push('"'),
            b'\\' => lit.push('\\'),
            b'u' | b'U' => {
                let len = if c == b'u' { 4 } else { 8 };
                let hex = self
                    .text
                    .get(self.pos..self.pos + len)
                    .ok_or_else(|| self.err("invalid unicode escape"))?;
                let code =
                    u32::from_str_radix(hex, 16).map_err(|_| self.err("invalid unicode escape"))?;
                lit.push(char::from_u32(code).ok_or_else(|| self.err("invalid unicode escape"))?);
                self.pos += len;
            }
            other => {
                return Err(self.err(&format!("invalid escape sequence '\\{}'", other as char)));
            }
        }
        Ok(())
    }

    /// Consume an optional `~` and the closing `}` of a template sequence.
    fn close_sequence(&mut self) -> Res<bool> {
        self.ws(true);
        let strip = self.peek() == Some(b'~');
        if strip {
            self.pos += 1;
        }
        self.expect(b'}')?;
        Ok(strip)
    }

    /// Parse template content up to the closing quote (when `quoted`), the
    /// end of input, or a directive that closes an enclosing `if`/`for`.
    fn template_seq(&mut self, quoted: bool) -> Res<(Tpl, Stop)> {
        let mut out: Vec<TplEl> = Vec::new();
        let mut lit = String::new();
        let mut trim_start = std::mem::take(&mut self.trim_after_stop);

        macro_rules! flush {
            ($strip_end:expr) => {{
                let mut text = std::mem::take(&mut lit);
                if trim_start {
                    text = text.trim_start().to_string();
                }
                if $strip_end {
                    text = text.trim_end().to_string();
                }
                if !text.is_empty() {
                    out.push(TplEl::Lit(text));
                }
                #[allow(unused_assignments)]
                {
                    trim_start = false;
                }
            }};
        }

        loop {
            let Some(c) = self.peek() else {
                if quoted {
                    return Err(self.err("unterminated string"));
                }
                flush!(false);
                return Ok((Tpl(out), Stop::End));
            };
            match c {
                b'"' if quoted => {
                    flush!(false);
                    return Ok((Tpl(out), Stop::End));
                }
                b'\n' if quoted => return Err(self.err("unterminated string")),
                b'\\' if quoted => self.escape(&mut lit)?,
                b'$' | b'%' if self.peek_at(1) == Some(c) && self.peek_at(2) == Some(b'{') => {
                    // `$${` and `%%{` are escapes for a literal sequence.
                    lit.push(c as char);
                    lit.push('{');
                    self.pos += 3;
                }
                b'$' if self.peek_at(1) == Some(b'{') => {
                    self.pos += 2;
                    let strip_left = self.peek() == Some(b'~');
                    if strip_left {
                        self.pos += 1;
                    }
                    flush!(strip_left);
                    let e = self.expr(true)?;
                    trim_start = self.close_sequence()?;
                    out.push(TplEl::Interp(e));
                }
                b'%' if self.peek_at(1) == Some(b'{') => {
                    self.pos += 2;
                    let strip_left = self.peek() == Some(b'~');
                    if strip_left {
                        self.pos += 1;
                    }
                    flush!(strip_left);
                    self.ws(true);
                    if self.at_keyword("if") {
                        self.pos += 2;
                        let cond = self.expr(true)?;
                        self.trim_after_stop = self.close_sequence()?;
                        let (then, stop) = self.template_seq(quoted)?;
                        let (otherwise, stop) = if stop == Stop::Else {
                            let (o, s) = self.template_seq(quoted)?;
                            (Some(o), s)
                        } else {
                            (None, stop)
                        };
                        if stop != Stop::EndIf {
                            return Err(self.err("expected %{ endif }"));
                        }
                        trim_start = std::mem::take(&mut self.trim_after_stop);
                        out.push(TplEl::If {
                            cond,
                            then,
                            otherwise,
                        });
                    } else if self.at_keyword("for") {
                        self.pos += 3;
                        self.ws(true);
                        let first = self.ident()?;
                        self.ws(true);
                        let (key_var, value_var) = if self.peek() == Some(b',') {
                            self.pos += 1;
                            self.ws(true);
                            (Some(first), self.ident()?)
                        } else {
                            (None, first)
                        };
                        self.ws(true);
                        if !self.at_keyword("in") {
                            return Err(self.err("expected 'in' in template for directive"));
                        }
                        self.pos += 2;
                        let collection = self.expr(true)?;
                        self.trim_after_stop = self.close_sequence()?;
                        let (body, stop) = self.template_seq(quoted)?;
                        if stop != Stop::EndFor {
                            return Err(self.err("expected %{ endfor }"));
                        }
                        trim_start = std::mem::take(&mut self.trim_after_stop);
                        out.push(TplEl::For {
                            key_var,
                            value_var,
                            collection,
                            body,
                        });
                    } else {
                        let stop = if self.at_keyword("else") {
                            self.pos += 4;
                            Stop::Else
                        } else if self.at_keyword("endif") {
                            self.pos += 5;
                            Stop::EndIf
                        } else if self.at_keyword("endfor") {
                            self.pos += 6;
                            Stop::EndFor
                        } else {
                            return Err(self.err("unknown template directive"));
                        };
                        self.trim_after_stop = self.close_sequence()?;
                        return Ok((Tpl(out), stop));
                    }
                }
                _ => {
                    // Copy one UTF-8 character.
                    let ch_len = self.text[self.pos..]
                        .chars()
                        .next()
                        .map(char::len_utf8)
                        .unwrap_or(1);
                    lit.push_str(&self.text[self.pos..self.pos + ch_len]);
                    self.pos += ch_len;
                }
            }
        }
    }
}

/// `<<-` heredocs drop the indentation common to all their lines.
fn dedent(raw: &str) -> String {
    let lines: Vec<&str> = raw.split_inclusive('\n').collect();
    let min = lines
        .iter()
        .filter(|l| !l.trim().is_empty())
        .map(|l| l.len() - l.trim_start_matches([' ', '\t']).len())
        .min()
        .unwrap_or(0);
    lines
        .iter()
        .map(|l| {
            let lead = l.len() - l.trim_start_matches([' ', '\t']).len();
            &l[lead.min(min)..]
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn attr(src: &str) -> Expr {
        parse(src).unwrap().attrs.remove(0).1
    }

    #[test]
    fn structure() {
        let b = parse(
            "# c\ninclude \"root\" {\n  path = find_in_parent_folders()\n}\nlocals { a = 1 }\ninputs = {\n  x = 1\n}\n",
        )
        .unwrap();
        assert_eq!(b.blocks.len(), 2);
        assert_eq!(b.blocks[0].kind, "include");
        assert_eq!(b.blocks[0].labels, vec!["root"]);
        assert_eq!(b.blocks[1].body.attrs[0].0, "a");
        assert_eq!(b.attrs[0].0, "inputs");
    }

    #[test]
    fn duplicate_object_keys_are_accepted() {
        assert!(
            matches!(attr("a = {\n  x = 1\n  x = 2\n}\n"), Expr::Object(items) if items.len() == 2)
        );
    }

    #[test]
    fn templates() {
        assert!(matches!(attr("a = \"plain\"\n"), Expr::Lit(Value::Str(_))));
        assert!(matches!(attr("a = \"${x}/b\"\n"), Expr::Template(t) if t.0.len() == 2));
        assert!(matches!(attr("a = \"$${x}\"\n"), Expr::Lit(Value::Str(s)) if &*s == "${x}"));
        let Expr::Lit(Value::Str(h)) = attr("a = <<-EOT\n    one\n      two\n    EOT\n") else {
            panic!("expected a literal heredoc");
        };
        assert_eq!(&*h, "one\n  two\n");
    }

    #[test]
    fn expressions() {
        assert!(matches!(attr("a = x ? 1 : 2\n"), Expr::Cond(..)));
        assert!(matches!(
            attr("a = [for v in l : v if v != 1]\n"),
            Expr::For(_)
        ));
        assert!(matches!(attr("a = {for k, v in m : k => v...}\n"), Expr::For(f) if f.grouping));
        assert!(matches!(
            attr("a = f(1, [2]...)\n"),
            Expr::Call { expand: true, .. }
        ));
        assert!(matches!(attr("a = l[*].name\n"), Expr::Traversal(_, ops) if ops.len() == 2));
        assert!(matches!(
            attr("a = 1 + 2 * 3 == 7 && true\n"),
            Expr::Binary(_, BinOp::And, _)
        ));
        assert!(matches!(attr("a = some-name\n"), Expr::Var(n) if n == "some-name"));
    }
}
