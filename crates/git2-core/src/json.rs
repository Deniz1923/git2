//! Zero-dependency canonical RFC 8259 JSON encoder, byte-safe helpers, and bounded parser.
//!
//! Git paths, ref names, and arbitrary payloads on Unix are raw byte sequences
//! that are not guaranteed to be valid UTF-8. Every byte-oriented field in `git2`
//! `--json` output encodes both a lossy-free optional `"utf8"` string (present
//! only when valid UTF-8) and an unambiguous lowercase `"hex"` string so scripts
//! and coding agents never suffer path corruption or NUL/control ambiguity.

use std::fmt::Write as _;

use crate::{Error, Result};

/// Current machine-readable CLI JSON schema version.
pub const SCHEMA_VERSION: u32 = 1;

/// Maximum JSON nesting depth accepted by [`parse`].
pub const MAX_JSON_DEPTH: usize = 64;

/// Maximum raw JSON document size accepted by [`parse`] (16 MiB).
pub const MAX_JSON_BYTES: usize = 16 * 1024 * 1024;

/// Deterministic, order-preserving RFC 8259 JSON value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JsonValue {
    /// JSON `null`.
    Null,
    /// JSON `true` or `false`.
    Bool(bool),
    /// Signed 64-bit integer.
    Int(i64),
    /// Unsigned 64-bit integer.
    Uint(u64),
    /// UTF-8 JSON string (properly escaped on serialization).
    String(String),
    /// Ordered JSON array.
    Array(Vec<Self>),
    /// Ordered JSON object entries (`(key, value)` preserving insertion order).
    Object(Vec<(String, Self)>),
}

impl JsonValue {
    /// Construct a JSON string from `&str` or `String`.
    #[must_use]
    pub fn string(value: impl Into<String>) -> Self {
        Self::String(value.into())
    }

    /// Construct a JSON object from an iterator of `(key, value)` pairs.
    #[must_use]
    pub fn obj(entries: impl IntoIterator<Item = (&'static str, Self)>) -> Self {
        Self::Object(
            entries
                .into_iter()
                .map(|(k, v)| (k.to_owned(), v))
                .collect(),
        )
    }

    /// Encode arbitrary Unix bytes losslessly as `{"utf8": string | null, "hex": "..."}`.
    #[must_use]
    pub fn bytes_field(bytes: &[u8]) -> Self {
        let utf8 = match std::str::from_utf8(bytes) {
            Ok(text) => Self::String(text.to_owned()),
            Err(_) => Self::Null,
        };
        Self::obj([("utf8", utf8), ("hex", Self::String(encode_hex(bytes)))])
    }

    /// Look up an object property by key.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&Self> {
        let Self::Object(entries) = self else {
            return None;
        };
        entries.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }

    /// Return the inner string if this value is [`JsonValue::String`].
    #[must_use]
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(s) => Some(s.as_str()),
            _ => None,
        }
    }

    /// Return the inner unsigned integer if this value is [`JsonValue::Uint`] or non-negative [`JsonValue::Int`].
    #[must_use]
    pub fn as_u64(&self) -> Option<u64> {
        match self {
            Self::Uint(n) => Some(*n),
            Self::Int(n) => u64::try_from(*n).ok(),
            _ => None,
        }
    }

    /// Return the inner slice if this value is [`JsonValue::Array`].
    #[must_use]
    pub fn as_array(&self) -> Option<&[Self]> {
        match self {
            Self::Array(items) => Some(items.as_slice()),
            _ => None,
        }
    }

    /// Serialize to compact single-line RFC 8259 JSON without trailing newline.
    #[must_use]
    pub fn to_json_string(&self) -> String {
        let mut out = String::new();
        self.write_json(&mut out);
        out
    }

    /// Append compact single-line RFC 8259 JSON to `out`.
    pub fn write_json(&self, out: &mut String) {
        match self {
            Self::Null => out.push_str("null"),
            Self::Bool(true) => out.push_str("true"),
            Self::Bool(false) => out.push_str("false"),
            Self::Int(n) => {
                let _ = write!(out, "{n}");
            }
            Self::Uint(n) => {
                let _ = write!(out, "{n}");
            }
            Self::String(s) => write_json_string(s, out),
            Self::Array(items) => {
                out.push('[');
                for (index, item) in items.iter().enumerate() {
                    if index > 0 {
                        out.push(',');
                    }
                    item.write_json(out);
                }
                out.push(']');
            }
            Self::Object(entries) => {
                out.push('{');
                for (index, (key, value)) in entries.iter().enumerate() {
                    if index > 0 {
                        out.push(',');
                    }
                    write_json_string(key, out);
                    out.push(':');
                    value.write_json(out);
                }
                out.push('}');
            }
        }
    }
}

/// Encode `bytes` as lowercase hexadecimal characters.
#[must_use]
pub fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(char::from(HEX[usize::from(byte >> 4)]));
        out.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    out
}

fn write_json_string(text: &str, out: &mut String) {
    out.push('"');
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Parse bounded RFC 8259 JSON (objects, arrays, strings, integers, booleans, null).
///
/// Enforces [`MAX_JSON_BYTES`] and [`MAX_JSON_DEPTH`] and rejects trailing bytes,
/// unescaped control characters, invalid Unicode escapes/surrogates, and non-finite numbers.
///
/// # Errors
///
/// Returns [`Error::CorruptRecovery`] if `input` is invalid or exceeds bounds.
pub fn parse(input: &[u8]) -> Result<JsonValue> {
    if input.len() > MAX_JSON_BYTES {
        return Err(Error::CorruptRecovery(format!(
            "JSON input exceeds {MAX_JSON_BYTES} byte limit"
        )));
    }
    let text = std::str::from_utf8(input)
        .map_err(|_| Error::CorruptRecovery("JSON input is not valid UTF-8".to_owned()))?;
    let mut parser = Parser {
        bytes: text.as_bytes(),
        pos: 0,
    };
    parser.skip_ws();
    let value = parser.parse_value(0)?;
    parser.skip_ws();
    if parser.pos != parser.bytes.len() {
        return Err(Error::CorruptRecovery(
            "unexpected trailing content in JSON".to_owned(),
        ));
    }
    Ok(value)
}

struct Parser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl Parser<'_> {
    fn skip_ws(&mut self) {
        while let Some(&b) = self.bytes.get(self.pos) {
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn next(&mut self) -> Result<u8> {
        let Some(&b) = self.bytes.get(self.pos) else {
            return Err(Error::CorruptRecovery("unexpected end of JSON".to_owned()));
        };
        self.pos += 1;
        Ok(b)
    }

    fn expect_literal(&mut self, lit: &[u8]) -> Result<()> {
        if self.bytes.get(self.pos..self.pos + lit.len()) == Some(lit) {
            self.pos += lit.len();
            Ok(())
        } else {
            Err(Error::CorruptRecovery("invalid JSON literal".to_owned()))
        }
    }

    fn parse_value(&mut self, depth: usize) -> Result<JsonValue> {
        if depth > MAX_JSON_DEPTH {
            return Err(Error::CorruptRecovery(format!(
                "JSON nesting depth exceeds {MAX_JSON_DEPTH}"
            )));
        }
        self.skip_ws();
        match self.peek() {
            Some(b'n') => {
                self.expect_literal(b"null")?;
                Ok(JsonValue::Null)
            }
            Some(b't') => {
                self.expect_literal(b"true")?;
                Ok(JsonValue::Bool(true))
            }
            Some(b'f') => {
                self.expect_literal(b"false")?;
                Ok(JsonValue::Bool(false))
            }
            Some(b'"') => self.parse_string().map(JsonValue::String),
            Some(b'[') => self.parse_array(depth),
            Some(b'{') => self.parse_object(depth),
            Some(b'-' | b'0'..=b'9') => self.parse_number(),
            _ => Err(Error::CorruptRecovery("invalid JSON token".to_owned())),
        }
    }

    fn parse_array(&mut self, depth: usize) -> Result<JsonValue> {
        self.pos += 1; // '['
        self.skip_ws();
        let mut items = Vec::new();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(JsonValue::Array(items));
        }
        loop {
            items.push(self.parse_value(depth + 1)?);
            self.skip_ws();
            match self.next()? {
                b',' => {}
                b']' => return Ok(JsonValue::Array(items)),
                _ => {
                    return Err(Error::CorruptRecovery(
                        "expected ',' or ']' in JSON array".to_owned(),
                    ));
                }
            }
        }
    }

    fn parse_object(&mut self, depth: usize) -> Result<JsonValue> {
        self.pos += 1; // '{'
        self.skip_ws();
        let mut entries = Vec::new();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(JsonValue::Object(entries));
        }
        loop {
            self.skip_ws();
            if self.peek() != Some(b'"') {
                return Err(Error::CorruptRecovery(
                    "expected string key in JSON object".to_owned(),
                ));
            }
            let key = self.parse_string()?;
            self.skip_ws();
            if self.next()? != b':' {
                return Err(Error::CorruptRecovery(
                    "expected ':' after JSON object key".to_owned(),
                ));
            }
            let value = self.parse_value(depth + 1)?;
            entries.push((key, value));
            self.skip_ws();
            match self.next()? {
                b',' => {}
                b'}' => return Ok(JsonValue::Object(entries)),
                _ => {
                    return Err(Error::CorruptRecovery(
                        "expected ',' or '}' in JSON object".to_owned(),
                    ));
                }
            }
        }
    }

    fn parse_string(&mut self) -> Result<String> {
        self.pos += 1; // '"'
        let mut out = String::new();
        loop {
            let start = self.pos;
            while let Some(&b) = self.bytes.get(self.pos) {
                if b == b'"' || b == b'\\' {
                    break;
                }
                if b < 0x20 {
                    return Err(Error::CorruptRecovery(
                        "unescaped control character in JSON string".to_owned(),
                    ));
                }
                self.pos += 1;
            }
            if self.pos == self.bytes.len() {
                return Err(Error::CorruptRecovery(
                    "unterminated JSON string".to_owned(),
                ));
            }
            // Input is valid UTF-8 and boundaries only stop on ASCII quotes/backslashes.
            let chunk = std::str::from_utf8(&self.bytes[start..self.pos])
                .map_err(|_| Error::CorruptRecovery("invalid UTF-8 slice in JSON".to_owned()))?;
            out.push_str(chunk);
            match self.next()? {
                b'"' => return Ok(out),
                b'\\' => self.parse_escape(&mut out)?,
                _ => {
                    return Err(Error::CorruptRecovery(
                        "invalid JSON string state".to_owned(),
                    ));
                }
            }
        }
    }

    fn parse_escape(&mut self, out: &mut String) -> Result<()> {
        match self.next()? {
            b'"' => out.push('"'),
            b'\\' => out.push('\\'),
            b'/' => out.push('/'),
            b'b' => out.push('\x08'),
            b'f' => out.push('\x0c'),
            b'n' => out.push('\n'),
            b'r' => out.push('\r'),
            b't' => out.push('\t'),
            b'u' => {
                let code = self.parse_hex4()?;
                if (0xd800..=0xdbff).contains(&code) {
                    if self.bytes.get(self.pos..self.pos + 2) != Some(b"\\u") {
                        return Err(Error::CorruptRecovery(
                            "unpaired UTF-16 high surrogate in JSON".to_owned(),
                        ));
                    }
                    self.pos += 2;
                    let low = self.parse_hex4()?;
                    if !(0xdc00..=0xdfff).contains(&low) {
                        return Err(Error::CorruptRecovery(
                            "invalid UTF-16 low surrogate in JSON".to_owned(),
                        ));
                    }
                    let combined =
                        0x1_0000 + ((u32::from(code - 0xd800) << 10) | u32::from(low - 0xdc00));
                    let ch = char::from_u32(combined).ok_or_else(|| {
                        Error::CorruptRecovery("invalid Unicode scalar in JSON".to_owned())
                    })?;
                    out.push(ch);
                } else {
                    if (0xdc00..=0xdfff).contains(&code) {
                        return Err(Error::CorruptRecovery(
                            "unexpected UTF-16 low surrogate in JSON".to_owned(),
                        ));
                    }
                    let ch = char::from_u32(u32::from(code)).ok_or_else(|| {
                        Error::CorruptRecovery("invalid Unicode scalar in JSON".to_owned())
                    })?;
                    out.push(ch);
                }
            }
            _ => {
                return Err(Error::CorruptRecovery(
                    "invalid JSON escape sequence".to_owned(),
                ));
            }
        }
        Ok(())
    }

    fn parse_hex4(&mut self) -> Result<u16> {
        let slice = self
            .bytes
            .get(self.pos..self.pos + 4)
            .ok_or_else(|| Error::CorruptRecovery("truncated \\u escape in JSON".to_owned()))?;
        self.pos += 4;
        if !slice.iter().all(u8::is_ascii_hexdigit) {
            return Err(Error::CorruptRecovery(
                "invalid hex in \\u escape in JSON".to_owned(),
            ));
        }
        let hex_str = std::str::from_utf8(slice)
            .map_err(|_| Error::CorruptRecovery("non-ASCII \\u escape in JSON".to_owned()))?;
        u16::from_str_radix(hex_str, 16)
            .map_err(|_| Error::CorruptRecovery("invalid hex in \\u escape in JSON".to_owned()))
    }

    fn parse_number(&mut self) -> Result<JsonValue> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.next()? {
            b'0' => {
                if matches!(self.peek(), Some(b'0'..=b'9')) {
                    return Err(Error::CorruptRecovery(
                        "leading zero in JSON number".to_owned(),
                    ));
                }
            }
            b'1'..=b'9' => {
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => return Err(Error::CorruptRecovery("invalid JSON number".to_owned())),
        }
        if matches!(self.peek(), Some(b'.' | b'e' | b'E')) {
            return Err(Error::CorruptRecovery(
                "floating-point JSON numbers are outside the schema integer grammar".to_owned(),
            ));
        }
        let raw = std::str::from_utf8(&self.bytes[start..self.pos])
            .map_err(|_| Error::CorruptRecovery("invalid UTF-8 number".to_owned()))?;
        if raw == "-0" {
            return Ok(JsonValue::Uint(0));
        }
        if raw.starts_with('-') {
            let val: i64 = raw
                .parse()
                .map_err(|_| Error::CorruptRecovery("signed JSON integer overflow".to_owned()))?;
            Ok(JsonValue::Int(val))
        } else {
            let val: u64 = raw
                .parse()
                .map_err(|_| Error::CorruptRecovery("unsigned JSON integer overflow".to_owned()))?;
            Ok(JsonValue::Uint(val))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bytes_field_handles_utf8_and_arbitrary_bytes() {
        let valid = JsonValue::bytes_field(b"src/a\tb\n.rs");
        assert_eq!(
            valid.get("utf8"),
            Some(&JsonValue::String("src/a\tb\n.rs".to_owned()))
        );
        assert_eq!(
            valid.get("hex"),
            Some(&JsonValue::String("7372632f6109620a2e7273".to_owned()))
        );

        let raw = JsonValue::bytes_field(b"odd_\xfe_file.bin");
        assert_eq!(raw.get("utf8"), Some(&JsonValue::Null));
        assert_eq!(
            raw.get("hex"),
            Some(&JsonValue::String(
                "6f64645ffe5f66696c652e62696e".to_owned()
            ))
        );
    }

    #[test]
    fn encode_and_parse_round_trip_control_chars_and_unicode() {
        let doc = JsonValue::obj([
            ("schema_version", JsonValue::Uint(u64::from(SCHEMA_VERSION))),
            ("ok", JsonValue::Bool(true)),
            ("neg", JsonValue::Int(-42)),
            ("text", JsonValue::string("a\x00\x08\x0c\n\r\t\"\\😀z")),
            (
                "items",
                JsonValue::Array(vec![JsonValue::Null, JsonValue::Uint(7)]),
            ),
        ]);
        let encoded = doc.to_json_string();
        assert!(!encoded.contains('\n'));
        assert!(encoded.contains("\\u0000"));
        let decoded = parse(encoded.as_bytes()).unwrap();
        assert_eq!(decoded, doc);
    }

    #[test]
    fn negative_zero_round_trips_as_canonical_zero() {
        let value = parse(b"-0").unwrap();
        assert_eq!(value, JsonValue::Uint(0));
        assert_eq!(value.to_json_string(), "0");
    }

    #[test]
    fn parser_rejects_depth_limit_and_invalid_inputs() {
        let too_deep = "[".repeat(MAX_JSON_DEPTH + 2) + &"]".repeat(MAX_JSON_DEPTH + 2);
        assert!(parse(too_deep.as_bytes()).is_err());

        for bad in [
            b"".as_slice(),
            b"{\"a\":1} trailing",
            b"\"\n\"",
            b"\"\\uD800\"",
            b"01",
            b"1.5",
            b"{\"a\":}",
        ] {
            assert!(
                parse(bad).is_err(),
                "expected refusal for {:?}",
                String::from_utf8_lossy(bad)
            );
        }
    }
}
