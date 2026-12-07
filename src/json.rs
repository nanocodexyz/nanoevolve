//! TigerStyle zero-dependency JSON parser and deterministic serializer.
//!
//! Bounded in both depth (`MAX_JSON_DEPTH = 64`) and byte length (`MAX_JSON_BYTES = 16 MiB`).
//! Objects use `BTreeMap` so serialization order is strictly deterministic across runs.

use crate::Result;
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    path::PathBuf,
};

pub const MAX_JSON_DEPTH: usize = 64;
pub const MAX_JSON_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Null,
    Bool(bool),
    Int(i64),
    Uint(u64),
    Float(f64),
    String(String),
    Array(Vec<Value>),
    Object(BTreeMap<String, Value>),
}

impl Value {
    pub fn is_null(&self) -> bool {
        matches!(self, Value::Null)
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Value::Bool(b) => Some(*b),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Value::Int(i) => Some(*i),
            Value::Uint(u) => i64::try_from(*u).ok(),
            _ => None,
        }
    }

    pub fn as_u64(&self) -> Option<u64> {
        match self {
            Value::Uint(u) => Some(*u),
            Value::Int(i) if *i >= 0 => Some(*i as u64),
            _ => None,
        }
    }

    pub fn as_u64_lossy(&self) -> Option<u64> {
        match self {
            Value::Uint(u) => Some(*u),
            Value::Int(i) if *i >= 0 => Some(*i as u64),
            Value::Float(f) if f.is_finite() && *f >= 0.0 => Some(*f as u64),
            _ => None,
        }
    }

    pub fn as_usize(&self) -> Option<usize> {
        self.as_u64().and_then(|u| usize::try_from(u).ok())
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Value::Float(f) => Some(*f),
            Value::Int(i) => Some(*i as f64),
            Value::Uint(u) => Some(*u as f64),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::String(s) => Some(s.as_str()),
            _ => None,
        }
    }

    pub fn as_array(&self) -> Option<&[Value]> {
        match self {
            Value::Array(a) => Some(a.as_slice()),
            _ => None,
        }
    }

    pub fn as_object(&self) -> Option<&BTreeMap<String, Value>> {
        match self {
            Value::Object(m) => Some(m),
            _ => None,
        }
    }

    pub fn as_object_mut(&mut self) -> Option<&mut BTreeMap<String, Value>> {
        match self {
            Value::Object(m) => Some(m),
            _ => None,
        }
    }

    pub fn get(&self, key: &str) -> Option<&Value> {
        self.as_object()?.get(key)
    }

    pub fn get_mut(&mut self, key: &str) -> Option<&mut Value> {
        self.as_object_mut()?.get_mut(key)
    }

    pub fn to_string_compact(&self) -> String {
        to_string(self)
    }

    pub fn to_string_pretty(&self) -> String {
        to_string_pretty(self)
    }
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&to_string(self))
    }
}

impl From<bool> for Value {
    fn from(v: bool) -> Self {
        Value::Bool(v)
    }
}
impl From<i64> for Value {
    fn from(v: i64) -> Self {
        Value::Int(v)
    }
}
impl From<u64> for Value {
    fn from(v: u64) -> Self {
        Value::Uint(v)
    }
}
impl From<u32> for Value {
    fn from(v: u32) -> Self {
        Value::Uint(u64::from(v))
    }
}
impl From<usize> for Value {
    fn from(v: usize) -> Self {
        Value::Uint(v as u64)
    }
}
impl From<f64> for Value {
    fn from(v: f64) -> Self {
        if v.is_finite() { Value::Float(v) } else { Value::Null }
    }
}
impl From<String> for Value {
    fn from(v: String) -> Self {
        Value::String(v)
    }
}
impl From<&str> for Value {
    fn from(v: &str) -> Self {
        Value::String(v.to_owned())
    }
}
impl From<PathBuf> for Value {
    fn from(v: PathBuf) -> Self {
        Value::String(v.to_string_lossy().into_owned())
    }
}
impl From<&std::path::Path> for Value {
    fn from(v: &std::path::Path) -> Self {
        Value::String(v.to_string_lossy().into_owned())
    }
}

pub trait ToJson {
    fn to_json(&self) -> Value;
}

pub trait FromJson: Sized {
    fn from_json(v: &Value) -> Result<Self>;
}

impl ToJson for Value {
    fn to_json(&self) -> Value {
        self.clone()
    }
}
impl FromJson for Value {
    fn from_json(v: &Value) -> Result<Self> {
        Ok(v.clone())
    }
}

impl ToJson for bool {
    fn to_json(&self) -> Value {
        Value::Bool(*self)
    }
}
impl FromJson for bool {
    fn from_json(v: &Value) -> Result<Self> {
        v.as_bool().ok_or_else(|| format!("expected bool, got {v}").into())
    }
}

impl ToJson for u32 {
    fn to_json(&self) -> Value {
        Value::Uint(u64::from(*self))
    }
}
impl FromJson for u32 {
    fn from_json(v: &Value) -> Result<Self> {
        let u = v.as_u64().ok_or_else(|| format!("expected u32, got {v}"))?;
        u32::try_from(u).map_err(|_| format!("u32 overflow: {u}").into())
    }
}

impl ToJson for u64 {
    fn to_json(&self) -> Value {
        Value::Uint(*self)
    }
}
impl FromJson for u64 {
    fn from_json(v: &Value) -> Result<Self> {
        v.as_u64().ok_or_else(|| format!("expected u64, got {v}").into())
    }
}

impl ToJson for i64 {
    fn to_json(&self) -> Value {
        Value::Int(*self)
    }
}
impl FromJson for i64 {
    fn from_json(v: &Value) -> Result<Self> {
        v.as_i64().ok_or_else(|| format!("expected i64, got {v}").into())
    }
}

impl ToJson for usize {
    fn to_json(&self) -> Value {
        Value::Uint(*self as u64)
    }
}
impl FromJson for usize {
    fn from_json(v: &Value) -> Result<Self> {
        v.as_usize().ok_or_else(|| format!("expected usize, got {v}").into())
    }
}

impl ToJson for f64 {
    fn to_json(&self) -> Value {
        if self.is_finite() { Value::Float(*self) } else { Value::Null }
    }
}
impl FromJson for f64 {
    fn from_json(v: &Value) -> Result<Self> {
        v.as_f64().ok_or_else(|| format!("expected number, got {v}").into())
    }
}

impl ToJson for String {
    fn to_json(&self) -> Value {
        Value::String(self.clone())
    }
}
impl FromJson for String {
    fn from_json(v: &Value) -> Result<Self> {
        v.as_str().map(str::to_owned).ok_or_else(|| format!("expected string, got {v}").into())
    }
}

impl ToJson for str {
    fn to_json(&self) -> Value {
        Value::String(self.to_owned())
    }
}

// &str is covered by impl<T: ToJson + ?Sized> ToJson for &T below

impl ToJson for PathBuf {
    fn to_json(&self) -> Value {
        Value::String(self.to_string_lossy().into_owned())
    }
}
impl FromJson for PathBuf {
    fn from_json(v: &Value) -> Result<Self> {
        v.as_str().map(PathBuf::from).ok_or_else(|| format!("expected path string, got {v}").into())
    }
}

impl<T: ToJson> ToJson for Option<T> {
    fn to_json(&self) -> Value {
        match self {
            Some(x) => x.to_json(),
            None => Value::Null,
        }
    }
}
impl<T: FromJson> FromJson for Option<T> {
    fn from_json(v: &Value) -> Result<Self> {
        if v.is_null() { Ok(None) } else { Ok(Some(T::from_json(v)?)) }
    }
}

impl<T: ToJson> ToJson for Vec<T> {
    fn to_json(&self) -> Value {
        Value::Array(self.iter().map(ToJson::to_json).collect())
    }
}
impl<T: ToJson> ToJson for [T] {
    fn to_json(&self) -> Value {
        Value::Array(self.iter().map(ToJson::to_json).collect())
    }
}
impl<T: FromJson> FromJson for Vec<T> {
    fn from_json(v: &Value) -> Result<Self> {
        let arr = v.as_array().ok_or_else(|| format!("expected array, got {v}"))?;
        let mut out = Vec::with_capacity(arr.len());
        for (i, item) in arr.iter().enumerate() {
            out.push(T::from_json(item).map_err(|e| format!("array element {i}: {e}"))?);
        }
        Ok(out)
    }
}

impl<T: ToJson> ToJson for BTreeMap<String, T> {
    fn to_json(&self) -> Value {
        let mut map = BTreeMap::new();
        for (k, v) in self {
            map.insert(k.clone(), v.to_json());
        }
        Value::Object(map)
    }
}
impl<T: FromJson> FromJson for BTreeMap<String, T> {
    fn from_json(v: &Value) -> Result<Self> {
        let obj = v.as_object().ok_or_else(|| format!("expected object, got {v}"))?;
        let mut out = BTreeMap::new();
        for (k, val) in obj {
            out.insert(k.clone(), T::from_json(val).map_err(|e| format!("field {k:?}: {e}"))?);
        }
        Ok(out)
    }
}

impl<T: ToJson> ToJson for BTreeMap<usize, T> {
    fn to_json(&self) -> Value {
        let mut map = BTreeMap::new();
        for (k, v) in self {
            map.insert(k.to_string(), v.to_json());
        }
        Value::Object(map)
    }
}
impl<T: FromJson> FromJson for BTreeMap<usize, T> {
    fn from_json(v: &Value) -> Result<Self> {
        let obj = v.as_object().ok_or_else(|| format!("expected object, got {v}"))?;
        let mut out = BTreeMap::new();
        for (k, val) in obj {
            let id: usize = k.parse().map_err(|_| format!("expected integer key, got {k:?}"))?;
            out.insert(id, T::from_json(val).map_err(|e| format!("key {k:?}: {e}"))?);
        }
        Ok(out)
    }
}

/// Builder for deterministic JSON objects.
#[derive(Default)]
pub struct ObjBuilder {
    map: BTreeMap<String, Value>,
}

impl ObjBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn field<T: ToJson>(mut self, key: &str, value: &T) -> Self {
        self.map.insert(key.to_owned(), value.to_json());
        self
    }

    pub fn value(mut self, key: &str, value: Value) -> Self {
        self.map.insert(key.to_owned(), value);
        self
    }

    pub fn build(self) -> Value {
        Value::Object(self.map)
    }
}

/// Structured object reader supporting required/optional/aliased fields and strict unknown-field rejection.
pub struct ObjReader<'a> {
    map: &'a BTreeMap<String, Value>,
    seen: BTreeSet<&'a str>,
    context: &'static str,
}

impl<'a> ObjReader<'a> {
    pub fn new(v: &'a Value, context: &'static str) -> Result<Self> {
        let map = v.as_object().ok_or_else(|| format!("{context}: expected JSON object"))?;
        Ok(Self { map, seen: BTreeSet::new(), context })
    }

    pub fn has(&self, key: &str) -> bool {
        self.map.contains_key(key)
    }

    pub fn req<T: FromJson>(&mut self, key: &str) -> Result<T> {
        let (k, v) = self.map.get_key_value(key).ok_or_else(|| format!("{}: missing required field {key:?}", self.context))?;
        self.seen.insert(k.as_str());
        T::from_json(v).map_err(|e| format!("{}.{key}: {e}", self.context).into())
    }

    pub fn opt<T: FromJson>(&mut self, key: &str) -> Result<Option<T>> {
        let Some((k, v)) = self.map.get_key_value(key) else {
            return Ok(None);
        };
        self.seen.insert(k.as_str());
        if v.is_null() {
            return Ok(None);
        }
        T::from_json(v).map(Some).map_err(|e| format!("{}.{key}: {e}", self.context).into())
    }

    pub fn opt_or<T: FromJson>(&mut self, key: &str, default: T) -> Result<T> {
        Ok(self.opt(key)?.unwrap_or(default))
    }

    pub fn opt_or_else<T: FromJson>(&mut self, key: &str, default: impl FnOnce() -> T) -> Result<T> {
        match self.opt(key)? {
            Some(v) => Ok(v),
            None => Ok(default()),
        }
    }

    pub fn opt_raw(&mut self, key: &str) -> Option<&'a Value> {
        let (k, v) = self.map.get_key_value(key)?;
        self.seen.insert(k.as_str());
        Some(v)
    }

    pub fn opt_alias<T: FromJson>(&mut self, keys: &[&str]) -> Result<Option<T>> {
        for &key in keys {
            if let Some((k, v)) = self.map.get_key_value(key) {
                self.seen.insert(k.as_str());
                if v.is_null() {
                    return Ok(None);
                }
                return T::from_json(v).map(Some).map_err(|e| format!("{}.{key}: {e}", self.context).into());
            }
        }
        Ok(None)
    }

    pub fn ignore(&mut self, key: &str) {
        if let Some((k, _)) = self.map.get_key_value(key) {
            self.seen.insert(k.as_str());
        }
    }

    pub fn deny_unknown(self) -> Result<()> {
        for k in self.map.keys() {
            if !self.seen.contains(k.as_str()) {
                return Err(format!("{}: unknown field {k:?}", self.context).into());
            }
        }
        Ok(())
    }
}

/// Parses a JSON string into a `Value` with explicit byte and nesting bounds.
pub fn parse(input: &str) -> Result<Value> {
    if input.len() > MAX_JSON_BYTES {
        return Err(format!("JSON input exceeds MAX_JSON_BYTES ({} > {MAX_JSON_BYTES})", input.len()).into());
    }
    let mut parser = Parser { bytes: input.as_bytes(), pos: 0, depth: 0 };
    parser.skip_ws();
    let value = parser.parse_value()?;
    parser.skip_ws();
    if parser.pos != parser.bytes.len() {
        return Err(parser.err("trailing characters after JSON value").into());
    }
    assert_eq!(parser.depth, 0, "parser depth must return to 0");
    Ok(value)
}

pub fn from_str<T: FromJson>(input: &str) -> Result<T> {
    let v = parse(input)?;
    T::from_json(&v)
}

pub fn from_slice<T: FromJson>(input: &[u8]) -> Result<T> {
    let s = std::str::from_utf8(input).map_err(|e| format!("invalid UTF-8 JSON: {e}"))?;
    from_str(s)
}

pub fn to_json_string<T: ToJson + ?Sized>(value: &T) -> String {
    to_string(&value.to_json())
}

pub fn to_json_string_pretty<T: ToJson + ?Sized>(value: &T) -> String {
    to_string_pretty(&value.to_json())
}

pub fn to_string(value: &Value) -> String {
    let mut out = String::new();
    write_value(value, &mut out, None, 0);
    out
}

pub fn to_string_pretty(value: &Value) -> String {
    let mut out = String::new();
    write_value(value, &mut out, Some(2), 0);
    out
}

struct Parser<'a> {
    bytes: &'a [u8],
    pos: usize,
    depth: usize,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn bump(&mut self) -> Option<u8> {
        let b = self.peek()?;
        self.pos += 1;
        Some(b)
    }

    fn err(&self, msg: &str) -> String {
        format!("JSON parse error at byte {}: {msg}", self.pos)
    }

    fn skip_ws(&mut self) {
        while let Some(b) = self.peek() {
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn parse_value(&mut self) -> Result<Value> {
        let Some(b) = self.peek() else {
            return Err(self.err("unexpected end of input").into());
        };
        match b {
            b'n' => self.parse_literal(b"null", Value::Null),
            b't' => self.parse_literal(b"true", Value::Bool(true)),
            b'f' => self.parse_literal(b"false", Value::Bool(false)),
            b'"' => self.parse_string().map(Value::String),
            b'[' => self.parse_array(),
            b'{' => self.parse_object(),
            b'-' | b'0'..=b'9' => self.parse_number(),
            _ => Err(self.err(&format!("unexpected byte 0x{b:02x}")).into()),
        }
    }

    fn parse_literal(&mut self, lit: &[u8], val: Value) -> Result<Value> {
        if self.bytes[self.pos..].starts_with(lit) {
            self.pos += lit.len();
            Ok(val)
        } else {
            Err(self.err("invalid literal").into())
        }
    }

    fn parse_array(&mut self) -> Result<Value> {
        if self.depth >= MAX_JSON_DEPTH {
            return Err(self.err(&format!("exceeded MAX_JSON_DEPTH ({MAX_JSON_DEPTH})")).into());
        }
        assert_eq!(self.bump(), Some(b'['));
        self.depth += 1;
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.pos += 1;
            self.depth -= 1;
            return Ok(Value::Array(items));
        }
        loop {
            self.skip_ws();
            let item = self.parse_value()?;
            items.push(item);
            self.skip_ws();
            match self.bump() {
                Some(b',') => continue,
                Some(b']') => {
                    self.depth -= 1;
                    return Ok(Value::Array(items));
                }
                _ => return Err(self.err("expected ',' or ']' in array").into()),
            }
        }
    }

    fn parse_object(&mut self) -> Result<Value> {
        if self.depth >= MAX_JSON_DEPTH {
            return Err(self.err(&format!("exceeded MAX_JSON_DEPTH ({MAX_JSON_DEPTH})")).into());
        }
        assert_eq!(self.bump(), Some(b'{'));
        self.depth += 1;
        let mut map = BTreeMap::new();
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            self.depth -= 1;
            return Ok(Value::Object(map));
        }
        loop {
            self.skip_ws();
            if self.peek() != Some(b'"') {
                return Err(self.err("expected string key in object").into());
            }
            let key = self.parse_string()?;
            self.skip_ws();
            if self.bump() != Some(b':') {
                return Err(self.err("expected ':' after object key").into());
            }
            self.skip_ws();
            let val = self.parse_value()?;
            map.insert(key, val);
            self.skip_ws();
            match self.bump() {
                Some(b',') => continue,
                Some(b'}') => {
                    self.depth -= 1;
                    return Ok(Value::Object(map));
                }
                _ => return Err(self.err("expected ',' or '}' in object").into()),
            }
        }
    }

    fn parse_string(&mut self) -> Result<String> {
        assert_eq!(self.bump(), Some(b'"'));
        let mut out = String::new();
        let mut chunk_start = self.pos;
        while let Some(b) = self.peek() {
            match b {
                b'"' => {
                    let slice = std::str::from_utf8(&self.bytes[chunk_start..self.pos]).map_err(|_| self.err("invalid UTF-8 in string"))?;
                    out.push_str(slice);
                    self.pos += 1;
                    return Ok(out);
                }
                b'\\' => {
                    let slice = std::str::from_utf8(&self.bytes[chunk_start..self.pos]).map_err(|_| self.err("invalid UTF-8 in string"))?;
                    out.push_str(slice);
                    self.pos += 1;
                    let esc = self.bump().ok_or_else(|| self.err("unterminated escape sequence"))?;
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
                                // High surrogate: must be followed by \uXXXX low surrogate.
                                if self.bump() != Some(b'\\') || self.bump() != Some(b'u') {
                                    return Err(self.err("expected low surrogate after high surrogate").into());
                                }
                                let low = self.parse_hex4()?;
                                if !(0xDC00..=0xDFFF).contains(&low) {
                                    return Err(self.err("invalid UTF-16 low surrogate").into());
                                }
                                let cp = 0x10000 + (((u32::from(code) - 0xD800) << 10) | (u32::from(low) - 0xDC00));
                                let ch = char::from_u32(cp).ok_or_else(|| self.err("invalid unicode scalar"))?;
                                out.push(ch);
                            } else if (0xDC00..=0xDFFF).contains(&code) {
                                return Err(self.err("unexpected lone low surrogate").into());
                            } else {
                                let ch = char::from_u32(u32::from(code)).ok_or_else(|| self.err("invalid unicode scalar"))?;
                                out.push(ch);
                            }
                        }
                        _ => return Err(self.err("invalid escape character").into()),
                    }
                    chunk_start = self.pos;
                }
                0x00..=0x1F => return Err(self.err("unescaped control character in string").into()),
                _ => self.pos += 1,
            }
        }
        Err(self.err("unterminated string").into())
    }

    fn parse_hex4(&mut self) -> Result<u16> {
        let mut val: u16 = 0;
        for _ in 0..4 {
            let b = self.bump().ok_or_else(|| self.err("truncated \\u escape"))?;
            let d = match b {
                b'0'..=b'9' => (b - b'0') as u16,
                b'a'..=b'f' => (b - b'a' + 10) as u16,
                b'A'..=b'F' => (b - b'A' + 10) as u16,
                _ => return Err(self.err("invalid hex digit in \\u escape").into()),
            };
            val = (val << 4) | d;
        }
        Ok(val)
    }

    fn parse_number(&mut self) -> Result<Value> {
        let start = self.pos;
        let negative = if self.peek() == Some(b'-') {
            self.pos += 1;
            true
        } else {
            false
        };
        match self.peek() {
            Some(b'0') => {
                self.pos += 1;
                if matches!(self.peek(), Some(b'0'..=b'9')) {
                    return Err(self.err("leading zeros not allowed in JSON numbers").into());
                }
            }
            Some(b'1'..=b'9') => {
                self.pos += 1;
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => return Err(self.err("invalid number").into()),
        }
        let mut is_float = false;
        if self.peek() == Some(b'.') {
            is_float = true;
            self.pos += 1;
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(self.err("expected digit after decimal point").into());
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            is_float = true;
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(self.err("expected digit in exponent").into());
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        let raw = std::str::from_utf8(&self.bytes[start..self.pos]).map_err(|_| self.err("invalid UTF-8 in number"))?;
        if !is_float {
            if negative {
                if let Ok(i) = raw.parse::<i64>() {
                    return Ok(Value::Int(i));
                }
            } else if let Ok(u) = raw.parse::<u64>() {
                return Ok(Value::Uint(u));
            }
        }
        let f: f64 = raw.parse().map_err(|_| self.err("invalid floating-point number"))?;
        if !f.is_finite() {
            return Err(self.err("number out of f64 range").into());
        }
        Ok(Value::Float(f))
    }
}

fn write_indent(out: &mut String, indent: usize, level: usize) {
    for _ in 0..(indent * level) {
        out.push(' ');
    }
}

fn write_escaped_str(s: &str, out: &mut String) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{0008}' => out.push_str("\\b"),
            '\u{000C}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                use std::fmt::Write;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn write_value(val: &Value, out: &mut String, indent: Option<usize>, level: usize) {
    use std::fmt::Write;
    match val {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Int(i) => {
            let _ = write!(out, "{i}");
        }
        Value::Uint(u) => {
            let _ = write!(out, "{u}");
        }
        Value::Float(f) => {
            if !f.is_finite() {
                out.push_str("null");
            } else {
                let s = format!("{f}");
                out.push_str(&s);
                if !s.contains('.') && !s.contains('e') && !s.contains('E') {
                    out.push_str(".0");
                }
            }
        }
        Value::String(s) => write_escaped_str(s, out),
        Value::Array(items) => {
            out.push('[');
            if !items.is_empty() {
                if let Some(ind) = indent {
                    out.push('\n');
                    for (idx, item) in items.iter().enumerate() {
                        if idx > 0 {
                            out.push_str(",\n");
                        }
                        write_indent(out, ind, level + 1);
                        write_value(item, out, indent, level + 1);
                    }
                    out.push('\n');
                    write_indent(out, ind, level);
                } else {
                    for (idx, item) in items.iter().enumerate() {
                        if idx > 0 {
                            out.push(',');
                        }
                        write_value(item, out, None, level + 1);
                    }
                }
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            if !map.is_empty() {
                if let Some(ind) = indent {
                    out.push('\n');
                    for (idx, (k, v)) in map.iter().enumerate() {
                        if idx > 0 {
                            out.push_str(",\n");
                        }
                        write_indent(out, ind, level + 1);
                        write_escaped_str(k, out);
                        out.push_str(": ");
                        write_value(v, out, indent, level + 1);
                    }
                    out.push('\n');
                    write_indent(out, ind, level);
                } else {
                    for (idx, (k, v)) in map.iter().enumerate() {
                        if idx > 0 {
                            out.push(',');
                        }
                        write_escaped_str(k, out);
                        out.push(':');
                        write_value(v, out, None, level + 1);
                    }
                }
            }
            out.push('}');
        }
    }
}


impl<T: ToJson + ?Sized> ToJson for &T {
    fn to_json(&self) -> Value {
        (*self).to_json()
    }
}

impl<T: ToJson> ToJson for Box<T> {
    fn to_json(&self) -> Value {
        self.as_ref().to_json()
    }
}

impl ToJson for i32 {
    fn to_json(&self) -> Value {
        Value::Int(*self as i64)
    }
}
impl FromJson for i32 {
    fn from_json(v: &Value) -> Result<Self> {
        let i = v.as_i64().ok_or_else(|| format!("expected i32, got {v}"))?;
        i32::try_from(i).map_err(|_| format!("i32 overflow: {i}").into())
    }
}

static VALUE_NULL: Value = Value::Null;

impl std::ops::Index<&str> for Value {
    type Output = Value;
    fn index(&self, key: &str) -> &Value {
        self.get(key).unwrap_or(&VALUE_NULL)
    }
}

impl std::ops::IndexMut<&str> for Value {
    fn index_mut(&mut self, key: &str) -> &mut Value {
        if let Value::Object(m) = self {
            m.entry(key.to_owned()).or_insert(Value::Null)
        } else {
            panic!("cannot index non-object Value with str key");
        }
    }
}

#[macro_export]
macro_rules! json {
    ({$($key:literal : $val:expr),* $(,)?}) => {{
        #[allow(unused_imports)]
        use $crate::json::ToJson as _;
        let mut _m: ::std::collections::BTreeMap<::std::string::String, $crate::json::Value> =
            ::std::collections::BTreeMap::new();
        $( _m.insert($key.to_owned(), ($val).to_json()); )*
        $crate::json::Value::Object(_m)
    }};
    ([]) => { $crate::json::Value::Array(vec![]) };
    ([$($val:expr),* $(,)?]) => {{
        #[allow(unused_imports)]
        use $crate::json::ToJson as _;
        $crate::json::Value::Array(vec![$( ($val).to_json() ),*])
    }};
    (null) => { $crate::json::Value::Null };
    (true) => { $crate::json::Value::Bool(true) };
    (false) => { $crate::json::Value::Bool(false) };
    ($val:expr) => {{
        #[allow(unused_imports)]
        use $crate::json::ToJson as _;
        ($val).to_json()
    }};
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_complex_json_and_deterministic_ordering() {
        let src = r#"{"z": 1, "a": [true, false, null, -42, 10000000000000000, 3.125, "hello\n\u0041\uD83D\uDE00"]}"#;
        let v = parse(src).unwrap();
        let compact = to_string(&v);
        assert!(compact.starts_with(r#"{"a":"#), "BTreeMap keys sorted: {compact}");
        assert!(compact.contains("10000000000000000"), "exact u64 preserved");
        let reparsed = parse(&compact).unwrap();
        assert_eq!(v, reparsed);
        let pretty = to_string_pretty(&v);
        assert_eq!(parse(&pretty).unwrap(), v);
    }

    #[test]
    fn enforces_max_depth_and_rejects_malformed() {
        let deep = "[".repeat(MAX_JSON_DEPTH + 1) + &"]".repeat(MAX_JSON_DEPTH + 1);
        assert!(parse(&deep).is_err());
        let ok_deep = "[".repeat(MAX_JSON_DEPTH) + &"]".repeat(MAX_JSON_DEPTH);
        assert!(parse(&ok_deep).is_ok());
        assert!(parse(r#"{"a": 01}"#).is_err());
        assert!(parse(r#"{"a": 1} trailing"#).is_err());
        assert!(parse("\"unterminated").is_err());
        assert!(parse("[1, 2,]").is_err());
    }
}
