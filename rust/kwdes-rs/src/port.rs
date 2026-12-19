//! The Rust port of `kwDES.mjs`.
//!
//! Kuwo's `convert_url2` query encryption: a DES-like block cipher (key `ylzsxkwm`) that the
//! original implements with JavaScript `BigInt` arithmetic. The original functions take an
//! untyped JavaScript value (`Buffer`, string, array, …) and return a `Buffer`; the port models
//! the JavaScript operations it performs (`length`, indexing, `slice`, `BigInt(x)`) on the
//! JSON representation of those values, so the recorded cases — including the failing ones —
//! behave the same.
//!
//! After changing a signature, run `rust-anything refresh` to regenerate the bindings.
//! `rust-anything diff` checks behavior against what the source recorded.

#![forbid(unsafe_code)]

use serde_json::{Map, Value, json};

// ---------------------------------------------------------------------------------------------
// The original's `Long(n)` wraps a JavaScript BigInt. Every value here stays inside 64 bits of
// magnitude, so an i128 with two's-complement operators gives the same and/or/xor/not, shifts
// and masks as BigInt.
// ---------------------------------------------------------------------------------------------

type Long = i128;

fn array_mask(i: usize) -> Long {
    if i == 63 { -(1i128 << 63) } else { 1i128 << i }
}

/// JS `bitTransform(arrInt, n, l)`.
fn bit_transform(arr: &[i32], n: usize, l: Long) -> Long {
    let mut l2: Long = 0;
    for (i, &idx) in arr.iter().take(n).enumerate() {
        if idx < 0 || (l & array_mask(idx as usize)) == 0 {
            continue;
        }
        l2 |= array_mask(i);
    }
    l2
}

/// JS `DES64(longs, l)`.
fn des64(longs: &[Long; 16], l: Long) -> Long {
    let mut p_source: [Long; 2] = [0, 0];
    let out = bit_transform(&ARRAY_IP, 64, l);
    p_source[0] = out & 0xffff_ffff;
    p_source[1] = (out & -4294967296i128) >> 32;

    for &long in longs.iter() {
        let mut r = p_source[1];
        r = bit_transform(&ARRAY_E, 64, r);
        r ^= long;
        let mut pr: [Long; 8] = [0; 8];
        for (j, slot) in pr.iter_mut().enumerate() {
            *slot = (r >> (j * 8)) & 255;
        }
        let mut s_out: Long = 0;
        for (sbi, &p) in pr.iter().enumerate().rev() {
            // pr[sbi] is a BigInt used as a property key: its decimal value indexes the box.
            s_out = (s_out << 4) | Long::from(MATRIX_NS_BOX[sbi][p as usize]);
        }
        r = bit_transform(&ARRAY_P, 32, s_out);
        let l0 = p_source[0];
        p_source[0] = p_source[1];
        p_source[1] = l0 ^ r;
    }
    p_source.reverse();
    let out = ((p_source[1] << 32) & -4294967296i128) | (p_source[0] & 0xffff_ffff);
    bit_transform(&ARRAY_IP_1, 64, out)
}

/// JS `subKeys(l, longs, n)`.
fn sub_keys(l: Long, longs: &mut [Long; 16], n: i32) {
    let mut l2 = bit_transform(&ARRAY_PC_1, 56, l);
    for (i, &ls) in ARRAY_LS.iter().enumerate() {
        let m = ARRAY_LS_MASK[ls as usize];
        l2 = ((l2 & m) << (28 - ls)) | ((l2 & (!m)) >> ls);
        longs[i] = bit_transform(&ARRAY_PC_2, 64, l2);
    }
    if n == 1 {
        for j in 0..8 {
            longs.swap(j, 15 - j);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// JavaScript value model for the argument (`msg`) and `Buffer.from(query)`
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug)]
enum JsVal {
    Null,
    Undefined,
    Bool(bool),
    Num(f64),
    /// A JavaScript string as UTF-16 code units (`length` and indexing are in code units).
    Str(Vec<u16>),
    BigInt(Long),
    Array(Vec<Value>),
    Object(Map<String, Value>),
    Bytes(Vec<u8>),
}

fn marker_num(s: &str) -> f64 {
    match s {
        "NaN" => f64::NAN,
        "Infinity" => f64::INFINITY,
        "-Infinity" => f64::NEG_INFINITY,
        "-0" => -0.0,
        other => other.parse::<f64>().unwrap_or(f64::NAN),
    }
}

fn bytes_of(v: &Value) -> Option<Vec<u8>> {
    let arr = v.as_array()?;
    let mut out = Vec::with_capacity(arr.len());
    for x in arr {
        match x {
            Value::Number(n) => out.push(n.as_f64().unwrap_or(0.0).rem_euclid(256.0) as u8),
            Value::Bool(b) => out.push(u8::from(*b)),
            Value::Null => out.push(0),
            _ => out.push(0),
        }
    }
    Some(out)
}

impl JsVal {
    fn from_json(v: &Value) -> JsVal {
        match v {
            Value::Null => JsVal::Null,
            Value::Bool(b) => JsVal::Bool(*b),
            Value::Number(n) => JsVal::Num(n.as_f64().unwrap_or(f64::NAN)),
            Value::String(s) => JsVal::Str(s.encode_utf16().collect()),
            Value::Array(a) => JsVal::Array(a.clone()),
            Value::Object(o) => {
                if o.len() == 1 {
                    if o.get("$undefined") == Some(&Value::Bool(true)) {
                        return JsVal::Undefined;
                    }
                    if let Some(Value::String(s)) = o.get("$num") {
                        return JsVal::Num(marker_num(s));
                    }
                    if let Some(Value::String(s)) = o.get("$bigint") {
                        return JsVal::BigInt(s.parse::<i128>().unwrap_or(0));
                    }
                    if let Some(Value::Array(u)) = o.get("$utf16") {
                        return JsVal::Str(
                            u.iter()
                                .filter_map(|x| x.as_u64().map(|n| n as u16))
                                .collect(),
                        );
                    }
                    if let Some(a) = o.get("$buffer").or_else(|| o.get("$bytes"))
                        && let Some(b) = bytes_of(a)
                    {
                        return JsVal::Bytes(b);
                    }
                }
                JsVal::Object(o.clone())
            }
        }
    }
}

fn format_js_number(n: f64) -> String {
    if n.is_nan() {
        "NaN".to_string()
    } else if n == f64::INFINITY {
        "Infinity".to_string()
    } else if n == f64::NEG_INFINITY {
        "-Infinity".to_string()
    } else if n == 0.0 {
        "0".to_string()
    } else if n.fract() == 0.0 && n.abs() < 1e21 {
        format!("{n:.0}")
    } else {
        format!("{n}")
    }
}

fn js_to_string_of_value(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        Value::Array(a) => a
            .iter()
            .map(js_to_string_of_value)
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(o) => {
            if let Some(Value::String(s)) = o.get("$num") {
                s.clone()
            } else if o.get("$undefined") == Some(&Value::Bool(true)) {
                String::new()
            } else {
                "[object Object]".to_string()
            }
        }
    }
}

fn js_to_string(v: &JsVal) -> String {
    match v {
        JsVal::Null => "null".to_string(),
        JsVal::Undefined => "undefined".to_string(),
        JsVal::Bool(b) => b.to_string(),
        JsVal::Num(n) => format_js_number(*n),
        JsVal::Str(u) => String::from_utf16_lossy(u),
        JsVal::BigInt(i) => i.to_string(),
        JsVal::Array(a) => a
            .iter()
            .map(js_to_string_of_value)
            .collect::<Vec<_>>()
            .join(","),
        JsVal::Object(_) => "[object Object]".to_string(),
        JsVal::Bytes(b) => b.iter().map(u8::to_string).collect::<Vec<_>>().join(","),
    }
}

/// JavaScript ToNumber for the values JSON and the markers can hold.
fn to_number(v: &JsVal) -> f64 {
    match v {
        JsVal::Num(n) => *n,
        JsVal::Null => 0.0,
        JsVal::Bool(b) => f64::from(u8::from(*b)),
        JsVal::Undefined => f64::NAN,
        JsVal::BigInt(i) => *i as f64,
        JsVal::Str(u) => {
            let s = String::from_utf16_lossy(u);
            let t = s.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
            if t.is_empty() {
                return 0.0;
            }
            if let Some(hex) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
                return u128::from_str_radix(hex, 16).map_or(f64::NAN, |n| n as f64);
            }
            if let Some(bin) = t.strip_prefix("0b").or_else(|| t.strip_prefix("0B")) {
                return u128::from_str_radix(bin, 2).map_or(f64::NAN, |n| n as f64);
            }
            if let Some(oct) = t.strip_prefix("0o").or_else(|| t.strip_prefix("0O")) {
                return u128::from_str_radix(oct, 8).map_or(f64::NAN, |n| n as f64);
            }
            t.parse::<f64>().unwrap_or(f64::NAN)
        }
        JsVal::Array(_) | JsVal::Bytes(_) => {
            // Array.prototype.toString joins with "," and Number("") is 0.
            let joined = js_to_string(v);
            let t = joined.trim();
            if t.is_empty() {
                0.0
            } else {
                t.parse::<f64>().unwrap_or(f64::NAN)
            }
        }
        JsVal::Object(_) => f64::NAN,
    }
}

/// JavaScript `new Array(n)` validation (`range(n)`): a valid array length is an integer in
/// [0, 2^32 - 1]; anything else throws `RangeError: Invalid array length`.
fn array_length(n: f64) -> Result<usize, String> {
    if !(0.0..4294967296.0).contains(&n) || n.fract() != 0.0 {
        return Err("RangeError: Invalid array length".to_string());
    }
    Ok(n as usize)
}

/// JavaScript `StringToBigInt`: trims whitespace, accepts an optional sign and decimal,
/// `0x`/`0o`/`0b` prefixes, and empty text as 0.
fn parse_bigint_text(text: &str) -> Result<Long, String> {
    let t = text.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
    if t.is_empty() {
        return Ok(0);
    }
    let (neg, body) = match t.as_bytes()[0] {
        b'-' => (true, &t[1..]),
        b'+' => (false, &t[1..]),
        _ => (false, t),
    };
    let parsed = if let Some(h) = body.strip_prefix("0x").or_else(|| body.strip_prefix("0X")) {
        u128::from_str_radix(h, 16)
    } else if let Some(b) = body.strip_prefix("0b").or_else(|| body.strip_prefix("0B")) {
        u128::from_str_radix(b, 2)
    } else if let Some(o) = body.strip_prefix("0o").or_else(|| body.strip_prefix("0O")) {
        u128::from_str_radix(o, 8)
    } else if !body.is_empty() && body.bytes().all(|c| c.is_ascii_digit()) {
        body.parse::<u128>()
    } else {
        return Err(format!("SyntaxError: Cannot convert {t} to a BigInt"));
    };
    let n = parsed.map_err(|_| format!("SyntaxError: Cannot convert {t} to a BigInt"))?;
    let n = Long::try_from(n).map_err(|_| "RangeError: BigInt too large".to_string())?;
    Ok(if neg { -n } else { n })
}

/// JS `BigInt(v)`.
fn to_bigint(v: &JsVal) -> Result<Long, String> {
    match v {
        JsVal::BigInt(i) => Ok(*i),
        JsVal::Num(n) => {
            if !n.is_finite() || n.fract() != 0.0 {
                Err(format!(
                    "RangeError: The number {} cannot be converted to a BigInt because it is not an integer",
                    js_to_string(v)
                ))
            } else if n.abs() >= 1.7e38 {
                Err("RangeError: BigInt too large".to_string())
            } else {
                Ok(*n as Long)
            }
        }
        JsVal::Bool(b) => Ok(Long::from(u8::from(*b))),
        JsVal::Null => Err("TypeError: Cannot convert null to a BigInt".to_string()),
        JsVal::Undefined => Err("TypeError: Cannot convert undefined to a BigInt".to_string()),
        JsVal::Str(u) => parse_bigint_text(&String::from_utf16_lossy(u)),
        JsVal::Array(_) | JsVal::Bytes(_) => parse_bigint_text(&js_to_string(v)),
        JsVal::Object(_) => {
            Err("SyntaxError: Cannot convert [object Object] to a BigInt".to_string())
        }
    }
}

/// JS `msg.length` as a number (NaN when the property is absent). Null and undefined throw the
/// same TypeError as property access does.
fn length_number(msg: &JsVal) -> Result<f64, String> {
    match msg {
        JsVal::Null => {
            Err("TypeError: Cannot read properties of null (reading 'length')".to_string())
        }
        JsVal::Undefined => {
            Err("TypeError: Cannot read properties of undefined (reading 'length')".to_string())
        }
        JsVal::Str(u) => Ok(u.len() as f64),
        JsVal::Array(a) => Ok(a.len() as f64),
        JsVal::Bytes(b) => Ok(b.len() as f64),
        JsVal::Object(o) => match o.get("length") {
            Some(v) => Ok(to_number(&JsVal::from_json(v))),
            None => Ok(f64::NAN),
        },
        JsVal::Num(_) | JsVal::Bool(_) | JsVal::BigInt(_) => Ok(f64::NAN),
    }
}

/// JS `msg[i]`.
fn index(msg: &JsVal, i: usize) -> JsVal {
    match msg {
        JsVal::Str(u) => u.get(i).map_or(JsVal::Undefined, |c| JsVal::Str(vec![*c])),
        JsVal::Array(a) => a.get(i).map_or(JsVal::Undefined, JsVal::from_json),
        JsVal::Bytes(b) => b
            .get(i)
            .map_or(JsVal::Undefined, |x| JsVal::Num(f64::from(*x))),
        JsVal::Object(o) => o
            .get(&i.to_string())
            .map_or(JsVal::Undefined, JsVal::from_json),
        _ => JsVal::Undefined,
    }
}

enum Slice {
    Str(Vec<u16>),
    Items(Vec<JsVal>),
}

impl Slice {
    fn len(&self) -> usize {
        match self {
            Slice::Str(u) => u.len(),
            Slice::Items(v) => v.len(),
        }
    }

    fn index(&self, i: usize) -> JsVal {
        match self {
            Slice::Str(u) => u.get(i).map_or(JsVal::Undefined, |c| JsVal::Str(vec![*c])),
            Slice::Items(v) => v.get(i).cloned().unwrap_or(JsVal::Undefined),
        }
    }
}

/// JS `msg.slice(start)` (one non-negative argument).
fn js_slice(msg: &JsVal, start: usize) -> Result<Slice, String> {
    match msg {
        JsVal::Str(u) => Ok(Slice::Str(u[start.min(u.len())..].to_vec())),
        JsVal::Array(a) => Ok(Slice::Items(
            a[start.min(a.len())..]
                .iter()
                .map(JsVal::from_json)
                .collect(),
        )),
        JsVal::Bytes(b) => Ok(Slice::Items(
            b[start.min(b.len())..]
                .iter()
                .map(|x| JsVal::Num(f64::from(*x)))
                .collect(),
        )),
        _ => Err("TypeError: msg.slice is not a function".to_string()),
    }
}

// ---------------------------------------------------------------------------------------------
// crypt
// ---------------------------------------------------------------------------------------------

fn crypt(msg: &JsVal, key: &[u8; 8], mode: i32) -> Result<Vec<u8>, String> {
    // 处理密钥块
    let mut l: Long = 0;
    for (i, &byte) in key.iter().enumerate() {
        l |= Long::from(byte) << (i * 8);
    }

    let length = length_number(msg)?;
    let j = (length / 8.0).floor();
    let j = array_length(j)?;

    let mut arr_long1: [Long; 16] = [0; 16];
    sub_keys(l, &mut arr_long1, mode);

    // 前部分的明文
    let mut arr_long2: Vec<Long> = vec![0; j];
    for (m, slot) in arr_long2.iter_mut().enumerate() {
        for n in 0..8 {
            let v = to_bigint(&index(msg, n + m * 8))?;
            *slot |= v << (n * 8);
        }
    }

    // 密文
    let mut arr_long3: Vec<Long> = vec![0; j + 1];
    for (i1, block) in arr_long2.iter().enumerate() {
        arr_long3[i1] = des64(&arr_long1, *block);
    }

    // 多出来的字节
    let tail = js_slice(msg, j * 8)?;
    let mut l2: Long = 0;
    let rem = array_length(length % 8.0)?;
    for i1 in 0..rem {
        let v = to_bigint(&tail.index(i1))?;
        l2 |= v << (i1 * 8);
    }

    // 计算多出的那一位(最后一位)
    if tail.len() != 0 || mode == 0 {
        arr_long3[j] = des64(&arr_long1, l2);
    }

    let mut out = Vec::with_capacity(8 * arr_long3.len());
    for l3 in arr_long3 {
        for i6 in 0..8 {
            out.push(((l3 >> (i6 * 8)) & 255) as u8);
        }
    }
    Ok(out)
}

/// JS `Buffer.from(query)`.
fn buffer_from(v: &JsVal) -> Result<Vec<u8>, String> {
    match v {
        JsVal::Str(u) => Ok(String::from_utf16_lossy(u).into_bytes()),
        JsVal::Bytes(b) => Ok(b.clone()),
        JsVal::Array(a) => {
            let mut out = Vec::with_capacity(a.len());
            for item in a {
                let x = JsVal::from_json(item);
                let n = match x {
                    JsVal::BigInt(_) => {
                        return Err(
                            "TypeError: Cannot convert a BigInt value to a number".to_string()
                        );
                    }
                    other => to_number(&other),
                };
                let byte = if n.is_finite() {
                    (n.trunc() as i128).rem_euclid(256) as u8
                } else {
                    0
                };
                out.push(byte);
            }
            Ok(out)
        }
        JsVal::BigInt(_) => Err("TypeError: Cannot convert a BigInt value to a number".to_string()),
        JsVal::Object(o) => {
            // Buffer.from(object): an object with a `length` property is array-like; its
            // elements are read as bytes (`value.length >>> 0` of them).
            let Some(len_v) = o.get("length") else {
                return Err(buffer_type_error("an instance of Object"));
            };
            let n = to_number(&JsVal::from_json(len_v));
            let len = if n.is_finite() {
                (n.trunc() as i128).rem_euclid(4294967296) as usize
            } else {
                0
            };
            if len > 10_000_000 {
                return Err("RangeError: Invalid typed array length".to_string());
            }
            let mut out = Vec::with_capacity(len);
            for i in 0..len {
                let x = o
                    .get(&i.to_string())
                    .map(JsVal::from_json)
                    .unwrap_or(JsVal::Undefined);
                let v = match x {
                    JsVal::BigInt(_) => {
                        return Err(
                            "TypeError: Cannot convert a BigInt value to a number".to_string()
                        );
                    }
                    other => to_number(&other),
                };
                out.push(if v.is_finite() {
                    (v.trunc() as i128).rem_euclid(256) as u8
                } else {
                    0
                });
            }
            Ok(out)
        }
        other => Err(buffer_type_error(match other {
            JsVal::Null => "null",
            JsVal::Undefined => "undefined",
            JsVal::Bool(_) => "boolean",
            JsVal::Num(_) => "number",
            _ => "an unsupported value",
        })),
    }
}

fn buffer_type_error(received: &str) -> String {
    format!(
        "TypeError: The first argument must be of type string or an instance of Buffer, ArrayBuffer, or Array or an Array-like Object. Received {received}"
    )
}

fn base64(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = chunk.get(1).copied().map_or(0, u32::from);
        let b2 = chunk.get(2).copied().map_or(0, u32::from);
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

fn buffer_value(bytes: &[u8]) -> Value {
    json!({ "$buffer": bytes })
}

// ---------------------------------------------------------------------------------------------
// Exported functions of kwDES.mjs
// ---------------------------------------------------------------------------------------------

/// Port of `encrypt` (`kwDES.mjs:581`).
pub fn encrypt(msg: Value) -> Result<Value, String> {
    let bytes = crypt(&JsVal::from_json(&msg), SECRET_KEY, 0)?;
    Ok(buffer_value(&bytes))
}

/// Port of `decrypt` (`kwDES.mjs:582`).
pub fn decrypt(msg: Value) -> Result<Value, String> {
    let bytes = crypt(&JsVal::from_json(&msg), SECRET_KEY, 1)?;
    Ok(buffer_value(&bytes))
}

/// Port of `encryptQuery` (`kwDES.mjs:583`).
pub fn encrypt_query(query: Value) -> Result<Value, String> {
    let bytes = buffer_from(&JsVal::from_json(&query))?;
    let enc = crypt(&JsVal::Bytes(bytes), SECRET_KEY, 0)?;
    Ok(Value::String(base64(&enc)))
}

// ---------------------------------------------------------------------------------------------
// Tables (copied from kwDES.mjs)
// ---------------------------------------------------------------------------------------------

const SECRET_KEY: &[u8; 8] = b"ylzsxkwm";

const ARRAY_E: [i32; 64] = [
    31, 0, 1, 2, 3, 4, -1, -1, 3, 4, 5, 6, 7, 8, -1, -1, 7, 8, 9, 10, 11, 12, -1, -1, 11, 12, 13,
    14, 15, 16, -1, -1, 15, 16, 17, 18, 19, 20, -1, -1, 19, 20, 21, 22, 23, 24, -1, -1, 23, 24, 25,
    26, 27, 28, -1, -1, 27, 28, 29, 30, 31, 30, -1, -1,
];
const ARRAY_IP: [i32; 64] = [
    57, 49, 41, 33, 25, 17, 9, 1, 59, 51, 43, 35, 27, 19, 11, 3, 61, 53, 45, 37, 29, 21, 13, 5, 63,
    55, 47, 39, 31, 23, 15, 7, 56, 48, 40, 32, 24, 16, 8, 0, 58, 50, 42, 34, 26, 18, 10, 2, 60, 52,
    44, 36, 28, 20, 12, 4, 62, 54, 46, 38, 30, 22, 14, 6,
];
const ARRAY_IP_1: [i32; 64] = [
    39, 7, 47, 15, 55, 23, 63, 31, 38, 6, 46, 14, 54, 22, 62, 30, 37, 5, 45, 13, 53, 21, 61, 29,
    36, 4, 44, 12, 52, 20, 60, 28, 35, 3, 43, 11, 51, 19, 59, 27, 34, 2, 42, 10, 50, 18, 58, 26,
    33, 1, 41, 9, 49, 17, 57, 25, 32, 0, 40, 8, 48, 16, 56, 24,
];
const ARRAY_P: [i32; 32] = [
    15, 6, 19, 20, 28, 11, 27, 16, 0, 14, 22, 25, 4, 17, 30, 9, 1, 7, 23, 13, 31, 26, 2, 8, 18, 12,
    29, 5, 21, 10, 3, 24,
];
const ARRAY_PC_1: [i32; 56] = [
    56, 48, 40, 32, 24, 16, 8, 0, 57, 49, 41, 33, 25, 17, 9, 1, 58, 50, 42, 34, 26, 18, 10, 2, 59,
    51, 43, 35, 62, 54, 46, 38, 30, 22, 14, 6, 61, 53, 45, 37, 29, 21, 13, 5, 60, 52, 44, 36, 28,
    20, 12, 4, 27, 19, 11, 3,
];
const ARRAY_PC_2: [i32; 64] = [
    13, 16, 10, 23, 0, 4, -1, -1, 2, 27, 14, 5, 20, 9, -1, -1, 22, 18, 11, 3, 25, 7, -1, -1, 15, 6,
    26, 19, 12, 1, -1, -1, 40, 51, 30, 36, 46, 54, -1, -1, 29, 39, 50, 44, 32, 47, -1, -1, 43, 48,
    38, 55, 33, 52, -1, -1, 45, 41, 49, 35, 28, 31, -1, -1,
];
const ARRAY_LS: [i32; 16] = [1, 1, 2, 2, 2, 2, 2, 2, 1, 2, 2, 2, 2, 2, 2, 1];
const ARRAY_LS_MASK: [i128; 3] = [0, 0x100001, 0x300003];

const MATRIX_NS_BOX: [[u8; 64]; 8] = [
    [
        14, 4, 3, 15, 2, 13, 5, 3, 13, 14, 6, 9, 11, 2, 0, 5, 4, 1, 10, 12, 15, 6, 9, 10, 1, 8, 12,
        7, 8, 11, 7, 0, 0, 15, 10, 5, 14, 4, 9, 10, 7, 8, 12, 3, 13, 1, 3, 6, 15, 12, 6, 11, 2, 9,
        5, 0, 4, 2, 11, 14, 1, 7, 8, 13,
    ],
    [
        15, 0, 9, 5, 6, 10, 12, 9, 8, 7, 2, 12, 3, 13, 5, 2, 1, 14, 7, 8, 11, 4, 0, 3, 14, 11, 13,
        6, 4, 1, 10, 15, 3, 13, 12, 11, 15, 3, 6, 0, 4, 10, 1, 7, 8, 4, 11, 14, 13, 8, 0, 6, 2, 15,
        9, 5, 7, 1, 10, 12, 14, 2, 5, 9,
    ],
    [
        10, 13, 1, 11, 6, 8, 11, 5, 9, 4, 12, 2, 15, 3, 2, 14, 0, 6, 13, 1, 3, 15, 4, 10, 14, 9, 7,
        12, 5, 0, 8, 7, 13, 1, 2, 4, 3, 6, 12, 11, 0, 13, 5, 14, 6, 8, 15, 2, 7, 10, 8, 15, 4, 9,
        11, 5, 9, 0, 14, 3, 10, 7, 1, 12,
    ],
    [
        7, 10, 1, 15, 0, 12, 11, 5, 14, 9, 8, 3, 9, 7, 4, 8, 13, 6, 2, 1, 6, 11, 12, 2, 3, 0, 5,
        14, 10, 13, 15, 4, 13, 3, 4, 9, 6, 10, 1, 12, 11, 0, 2, 5, 0, 13, 14, 2, 8, 15, 7, 4, 15,
        1, 10, 7, 5, 6, 12, 11, 3, 8, 9, 14,
    ],
    [
        2, 4, 8, 15, 7, 10, 13, 6, 4, 1, 3, 12, 11, 7, 14, 0, 12, 2, 5, 9, 10, 13, 0, 3, 1, 11, 15,
        5, 6, 8, 9, 14, 14, 11, 5, 6, 4, 1, 3, 10, 2, 12, 15, 0, 13, 2, 8, 5, 11, 8, 0, 15, 7, 14,
        9, 4, 12, 7, 10, 9, 1, 13, 6, 3,
    ],
    [
        12, 9, 0, 7, 9, 2, 14, 1, 10, 15, 3, 4, 6, 12, 5, 11, 1, 14, 13, 0, 2, 8, 7, 13, 15, 5, 4,
        10, 8, 3, 11, 6, 10, 4, 6, 11, 7, 9, 0, 6, 4, 2, 13, 1, 9, 15, 3, 8, 15, 3, 1, 14, 12, 5,
        11, 0, 2, 12, 14, 7, 5, 10, 8, 13,
    ],
    [
        4, 1, 3, 10, 15, 12, 5, 0, 2, 11, 9, 6, 8, 7, 6, 9, 11, 4, 12, 15, 0, 3, 10, 5, 14, 13, 7,
        8, 13, 14, 1, 2, 13, 6, 14, 9, 4, 1, 2, 14, 11, 13, 5, 0, 1, 10, 8, 3, 0, 11, 3, 5, 9, 4,
        15, 2, 7, 8, 12, 15, 10, 7, 6, 12,
    ],
    [
        13, 7, 10, 0, 6, 9, 5, 15, 8, 4, 3, 10, 11, 14, 12, 5, 2, 11, 9, 6, 15, 12, 0, 3, 4, 1, 14,
        13, 1, 2, 7, 8, 1, 2, 12, 15, 10, 4, 0, 3, 13, 14, 6, 9, 7, 8, 9, 6, 15, 1, 5, 12, 3, 10,
        14, 5, 8, 7, 11, 0, 4, 13, 2, 11,
    ],
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encrypt_query_matches_reference_vector() {
        let q = "user=0&corp=kuwo&source=kwplayer_ar_5.1.0.0_B_jiakong_vh.apk&p2p=1&type=convert_url2&sig=0&format=mp3&rid=455880";
        let got = encrypt_query(Value::String(q.to_string())).unwrap();
        assert_eq!(
            got.as_str().unwrap(),
            "3HxQnWXTNdQ6RbicYxLOyHAu64fVpKoBz43BshH4RFaGBPBi+8dZdGuvz4Hu9TAfA75CH9prKR/wLP/IiYIvJoWxgCvU/gETNIqiGvqcuuscRcbgESVmpm7oNjCqzuWEIZJuWAS1Zw51wg8LZyTPJ2pjSIhT5B3R"
        );
    }

    #[test]
    fn encrypt_empty_buffer_matches_reference_vector() {
        let got = encrypt(json!({"$buffer": []})).unwrap();
        assert_eq!(
            got,
            json!({"$buffer": [106, 99, 72, 136, 83, 228, 29, 209]})
        );
    }

    #[test]
    fn encrypt_eight_bytes_matches_reference_vector() {
        let got = encrypt(json!({"$buffer": [1, 2, 3, 4, 5, 6, 7, 8]})).unwrap();
        assert_eq!(
            got,
            json!({"$buffer": [51, 232, 28, 39, 236, 253, 180, 234, 106, 99, 72, 136, 83, 228, 29, 209]})
        );
    }

    #[test]
    fn encrypt_decrypt_round_trip() {
        let plain = json!({"$buffer": b"hello world".to_vec()});
        let enc = encrypt(plain).unwrap();
        assert_eq!(
            enc,
            json!({"$buffer": [196, 54, 36, 20, 203, 122, 151, 143, 208, 101, 168, 145, 235, 183, 185, 159]})
        );
        let dec = decrypt(enc).unwrap();
        let bytes: Vec<u8> = dec["$buffer"]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| x.as_u64().unwrap() as u8)
            .collect();
        assert_eq!(&bytes[..11], b"hello world");
        // 16 cipher bytes are two blocks: the tail is empty and mode 1 appends no block, but
        // the preallocated (j + 1)th slot stays as its zero block, as the original returns it.
        assert_eq!(bytes.len(), 24);
        assert!(bytes[11..].iter().all(|&b| b == 0));
    }

    #[test]
    fn encrypt_of_string_reads_digits_like_bigint() {
        // A JS string is indexed by code unit; "12345678" makes one digit block.
        let got = encrypt(Value::String("12345678".to_string())).unwrap();
        assert!(got["$buffer"].as_array().is_some_and(|a| a.len() == 16));
        // A non-digit character throws BigInt's SyntaxError.
        let err = encrypt(Value::String("abc".to_string())).unwrap_err();
        assert!(
            err.starts_with("SyntaxError: Cannot convert a to a BigInt"),
            "{err}"
        );
        // null has no .length.
        let err = encrypt(Value::Null).unwrap_err();
        assert!(
            err.starts_with("TypeError: Cannot read properties of null"),
            "{err}"
        );
        // a plain object makes range(NaN) throw.
        let err = encrypt(json!({})).unwrap_err();
        assert_eq!(err, "RangeError: Invalid array length");
    }

    #[test]
    fn encrypt_query_accepts_array_like_objects() {
        let got = encrypt_query(json!({"length": 3})).unwrap();
        assert_eq!(got, Value::String("amNIiFPkHdE=".to_string()));
        let got = encrypt_query(json!({"length": "3"})).unwrap();
        assert_eq!(got, Value::String("amNIiFPkHdE=".to_string()));
        let got = encrypt_query(json!({"0": 1, "1": 2, "length": 2})).unwrap();
        assert_eq!(got, Value::String("8j/gvLiHhIs=".to_string()));
        let err = encrypt_query(json!({"a": 1})).unwrap_err();
        assert!(
            err.starts_with("TypeError: The first argument must be of type string"),
            "{err}"
        );
    }

    #[test]
    fn encrypt_query_rejects_non_buffer_input() {
        for bad in [
            Value::Null,
            json!({"$undefined": true}),
            json!(5),
            json!({}),
        ] {
            let err = encrypt_query(bad).unwrap_err();
            assert!(
                err.starts_with("TypeError: The first argument must be of type string"),
                "{err}"
            );
        }
        assert_eq!(
            encrypt_query(json!([])).unwrap(),
            Value::String("amNIiFPkHdE=".to_string())
        );
    }
}
