//! A JSON reader that accepts what Go's `encoding/json` accepts.
//!
//! The config guard refuses a `.json` file that Go cannot decode, and the
//! cli engine fails when Go cannot decode terragrunt's output, so "valid
//! JSON" has to mean the same thing here as there. `serde_json` differs in
//! ways that matter for that: it rejects numbers too large for a float,
//! unpaired surrogate escapes and invalid UTF-8, all of which Go takes, and
//! it stops at a nesting depth of 128 where Go stops at 10000.

/// Go's `maxNestingDepth`.
const MAX_DEPTH: usize = 10_000;

#[derive(Debug, Clone, PartialEq)]
pub enum Json {
    Null,
    Bool(bool),
    Number,
    Str(String),
    Arr(Vec<Json>),
    /// Members in the order written, repeated keys included.
    Obj(Vec<(String, Json)>),
}

/// `json.Unmarshal`: the input must be one value, with nothing but white
/// space around it.
pub fn decode_document(raw: &[u8]) -> Option<Json> {
    let mut d = Decoder { b: raw, pos: 0 };
    let value = d.value(0)?;
    d.skip_space();
    (d.pos == raw.len()).then_some(value)
}

/// `json.NewDecoder(..).Decode`: the first value of the input. What follows
/// it is not looked at, whatever it is: `"a": 1}` decodes as the string
/// `a`.
pub fn decode_first(raw: &[u8]) -> Option<Json> {
    Decoder { b: raw, pos: 0 }.value(0)
}

fn is_space(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\r' | b'\n')
}

struct Decoder<'a> {
    b: &'a [u8],
    pos: usize,
}

impl Decoder<'_> {
    fn peek(&self) -> Option<u8> {
        self.b.get(self.pos).copied()
    }

    fn skip_space(&mut self) {
        while matches!(self.peek(), Some(c) if is_space(c)) {
            self.pos += 1;
        }
    }

    fn literal(&mut self, word: &[u8], value: Json) -> Option<Json> {
        if self.b[self.pos..].starts_with(word) {
            self.pos += word.len();
            Some(value)
        } else {
            None
        }
    }

    fn value(&mut self, depth: usize) -> Option<Json> {
        self.skip_space();
        match self.peek()? {
            b'{' => {
                if depth >= MAX_DEPTH {
                    return None;
                }
                self.pos += 1;
                let mut members = Vec::new();
                self.skip_space();
                if self.peek()? == b'}' {
                    self.pos += 1;
                    return Some(Json::Obj(members));
                }
                loop {
                    self.skip_space();
                    if self.peek()? != b'"' {
                        return None;
                    }
                    let key = self.string()?;
                    self.skip_space();
                    if self.peek()? != b':' {
                        return None;
                    }
                    self.pos += 1;
                    members.push((key, self.value(depth + 1)?));
                    self.skip_space();
                    match self.peek()? {
                        b',' => self.pos += 1,
                        b'}' => {
                            self.pos += 1;
                            return Some(Json::Obj(members));
                        }
                        _ => return None,
                    }
                }
            }
            b'[' => {
                if depth >= MAX_DEPTH {
                    return None;
                }
                self.pos += 1;
                let mut items = Vec::new();
                self.skip_space();
                if self.peek()? == b']' {
                    self.pos += 1;
                    return Some(Json::Arr(items));
                }
                loop {
                    items.push(self.value(depth + 1)?);
                    self.skip_space();
                    match self.peek()? {
                        b',' => self.pos += 1,
                        b']' => {
                            self.pos += 1;
                            return Some(Json::Arr(items));
                        }
                        _ => return None,
                    }
                }
            }
            b'"' => self.string().map(Json::Str),
            b't' => self.literal(b"true", Json::Bool(true)),
            b'f' => self.literal(b"false", Json::Bool(false)),
            b'n' => self.literal(b"null", Json::Null),
            b'-' | b'0'..=b'9' => self.number(),
            _ => None,
        }
    }

    /// A number of any size: only its shape is checked.
    fn number(&mut self) -> Option<Json> {
        let digits = |d: &mut Self| -> usize {
            let start = d.pos;
            while matches!(d.peek(), Some(b'0'..=b'9')) {
                d.pos += 1;
            }
            d.pos - start
        };
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek()? {
            b'0' => self.pos += 1,
            b'1'..=b'9' => {
                digits(self);
            }
            _ => return None,
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            if digits(self) == 0 {
                return None;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if digits(self) == 0 {
                return None;
            }
        }
        Some(Json::Number)
    }

    fn hex4(&self, at: usize) -> Option<u32> {
        let digits = self.b.get(at..at + 4)?;
        if !digits.iter().all(u8::is_ascii_hexdigit) {
            return None;
        }
        u32::from_str_radix(std::str::from_utf8(digits).ok()?, 16).ok()
    }

    /// A `\uXXXX` escape at `at`, if there is one.
    fn unicode_escape(&self, at: usize) -> Option<u32> {
        if self.b.get(at..at + 2)? == b"\\u" {
            self.hex4(at + 2)
        } else {
            None
        }
    }

    /// A string, decoded as Go decodes it: an escape or a byte sequence
    /// that is no character becomes U+FFFD.
    fn string(&mut self) -> Option<String> {
        self.pos += 1; // the opening quote
        let mut out = String::new();
        loop {
            let c = self.peek()?;
            match c {
                b'"' => {
                    self.pos += 1;
                    return Some(out);
                }
                b'\\' => {
                    let escaped = *self.b.get(self.pos + 1)?;
                    self.pos += 2;
                    match escaped {
                        b'"' | b'\\' | b'/' => out.push(escaped as char),
                        b'b' => out.push('\u{8}'),
                        b'f' => out.push('\u{c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let unit = self.hex4(self.pos)?;
                            self.pos += 4;
                            let mut ch = char::from_u32(unit);
                            // The first half of a pair, completed by a
                            // second escape that is the other half.
                            if (0xD800..0xDC00).contains(&unit)
                                && let Some(low) = self.unicode_escape(self.pos)
                                && (0xDC00..0xE000).contains(&low)
                            {
                                self.pos += 6;
                                ch = char::from_u32(
                                    0x10000 + ((unit - 0xD800) << 10) + (low - 0xDC00),
                                );
                            }
                            out.push(ch.unwrap_or('\u{fffd}'));
                        }
                        _ => return None,
                    }
                }
                0x00..=0x1F => return None,
                0x20..=0x7F => {
                    out.push(c as char);
                    self.pos += 1;
                }
                _ => {
                    let need = match c {
                        0xC2..=0xDF => 2,
                        0xE0..=0xEF => 3,
                        0xF0..=0xF4 => 4,
                        _ => 1,
                    };
                    let ch = self
                        .b
                        .get(self.pos..self.pos + need)
                        .and_then(|seq| std::str::from_utf8(seq).ok())
                        .and_then(|s| s.chars().next());
                    match ch {
                        Some(ch) => {
                            out.push(ch);
                            self.pos += need;
                        }
                        None => {
                            out.push('\u{fffd}');
                            self.pos += 1;
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(text: &str) -> Json {
        Json::Str(text.to_string())
    }

    #[test]
    fn documents() {
        assert_eq!(
            decode_document(br#" [{"a": [1, -2.5e+10, true, null], "b": "x"}] "#),
            Some(Json::Arr(vec![Json::Obj(vec![
                (
                    "a".into(),
                    Json::Arr(vec![
                        Json::Number,
                        Json::Number,
                        Json::Bool(true),
                        Json::Null
                    ])
                ),
                ("b".into(), s("x")),
            ])]))
        );
        assert_eq!(decode_document(b"null"), Some(Json::Null));
        for bad in [
            "",
            " ",
            "[1,]",
            "{\"a\":1,}",
            "{a:1}",
            "[1 2]",
            "01",
            "1.",
            ".5",
            "+1",
            "1e",
            "tru",
            "\"a",
            "\"\\x\"",
            "\"a\nb\"",
            "[] x",
            "{} {}",
            "\u{feff}[]",
            "'a'",
            "nul",
        ] {
            assert_eq!(decode_document(bad.as_bytes()), None, "{bad:?}");
        }
    }

    #[test]
    fn takes_what_go_takes() {
        // A number of any size, repeated keys, lone surrogates, bad UTF-8.
        assert_eq!(decode_document(b"1e400"), Some(Json::Number));
        assert_eq!(
            decode_document(br#"{"k": 1, "k": "v"}"#),
            Some(Json::Obj(vec![
                ("k".into(), Json::Number),
                ("k".into(), s("v"))
            ]))
        );
        assert_eq!(decode_document(br#""\ud800x""#), Some(s("\u{fffd}x")));
        assert_eq!(decode_document(br#""\ud83d\ude00""#), Some(s("\u{1f600}")));
        assert_eq!(decode_document(br#""\ud83d\u0041""#), Some(s("\u{fffd}A")));
        assert_eq!(
            decode_document(b"\"\xe2\x82\""),
            Some(s("\u{fffd}\u{fffd}"))
        );
        assert_eq!(decode_document(br#""\u0072un_cmd\/""#), Some(s("run_cmd/")));
    }

    #[test]
    fn the_first_value_of_a_stream() {
        assert_eq!(decode_first(b"{} trailing"), Some(Json::Obj(vec![])));
        assert_eq!(decode_first(b"[]]"), Some(Json::Arr(vec![])));
        assert_eq!(decode_first(b"1 x"), Some(Json::Number));
        assert_eq!(decode_first(b"\"a\"\n"), Some(s("a")));
        assert_eq!(decode_first(b"1x"), Some(Json::Number));
        assert_eq!(decode_first(b"\"a\": [1]}"), Some(s("a")));
        assert_eq!(decode_first(b"truex"), Some(Json::Bool(true)));
        assert_eq!(decode_first(b"trux"), None);
        assert_eq!(decode_first(b""), None);
        assert_eq!(decode_first(b"{\"locals\": "), None);
    }

    #[test]
    fn nesting_has_gos_limit() {
        // The reader recurses; the guard runs it on a thread with room.
        std::thread::Builder::new()
            .stack_size(64 * 1024 * 1024)
            .spawn(|| {
                let nested = |n: usize| format!("{}{}", "[".repeat(n), "]".repeat(n));
                assert!(decode_document(nested(MAX_DEPTH).as_bytes()).is_some());
                assert!(decode_document(nested(MAX_DEPTH + 1).as_bytes()).is_none());
            })
            .unwrap()
            .join()
            .unwrap();
    }
}
