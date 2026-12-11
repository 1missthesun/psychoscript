//! JSON text to and from [`HostValue`]s, with no `serde_json::Value` in between: a run's input, delivered messages,
//! and posted ones.

use std::fmt;

use psychoscript::{HostString, HostValue};
use serde::de::{Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};

/// JSON text read as a host value: numbers as `f64`, objects keeping their keys' order.
pub(crate) struct Input(pub(crate) HostValue);

impl Input {
    pub(crate) fn parse(text: &str) -> Result<HostValue, serde_json::Error> {
        serde_json::from_str::<Input>(text).map(|i| i.0)
    }
}

impl<'de> Deserialize<'de> for Input {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Input, D::Error> {
        d.deserialize_any(Json).map(Input)
    }
}

struct Json;

/// The key serde_json's `arbitrary_precision` feature wraps each number's digits in (its `number::TOKEN`).
const NUMBER_TOKEN: &str = "$serde_json::private::Number";

impl<'de> Visitor<'de> for Json {
    type Value = HostValue;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("JSON")
    }

    fn visit_unit<E>(self) -> Result<HostValue, E> {
        Ok(HostValue::Null)
    }

    fn visit_bool<E>(self, b: bool) -> Result<HostValue, E> {
        Ok(HostValue::Bool(b))
    }

    fn visit_i64<E>(self, n: i64) -> Result<HostValue, E> {
        Ok(HostValue::Number(n as f64))
    }

    fn visit_u64<E>(self, n: u64) -> Result<HostValue, E> {
        Ok(HostValue::Number(n as f64))
    }

    fn visit_f64<E>(self, n: f64) -> Result<HostValue, E> {
        Ok(HostValue::Number(n))
    }

    fn visit_str<E>(self, s: &str) -> Result<HostValue, E> {
        Ok(HostValue::String(s.into()))
    }

    fn visit_string<E>(self, s: String) -> Result<HostValue, E> {
        Ok(HostValue::String(s.into()))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<HostValue, A::Error> {
        let mut items = Vec::with_capacity(seq.size_hint().unwrap_or(0));
        while let Some(Input(item)) = seq.next_element()? {
            items.push(Some(item));
        }
        Ok(HostValue::Array(items))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<HostValue, A::Error> {
        let mut fields: Vec<(HostString, HostValue)> =
            Vec::with_capacity(map.size_hint().unwrap_or(0));
        // serde_json built with `arbitrary_precision` (Cargo turns it on for the whole build when any
        // crate in it asks, as rolldown does in Stella's desktop engine) hands every number to the
        // visitor as a one-entry map `{NUMBER_TOKEN: "27.13"}`. Read that back as the number, or the
        // program sees `{"$serde_json::private::Number":"27.13"}` where its JSON had 27.13.
        if let Some((key, Input(value))) = map.next_entry::<String, Input>()? {
            if key == NUMBER_TOKEN
                && let HostValue::String(digits) = &value
                && let Some(n) = digits.as_str().and_then(|d| d.parse::<f64>().ok())
            {
                match map.next_entry::<String, Input>()? {
                    None => return Ok(HostValue::Number(n)),
                    Some((next, Input(next_value))) => {
                        fields.push((key.into(), value));
                        fields.push((next.into(), next_value));
                    }
                }
            } else {
                fields.push((key.into(), value));
            }
        }
        // A repeated key stays repeated: the run sets it again, so its last value wins at its first
        // place, as with `JSON.parse`.
        while let Some((key, Input(value))) = map.next_entry::<String, Input>()? {
            fields.push((key.into(), value));
        }
        Ok(HostValue::Object(fields))
    }
}

/// Maximum nesting accepted when converting a pre-parsed `serde_json::Value` directly, matching
/// `serde_json`'s default JSON parser recursion limit (128).
const MAX_SERDE_DEPTH: usize = 128;

/// Converts a parsed `serde_json::Value` directly into a `HostValue` with no intermediate JSON string,
/// bounding recursion depth so programmatically nested inputs cannot overflow the caller's stack.
pub(crate) fn from_serde_value(v: &serde_json::Value) -> Result<HostValue, ()> {
    from_serde_value_depth(v, 0)
}

fn from_serde_value_depth(v: &serde_json::Value, depth: usize) -> Result<HostValue, ()> {
    if depth > MAX_SERDE_DEPTH {
        return Err(());
    }
    Ok(match v {
        serde_json::Value::Null => HostValue::Null,
        serde_json::Value::Bool(b) => HostValue::Bool(*b),
        serde_json::Value::Number(n) => HostValue::Number(n.as_f64().unwrap_or(f64::NAN)),
        serde_json::Value::String(s) => HostValue::String(s.as_str().into()),
        serde_json::Value::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(Some(from_serde_value_depth(item, depth + 1)?));
            }
            HostValue::Array(out)
        }
        serde_json::Value::Object(map) => {
            let mut fields = Vec::with_capacity(map.len());
            for (k, val) in map {
                fields.push((k.as_str().into(), from_serde_value_depth(val, depth + 1)?));
            }
            HostValue::Object(fields)
        }
    })
}

/// Fast shallow capacity hint so `write` avoids repeated `String` reallocations.
fn estimate_len(value: &HostValue, depth: u8) -> usize {
    if depth >= 4 {
        return 32;
    }
    match value {
        HostValue::Null | HostValue::Bool(_) => 5,
        HostValue::Number(_) => 10,
        HostValue::String(s) => s.as_str().map_or(16, |t| t.len() + 2),
        HostValue::Array(items) => {
            let mut n = 2 + items.len();
            for item in items.iter().take(128).flatten() {
                n += estimate_len(item, depth + 1);
            }
            if items.len() > 128 {
                n += (items.len() - 128) * 16;
            }
            n
        }
        HostValue::Object(fields) => {
            let mut n = 2 + fields.len() * 4;
            for (k, v) in fields.iter().take(64) {
                n += k.as_str().map_or(8, |t| t.len() + 3) + estimate_len(v, depth + 1);
            }
            n
        }
        _ => 16,
    }
}

/// A host value as `JSON.stringify` writes it: `undefined` and functions are left out of objects, `null` in arrays and
/// at the top; non-finite numbers are `null`.
pub(crate) fn write(value: &HostValue) -> String {
    let mut out = String::with_capacity(estimate_len(value, 0).clamp(64, 1 << 20));
    write_into(value, &mut out);
    out
}

fn write_into(value: &HostValue, out: &mut String) {
    match value.unlabeled() {
        HostValue::Null => out.push_str("null"),
        HostValue::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        HostValue::Number(n) => number(*n, out),
        HostValue::String(s) => match s.as_str() {
            Some(t) => string(t, out),
            None => string(&s.to_string_lossy(), out),
        },
        HostValue::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                match item {
                    Some(item) if !skipped(item) => write_into(item, out),
                    _ => out.push_str("null"),
                }
            }
            out.push(']');
        }
        HostValue::Object(fields) => {
            out.push('{');
            let mut first = true;
            for (k, v) in fields.iter().filter(|(_, v)| !skipped(v)) {
                if !first {
                    out.push(',');
                }
                first = false;
                match k.as_str() {
                    Some(t) => string(t, out),
                    None => string(&k.to_string_lossy(), out),
                }
                out.push(':');
                write_into(v, out);
            }
            out.push('}');
        }
        other => match other.to_json() {
            Some(json) => out.push_str(&json.to_string()),
            None => out.push_str("null"),
        },
    }
}

/// What `JSON.stringify` leaves out of an object: a labeled value as its value (the app has no labels).
fn skipped(v: &HostValue) -> bool {
    matches!(
        v.unlabeled(),
        HostValue::Undefined
            | HostValue::Function(_)
            | HostValue::Durable(_)
            | HostValue::Namespace(_)
            | HostValue::FunctionMarker
            | HostValue::Interrupt
    )
}

struct StackBuf {
    buf: [u8; 32],
    len: usize,
}

impl std::io::Write for StackBuf {
    #[inline]
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        let avail = self.buf.len() - self.len;
        let take = data.len().min(avail);
        self.buf[self.len..self.len + take].copy_from_slice(&data[..take]);
        self.len += take;
        Ok(take)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[inline]
fn write_i64(n: i64, out: &mut String) {
    let mut buf = [0u8; 20];
    let mut at = buf.len();
    let mut m = n.unsigned_abs();
    loop {
        at -= 1;
        buf[at] = b'0' + (m % 10) as u8;
        m /= 10;
        if m == 0 {
            break;
        }
    }
    if n < 0 {
        out.push('-');
    }
    if let Ok(s) = std::str::from_utf8(&buf[at..]) {
        out.push_str(s);
    }
}

#[inline]
fn number(n: f64, out: &mut String) {
    if !n.is_finite() {
        out.push_str("null");
    } else if n.fract() == 0.0 && n.abs() < 9.0e15 {
        write_i64(n as i64, out);
    } else if let Some(num) = serde_json::Number::from_f64(n) {
        let mut sb = StackBuf {
            buf: [0u8; 32],
            len: 0,
        };
        if serde_json::to_writer(&mut sb, &num).is_ok()
            && let Ok(s) = std::str::from_utf8(&sb.buf[..sb.len])
        {
            out.push_str(s);
        } else {
            out.push_str(&num.to_string());
        }
    } else {
        out.push_str("null");
    }
}

#[inline]
fn string(s: &str, out: &mut String) {
    out.push('"');
    let bytes = s.as_bytes();
    let mut start = 0;
    for (i, &b) in bytes.iter().enumerate() {
        if b >= 0x20 && b != b'"' && b != b'\\' {
            continue;
        }
        if start < i {
            out.push_str(&s[start..i]);
        }
        match b {
            b'"' => out.push_str("\\\""),
            b'\\' => out.push_str("\\\\"),
            b'\n' => out.push_str("\\n"),
            b'\r' => out.push_str("\\r"),
            b'\t' => out.push_str("\\t"),
            0x08 => out.push_str("\\b"),
            0x0c => out.push_str("\\f"),
            c => {
                const HEX: &[u8; 16] = b"0123456789abcdef";
                let esc = [
                    b'\\',
                    b'u',
                    b'0',
                    b'0',
                    HEX[(c >> 4) as usize],
                    HEX[(c & 0xf) as usize],
                ];
                if let Ok(t) = std::str::from_utf8(&esc) {
                    out.push_str(t);
                }
            }
        }
        start = i + 1;
    }
    if start < bytes.len() {
        out.push_str(&s[start..]);
    }
    out.push('"');
}
