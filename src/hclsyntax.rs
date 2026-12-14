//! What HashiCorp's `hclsyntax` package makes of a piece of HCL: whether it
//! parses without an error, and which functions it calls.
//!
//! The config guard and the cli engine's stack probe both depend on exactly
//! that answer. The original refuses to start terragrunt when a file that
//! *parses* calls `run_cmd`, and ignores a file that does not parse, so a
//! parser that accepts a little more or a little less than hclsyntax would
//! either refuse repositories the original accepts or, worse, let through a
//! command the original stops. The evaluator's own parser (`hclparse`) is
//! built for evaluating and is deliberately more forgiving, so it cannot
//! give this answer.
//!
//! This is a recogniser, not an evaluator: a scanner that produces the token
//! stream hclsyntax's scanner produces (its template and heredoc corner
//! cases included), and a parser that takes the same decisions as
//! hclsyntax's and stops at the first thing it would report as an error.
//! It was checked against hclsyntax v2.24 on generated inputs.

use crate::hclident;
use std::ops::Range;

/// Why hclsyntax would not give a usable syntax tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reject {
    /// hclsyntax reports at least one error.
    Syntax,
    /// Nested deeper than this recogniser follows. Callers must not read
    /// this as "does not parse".
    TooDeep,
}

type R<T> = Result<T, Reject>;

/// Expressions and blocks nested deeper than this are not followed. The
/// original has no such limit short of exhausting its stack.
const MAX_DEPTH: usize = 20_000;

#[derive(Debug, Default)]
pub struct Body {
    pub attrs: Vec<Attr>,
    pub blocks: Vec<Block>,
}

#[derive(Debug)]
pub struct Attr {
    pub name: String,
    /// Where the value's expression is in the source.
    pub expr: Range<usize>,
    /// The functions the expression calls, in the order a walk of the
    /// syntax tree meets them.
    pub calls: Vec<String>,
}

#[derive(Debug)]
pub struct Block {
    pub kind: String,
    pub labels: usize,
    pub body: Body,
}

impl Body {
    /// Every function called in the body: its attributes first, then its
    /// blocks, as the original's scan visits them.
    pub fn calls(&self) -> Vec<&str> {
        let mut out: Vec<&str> = Vec::new();
        self.collect_calls(&mut out);
        out
    }

    fn collect_calls<'a>(&'a self, out: &mut Vec<&'a str>) {
        for attr in &self.attrs {
            out.extend(attr.calls.iter().map(String::as_str));
        }
        for block in &self.blocks {
            block.body.collect_calls(out);
        }
    }
}

/// `hclsyntax.ParseConfig`
pub fn parse_config(src: &[u8]) -> R<Body> {
    let (src, base) = strip_bom(src);
    let toks = Scanner::new(src, Mode::Main).run()?;
    let mut parser = Parser::new(src, base, toks);
    parser.body(T::Eof)
}

/// `hclsyntax.ParseTemplate`: the functions called by a bare template, as
/// found in the strings of a JSON config.
pub fn template_calls(src: &[u8]) -> R<Vec<String>> {
    let (src, base) = strip_bom(src);
    let toks = Scanner::new(src, Mode::Bare).run()?;
    let mut parser = Parser::new(src, base, toks);
    parser.template(T::Eof)?;
    Ok(parser.calls)
}

fn strip_bom(src: &[u8]) -> (&[u8], usize) {
    match src.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        Some(rest) => (rest, 3),
        None => (src, 0),
    }
}

// ---------------------------------------------------------------------------
// Tokens
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum T {
    Ident,
    Number,
    OBrace,
    CBrace,
    OBrack,
    CBrack,
    OParen,
    CParen,
    OQuote,
    CQuote,
    OHeredoc,
    CHeredoc,
    /// `${`
    Interp,
    /// `%{`
    Control,
    /// The `}` that ends a template sequence.
    SeqEnd,
    QuotedLit,
    StringLit,
    Star,
    Minus,
    Bang,
    /// Any other binary operator.
    Op,
    Equal,
    Dot,
    Comma,
    Ellipsis,
    FatArrow,
    Question,
    Colon,
    DoubleColon,
    Newline,
    Comment,
    Eof,
}

#[derive(Clone, Copy, Debug)]
struct Tok {
    ty: T,
    start: usize,
    end: usize,
}

// ---------------------------------------------------------------------------
// Scanner
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mode {
    Main,
    /// Inside a quoted template.
    Quoted,
    Heredoc,
    /// A template that is the whole input.
    Bare,
}

struct Heredoc {
    marker: Range<usize>,
    /// Whether the next literal starts a line, and so may be the marker.
    start_of_line: bool,
}

struct Scanner<'a> {
    src: &'a [u8],
    pos: usize,
    toks: Vec<Tok>,
    mode: Mode,
    /// The modes to return to, innermost last.
    returns: Vec<Mode>,
    braces: i64,
    /// For each open template sequence, the brace depth at which a `}`
    /// closes it rather than an object.
    ret_braces: Vec<i64>,
    heredocs: Vec<Heredoc>,
}

/// The length of the sequence at the start of `b` that hclsyntax's scanner
/// takes for one character. It checks the shape of the bytes only, so
/// overlong forms and surrogates count.
fn any_utf8_len(b: &[u8]) -> Option<usize> {
    let need = match *b.first()? {
        0x00..=0x7F => return Some(1),
        0xC0..=0xDF => 2,
        0xE0..=0xEF => 3,
        0xF0..=0xF7 => 4,
        _ => return None,
    };
    if b.len() >= need && b[1..need].iter().all(|c| (0x80..=0xBF).contains(c)) {
        Some(need)
    } else {
        None
    }
}

fn ident_start_len(b: &[u8]) -> usize {
    match b.first() {
        Some(b'_') => 1,
        _ => hclident::start_len(b),
    }
}

fn ident_continue_len(b: &[u8]) -> usize {
    match b.first() {
        Some(b'-') => 1,
        _ => hclident::continue_len(b),
    }
}

fn ident_len(b: &[u8]) -> usize {
    let mut len = ident_start_len(b);
    if len == 0 {
        return 0;
    }
    loop {
        match ident_continue_len(&b[len..]) {
            0 => return len,
            n => len += n,
        }
    }
}

/// Go's `bytes.TrimSpace`.
fn trim_space(mut b: &[u8]) -> &[u8] {
    fn space_len(b: &[u8], at_end: bool) -> usize {
        // The widest white space character takes three bytes.
        for len in 1..=3usize.min(b.len()) {
            let part = if at_end {
                &b[b.len() - len..]
            } else {
                &b[..len]
            };
            if let Ok(s) = std::str::from_utf8(part) {
                let mut chars = s.chars();
                if let (Some(c), None) = (chars.next(), chars.next()) {
                    return if c.is_whitespace() { len } else { 0 };
                }
            }
        }
        0
    }
    loop {
        match space_len(b, false) {
            0 => break,
            n => b = &b[n..],
        }
    }
    loop {
        match space_len(b, true) {
            0 => break,
            n => b = &b[..b.len() - n],
        }
    }
    b
}

/// The escape sequences of one quoted literal token, checked as
/// hclsyntax's `ParseStringLiteralToken` checks them.
fn quoted_literal_is_valid(tok: &[u8]) -> bool {
    let hex_run = |from: usize, max: usize| -> usize {
        tok[from.min(tok.len())..]
            .iter()
            .take(max)
            .take_while(|c| c.is_ascii_hexdigit())
            .count()
    };
    let code = |digits: &[u8]| -> Option<u32> {
        u32::from_str_radix(std::str::from_utf8(digits).ok()?, 16).ok()
    };
    let mut i = 0;
    while i < tok.len() {
        if tok[i] != b'\\' {
            i += 1;
            continue;
        }
        let Some(selector) = tok.get(i + 1) else {
            return false;
        };
        match selector {
            b'n' | b'r' | b't' | b'"' | b'\\' => i += 2,
            b'u' | b'U' => {
                let want = if *selector == b'u' { 4 } else { 8 };
                if hex_run(i + 2, want) != want {
                    return false;
                }
                // A code point that cannot be encoded is refused.
                match code(&tok[i + 2..i + 2 + want]).and_then(char::from_u32) {
                    Some(_) => i += 2 + want,
                    None => return false,
                }
            }
            _ => return false,
        }
    }
    true
}

/// Whether `cty.ParseNumberVal` accepts a number token. The scanner's
/// number tokens are looser than numbers: `1..2` and `1e5.5` are tokens.
fn number_is_valid(tok: &[u8]) -> bool {
    let digits = |from: usize| -> usize {
        tok[from..]
            .iter()
            .take_while(|c| c.is_ascii_digit())
            .count()
    };
    let int_len = digits(0);
    if int_len == 0 {
        return false;
    }
    let mut i = int_len;
    let mut frac_len = 0;
    if tok.get(i) == Some(&b'.') {
        frac_len = digits(i + 1);
        i += 1 + frac_len;
    }
    let mut exponent: i128 = 0;
    if matches!(tok.get(i), Some(b'e' | b'E')) {
        i += 1;
        let negative = tok.get(i) == Some(&b'-');
        if matches!(tok.get(i), Some(b'+' | b'-')) {
            i += 1;
        }
        let exp_len = digits(i);
        if exp_len == 0 {
            return false;
        }
        // Go reads the exponent into an int64 and fails when it overflows.
        let Some(value) = std::str::from_utf8(&tok[i..i + exp_len])
            .ok()
            .and_then(|s| s.parse::<i64>().ok())
        else {
            return false;
        };
        exponent = if negative {
            -(value as i128)
        } else {
            value as i128
        };
        i += exp_len;
    }
    if i != tok.len() {
        return false;
    }
    // A non-zero mantissa must leave a binary exponent that fits math/big's
    // int32: the bit length of the mantissa's digits read as an integer,
    // less the fractional digits, plus the decimal exponent.
    let mantissa: Vec<u8> = tok[..int_len]
        .iter()
        .chain(
            &tok[int_len + usize::from(frac_len > 0 || tok.get(int_len) == Some(&b'.'))..]
                [..frac_len],
        )
        .copied()
        .skip_while(|c| *c == b'0')
        .collect();
    if mantissa.is_empty() {
        return true;
    }
    let bits: i128 = match std::str::from_utf8(&mantissa)
        .ok()
        .and_then(|s| s.parse::<u128>().ok())
    {
        Some(n) => (128 - n.leading_zeros()) as i128,
        None => (mantissa.len() as f64 * std::f64::consts::LOG2_10).ceil() as i128,
    };
    let binary_exponent = bits - frac_len as i128 + exponent;
    (i32::MIN as i128..=i32::MAX as i128).contains(&binary_exponent)
}

impl<'a> Scanner<'a> {
    fn new(src: &'a [u8], mode: Mode) -> Self {
        Scanner {
            src,
            pos: 0,
            toks: Vec::new(),
            mode,
            returns: Vec::new(),
            braces: 0,
            ret_braces: Vec::new(),
            heredocs: Vec::new(),
        }
    }

    fn run(mut self) -> R<Vec<Tok>> {
        while self.pos < self.src.len() {
            match self.mode {
                Mode::Main => self.main_step()?,
                Mode::Quoted => self.quoted_step()?,
                Mode::Heredoc => self.heredoc_step()?,
                Mode::Bare => self.bare_step()?,
            }
        }
        let end = self.src.len();
        self.toks.push(Tok {
            ty: T::Eof,
            start: end,
            end,
        });
        Ok(self.toks)
    }

    fn at(&self, i: usize) -> Option<u8> {
        self.src.get(i).copied()
    }

    /// Adds a token that ends at `end` and moves there.
    fn emit(&mut self, ty: T, end: usize) {
        self.toks.push(Tok {
            ty,
            start: self.pos,
            end,
        });
        self.pos = end;
    }

    fn call(&mut self, mode: Mode) {
        self.returns.push(self.mode);
        self.mode = mode;
    }

    fn ret(&mut self) {
        if let Some(mode) = self.returns.pop() {
            self.mode = mode;
        }
    }

    /// The end of a newline starting at `i`, if there is one there.
    fn newline_end(&self, i: usize) -> Option<usize> {
        match self.at(i) {
            Some(b'\n') => Some(i + 1),
            Some(b'\r') if self.at(i + 1) == Some(b'\n') => Some(i + 2),
            _ => None,
        }
    }

    /// `${` or `%{` at the current position, with its strip marker.
    fn begin_sequence(&mut self) {
        let p = self.pos;
        let ty = if self.src[p] == b'$' {
            T::Interp
        } else {
            T::Control
        };
        let len = if self.at(p + 2) == Some(b'~') { 3 } else { 2 };
        self.emit(ty, p + len);
        self.braces += 1;
        self.ret_braces.push(self.braces);
        if let Some(doc) = self.heredocs.last_mut() {
            doc.start_of_line = false;
        }
        self.call(Mode::Main);
    }

    /// The end of an escaped sequence opener (`$${`, `%%{`) at `p`.
    fn escaped_opener_end(&self, p: usize) -> Option<usize> {
        let s = self.src[p];
        if self.at(p + 1) == Some(s) && self.at(p + 2) == Some(b'{') {
            Some(if self.at(p + 3) == Some(b'~') {
                p + 4
            } else {
                p + 3
            })
        } else {
            None
        }
    }

    /// The end of the run of literal characters starting at `i`: everything
    /// up to a `$`, a `%`, a line end or a byte that is not a character.
    fn literal_run_end(&self, mut i: usize) -> usize {
        while let Some(c) = self.at(i) {
            if matches!(c, b'$' | b'%' | b'\r' | b'\n') {
                break;
            }
            match any_utf8_len(&self.src[i..]) {
                Some(n) => i += n,
                None => break,
            }
        }
        i
    }

    fn main_step(&mut self) -> R<()> {
        let s = self.src;
        let p = self.pos;
        let b = s[p];
        let next = self.at(p + 1);
        match b {
            b' ' | b'\t' => {
                while matches!(self.at(self.pos), Some(b' ' | b'\t')) {
                    self.pos += 1;
                }
            }
            b'0'..=b'9' => {
                // A digit, then digits, dots and exponents, ending on
                // anything but a dot.
                let mut i = p + 1;
                let mut end = i;
                loop {
                    match self.at(i) {
                        Some(b'0'..=b'9') => {
                            i += 1;
                            end = i;
                        }
                        Some(b'.') => i += 1,
                        Some(b'e' | b'E') => {
                            let sign = usize::from(matches!(self.at(i + 1), Some(b'+' | b'-')));
                            if matches!(self.at(i + 1 + sign), Some(b'0'..=b'9')) {
                                i += 2 + sign;
                                end = i;
                            } else {
                                break;
                            }
                        }
                        _ => break,
                    }
                }
                if !number_is_valid(&s[p..end]) {
                    return Err(Reject::Syntax);
                }
                self.emit(T::Number, end);
            }
            b'#' => self.line_comment(),
            b'/' if next == Some(b'/') => self.line_comment(),
            b'/' if next == Some(b'*') => {
                // An unclosed comment leaves a `/` and a `*`, which no
                // expression can follow with.
                let close = s[p + 2..]
                    .windows(2)
                    .position(|w| w == b"*/")
                    .ok_or(Reject::Syntax)?;
                self.emit(T::Comment, p + 2 + close + 2);
            }
            b'\n' => self.emit(T::Newline, p + 1),
            b'\r' if next == Some(b'\n') => self.emit(T::Newline, p + 2),
            b'{' => {
                self.emit(T::OBrace, p + 1);
                self.braces += 1;
            }
            b'}' => {
                if self.ret_braces.last() == Some(&self.braces) {
                    self.emit(T::SeqEnd, p + 1);
                    self.ret_braces.pop();
                    self.ret();
                } else {
                    self.emit(T::CBrace, p + 1);
                }
                self.braces -= 1;
            }
            b'~' if next == Some(b'}') => {
                // Anywhere else than at the end of a sequence the parser
                // has no use for it.
                if self.ret_braces.last() != Some(&self.braces) {
                    return Err(Reject::Syntax);
                }
                self.emit(T::SeqEnd, p + 2);
                self.ret_braces.pop();
                self.braces -= 1;
                self.ret();
            }
            b'"' => {
                self.emit(T::OQuote, p + 1);
                self.call(Mode::Quoted);
            }
            b'<' if next == Some(b'<') && self.heredoc_intro().is_some() => {
                let (marker, end) = self.heredoc_intro().expect("just checked");
                self.emit(T::OHeredoc, end);
                self.heredocs.push(Heredoc {
                    marker,
                    start_of_line: true,
                });
                self.call(Mode::Heredoc);
            }
            _ => {
                let two = (b, next.unwrap_or(0));
                let (ty, len) = match two {
                    (b'=', b'=') | (b'!', b'=') | (b'>', b'=') | (b'<', b'=') => (T::Op, 2),
                    (b'&', b'&') | (b'|', b'|') => (T::Op, 2),
                    (b':', b':') => (T::DoubleColon, 2),
                    (b'=', b'>') => (T::FatArrow, 2),
                    (b'.', b'.') if self.at(p + 2) == Some(b'.') => (T::Ellipsis, 3),
                    _ => match b {
                        b'[' => (T::OBrack, 1),
                        b']' => (T::CBrack, 1),
                        b'(' => (T::OParen, 1),
                        b')' => (T::CParen, 1),
                        b'.' => (T::Dot, 1),
                        b',' => (T::Comma, 1),
                        b'*' => (T::Star, 1),
                        b'-' => (T::Minus, 1),
                        b'!' => (T::Bang, 1),
                        b'=' => (T::Equal, 1),
                        b'?' => (T::Question, 1),
                        b':' => (T::Colon, 1),
                        b'/' | b'%' | b'+' | b'<' | b'>' => (T::Op, 1),
                        _ => match ident_len(&s[p..]) {
                            // `&`, `|`, `~`, `^`, `;`, a backtick, `'`, a
                            // lone carriage return, anything else that is
                            // not part of the language, and broken UTF-8.
                            0 => return Err(Reject::Syntax),
                            n => (T::Ident, n),
                        },
                    },
                };
                self.emit(ty, p + len);
            }
        }
        Ok(())
    }

    fn line_comment(&mut self) {
        let end = self.src[self.pos..]
            .iter()
            .position(|c| *c == b'\n')
            .map(|i| self.pos + i + 1)
            .unwrap_or(self.src.len());
        self.emit(T::Comment, end);
    }

    /// The marker and the end of a heredoc introducer (`<<EOT` or `<<-EOT`
    /// and its line end) at the current position.
    fn heredoc_intro(&self) -> Option<(Range<usize>, usize)> {
        let mut q = self.pos + 2;
        if self.at(q) == Some(b'-') {
            q += 1;
        }
        let len = ident_len(self.src.get(q..)?);
        if len == 0 {
            return None;
        }
        let end = self.newline_end(q + len)?;
        Some((q..q + len, end))
    }

    fn quoted_step(&mut self) -> R<()> {
        let p = self.pos;
        match self.src[p] {
            b'"' => {
                self.emit(T::CQuote, p + 1);
                self.ret();
            }
            b'$' | b'%' => {
                if self.at(p + 1) == Some(b'{') {
                    self.begin_sequence();
                } else if let Some(end) = self.escaped_opener_end(p) {
                    self.emit(T::QuotedLit, end);
                } else if p + 1 < self.src.len() {
                    self.emit(T::QuotedLit, p + 1);
                } else {
                    return Err(Reject::Syntax);
                }
            }
            _ => {
                // Characters and backslash pairs, up to the next `$`, `%`,
                // quote or line end. A line end, a backslash with nothing
                // to escape and broken UTF-8 are all errors.
                let mut i = p;
                while let Some(c) = self.at(i) {
                    if matches!(c, b'$' | b'%' | b'"' | b'\r' | b'\n') {
                        break;
                    }
                    let from = if c == b'\\' { i + 1 } else { i };
                    match self.src.get(from..).and_then(any_utf8_len) {
                        Some(n) if c != b'\\' || !matches!(self.src[from], b'\r' | b'\n') => {
                            i = from + n;
                        }
                        _ => break,
                    }
                }
                if i == p || !quoted_literal_is_valid(&self.src[p..i]) {
                    return Err(Reject::Syntax);
                }
                self.emit(T::QuotedLit, i);
            }
        }
        Ok(())
    }

    /// What a `$` or `%` that opens nothing takes with it in a heredoc or a
    /// bare template: the byte after it when a line end follows that byte,
    /// and nothing otherwise. (The scanner looks one byte past the pair for
    /// a line end, and gives the byte back when there is none.)
    fn lone_marker_end(&self, p: usize) -> usize {
        if matches!(self.at(p + 2), Some(b'\n' | b'\r')) {
            p + 2
        } else {
            p + 1
        }
    }

    fn heredoc_step(&mut self) -> R<()> {
        let p = self.pos;
        if matches!(self.src[p], b'$' | b'%') {
            if self.at(p + 1) == Some(b'{') {
                self.begin_sequence();
                return Ok(());
            }
            if let Some(end) = self.escaped_opener_end(p) {
                let line_end = self.newline_end(end);
                self.emit(T::StringLit, line_end.unwrap_or(end));
                self.heredocs
                    .last_mut()
                    .expect("in a heredoc")
                    .start_of_line = line_end.is_some();
                return Ok(());
            }
            if p + 1 >= self.src.len() {
                return Err(Reject::Syntax);
            }
            let end = self.lone_marker_end(p);
            self.emit(T::StringLit, end);
            self.heredocs
                .last_mut()
                .expect("in a heredoc")
                .start_of_line = false;
            return Ok(());
        }
        let run_end = self.literal_run_end(p);
        match self.newline_end(run_end) {
            Some(line_end) => {
                let doc = self.heredocs.last_mut().expect("in a heredoc");
                let is_marker = doc.start_of_line
                    && trim_space(&self.src[p..line_end]) == &self.src[doc.marker.clone()];
                if is_marker {
                    // The marker, then the line end as a token of its own:
                    // it ends the attribute the heredoc is the value of.
                    self.heredocs.pop();
                    self.emit(T::CHeredoc, run_end);
                    self.emit(T::Newline, line_end);
                    self.ret();
                } else {
                    doc.start_of_line = true;
                    self.emit(T::StringLit, line_end);
                }
            }
            // A carriage return on its own, or broken UTF-8.
            None if run_end == p => return Err(Reject::Syntax),
            None => {
                self.heredocs
                    .last_mut()
                    .expect("in a heredoc")
                    .start_of_line = false;
                self.emit(T::StringLit, run_end);
            }
        }
        Ok(())
    }

    fn bare_step(&mut self) -> R<()> {
        let p = self.pos;
        let len = self.src.len();
        if matches!(self.src[p], b'$' | b'%') {
            if self.at(p + 1) == Some(b'{') {
                self.begin_sequence();
            } else if let Some(end) = self.escaped_opener_end(p) {
                self.emit(T::StringLit, end);
            } else if p + 1 >= len {
                self.emit(T::StringLit, len);
            } else {
                let end = self.lone_marker_end(p);
                self.emit(T::StringLit, end);
            }
            return Ok(());
        }
        let run_end = self.literal_run_end(p);
        let end = self.newline_end(run_end).unwrap_or(run_end);
        if end > p {
            self.emit(T::StringLit, end);
        } else if self.src[p] == b'\r' {
            // The scanner stops at a carriage return that no line feed
            // follows, and hclsyntax takes the rest of the input for a
            // literal: sequences after it are not parsed.
            self.emit(T::StringLit, len);
        } else {
            return Err(Reject::Syntax);
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Parser
// ---------------------------------------------------------------------------

/// The parts of a template, once its sequences are parsed.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Part {
    /// A literal or an interpolation.
    Plain,
    If,
    Else,
    EndIf,
    For,
    EndFor,
}

struct Parser<'a> {
    src: &'a [u8],
    /// Added to positions reported to the caller (a byte order mark).
    base: usize,
    toks: Vec<Tok>,
    next: usize,
    /// Whether newlines are tokens here; the innermost context is last.
    newlines: Vec<bool>,
    /// The calls of the expression being parsed.
    calls: Vec<String>,
    depth: usize,
}

impl<'a> Parser<'a> {
    fn new(src: &'a [u8], base: usize, toks: Vec<Tok>) -> Self {
        Parser {
            src,
            base,
            toks,
            next: 0,
            newlines: vec![true],
            calls: Vec::new(),
            depth: 0,
        }
    }

    /// The next token the parser sees, and the index after it. Comments are
    /// skipped, except that one ending a line stands for its newline where
    /// newlines count.
    fn next_token(&self) -> (Tok, usize) {
        let newlines = *self.newlines.last().expect("never empty");
        for i in self.next..self.toks.len() {
            let tok = self.toks[i];
            match tok.ty {
                T::Comment => {
                    if newlines && self.src[tok.end - 1] == b'\n' {
                        return (
                            Tok {
                                ty: T::Newline,
                                ..tok
                            },
                            i + 1,
                        );
                    }
                }
                T::Newline if !newlines => {}
                _ => return (tok, i + 1),
            }
        }
        (*self.toks.last().expect("ends with EOF"), self.toks.len())
    }

    fn peek(&self) -> Tok {
        self.next_token().0
    }

    fn read(&mut self) -> Tok {
        let (tok, next) = self.next_token();
        self.next = next;
        tok
    }

    /// Reads the next token, which must be of the given type.
    fn expect(&mut self, ty: T) -> R<Tok> {
        let tok = self.read();
        if tok.ty == ty {
            Ok(tok)
        } else {
            Err(Reject::Syntax)
        }
    }

    fn text(&self, tok: Tok) -> &'a [u8] {
        &self.src[tok.start..tok.end]
    }

    fn is_keyword(&self, tok: Tok, keyword: &[u8]) -> bool {
        tok.ty == T::Ident && self.text(tok) == keyword
    }

    fn name(&self, tok: Tok) -> String {
        String::from_utf8_lossy(self.text(tok)).into_owned()
    }

    fn enter(&mut self) -> R<()> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            Err(Reject::TooDeep)
        } else {
            Ok(())
        }
    }

    // ---- structure ----

    fn body(&mut self, end: T) -> R<Body> {
        self.enter()?;
        let mut body = Body::default();
        loop {
            let next = self.peek();
            if next.ty == end {
                self.read();
                break;
            }
            match next.ty {
                T::Newline => {
                    self.read();
                }
                T::Ident => {
                    let ident = self.read();
                    match self.peek().ty {
                        T::Equal => {
                            let attr = self.attribute(ident, false)?;
                            if body.attrs.iter().any(|a| a.name == attr.name) {
                                return Err(Reject::Syntax);
                            }
                            body.attrs.push(attr);
                        }
                        T::OQuote | T::OBrace | T::Ident => {
                            let block = self.block(ident)?;
                            body.blocks.push(block);
                        }
                        _ => return Err(Reject::Syntax),
                    }
                }
                _ => return Err(Reject::Syntax),
            }
        }
        self.depth -= 1;
        Ok(body)
    }

    fn attribute(&mut self, ident: Tok, single_line: bool) -> R<Attr> {
        self.read(); // the equals sign
        let outer = std::mem::take(&mut self.calls);
        let start = self.peek().start;
        self.expr()?;
        let end = self.toks[self.next - 1].end;
        if !single_line {
            let after = self.read();
            if !matches!(after.ty, T::Newline | T::Eof) {
                return Err(Reject::Syntax);
            }
        }
        Ok(Attr {
            name: self.name(ident),
            expr: self.base + start..self.base + end,
            calls: std::mem::replace(&mut self.calls, outer),
        })
    }

    fn block(&mut self, ident: Tok) -> R<Block> {
        let mut labels = 0;
        loop {
            match self.read().ty {
                T::OBrace => break,
                T::OQuote => {
                    // A label is a plain string: no template sequences.
                    loop {
                        match self.read().ty {
                            T::CQuote => break,
                            T::QuotedLit => {}
                            _ => return Err(Reject::Syntax),
                        }
                    }
                    labels += 1;
                }
                T::Ident => labels += 1,
                _ => return Err(Reject::Syntax),
            }
        }
        let body = match self.peek().ty {
            T::Newline | T::Eof | T::CBrace => self.body(T::CBrace)?,
            _ => {
                // A block on one line holds exactly one attribute.
                let name = self.expect(T::Ident)?;
                if self.peek().ty != T::Equal {
                    return Err(Reject::Syntax);
                }
                let attr = self.attribute(name, true)?;
                self.expect(T::CBrace)?;
                Body {
                    attrs: vec![attr],
                    blocks: Vec::new(),
                }
            }
        };
        if !matches!(self.read().ty, T::Newline | T::Eof) {
            return Err(Reject::Syntax);
        }
        Ok(Block {
            kind: self.name(ident),
            labels,
            body,
        })
    }

    // ---- expressions ----

    fn expr(&mut self) -> R<()> {
        self.enter()?;
        self.operand()?;
        // Precedence does not change what is accepted: any operator may
        // follow any operand.
        while matches!(self.peek().ty, T::Op | T::Star | T::Minus) {
            self.read();
            self.operand()?;
        }
        if self.peek().ty == T::Question {
            self.read();
            self.expr()?;
            self.expect(T::Colon)?;
            self.expr()?;
        }
        self.depth -= 1;
        Ok(())
    }

    fn operand(&mut self) -> R<()> {
        self.term()?;
        self.traversals()
    }

    fn legacy_index(&mut self) -> R<()> {
        // `.0` is an index; `.0.1` scans as one number and is refused.
        let number = self.read();
        if self.text(number).contains(&b'.') {
            return Err(Reject::Syntax);
        }
        Ok(())
    }

    fn traversals(&mut self) -> R<()> {
        loop {
            match self.peek().ty {
                T::Dot => {
                    self.read();
                    match self.peek().ty {
                        T::Ident => {
                            self.read();
                        }
                        T::Number => self.legacy_index()?,
                        T::Star => {
                            self.read();
                            while self.peek().ty == T::Dot {
                                self.read();
                                match self.peek().ty {
                                    T::Number => self.legacy_index()?,
                                    T::Ident => {
                                        self.read();
                                    }
                                    _ => return Err(Reject::Syntax),
                                }
                            }
                        }
                        _ => return Err(Reject::Syntax),
                    }
                }
                T::OBrack => {
                    self.read();
                    if self.peek().ty == T::Star {
                        self.read();
                        self.expect(T::CBrack)?;
                    } else {
                        self.newlines.push(false);
                        self.expr()?;
                        self.expect(T::CBrack)?;
                        self.newlines.pop();
                    }
                }
                _ => return Ok(()),
            }
        }
    }

    fn term(&mut self) -> R<()> {
        let start = self.peek();
        match start.ty {
            T::OParen => {
                self.read();
                self.newlines.push(false);
                self.expr()?;
                self.expect(T::CParen)?;
                self.newlines.pop();
            }
            T::Number => {
                self.read();
            }
            T::Ident => {
                self.read();
                if matches!(self.peek().ty, T::OParen | T::DoubleColon) {
                    self.function_call(start)?;
                }
            }
            T::OQuote => {
                self.read();
                self.template(T::CQuote)?;
            }
            T::OHeredoc => {
                self.read();
                self.template(T::CHeredoc)?;
            }
            T::Minus | T::Bang => {
                self.read();
                self.operand()?;
            }
            T::OBrack => self.tuple()?,
            T::OBrace => self.object()?,
            _ => return Err(Reject::Syntax),
        }
        Ok(())
    }

    fn function_call(&mut self, first: Tok) -> R<()> {
        let mut name = self.name(first);
        let mut open = self.read();
        while open.ty == T::DoubleColon {
            let part = self.expect(T::Ident)?;
            name.push_str("::");
            name.push_str(&self.name(part));
            open = self.read();
        }
        if open.ty != T::OParen {
            return Err(Reject::Syntax);
        }
        // A walk of the tree meets the call before its arguments.
        self.calls.push(name);
        self.newlines.push(false);
        loop {
            if self.peek().ty == T::CParen {
                self.read();
                break;
            }
            self.expr()?;
            match self.read().ty {
                T::CParen => break,
                T::Ellipsis => {
                    self.expect(T::CParen)?;
                    break;
                }
                T::Comma => {}
                _ => return Err(Reject::Syntax),
            }
        }
        self.newlines.pop();
        Ok(())
    }

    fn tuple(&mut self) -> R<()> {
        self.read();
        self.newlines.push(false);
        if self.is_keyword(self.peek(), b"for") {
            self.for_expr(T::CBrack)?;
        } else {
            loop {
                if self.peek().ty == T::CBrack {
                    self.read();
                    break;
                }
                self.expr()?;
                match self.read().ty {
                    T::CBrack => break,
                    T::Comma => {}
                    _ => return Err(Reject::Syntax),
                }
            }
        }
        self.newlines.pop();
        Ok(())
    }

    fn object(&mut self) -> R<()> {
        self.read();
        // A `for` may follow the brace on a later line, although newlines
        // separate the items of an object.
        self.newlines.push(false);
        let is_for = self.is_keyword(self.peek(), b"for");
        self.newlines.pop();
        if is_for {
            return self.for_expr(T::CBrace);
        }
        self.newlines.push(true);
        loop {
            match self.peek().ty {
                T::Newline => {
                    self.read();
                    continue;
                }
                T::CBrace => {
                    self.read();
                    break;
                }
                _ => {}
            }
            self.expr()?;
            if !matches!(self.read().ty, T::Equal | T::Colon) {
                return Err(Reject::Syntax);
            }
            self.expr()?;
            match self.read().ty {
                T::CBrace => break,
                T::Comma | T::Newline => {}
                _ => return Err(Reject::Syntax),
            }
        }
        self.newlines.pop();
        Ok(())
    }

    /// A `for` expression, after its opening bracket or brace.
    fn for_expr(&mut self, close: T) -> R<()> {
        self.newlines.push(false);
        self.read(); // `for`
        self.for_intro()?;
        self.expect(T::Colon)?;
        self.expr()?;
        let has_key = self.peek().ty == T::FatArrow;
        if has_key {
            self.read();
            self.expr()?;
        }
        let grouped = self.peek().ty == T::Ellipsis;
        if grouped {
            self.read();
        }
        if self.is_keyword(self.peek(), b"if") {
            self.read();
            self.expr()?;
        }
        self.expect(close)?;
        // A tuple takes neither a key nor a grouping; an object needs a key.
        let is_object = close == T::CBrace;
        if has_key != is_object || (grouped && !is_object) {
            return Err(Reject::Syntax);
        }
        self.newlines.pop();
        Ok(())
    }

    /// `v in coll` or `k, v in coll`, after the `for`.
    fn for_intro(&mut self) -> R<()> {
        self.expect(T::Ident)?;
        if self.peek().ty == T::Comma {
            self.read();
            self.expect(T::Ident)?;
        }
        if !self.is_keyword(self.peek(), b"in") {
            return Err(Reject::Syntax);
        }
        self.read();
        self.expr()
    }

    // ---- templates ----

    /// A template, after its opening token, up to and including `end`.
    fn template(&mut self, end: T) -> R<()> {
        let mut parts: Vec<Part> = Vec::new();
        loop {
            let next = self.read();
            if next.ty == end {
                break;
            }
            match next.ty {
                T::StringLit | T::QuotedLit => parts.push(Part::Plain),
                T::Interp => {
                    self.newlines.push(false);
                    self.expr()?;
                    self.expect(T::SeqEnd)?;
                    self.newlines.pop();
                    parts.push(Part::Plain);
                }
                T::Control => {
                    self.newlines.push(false);
                    let keyword = self.expect(T::Ident)?;
                    let part = match self.text(keyword) {
                        b"if" => {
                            self.expr()?;
                            Part::If
                        }
                        b"else" => Part::Else,
                        b"endif" => Part::EndIf,
                        b"for" => {
                            self.for_intro()?;
                            Part::For
                        }
                        b"endfor" => Part::EndFor,
                        _ => return Err(Reject::Syntax),
                    };
                    self.expect(T::SeqEnd)?;
                    self.newlines.pop();
                    parts.push(part);
                }
                // The end of the input inside a quoted string or a heredoc.
                _ => return Err(Reject::Syntax),
            }
        }
        let mut i = 0;
        while i < parts.len() {
            i = directive(&parts, i, 0)?;
        }
        Ok(())
    }
}

/// Checks that the `if` and `for` directives of a template are balanced,
/// from part `i`; returns the index after the construct that starts there.
fn directive(parts: &[Part], i: usize, depth: usize) -> R<usize> {
    if depth > MAX_DEPTH {
        return Err(Reject::TooDeep);
    }
    let is_if = match parts[i] {
        Part::Plain => return Ok(i + 1),
        Part::If => true,
        Part::For => false,
        Part::Else | Part::EndIf | Part::EndFor => return Err(Reject::Syntax),
    };
    let mut in_else = false;
    let mut i = i + 1;
    loop {
        match parts.get(i) {
            None => return Err(Reject::Syntax),
            Some(Part::Else) if is_if && !in_else => {
                in_else = true;
                i += 1;
            }
            Some(Part::EndIf) if is_if => return Ok(i + 1),
            Some(Part::EndFor) if !is_if => return Ok(i + 1),
            Some(Part::Else | Part::EndIf | Part::EndFor) => return Err(Reject::Syntax),
            Some(_) => i = directive(parts, i, depth + 1)?,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn calls(src: &str) -> Option<Vec<String>> {
        parse_config(src.as_bytes())
            .ok()
            .map(|b| b.calls().into_iter().map(str::to_string).collect())
    }

    fn tpl(src: &str) -> Option<Vec<String>> {
        template_calls(src.as_bytes()).ok()
    }

    #[test]
    fn finds_calls_in_attributes_and_blocks() {
        assert_eq!(
            calls("locals {\n  x = run_cmd(\"sh\", \"-c\", \"true\")\n}\n").unwrap(),
            vec!["run_cmd"]
        );
        // Attributes come before blocks, whatever the order in the file.
        assert_eq!(
            calls("a {\n  b = f(g(1))\n}\nc = \"${h()}-${ns::i()}\"\n").unwrap(),
            vec!["h", "ns::i", "f", "g"]
        );
        assert_eq!(
            calls("a = <<EOT\n  %{ if f() }x%{ else }${g()}%{ endif }\nEOT\n").unwrap(),
            vec!["f", "g"]
        );
        assert_eq!(
            calls("a = { (f()) = [for x in g() : h(x) if i(x)] }\n")
                .unwrap()
                .len(),
            4
        );
    }

    #[test]
    fn a_call_may_be_separated_from_its_parenthesis() {
        assert_eq!(calls("a = f /* c */ (1)\n").unwrap(), vec!["f"]);
        assert_eq!(calls("a = (f\n(1))\n").unwrap(), vec!["f"]);
        // Outside brackets the newline ends the attribute.
        assert_eq!(calls("a = f\n(1)\n"), None);
    }

    #[test]
    fn refuses_what_hclsyntax_reports_as_an_error() {
        for src in [
            "a = 1\na = 2\n",
            "a = \n",
            "a = 1 b = 2\n",
            "a {\n",
            "a { b = 1 c = 2 }\n",
            "a { b = 1\n}\n",
            "a = \"x\ny\"\n",
            "a = \"\\q\"\n",
            "a = \"\\u12\"\n",
            "a = \"\\ud800\"\n",
            "a = 1..2\n",
            "a = x.0.1\n",
            "a = 1 & 2\n",
            "a = 'x'\n",
            "a = 1;\n",
            "a\r= 1\n",
            "a = [for x in y : k => x]\n",
            "a = {for x in y : x}\n",
            "a = { for = 1 }\n",
            "a = \"${x\"\n",
            "a = \"%{ if x }\"\n",
            "a = \"%{ endif }\"\n",
            "a = <<EOT\nx\nEOT",
            "a = <<EOT\nx\ry\nEOT\n",
            "a = 1 /* open\n",
            "\"a\" = 1\n",
            "a = f(1 2)\n",
            "a = { b = 1 ~}\n",
            "a = \u{201c}x\u{201d}\n",
        ] {
            assert_eq!(calls(src), None, "{src:?}");
        }
    }

    #[test]
    fn accepts_what_hclsyntax_accepts() {
        for src in [
            "",
            "a = 1",
            "a = 1 # c",
            "a { b = 1 }",
            "a \"l\" x {\n}\n",
            "a = \"$\"\nb = \"100%\"\nc = \"$${x} %%{y}\"\n",
            "a = <<-EOT\n  x ${y} $z\n  EOT\n",
            "a = <<EOT\nexit $?\r\nEOT\r\n",
            "a = [<<EOT\nx\nEOT\n, 2]\n",
            "a = {\n  b = 1, c = 2\n  \"d\": 3\n  (e) = 4\n}\n",
            "a = {for k, v in m : k => v... if v}\n",
            "a = x.*.y.0\nb = x[*].y[0]\nc = x.0\n",
            "a = 1.e5\nb = 1e5\nc = 0.5\n",
            "a = !x ? -1 : y % 2 == 0 || z\n",
            "a = 1 /* x\n*/ + 2\n",
            "\u{feff}a = \u{e9}t\u{e9}\n",
            "a = \"\\u00e9\\U0001F600\\n\\t\\\"\\\\\"\n",
        ] {
            assert!(calls(src).is_some(), "{src:?}");
        }
    }

    #[test]
    fn expression_ranges_cover_the_value() {
        let src = "unit \"a\" {\n  source = \"../x\" # c\n  path = f(\n    1\n  )\n}\n";
        let body = parse_config(src.as_bytes()).unwrap();
        let block = &body.blocks[0];
        assert_eq!((block.kind.as_str(), block.labels), ("unit", 1));
        assert_eq!(&src[block.body.attrs[0].expr.clone()], "\"../x\"");
        assert_eq!(&src[block.body.attrs[1].expr.clone()], "f(\n    1\n  )");
    }

    #[test]
    fn bare_templates() {
        assert_eq!(tpl("${run_cmd(\"sh\")}").unwrap(), vec!["run_cmd"]);
        assert_eq!(tpl("${run_cmd (\"sh\")}").unwrap(), vec!["run_cmd"]);
        assert_eq!(tpl("${run_cmd/**/(\"sh\")}").unwrap(), vec!["run_cmd"]);
        assert_eq!(tpl("plain run_cmd()").unwrap(), Vec::<String>::new());
        assert_eq!(tpl("$${run_cmd()}").unwrap(), Vec::<String>::new());
        assert_eq!(tpl("$$${f()}").unwrap(), Vec::<String>::new());
        assert_eq!(tpl("$%{if f()}x%{endif}").unwrap(), vec!["f"]);
        assert_eq!(tpl("a$").unwrap(), Vec::<String>::new());
        // After a lone carriage return everything is a literal.
        assert_eq!(tpl("a\r${f()}").unwrap(), Vec::<String>::new());
        assert_eq!(tpl("a\r\n${f()}").unwrap(), vec!["f"]);
        assert_eq!(tpl("$\r\r\n${f()}").unwrap(), vec!["f"]);
        assert_eq!(tpl("$\r${f()}").unwrap(), Vec::<String>::new());
        assert!(tpl("${f(}").is_none());
        assert!(tpl("${f()").is_none());
        assert!(tpl("%{ if x }").is_none());
    }

    #[test]
    fn nesting_beyond_the_limit_is_not_a_syntax_error() {
        let deep = format!(
            "a = {}1{}\n",
            "(".repeat(MAX_DEPTH + 1),
            ")".repeat(MAX_DEPTH + 1)
        );
        let result = std::thread::Builder::new()
            .stack_size(256 * 1024 * 1024)
            .spawn(move || parse_config(deep.as_bytes()).map(|_| ()))
            .unwrap()
            .join()
            .unwrap();
        assert_eq!(result, Err(Reject::TooDeep));
    }

    #[test]
    fn numbers() {
        for ok in [
            "0",
            "007",
            "1.5",
            "1.",
            "1.e5",
            "1e5",
            "1E+5",
            "0e99999999999",
        ] {
            assert!(number_is_valid(ok.as_bytes()), "{ok}");
        }
        for bad in [
            "1..2",
            "1.2.3",
            "1e5.5",
            "1e5e5",
            "1e99999999999",
            "1e99999999999999999999",
        ] {
            assert!(!number_is_valid(bad.as_bytes()), "{bad}");
        }
    }
}
