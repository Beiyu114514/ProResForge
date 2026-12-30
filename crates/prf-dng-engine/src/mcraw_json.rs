//! Minimal zero-dependency RFC 8259 JSON parser tailored for MotionCam `.mcraw` metadata.
//!
//! Avoids pulling external crates into `prf-dng-engine` while handling every JSON feature
//! present in MotionCam container & per-frame metadata (nested objects, float/int arrays,
//! string-encoded 64-bit timestamps, escaped strings, booleans, nulls).

use crate::error::{EngineError, Result};

const MAX_DEPTH: usize = 64;

#[derive(Debug, Clone, PartialEq)]
pub enum JsonValue {
    Null,
    Bool(bool),
    Number(f64),
    Str(String),
    Array(Vec<JsonValue>),
    Object(Vec<(String, JsonValue)>),
}

impl JsonValue {
    pub fn get(&self, key: &str) -> Option<&JsonValue> {
        match self {
            JsonValue::Object(entries) => {
                entries.iter().rev().find(|(k, _)| k == key).map(|(_, v)| v)
            }
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            JsonValue::Bool(b) => Some(*b),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            JsonValue::Number(n) if n.is_finite() => Some(*n),
            JsonValue::Str(s) => s.trim().parse::<f64>().ok().filter(|n| n.is_finite()),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        match self {
            JsonValue::Number(n) if n.is_finite() => Some(n.round() as i64),
            JsonValue::Str(s) => s.trim().parse::<i64>().ok(),
            _ => None,
        }
    }

    pub fn as_u32(&self) -> Option<u32> {
        self.as_i64().and_then(|v| u32::try_from(v).ok())
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            JsonValue::Str(s) => Some(s.as_str()),
            _ => None,
        }
    }

    pub fn as_array(&self) -> Option<&[JsonValue]> {
        match self {
            JsonValue::Array(a) => Some(a.as_slice()),
            _ => None,
        }
    }

    pub fn as_f64_array<const N: usize>(&self) -> Option<[f64; N]> {
        let arr = self.as_array()?;
        if arr.len() < N {
            return None;
        }
        let mut out = [0.0f64; N];
        for (dst, item) in out.iter_mut().zip(arr.iter()) {
            *dst = item.as_f64()?;
        }
        Some(out)
    }

    pub fn as_f32_vec(&self) -> Option<Vec<f32>> {
        let arr = self.as_array()?;
        let mut out = Vec::with_capacity(arr.len());
        for item in arr {
            out.push(item.as_f64()? as f32);
        }
        Some(out)
    }
}

pub fn parse_json(bytes: &[u8]) -> Result<JsonValue> {
    let text = std::str::from_utf8(bytes)
        .map_err(|_| EngineError::invalid("mcraw metadata JSON is not valid UTF-8"))?;
    let mut p = Parser {
        bytes: text.as_bytes(),
        pos: 0,
    };
    let val = p.parse_value(0)?;
    p.skip_ws();
    if p.pos != p.bytes.len() {
        return Err(EngineError::invalid(
            "mcraw metadata JSON has trailing garbage",
        ));
    }
    Ok(val)
}

struct Parser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Parser<'a> {
    #[inline]
    fn skip_ws(&mut self) {
        while let Some(&b) = self.bytes.get(self.pos) {
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    #[inline]
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn parse_value(&mut self, depth: usize) -> Result<JsonValue> {
        if depth > MAX_DEPTH {
            return Err(EngineError::invalid(
                "mcraw metadata JSON exceeded max nesting depth",
            ));
        }
        self.skip_ws();
        match self.peek() {
            Some(b'{') => self.parse_object(depth + 1),
            Some(b'[') => self.parse_array(depth + 1),
            Some(b'"') => Ok(JsonValue::Str(self.parse_string()?)),
            Some(b't') => {
                self.expect_bytes(b"true")?;
                Ok(JsonValue::Bool(true))
            }
            Some(b'f') => {
                self.expect_bytes(b"false")?;
                Ok(JsonValue::Bool(false))
            }
            Some(b'n') => {
                self.expect_bytes(b"null")?;
                Ok(JsonValue::Null)
            }
            Some(b'-' | b'0'..=b'9') => Ok(JsonValue::Number(self.parse_number()?)),
            _ => Err(EngineError::invalid(format!(
                "mcraw JSON unexpected token at offset {}",
                self.pos
            ))),
        }
    }

    fn expect_bytes(&mut self, expected: &[u8]) -> Result<()> {
        if self.bytes.get(self.pos..self.pos + expected.len()) == Some(expected) {
            self.pos += expected.len();
            Ok(())
        } else {
            Err(EngineError::invalid(format!(
                "mcraw JSON invalid literal at offset {}",
                self.pos
            )))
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
                return Err(EngineError::invalid(format!(
                    "mcraw JSON expected string key at offset {}",
                    self.pos
                )));
            }
            let key = self.parse_string()?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err(EngineError::invalid(format!(
                    "mcraw JSON expected ':' at offset {}",
                    self.pos
                )));
            }
            self.pos += 1;
            let val = self.parse_value(depth)?;
            entries.push((key, val));
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(JsonValue::Object(entries));
                }
                _ => {
                    return Err(EngineError::invalid(format!(
                        "mcraw JSON expected ',' or '}}' at offset {}",
                        self.pos
                    )))
                }
            }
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
            let val = self.parse_value(depth)?;
            items.push(val);
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b']') => {
                    self.pos += 1;
                    return Ok(JsonValue::Array(items));
                }
                _ => {
                    return Err(EngineError::invalid(format!(
                        "mcraw JSON expected ',' or ']' at offset {}",
                        self.pos
                    )))
                }
            }
        }
    }

    fn parse_string(&mut self) -> Result<String> {
        self.pos += 1; // '"'
        let start = self.pos;
        // Fast path: scan for unescaped string end.
        while let Some(&b) = self.bytes.get(self.pos) {
            if b == b'"' {
                let s = std::str::from_utf8(&self.bytes[start..self.pos])
                    .map_err(|_| EngineError::invalid("mcraw JSON invalid UTF-8 string"))?
                    .to_owned();
                self.pos += 1;
                return Ok(s);
            }
            if b == b'\\' {
                break;
            }
            if b < 0x20 {
                return Err(EngineError::invalid(
                    "mcraw JSON unescaped control char in string",
                ));
            }
            self.pos += 1;
        }
        let mut out = String::from(
            std::str::from_utf8(&self.bytes[start..self.pos])
                .map_err(|_| EngineError::invalid("mcraw JSON invalid UTF-8 string"))?,
        );
        while let Some(&b) = self.bytes.get(self.pos) {
            self.pos += 1;
            if b == b'"' {
                return Ok(out);
            }
            if b == b'\\' {
                let esc = *self
                    .bytes
                    .get(self.pos)
                    .ok_or_else(|| EngineError::invalid("mcraw JSON truncated escape"))?;
                self.pos += 1;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\u{0008}'),
                    b'f' => out.push('\u{000C}'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        let code = self.parse_hex4()?;
                        if (0xD800..=0xDBFF).contains(&code) {
                            // UTF-16 surrogate pair
                            if self.bytes.get(self.pos..self.pos + 2) != Some(b"\\u") {
                                return Err(EngineError::invalid(
                                    "mcraw JSON unpaired high surrogate",
                                ));
                            }
                            self.pos += 2;
                            let low = self.parse_hex4()?;
                            if !(0xDC00..=0xDFFF).contains(&low) {
                                return Err(EngineError::invalid(
                                    "mcraw JSON invalid low surrogate",
                                ));
                            }
                            let cp =
                                0x10000 + (((code as u32 - 0xD800) << 10) | (low as u32 - 0xDC00));
                            let ch = char::from_u32(cp)
                                .ok_or_else(|| EngineError::invalid("mcraw JSON invalid scalar"))?;
                            out.push(ch);
                        } else {
                            let ch = char::from_u32(code as u32).ok_or_else(|| {
                                EngineError::invalid("mcraw JSON invalid unicode escape")
                            })?;
                            out.push(ch);
                        }
                    }
                    _ => {
                        return Err(EngineError::invalid("mcraw JSON invalid escape sequence"));
                    }
                }
            } else if b < 0x20 {
                return Err(EngineError::invalid(
                    "mcraw JSON unescaped control char in string",
                ));
            } else {
                // Multi-byte UTF-8 sequence: find full char boundary from input `&str`.
                let mut end = self.pos;
                while end < self.bytes.len() && (self.bytes[end] & 0xC0) == 0x80 {
                    end += 1;
                }
                let slice = std::str::from_utf8(&self.bytes[self.pos - 1..end])
                    .map_err(|_| EngineError::invalid("mcraw JSON invalid UTF-8 char"))?;
                out.push_str(slice);
                self.pos = end;
            }
        }
        Err(EngineError::invalid("mcraw JSON unterminated string"))
    }

    fn parse_hex4(&mut self) -> Result<u16> {
        let slice = self
            .bytes
            .get(self.pos..self.pos + 4)
            .ok_or_else(|| EngineError::invalid("mcraw JSON truncated \\u escape"))?;
        let s = std::str::from_utf8(slice)
            .map_err(|_| EngineError::invalid("mcraw JSON invalid \\u escape"))?;
        self.pos += 4;
        u16::from_str_radix(s, 16)
            .map_err(|_| EngineError::invalid("mcraw JSON invalid hex digits in \\u escape"))
    }

    fn parse_number(&mut self) -> Result<f64> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek() {
            Some(b'0') => self.pos += 1,
            Some(b'1'..=b'9') => {
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => {
                return Err(EngineError::invalid(format!(
                    "mcraw JSON invalid number at offset {start}"
                )))
            }
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(EngineError::invalid(
                    "mcraw JSON missing fraction digits in number",
                ));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(EngineError::invalid(
                    "mcraw JSON missing exponent digits in number",
                ));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        let s = std::str::from_utf8(&self.bytes[start..self.pos])
            .map_err(|_| EngineError::invalid("mcraw JSON non-UTF8 number"))?;
        s.parse::<f64>()
            .ok()
            .filter(|v| v.is_finite())
            .ok_or_else(|| EngineError::invalid(format!("mcraw JSON invalid float '{s}'")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_motioncam_container_and_frame_json() {
        let sample = br#"{
            "whiteLevel": 1023.0,
            "blackLevel": [64.0, 64.0, 64.0, 64.0],
            "sensorArrangment": "gbrg",
            "colorMatrix1": [0.66, -0.13, -0.07, -0.32, 1.17, 0.11, 0.0, 0.26, 0.42],
            "extraData": {
                "audioSampleRate": 48000,
                "audioChannels": 2,
                "useAccurateTimestamp": true
            },
            "timestamp": "5070880731945",
            "escaped": "a\nb\"c\u0041"
        }"#;
        let v = parse_json(sample).unwrap();
        assert_eq!(v.get("whiteLevel").unwrap().as_f64(), Some(1023.0));
        assert_eq!(v.get("sensorArrangment").unwrap().as_str(), Some("gbrg"));
        assert_eq!(
            v.get("extraData")
                .unwrap()
                .get("audioSampleRate")
                .unwrap()
                .as_u32(),
            Some(48000)
        );
        assert_eq!(
            v.get("extraData")
                .unwrap()
                .get("useAccurateTimestamp")
                .unwrap()
                .as_bool(),
            Some(true)
        );
        assert_eq!(
            v.get("timestamp").unwrap().as_i64(),
            Some(5_070_880_731_945)
        );
        assert_eq!(v.get("escaped").unwrap().as_str(), Some("a\nb\"cA"));
        let cm: [f64; 9] = v.get("colorMatrix1").unwrap().as_f64_array().unwrap();
        assert!((cm[4] - 1.17).abs() < 1e-9);
    }
}
