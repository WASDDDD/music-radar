//! The Rust port of `playback.mjs`.
//!
//! `resolve` turns a search result (`{source, id, name, artist}`) into a verified, locally cached
//! audio file: the platform's official metadata and URL first, then a same-name/same-artist
//! fallback across NetEase / QQ / Kugou / JOOX / Kuwo. Every candidate is downloaded in full and
//! checked with ffprobe (duration, codec) and two ffmpeg decodes (whole file, tail) before it is
//! served from `MUSIC_CACHE` through `/media/<token>`.
//!
//! Errors keep the original's `PlaybackError` code so the HTTP layer can answer with the same
//! status and body: `PlaybackError:CODE:message`.
//!
//! After changing a signature, run `rust-anything refresh` to regenerate the bindings.
//! `rust-anything diff` checks behavior against what the source recorded.

#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use serde_json::{Map, Number, Value, json};
// SPAWNS: ffprobe/ffmpeg verify the downloaded audio; the original spawns the same tools in
// playback.mjs `command()`.
use tokio::process::Command;
use tokio::sync::{Mutex as AsyncMutex, watch};
use url::Url;

const DEFAULT_CACHE: &str = "/root/workspace/run/music-playback-research/verified-cache";
const KUWO_UA: &str = "okhttp/3.10.0";
const KUWO_REF: &str = "https://www.kuwo.cn/";
const QQ_UA: &str = "Mozilla/5.0";
const QQ_REF: &str = "https://y.qq.com/";

// ---------------------------------------------------------------------------------------------
// Audio verification hook
// ---------------------------------------------------------------------------------------------

/// What an audio verifier reports for a downloaded file: the original's `ffprobe` answer
/// (duration, an audio stream, codec) and the two `ffmpeg` decode runs (whole file, and the
/// 5 s tail starting 8 s before the end).
#[derive(Clone, Debug)]
pub struct ProbeOutcome {
    pub duration: f64,
    pub codec: String,
    pub has_audio: bool,
    pub full_decoded: bool,
    pub tail_decoded: bool,
}

/// A host-supplied audio verifier: the iOS app's AVFoundation probe, used where `ffprobe` and
/// `ffmpeg` do not exist. Installed by `rust/musicradar-ios`; `None` keeps ffprobe/ffmpeg.
pub type ProbeHook = fn(&str) -> Option<ProbeOutcome>;

static PROBE_HOOK: OnceLock<ProbeHook> = OnceLock::new();

/// Installs the host's audio verifier (first call wins).
pub fn set_probe_hook(hook: ProbeHook) {
    let _ = PROBE_HOOK.set(hook);
}

// ---------------------------------------------------------------------------------------------
// Upstream endpoints — the original's literal URLs, in one table so tests can point a local
// mock server at them.
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct Endpoints {
    qq_api: String,
    kugou_info: String,
    netease_detail: String,
    netease_search: String,
    kuwo_info: String,
    kuwo_search: String,
    kuwo_mobi: String,
    meting_hosts: [String; 2],
    gd: String,
}

impl Default for Endpoints {
    fn default() -> Self {
        Endpoints {
            qq_api: "https://u.y.qq.com/cgi-bin/musicu.fcg".to_string(),
            kugou_info: "https://m.kugou.com/api/v1/song/get_song_info".to_string(),
            netease_detail: "https://music.163.com/api/song/detail".to_string(),
            netease_search: "https://music.163.com/api/search/get".to_string(),
            kuwo_info: "http://m.kuwo.cn/newh5/singles/songinfoandlrc".to_string(),
            kuwo_search: "http://search.kuwo.cn/r.s".to_string(),
            kuwo_mobi: "http://mobi.kuwo.cn/mobi.s".to_string(),
            meting_hosts: [
                "https://api.qijieya.cn/meting/".to_string(),
                "https://api.injahow.cn/meting/".to_string(),
            ],
            gd: "http://music-api.gdstudio.xyz/api.php".to_string(),
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------------------------

/// A `PlaybackError` with its `code`, encoded so the HTTP glue can rebuild `{error, code}`.
#[rustfmt::skip]
fn pb(code: &str, message: impl Into<String>) -> String { format!("PlaybackError:{code}:{}", message.into()) }

/// The message a JavaScript caller would read from `e.message` for an error string of the port.
fn error_message(err: &str) -> String {
    if let Some(rest) = err.strip_prefix("PlaybackError:") {
        if let Some((_, msg)) = rest.split_once(':') {
            return msg.to_string();
        }
        return rest.to_string();
    }
    for class in [
        "TypeError",
        "RangeError",
        "SyntaxError",
        "ReferenceError",
        "URIError",
        "Error",
        "TimeoutError",
    ] {
        if let Some(rest) = err.strip_prefix(class)
            && let Some(msg) = rest.strip_prefix(": ")
        {
            return msg.to_string();
        }
    }
    err.to_string()
}

// ---------------------------------------------------------------------------------------------
// JavaScript value helpers (JSON + the `$undefined` / `$num` markers the bindings use)
// ---------------------------------------------------------------------------------------------

#[rustfmt::skip]
fn is_undefined(v: &Value) -> bool { matches!(v, Value::Object(o) if o.len() == 1 && o.get("$undefined") == Some(&Value::Bool(true))) }

#[rustfmt::skip]
fn undefined() -> Value { json!({ "$undefined": true }) }

fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Value::String(s) => !s.is_empty(),
        Value::Array(_) => true,
        Value::Object(o) => {
            if o.len() == 1 {
                if let Some(b) = o.get("$undefined").and_then(Value::as_bool) {
                    return !b;
                }
                if let Some(Value::String(s)) = o.get("$num") {
                    let f = marker_f64(s);
                    return f != 0.0 && !f.is_nan();
                }
                if let Some(Value::String(s)) = o.get("$bigint") {
                    return s.trim_start_matches('-').bytes().any(|b| b != b'0');
                }
                if let Some(Value::Array(u)) = o.get("$utf16") {
                    return !u.is_empty();
                }
            }
            true
        }
    }
}

fn marker_f64(s: &str) -> f64 {
    match s {
        "NaN" => f64::NAN,
        "Infinity" => f64::INFINITY,
        "-Infinity" => f64::NEG_INFINITY,
        "-0" => -0.0,
        other => other.parse::<f64>().unwrap_or(f64::NAN),
    }
}

/// JavaScript Number-to-String (`String(n)`).
fn num_to_string(n: f64) -> String {
    if n.is_nan() {
        return "NaN".to_string();
    }
    if n == f64::INFINITY {
        return "Infinity".to_string();
    }
    if n == f64::NEG_INFINITY {
        return "-Infinity".to_string();
    }
    if n == 0.0 {
        return "0".to_string();
    }
    if n.fract() == 0.0 && n.abs() < 1e21 {
        return format!("{n:.0}");
    }
    let abs = n.abs();
    if (1e-6..1e21).contains(&abs) {
        return format!("{n}");
    }
    // Exponent form: JavaScript writes `1e+21`, `1.5e-7`.
    let s = format!("{n:e}");
    match s.split_once('e') {
        Some((mant, exp)) => {
            let mant = mant.trim_end_matches('0').trim_end_matches('.');
            let (sign, digits) = if let Some(e) = exp.strip_prefix('-') {
                ("-", e)
            } else {
                ("+", exp)
            };
            format!("{mant}e{sign}{digits}")
        }
        None => s,
    }
}

/// JavaScript String(value) (`ToString`).
fn js_string(v: &Value) -> String {
    match v {
        Value::Null => "null".to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => num_to_string(n.as_f64().unwrap_or(f64::NAN)),
        Value::String(s) => s.clone(),
        Value::Array(items) => items
            .iter()
            .map(|x| {
                if x.is_null() || is_undefined(x) {
                    String::new()
                } else {
                    js_string(x)
                }
            })
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(o) => {
            if o.len() == 1 {
                if o.get("$undefined").and_then(Value::as_bool) == Some(true) {
                    return "undefined".to_string();
                }
                if let Some(Value::String(s)) = o.get("$num") {
                    return marker_to_string(s);
                }
                if let Some(Value::String(s)) = o.get("$bigint") {
                    return s.clone();
                }
                if let Some(Value::Array(u)) = o.get("$utf16") {
                    let units: Vec<u16> = u
                        .iter()
                        .filter_map(|x| x.as_u64().map(|n| n as u16))
                        .collect();
                    return String::from_utf16_lossy(&units);
                }
                if let Some(Value::Array(a)) = o.get("$buffer").or_else(|| o.get("$bytes")) {
                    return a.iter().map(js_string).collect::<Vec<_>>().join(",");
                }
            }
            "[object Object]".to_string()
        }
    }
}

fn marker_to_string(s: &str) -> String {
    match s {
        "NaN" | "Infinity" | "-Infinity" => s.to_string(),
        "-0" => "0".to_string(),
        other => num_to_string(other.parse::<f64>().unwrap_or(f64::NAN)),
    }
}

/// JavaScript Number(value).
fn js_number(v: &Value) -> f64 {
    match v {
        Value::Null => 0.0,
        Value::Bool(b) => f64::from(u8::from(*b)),
        Value::Number(n) => n.as_f64().unwrap_or(f64::NAN),
        Value::String(s) => string_to_number(s),
        Value::Array(items) => string_to_number(
            &items
                .iter()
                .map(|x| {
                    if x.is_null() || is_undefined(x) {
                        String::new()
                    } else {
                        js_string(x)
                    }
                })
                .collect::<Vec<_>>()
                .join(","),
        ),
        Value::Object(o) => {
            if o.len() == 1 {
                if o.get("$undefined") == Some(&Value::Bool(true)) {
                    return f64::NAN;
                }
                if let Some(Value::String(s)) = o.get("$num") {
                    return marker_f64(s);
                }
                if let Some(Value::String(s)) = o.get("$bigint") {
                    return s.parse::<f64>().unwrap_or(f64::NAN);
                }
                if let Some(Value::Array(u)) = o.get("$utf16") {
                    let units: Vec<u16> = u
                        .iter()
                        .filter_map(|x| x.as_u64().map(|n| n as u16))
                        .collect();
                    return string_to_number(&String::from_utf16_lossy(&units));
                }
            }
            f64::NAN
        }
    }
}

fn string_to_number(s: &str) -> f64 {
    let t = s.trim_matches(is_js_whitespace);
    if t.is_empty() {
        return 0.0;
    }
    if let Some(h) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        return u128::from_str_radix(h, 16).map_or(f64::NAN, |n| n as f64);
    }
    if let Some(b) = t.strip_prefix("0b").or_else(|| t.strip_prefix("0B")) {
        return u128::from_str_radix(b, 2).map_or(f64::NAN, |n| n as f64);
    }
    if let Some(o) = t.strip_prefix("0o").or_else(|| t.strip_prefix("0O")) {
        return u128::from_str_radix(o, 8).map_or(f64::NAN, |n| n as f64);
    }
    t.parse::<f64>().unwrap_or(f64::NAN)
}

/// A JSON number that serializes the way JavaScript's Number does (integral values without a
/// fractional part, non-finite values as null).
fn num_value(n: f64) -> Value {
    if !n.is_finite() {
        return Value::Null;
    }
    if n.fract() == 0.0 && n.abs() < 9_007_199_254_740_992.0 {
        Value::Number(Number::from(n as i64))
    } else {
        Number::from_f64(n).map_or(Value::Null, Value::Number)
    }
}

fn is_js_whitespace(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n' | '\u{0b}' | '\u{0c}' | '\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200a}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202f}'
                | '\u{205f}'
                | '\u{3000}'
                | '\u{feff}'
    )
}

fn trim_js(s: &str) -> &str {
    s.trim_matches(is_js_whitespace)
}

/// Property access `v[key]` (None = undefined). Primitives have no such properties; null and
/// undefined throw in JavaScript, which callers here treat as undefined.
fn get<'a>(v: &'a Value, key: &str) -> Option<&'a Value> {
    match v {
        Value::Object(o) => o.get(key),
        Value::Array(a) => {
            if key == "length" {
                None
            } else {
                key.parse::<usize>().ok().and_then(|i| a.get(i))
            }
        }
        _ => None,
    }
}

/// `v[key] || fallback` for a string fallback.
fn str_or(v: Option<&Value>, fallback: &str) -> String {
    match v {
        Some(x) if truthy(x) => js_string(x),
        _ => fallback.to_string(),
    }
}

/// `v || ''` as a JavaScript string.
fn or_empty(v: Option<&Value>) -> String {
    match v {
        Some(x) if truthy(x) => js_string(x),
        _ => String::new(),
    }
}

fn valid_alnum(s: &str, min: usize, max: usize) -> bool {
    let body = s.trim_end_matches(['\n', '\r', '\u{2028}', '\u{2029}']);
    let ok_tail = &s[body.len()..];
    let tail_ok = ok_tail.is_empty()
        || ok_tail == "\r\n"
        || (ok_tail.chars().count() == 1
            && matches!(
                ok_tail.chars().next(),
                Some('\n' | '\r' | '\u{2028}' | '\u{2029}')
            ));
    tail_ok
        && body.len() >= min
        && body.len() <= max
        && body.bytes().all(|b| b.is_ascii_alphanumeric())
}

fn valid_digits(s: &str, min: usize, max: usize) -> bool {
    let body = s.trim_end_matches(['\n', '\r', '\u{2028}', '\u{2029}']);
    let ok_tail = &s[body.len()..];
    let tail_ok = ok_tail.is_empty()
        || ok_tail == "\r\n"
        || (ok_tail.chars().count() == 1
            && matches!(
                ok_tail.chars().next(),
                Some('\n' | '\r' | '\u{2028}' | '\u{2029}')
            ));
    tail_ok && body.bytes().all(|b| b.is_ascii_digit()) && body.len() >= min && body.len() <= max
}

fn valid_hex32(s: &str) -> bool {
    let body = s.trim_end_matches(['\n', '\r', '\u{2028}', '\u{2029}']);
    let ok_tail = &s[body.len()..];
    let tail_ok = ok_tail.is_empty()
        || ok_tail == "\r\n"
        || (ok_tail.chars().count() == 1
            && matches!(
                ok_tail.chars().next(),
                Some('\n' | '\r' | '\u{2028}' | '\u{2029}')
            ));
    tail_ok && body.len() == 32 && body.bytes().all(|b| b.is_ascii_hexdigit())
}

/// JavaScript `encodeURIComponent`.
fn encode_uri_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        let c = b as char;
        if c.is_ascii_alphanumeric()
            || matches!(c, '-' | '_' | '.' | '!' | '~' | '*' | '\'' | '(' | ')')
        {
            out.push(c);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// `new URLSearchParams([(k, v), ...]).toString()`: application/x-www-form-urlencoded, in order.
fn form_encode(pairs: &[(&str, &str)]) -> String {
    let mut out = String::new();
    for (i, (k, v)) in pairs.iter().enumerate() {
        if i > 0 {
            out.push('&');
        }
        out.push_str(&form_encode_part(k));
        out.push('=');
        out.push_str(&form_encode_part(v));
    }
    out
}

fn form_encode_part(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'*' | b'-' | b'.' | b'_' => {
                out.push(b as char)
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

// ---------------------------------------------------------------------------------------------
// Text matching: normalize / artistSet / fold / toSimp / looseName / canonKey
// ---------------------------------------------------------------------------------------------

/// `normalize(x)`: String(x||'').normalize('NFKC').toLowerCase().replace(/[\s·.,，。!?！？、_\-]/g,'').
fn normalize(x: &Value) -> String {
    use unicode_normalization::UnicodeNormalization;
    let s = or_empty(Some(x));
    let nfkc: String = s.nfkc().collect();
    nfkc.to_lowercase()
        .chars()
        .filter(|c| {
            !(is_js_whitespace(*c)
                || matches!(
                    c,
                    '·' | '.' | ',' | '，' | '。' | '!' | '?' | '！' | '？' | '、' | '_' | '-'
                ))
        })
        .collect()
}

fn normalize_str(s: &str) -> String {
    normalize(&Value::String(s.to_string()))
}

/// JS default `Array.prototype.sort()` order: UTF-16 code unit by code unit.
fn utf16_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
}

/// `artistSet(x)`: split on `/、&,，`, normalize, drop empties, sort, join with `|`.
fn artist_set(x: &str) -> String {
    let mut parts: Vec<String> = x
        .split(['/', '、', '&', ',', '，'])
        .map(normalize_str)
        .filter(|s| !s.is_empty())
        .collect();
    parts.sort_by(|a, b| utf16_cmp(a, b));
    parts.join("|")
}

/// `fold(x)`: normalize, drop bracketed groups `（…）(…)【…】[…]`, then any leftover opening bracket.
fn fold(x: &str) -> String {
    let n = normalize_str(x);
    let chars: Vec<char> = n.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if matches!(c, '（' | '(' | '【' | '[') {
            let mut j = i + 1;
            let mut found = None;
            while j < chars.len() {
                if matches!(chars[j], '）' | ')' | '】' | ']') {
                    found = Some(j);
                    break;
                }
                j += 1;
            }
            if let Some(close) = found {
                i = close + 1;
            } else {
                i += 1;
            }
            continue;
        }
        if matches!(c, '）' | ')' | '】' | ']') {
            out.push(c);
            i += 1;
            continue;
        }
        out.push(c);
        i += 1;
    }
    out
}

/// `toSimp(x)`: the original's traditional→simplified table `T2S`, per code point.
fn to_simp(x: &str) -> String {
    x.chars().map(|c| t2s(c).unwrap_or(c)).collect()
}

fn loose_name(a: &str, b: &str) -> bool {
    let x = fold(a);
    let y = fold(b);
    if x.is_empty() || y.is_empty() {
        return false;
    }
    if x == y || x.contains(&y) || y.contains(&x) {
        return true;
    }
    let tx = to_simp(&x);
    let ty = to_simp(&y);
    tx == ty || tx.contains(&ty) || ty.contains(&tx)
}

/// The bracketed groups of a title, e.g. `迟来的情话 (抖音完整版) (张家旺)` → ["抖音完整版", "张家旺"].
/// Uploads that re-post the original singer's track often put that singer in brackets in the
/// title (the uploader is the artist, not the singer); see `alternative`'s last step.
fn bracket_groups(name: &str) -> Vec<String> {
    let chars: Vec<char> = name.chars().collect();
    let mut out: Vec<String> = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if matches!(chars[i], '（' | '(' | '【' | '[') {
            let mut j = i + 1;
            while j < chars.len() && !matches!(chars[j], '）' | ')' | '】' | ']') {
                j += 1;
            }
            if j < chars.len() {
                let g: String = chars[i + 1..j]
                    .iter()
                    .collect::<String>()
                    .trim()
                    .to_string();
                if !g.is_empty() && !out.contains(&g) {
                    out.push(g);
                }
                i = j + 1;
                continue;
            }
        }
        i += 1;
    }
    out
}

/// The title with every bracketed group removed (original case kept).
fn title_without_groups(name: &str) -> String {
    let chars: Vec<char> = name.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        if matches!(chars[i], '（' | '(' | '【' | '[') {
            let mut j = i + 1;
            while j < chars.len() && !matches!(chars[j], '）' | ')' | '】' | ']') {
                j += 1;
            }
            if j < chars.len() {
                i = j + 1;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out.trim().to_string()
}

/// `canonKey(name, artist)`: toSimp(fold(name)) + '::' + artistSet(artist).
fn canon_key(name: &str, artist: &str) -> String {
    format!("{}::{}", to_simp(&fold(name)), artist_set(artist))
}

fn has_ascii_word(hay: &str, word: &str) -> bool {
    let lower = hay.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let w = word.as_bytes();
    let is_word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let mut from = 0;
    while let Some(pos) = lower[from..].find(word) {
        let start = from + pos;
        let end = start + w.len();
        let before_ok = start == 0 || !is_word(bytes[start - 1]);
        let after_ok = end == bytes.len() || !is_word(bytes[end]);
        if before_ok && after_ok {
            return true;
        }
        from = start + 1;
        if from >= lower.len() {
            break;
        }
    }
    false
}

/// `KUWO_BAD.test(name)`.
fn kuwo_bad(name: &str) -> bool {
    const JIANG: &[&str] = &[
        "伴奏",
        "伴唱",
        "翻唱",
        "纯音乐",
        "铃声",
        "片段",
        "抢听",
        "试听",
        "钢琴",
        "助眠",
        "抖音",
        "精选",
        "演唱会",
    ];
    let lower = name.to_ascii_lowercase();
    JIANG.iter().any(|w| name.contains(w))
        || ["ktv", "remix", "cover", "instrumental"]
            .iter()
            .any(|w| lower.contains(w))
        || has_ascii_word(name, "dj")
        || has_ascii_word(name, "live")
}

/// The JOOX candidate filter: `/伴奏|DJ|降調|降调|絕對|绝对|彈唱|弹唱|翻唱|remix|instrumental|0\.8x|阿卓/i`.
fn joox_bad(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    [
        "伴奏", "降調", "降调", "絕對", "绝对", "彈唱", "弹唱", "翻唱", "阿卓",
    ]
    .iter()
    .any(|w| name.contains(w))
        || ["remix", "instrumental", "dj"]
            .iter()
            .any(|w| lower.contains(w))
        || lower.contains("0.8x")
}

fn t2s(c: char) -> Option<char> {
    Some(match c {
        '澗' => '涧',
        '愛' => '爱',
        '聽' => '听',
        '夢' => '梦',
        '傷' => '伤',
        '淚' => '泪',
        '風' => '风',
        '雲' => '云',
        '龍' => '龙',
        '鳳' => '凤',
        '國' => '国',
        '學' => '学',
        '樂' => '乐',
        '歡' => '欢',
        '氣' => '气',
        '無' => '无',
        '時' => '时',
        '間' => '间',
        '東' => '东',
        '車' => '车',
        '馬' => '马',
        '鳥' => '鸟',
        '魚' => '鱼',
        '頭' => '头',
        '發' => '发',
        '電' => '电',
        '飛' => '飞',
        '靈' => '灵',
        '靜' => '静',
        '聲' => '声',
        '讀' => '读',
        '寫' => '写',
        '軍' => '军',
        '與' => '与',
        '從' => '从',
        '當' => '当',
        '會' => '会',
        '圖' => '图',
        '號' => '号',
        '詞' => '词',
        '線' => '线',
        '點' => '点',
        '體' => '体',
        '樣' => '样',
        '種' => '种',
        '給' => '给',
        '讓' => '让',
        '說' => '说',
        '話' => '话',
        '誰' => '谁',
        '這' => '这',
        '後' => '后',
        '對' => '对',
        '開' => '开',
        '關' => '关',
        '門' => '门',
        '問' => '问',
        '買' => '买',
        '賣' => '卖',
        '貴' => '贵',
        '錢' => '钱',
        '銀' => '银',
        '鐵' => '铁',
        '鋼' => '钢',
        '錄' => '录',
        '歸' => '归',
        '歲' => '岁',
        '舊' => '旧',
        '懷' => '怀',
        '憶' => '忆',
        '戀' => '恋',
        '態' => '态',
        '應' => '应',
        '該' => '该',
        '總' => '总',
        '個' => '个',
        '幾' => '几',
        '處' => '处',
        '場' => '场',
        '鄉' => '乡',
        '鄭' => '郑',
        '陳' => '陈',
        '劉' => '刘',
        '張' => '张',
        '楊' => '杨',
        '黃' => '黄',
        '趙' => '赵',
        '吳' => '吴',
        '蘇' => '苏',
        '羅' => '罗',
        '韓' => '韩',
        '馮' => '冯',
        '呂' => '吕',
        '蕭' => '萧',
        '華' => '华',
        '豐' => '丰',
        '業' => '业',
        '產' => '产',
        '經' => '经',
        '紅' => '红',
        '綠' => '绿',
        '藍' => '蓝',
        '潔' => '洁',
        '淨' => '净',
        '臟' => '脏',
        '腦' => '脑',
        '臉' => '脸',
        '腳' => '脚',
        '書' => '书',
        '畫' => '画',
        '語' => '语',
        '詩' => '诗',
        '輕' => '轻',
        '遠' => '远',
        '邊' => '边',
        '過' => '过',
        '還' => '还',
        '進' => '进',
        '運' => '运',
        '導' => '导',
        '層' => '层',
        '屬' => '属',
        '眾' => '众',
        '兒' => '儿',
        '內' => '内',
        '兩' => '两',
        '準' => '准',
        '減' => '减',
        '溫' => '温',
        '濕' => '湿',
        '熱' => '热',
        '燈' => '灯',
        '煙' => '烟',
        '驚' => '惊',
        '麗' => '丽',
        '齊' => '齐',
        '齒' => '齿',
        _ => return None,
    })
}

// ---------------------------------------------------------------------------------------------
// Process and HTTP helpers
// ---------------------------------------------------------------------------------------------

fn fetch_failed(e: &reqwest::Error) -> String {
    if e.is_timeout() {
        "TimeoutError: The operation was aborted due to timeout".to_string()
    } else {
        "TypeError: fetch failed".to_string()
    }
}

/// One `fetch` of a text body with `AbortSignal.timeout(timeout_ms)` over the whole exchange.
/// Returns (status, body text); transport failures are errors (as `fetch` rejects).
async fn fetch_text(
    client: &reqwest::Client,
    url: &str,
    ua: &str,
    referer: Option<&str>,
    timeout_ms: u64,
) -> Result<(u16, String), String> {
    let mut req = client.get(url).header("User-Agent", ua);
    if let Some(r) = referer {
        req = req.header("Referer", r);
    }
    let fut = async {
        let resp = req.send().await.map_err(|e| fetch_failed(&e))?;
        let status = resp.status().as_u16();
        let text = resp.text().await.map_err(|e| fetch_failed(&e))?;
        Ok::<(u16, String), String>((status, text))
    };
    match tokio::time::timeout(Duration::from_millis(timeout_ms), fut).await {
        Ok(r) => r,
        Err(_) => Err("TimeoutError: The operation was aborted due to timeout".to_string()),
    }
}

/// `json(url)`: the original's shared JSON fetch — `headers` (QQ UA and referer), 16 s timeout,
/// a non-2xx status is `PlaybackError('上游 HTTP <status>', 'UPSTREAM')`.
async fn json_get(client: &reqwest::Client, url: &str) -> Result<Value, String> {
    let (status, text) = fetch_text(client, url, QQ_UA, Some(QQ_REF), 16000).await?;
    if !(200..300).contains(&status) {
        return Err(pb("UPSTREAM", format!("上游 HTTP {status}")));
    }
    serde_json::from_str::<Value>(&text).map_err(|e| format!("SyntaxError: {e}"))
}

/// `command(program, args, timeout)`: spawn, capture stdout/stderr, kill after 30 s.
/// A non-zero exit (including the kill) is `PlaybackError('... 音频核验失败: <stderr tail>', 'INVALID_AUDIO')`.
async fn command(program: &str, args: &[String]) -> Result<String, String> {
    // SPAWNS: the original runs ffprobe and ffmpeg here too (playback.mjs `command`).
    let mut child = Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("Error: spawn {program} {e}"))?;
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    let read_out = async {
        let mut buf = Vec::new();
        if let Some(s) = stdout.as_mut() {
            use tokio::io::AsyncReadExt;
            let _ = s.read_to_end(&mut buf).await;
        }
        buf
    };
    let read_err = async {
        let mut buf = Vec::new();
        if let Some(s) = stderr.as_mut() {
            use tokio::io::AsyncReadExt;
            let _ = s.read_to_end(&mut buf).await;
        }
        buf
    };
    let joined = async {
        let (o, e, status) = tokio::join!(read_out, read_err, child.wait());
        (o, e, status)
    };
    let (out, err, status) = match tokio::time::timeout(Duration::from_millis(30000), joined).await
    {
        Ok(v) => v,
        Err(_) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            return Err(pb("INVALID_AUDIO", format!("{program} 音频核验失败: ")));
        }
    };
    let code = status.map(|s| s.code().unwrap_or(-1)).unwrap_or(-1);
    if code == 0 {
        Ok(String::from_utf8_lossy(&out).into_owned())
    } else {
        let err_text = String::from_utf8_lossy(&err);
        let tail: String = {
            let units: Vec<char> = err_text.chars().collect();
            let start = units.len().saturating_sub(180);
            units[start..].iter().collect()
        };
        Err(pb(
            "INVALID_AUDIO",
            format!("{program} 音频核验失败: {tail}"),
        ))
    }
}

/// `randomBytes(18).toString('hex')`.
fn new_token() -> String {
    use std::io::Read;
    let mut buf = [0u8; 18];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom")
        && f.read_exact(&mut buf).is_ok()
    {
        return buf.iter().map(|b| format!("{b:02x}")).collect();
    }
    // INFALLIBLE: /dev/urandom exists on every supported target; this fallback only keeps the
    // function total if opening it fails (clock + address entropy, still a 36-hex token).
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut x = nanos as u64 ^ 0x9e37_79b9_7f4a_7c15;
    let mut out = String::with_capacity(36);
    for _ in 0..18 {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        out.push_str(&format!("{:02x}", (x & 0xff) as u8));
    }
    out
}

// ---------------------------------------------------------------------------------------------
// Engine state: the module-level `CACHE`, `results`, `pending`, `media` and `manifest` of
// playback.mjs.
// ---------------------------------------------------------------------------------------------

#[rustfmt::skip]
struct Media { file: String, size: u64, mime: String }

type Outcome = Result<Value, String>;
type PendingSender = watch::Sender<Option<Outcome>>;

pub struct Engine {
    cache: PathBuf,
    client: reqwest::Client,
    results: AsyncMutex<HashMap<String, Value>>,
    pending: AsyncMutex<HashMap<String, Arc<PendingSender>>>,
    media: Mutex<HashMap<String, Media>>,
    manifest: Mutex<Map<String, Value>>,
}

impl Engine {
    fn new(cache: PathBuf) -> Result<Engine, String> {
        std::fs::create_dir_all(&cache).map_err(|e| format!("Error: {e}"))?;
        let manifest = std::fs::read_to_string(cache.join("manifest.json"))
            .ok()
            .and_then(|t| serde_json::from_str::<Map<String, Value>>(&t).ok())
            .unwrap_or_default();
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::limited(10))
            .dns_resolver(crate::doh::DohResolver::new())
            .build()
            .map_err(|e| format!("Error: {e}"))?;
        Ok(Engine {
            cache,
            client,
            results: AsyncMutex::new(HashMap::new()),
            pending: AsyncMutex::new(HashMap::new()),
            media: Mutex::new(HashMap::new()),
            manifest: Mutex::new(manifest),
        })
    }

    async fn save_manifest(&self) -> Result<(), String> {
        let text = {
            let m = self
                .manifest
                .lock()
                .map_err(|_| "Error: manifest lock poisoned".to_string())?;
            serde_json::to_string(&Value::Object(m.clone())).map_err(|e| format!("Error: {e}"))?
        };
        tokio::fs::write(self.cache.join("manifest.json"), text)
            .await
            .map_err(|e| format!("Error: {e}"))
    }
}

fn engine() -> Result<&'static Arc<Engine>, String> {
    static ENGINE: OnceLock<Result<Arc<Engine>, String>> = OnceLock::new();
    ENGINE
        .get_or_init(|| {
            let cache = match std::env::var("MUSIC_CACHE") {
                Ok(v) if !v.is_empty() => PathBuf::from(v),
                _ => PathBuf::from(DEFAULT_CACHE),
            };
            Engine::new(cache).map(Arc::new)
        })
        .as_ref()
        .map_err(|e| e.clone())
}

// ---------------------------------------------------------------------------------------------
// official(source, id)
// ---------------------------------------------------------------------------------------------

async fn qq(
    ep: &Endpoints,
    client: &reqwest::Client,
    module: &str,
    method: &str,
    param: Value,
) -> Result<Value, String> {
    let data = json!({
        "comm": {"uin": 0, "format": "json", "ct": 24, "cv": 0},
        "req_0": {"module": module, "method": method, "param": param},
    });
    let url = format!(
        "{}?data={}",
        ep.qq_api,
        encode_uri_component(&serde_json::to_string(&data).map_err(|e| e.to_string())?)
    );
    let d = json_get(client, &url).await?;
    let code = get(&d, "req_0")
        .and_then(|r| get(r, "code"))
        .cloned()
        .unwrap_or_else(undefined);
    let ok = matches!(&code, Value::Number(n) if n.as_f64() == Some(0.0));
    if !ok {
        return Err(pb("UPSTREAM", "QQ 官方接口暂时不可用"));
    }
    get(&d, "req_0")
        .and_then(|r| get(r, "data"))
        .cloned()
        .ok_or_else(|| {
            "TypeError: Cannot read properties of undefined (reading 'data')".to_string()
        })
}

fn join_artist_names(v: Option<&Value>) -> String {
    match v {
        Some(Value::Array(items)) => items
            .iter()
            .map(|x| {
                get(x, "name")
                    .map(js_string)
                    .unwrap_or_else(|| "undefined".to_string())
            })
            .collect::<Vec<_>>()
            .join("/"),
        _ => String::new(),
    }
}

async fn official_impl(
    ep: &Endpoints,
    e: &Engine,
    source: &Value,
    id: &Value,
) -> Result<Value, String> {
    let src = js_string(source);
    match src.as_str() {
        "tencent" => {
            let id_s = js_string(id);
            if !valid_alnum(&id_s, 8, 20) {
                return Err(pb("PARAM", "无效的 QQ 歌曲标识"));
            }
            let data = qq(
                ep,
                &e.client,
                "music.pf_song_detail_svr",
                "get_song_detail_yqq",
                json!({"song_mid": id_s}),
            )
            .await?;
            let t = match get(&data, "track_info") {
                Some(t) if truthy(t) => t.clone(),
                _ => return Err(pb("UPSTREAM", "QQ 未返回曲目资料")),
            };
            let album_v = get(&t, "album").filter(|v| truthy(v));
            let album = album_v
                .and_then(|a| get(a, "title").filter(|v| truthy(v)))
                .or_else(|| album_v.and_then(|a| get(a, "name").filter(|v| truthy(v))))
                .map(js_string)
                .unwrap_or_default();
            let expected = js_number(get(&t, "interval").unwrap_or(&undefined()));
            let mut meta = Map::new();
            meta.insert("source".into(), Value::String(src.clone()));
            meta.insert("id".into(), Value::String(id_s.clone()));
            let name = get(&t, "title")
                .filter(|v| truthy(v))
                .or_else(|| get(&t, "name"))
                .cloned()
                .unwrap_or_else(undefined);
            if !is_undefined(&name) {
                meta.insert("name".into(), name);
            }
            meta.insert(
                "artist".into(),
                Value::String(join_artist_names(get(&t, "singer"))),
            );
            meta.insert("album".into(), Value::String(album));
            meta.insert("expectedDuration".into(), num_value(expected));
            meta.insert("pic".into(), Value::String(String::new()));

            let file_mid = get(&t, "file")
                .filter(|v| truthy(v))
                .and_then(|f| get(f, "media_mid"))
                .filter(|v| truthy(v))
                .cloned();
            let media_mid = file_mid
                .map(|v| js_string(&v))
                .unwrap_or_else(|| format!("{id_s}{id_s}"));
            let filename = format!("M500{media_mid}.mp3");
            // Math.floor(1e9 + Math.random() * 8e9)
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.subsec_nanos())
                .unwrap_or(0);
            let frac = (nanos as f64) / 1_000_000_000.0;
            let guid = format!("{:.0}", (1e9 + frac * 8e9).floor());
            let param = json!({
                "uin": "0",
                "filename": [filename],
                "guid": guid,
                "songmid": [id_s],
                "songtype": [0],
                "ctx": 0,
            });
            let d = qq(ep, &e.client, "music.vkey.GetVkey", "UrlGetVkey", param).await?;
            let purl = get(&d, "midurlinfo")
                .and_then(|m| m.as_array())
                .and_then(|a| a.first())
                .and_then(|x| get(x, "purl"))
                .map(js_string)
                .unwrap_or_default();
            if !purl.is_empty() && truthy(&Value::String(purl.clone())) {
                let sip = get(&d, "sip")
                    .and_then(|s| s.as_array())
                    .cloned()
                    .unwrap_or_default();
                let base = sip
                    .iter()
                    .find(|x| x.as_str().is_some_and(|s| s.starts_with("https://")))
                    .or_else(|| sip.first())
                    .map(js_string)
                    .unwrap_or_else(|| "https://isure.stream.qqmusic.qq.com/".to_string());
                let resolved = Url::parse(&base)
                    .and_then(|b| b.join(&purl))
                    .map(|u| u.to_string())
                    .map_err(|_| "TypeError: Invalid URL".to_string())?;
                meta.insert("url".into(), Value::String(resolved));
                return Ok(Value::Object(meta));
            }
            meta.insert("unavailable".into(), Value::Bool(true));
            meta.insert(
                "reason".into(),
                Value::String("QQ 当前账号未获得这首歌的完整播放地址".into()),
            );
            Ok(Value::Object(meta))
        }
        "kugou" => {
            let id_s = js_string(id);
            if !valid_hex32(&id_s) {
                return Err(pb("PARAM", "无效的酷狗歌曲标识"));
            }
            let url = format!("{}?hash={}&cmd=playInfo", ep.kugou_info, id_s);
            let d = json_get(&e.client, &url).await?;
            let extra = get(&d, "extra").cloned().unwrap_or_else(|| json!({}));
            let name = get(&d, "songName")
                .filter(|v| truthy(v))
                .or_else(|| get(&d, "songname").filter(|v| truthy(v)))
                .map(js_string)
                .unwrap_or_default();
            let artist = get(&d, "singerName")
                .filter(|v| truthy(v))
                .or_else(|| get(&d, "singername").filter(|v| truthy(v)))
                .map(js_string)
                .unwrap_or_default();
            let tlen = js_number(get(&d, "timeLength").unwrap_or(&undefined()));
            let t128 = js_number(get(&extra, "128timelength").unwrap_or(&undefined())) / 1000.0;
            let expected = if truthy(&num_value(tlen)) {
                tlen
            } else if truthy(&num_value(t128)) {
                t128
            } else {
                0.0
            };
            let album = get(&d, "album_name").map(js_string).unwrap_or_default();
            let mut meta = Map::new();
            meta.insert("source".into(), Value::String(src.clone()));
            meta.insert("id".into(), Value::String(id_s));
            meta.insert("name".into(), Value::String(name));
            meta.insert("artist".into(), Value::String(artist));
            meta.insert("expectedDuration".into(), num_value(expected));
            meta.insert("album".into(), Value::String(album));
            let mut found: Option<String> = None;
            let direct = get(&d, "url").map(js_string).unwrap_or_default();
            if truthy(&Value::String(direct.clone())) {
                found = Some(direct);
            } else if let Some(bk) = get(&d, "backup_url") {
                match bk {
                    Value::Array(items) => {
                        if let Some(x) = items.iter().find(|x| x.is_string()) {
                            found = Some(js_string(x));
                        }
                    }
                    Value::Object(o) => {
                        if let Some(x) = o
                            .values()
                            .find(|x| x.as_str().is_some_and(|s| s.starts_with("http")))
                        {
                            found = Some(js_string(x));
                        }
                    }
                    _ => {}
                }
            }
            if let Some(u) = found {
                meta.insert("url".into(), Value::String(u));
                return Ok(Value::Object(meta));
            }
            meta.insert("unavailable".into(), Value::Bool(true));
            let reason = get(&d, "error")
                .filter(|v| truthy(v))
                .map(js_string)
                .unwrap_or_else(|| "酷狗未提供完整播放地址".to_string());
            meta.insert("reason".into(), Value::String(reason));
            Ok(Value::Object(meta))
        }
        "netease" => {
            let id_s = js_string(id);
            if !valid_digits(&id_s, 1, 18) {
                return Err(pb("PARAM", "无效的网易歌曲标识"));
            }
            let ids_json = serde_json::to_string(&vec![id_s.clone()]).map_err(|e| e.to_string())?;
            let url = format!(
                "{}?{}",
                ep.netease_detail,
                form_encode(&[("id", &id_s), ("ids", &ids_json)])
            );
            let d = json_get(&e.client, &url).await?;
            let t = match get(&d, "songs")
                .and_then(|s| s.as_array())
                .and_then(|a| a.first())
            {
                Some(t) => t.clone(),
                None => return Err(pb("UPSTREAM", "网易未返回曲目资料")),
            };
            let artists_v = get(&t, "artists")
                .filter(|v| truthy(v))
                .or_else(|| get(&t, "ar").filter(|v| truthy(v)));
            let album_v = get(&t, "album").filter(|v| truthy(v));
            let album = album_v
                .and_then(|a| get(a, "name").filter(|v| truthy(v)))
                .or_else(|| {
                    get(&t, "al")
                        .filter(|v| truthy(v))
                        .and_then(|a| get(a, "name").filter(|v| truthy(v)))
                })
                .map(js_string)
                .unwrap_or_default();
            let dur_v = get(&t, "duration")
                .filter(|v| truthy(v))
                .or_else(|| get(&t, "dt"));
            let expected = js_number(dur_v.unwrap_or(&undefined())) / 1000.0;
            let urls: Vec<Value> = ep
                .meting_hosts
                .iter()
                .map(|h| {
                    Value::String(format!(
                        "{}?{}",
                        h,
                        form_encode(&[("server", "netease"), ("type", "url"), ("id", &id_s)])
                    ))
                })
                .collect();
            let mut meta = Map::new();
            meta.insert("source".into(), Value::String(src.clone()));
            meta.insert("id".into(), Value::String(id_s.clone()));
            meta.insert(
                "name".into(),
                Value::String(str_or(get(&t, "name"), "undefined")),
            );
            meta.insert("artist".into(), Value::String(join_artist_names(artists_v)));
            meta.insert("album".into(), Value::String(album));
            meta.insert("expectedDuration".into(), num_value(expected));
            meta.insert("url".into(), urls[0].clone());
            meta.insert("urls".into(), Value::Array(urls));
            Ok(Value::Object(meta))
        }
        "kuwo" => {
            let id_s = js_string(id);
            if !valid_digits(&id_s, 1, 15) {
                return Err(pb("PARAM", "无效的酷我歌曲标识"));
            }
            let info_url = format!("{}?musicId={}&httpsStatus=1", ep.kuwo_info, id_s);
            let mut info = Value::Null;
            if let Ok((_status, text)) =
                fetch_text(&e.client, &info_url, KUWO_UA, Some(KUWO_REF), 16000).await
                && let Ok(d) = serde_json::from_str::<Value>(&text)
                && let Some(si) = get(&d, "data").and_then(|d| get(d, "songinfo"))
                && truthy(si)
            {
                info = si.clone();
            }
            let mut meta = Map::new();
            meta.insert("source".into(), Value::String(src.clone()));
            meta.insert("id".into(), Value::String(id_s.clone()));
            meta.insert(
                "name".into(),
                Value::String(str_or(get(&info, "songName"), "")),
            );
            meta.insert(
                "artist".into(),
                Value::String(str_or(get(&info, "artist"), "")),
            );
            meta.insert(
                "album".into(),
                Value::String(str_or(get(&info, "album"), "")),
            );
            let expected = js_number(get(&info, "duration").unwrap_or(&undefined()));
            meta.insert("expectedDuration".into(), num_value(expected));
            meta.insert("pic".into(), Value::String(str_or(get(&info, "pic"), "")));
            match kuwo_url(ep, &e.client, &id_s).await {
                Some(u) => {
                    meta.insert("url".into(), Value::String(u));
                    Ok(Value::Object(meta))
                }
                None => {
                    meta.insert("unavailable".into(), Value::Bool(true));
                    meta.insert(
                        "reason".into(),
                        Value::String("酷我未提供完整播放地址".into()),
                    );
                    Ok(Value::Object(meta))
                }
            }
        }
        _ => Err(pb("PARAM", "不支持的音乐源")),
    }
}

/// `kuwoUrl(rid)`: `mobi.kuwo.cn/mobi.s` with the DES-encrypted `convert_url2` query.
async fn kuwo_url(ep: &Endpoints, client: &reqwest::Client, rid: &str) -> Option<String> {
    let q = format!(
        "user=0&corp=kuwo&source=kwplayer_ar_5.1.0.0_B_jiakong_vh.apk&p2p=1&type=convert_url2&sig=0&format=mp3&rid={rid}"
    );
    let encrypted = kwdes::encrypt_query(&q);
    let url = format!(
        "{}?f=kuwo&q={}",
        ep.kuwo_mobi,
        encode_uri_component(&encrypted)
    );
    match fetch_text(client, &url, KUWO_UA, None, 16000).await {
        Ok((_status, text)) => {
            let bytes = text.as_bytes();
            let mut i = 0;
            while i + 4 <= bytes.len() {
                if &bytes[i..i + 4] == b"http" {
                    let mut j = i + 4;
                    while j < bytes.len() {
                        let b = bytes[j];
                        if b == b'$' || b == b'"' || b.is_ascii_whitespace() {
                            break;
                        }
                        // `\s` in the JavaScript regex is Unicode whitespace.
                        let ch = text[j..].chars().next().unwrap_or('\0');
                        if is_js_whitespace(ch) {
                            break;
                        }
                        j += ch.len_utf8();
                    }
                    return Some(text[i..j].to_string());
                }
                i += 1;
            }
            None
        }
        Err(_) => None,
    }
}

/// `kuwoLyric(id)`.
async fn kuwo_lyric_impl(
    ep: &Endpoints,
    client: &reqwest::Client,
    id: &Value,
) -> Result<String, String> {
    let id_s = js_string(id);
    let url = format!("{}?musicId={}&httpsStatus=1", ep.kuwo_info, id_s);
    let text = match fetch_text(client, &url, KUWO_UA, Some(KUWO_REF), 16000).await {
        Ok((_status, t)) => t,
        Err(_) => return Ok(String::new()),
    };
    let d = match serde_json::from_str::<Value>(&text) {
        Ok(d) => d,
        Err(_) => return Ok(String::new()),
    };
    let list = get(&d, "data")
        .and_then(|d| get(d, "lrclist"))
        .and_then(|l| l.as_array())
        .cloned()
        .unwrap_or_default();
    if list.is_empty() {
        return Ok(String::new());
    }
    let mut lines = Vec::with_capacity(list.len());
    for x in &list {
        let t = js_number(get(x, "time").unwrap_or(&undefined()));
        let t = if t == 0.0 || t.is_nan() { 0.0 } else { t };
        let m = (t / 60.0).floor();
        let sec_raw = t % 60.0;
        let sec = format!("{sec_raw:.2}");
        let sec = if sec.len() < 5 {
            format!("{}{}", "0".repeat(5 - sec.len()), sec)
        } else {
            sec
        };
        let m_str = format!("{m:.0}");
        let m_pad = if m_str.len() < 2 {
            format!("{}{}", "0".repeat(2 - m_str.len()), m_str)
        } else {
            m_str
        };
        let line = str_or(get(x, "lineLyric"), "");
        lines.push(format!("[{m_pad}:{sec}]{line}"));
    }
    Ok(lines.join("\n"))
}

/// `kuwoSearch(name, artist, pagesize, pn)`.
async fn kuwo_search_impl(
    ep: &Endpoints,
    client: &reqwest::Client,
    name: &Value,
    artist: &Value,
    pagesize: Option<f64>,
    pn: Option<f64>,
) -> Vec<Value> {
    let artist_s = or_empty(Some(artist));
    let all = trim_js(&format!("{} {}", js_string(name), artist_s)).to_string();
    let pn_s = num_to_string(pn.unwrap_or(0.0));
    let rn_s = num_to_string(pagesize.unwrap_or(30.0));
    let q = form_encode(&[
        ("client", "kt"),
        ("all", &all),
        ("pn", &pn_s),
        ("rn", &rn_s),
        ("uid", "794762523"),
        ("ver", "kwplayer_ar_9.2.2.1"),
        ("vipver", "1"),
        ("show_copyright_off", "1"),
        ("newver", "1"),
        ("ft", "music"),
        ("cluster", "0"),
        ("strategy", "2012"),
        ("encoding", "utf8"),
        ("rformat", "json"),
        ("vermerge", "1"),
        ("mobi", "1"),
    ]);
    let url = format!("{}?{}", ep.kuwo_search, q);
    let text = match fetch_text(client, &url, KUWO_UA, None, 16000).await {
        Ok((_status, t)) => t,
        Err(_) => return Vec::new(),
    };
    let d = match serde_json::from_str::<Value>(&text.replace('\'', "\"")) {
        Ok(d) => d,
        Err(_) => return Vec::new(),
    };
    let list = match get(&d, "abslist").and_then(|l| l.as_array()) {
        Some(l) => l.clone(),
        None => return Vec::new(),
    };
    let mut rows = Vec::with_capacity(list.len());
    for x in &list {
        let rid = str_or(get(x, "MUSICRID").or_else(|| get(x, "musicrid")), "");
        let id = rid.replacen("MUSIC_", "", 1);
        let clean = |v: Option<&Value>| -> String {
            trim_js(&str_or(v, "").replace("&nbsp;", " ")).to_string()
        };
        let name = clean(
            get(x, "NAME")
                .filter(|v| truthy(v))
                .or_else(|| get(x, "SONGNAME")),
        );
        let artist = clean(get(x, "ARTIST"));
        let album = clean(get(x, "ALBUM"));
        let dur = js_number(get(x, "DURATION").unwrap_or(&undefined()));
        let dur = if dur == 0.0 || dur.is_nan() { 0.0 } else { dur };
        let pic_short = get(x, "web_albumpic_short").filter(|v| truthy(v));
        let pic = match pic_short {
            Some(v) => format!(
                "https://img1.kuwo.cn/star/albumcover/{}",
                js_string(v).trim_start_matches('/')
            ),
            None => String::new(),
        };
        let mut row = Map::new();
        row.insert("id".into(), Value::String(id));
        row.insert("name".into(), Value::String(name));
        row.insert("artist".into(), Value::String(artist));
        row.insert("album".into(), Value::String(album));
        row.insert("dur".into(), num_value(dur));
        row.insert("pic".into(), Value::String(pic));
        rows.push(Value::Object(row));
    }
    rows
}

/// `gd(params)`: the GD Studio music API, four tries, 1.5 s between them; returns the last
/// valid JSON answer (or `null`).
async fn gd(ep: &Endpoints, client: &reqwest::Client, params: &[(&str, &str)]) -> Option<Value> {
    let url = format!("{}?{}", ep.gd, form_encode(params));
    let mut last: Option<Value> = None;
    for i in 0..4 {
        if let Ok((status, text)) = fetch_text(client, &url, "Mozilla/5.0", None, 30000).await
            && (200..300).contains(&status)
            && let Ok(j) = serde_json::from_str::<Value>(&text)
        {
            let good = match &j {
                Value::Array(a) => !a.is_empty(),
                other => get(other, "url").is_some_and(truthy),
            };
            if good {
                return Some(j);
            }
            last = Some(j);
        }
        if i < 3 {
            tokio::time::sleep(Duration::from_millis(1500)).await;
        }
    }
    last
}

// ---------------------------------------------------------------------------------------------
// download(meta): fetch the whole file, verify it, store it in the cache
// ---------------------------------------------------------------------------------------------

async fn download(e: &Engine, meta: &Value) -> Result<Value, String> {
    let url_v = get(meta, "url").cloned().unwrap_or_else(undefined);
    if !truthy(&url_v) {
        return Err(pb("UNAVAILABLE", "没有可用的完整音频地址"));
    }
    let url_s = js_string(&url_v);
    let parsed = Url::parse(&url_s).map_err(|_| "TypeError: Invalid URL".to_string())?;
    let scheme = parsed.scheme().to_string();
    if scheme != "https" && scheme != "http" {
        return Err(pb("UNAVAILABLE", "没有可用的完整音频地址"));
    }
    let hdr = get(meta, "headers").filter(|v| truthy(v));
    let (ua, referer) = match hdr {
        Some(h) => (
            str_or(get(h, "User-Agent"), QQ_UA),
            get(h, "Referer").filter(|v| truthy(v)).map(js_string),
        ),
        None => (QQ_UA.to_string(), Some(QQ_REF.to_string())),
    };

    let fut = async {
        let mut req = e.client.get(&url_s).header("User-Agent", &ua);
        if let Some(r) = &referer {
            req = req.header("Referer", r);
        }
        let resp = req.send().await.map_err(|er| fetch_failed(&er))?;
        let status = resp.status().as_u16();
        if !(200..300).contains(&status) {
            return Err(pb("UPSTREAM", format!("音频文件 HTTP {status}")));
        }
        let bytes = resp.bytes().await.map_err(|er| fetch_failed(&er))?;
        Ok::<Vec<u8>, String>(bytes.to_vec())
    };
    let bytes = match tokio::time::timeout(Duration::from_millis(45000), fut).await {
        Ok(r) => r?,
        Err(_) => return Err("TimeoutError: The operation was aborted due to timeout".to_string()),
    };
    if bytes.len() > 40 * 1024 * 1024 {
        return Err(pb("SIZE", "音频文件超过 40MB 限制"));
    }
    if bytes.len() < 4096 {
        return Err(pb("INVALID_AUDIO", "上游返回空文件或错误内容"));
    }
    let token = new_token();
    let file = e.cache.join(format!("{token}.audio"));
    tokio::fs::write(&file, &bytes)
        .await
        .map_err(|er| format!("Error: {er}"))?;
    let file_s = file.to_string_lossy().into_owned();

    // `ffprobe` gives duration, audio stream and codec; two `ffmpeg` runs decode the whole file
    // and its tail. On a host without those tools (the iOS app) an installed probe hook answers
    // for both, through AVFoundation.
    let (duration, has_audio, codec, tags, decodes) = if let Some(hook) = PROBE_HOOK.get() {
        match hook(&file_s) {
            Some(o) => (
                o.duration,
                o.has_audio,
                o.codec,
                None,
                Some((o.full_decoded, o.tail_decoded)),
            ),
            None => {
                return Err(pb(
                    "INVALID_AUDIO",
                    "ffprobe 音频核验失败: 无法读取音频文件",
                ));
            }
        }
    } else {
        let probe_args: Vec<String> = [
            "-v",
            "error",
            "-show_entries",
            "format=duration:stream=codec_type,codec_name",
            "-of",
            "json",
        ]
        .iter()
        .map(|s| s.to_string())
        .chain(std::iter::once(file_s.clone()))
        .collect();
        let probe = command("ffprobe", &probe_args).await?;
        let info: Value =
            serde_json::from_str(&probe).map_err(|er| format!("SyntaxError: {er}"))?;
        let duration = get(&info, "format")
            .and_then(|f| get(f, "duration"))
            .map(js_number)
            .unwrap_or(f64::NAN);
        let streams: Vec<Value> = get(&info, "streams")
            .and_then(|s| s.as_array())
            .cloned()
            .unwrap_or_default();
        let has_audio = streams
            .iter()
            .any(|s| get(s, "codec_type").map(js_string).as_deref() == Some("audio"));
        let codec = streams
            .iter()
            .find(|s| get(s, "codec_type").map(js_string).as_deref() == Some("audio"))
            .and_then(|s| get(s, "codec_name"))
            .map(js_string)
            .unwrap_or_else(|| "undefined".to_string());
        let tags = get(&info, "format").and_then(|f| get(f, "tags")).cloned();
        (duration, has_audio, codec, tags, None)
    };
    if !has_audio || !duration.is_finite() || duration < 10.0 {
        return Err(pb("INVALID_AUDIO", "文件不是可播放歌曲"));
    }
    let expected_v = get(meta, "expectedDuration")
        .cloned()
        .unwrap_or_else(undefined);
    let exp_num = js_number(&expected_v);
    let tol = match get(meta, "durationTolerance") {
        Some(v) if truthy(v) => js_number(v),
        _ => f64::max(4.0, exp_num * 0.025),
    };
    let verify_tags = get(meta, "verifyTags").filter(|v| truthy(v));
    if !truthy(&expected_v) && verify_tags.is_none() {
        return Err(pb(
            "DURATION_MISMATCH",
            "音频时长与原曲不符，已拒绝试听或错误版本",
        ));
    }
    if truthy(&expected_v) && (duration - exp_num).abs() > tol {
        return Err(pb(
            "DURATION_MISMATCH",
            "音频时长与原曲不符，已拒绝试听或错误版本",
        ));
    }
    if let (Some(vt), Some(tags)) = (verify_tags, tags.as_ref()) {
        let tt = str_or(
            get(tags, "title")
                .filter(|v| truthy(v))
                .or_else(|| get(tags, "TITLE")),
            "",
        );
        let ta = str_or(
            get(tags, "artist")
                .filter(|v| truthy(v))
                .or_else(|| get(tags, "ARTIST")),
            "",
        );
        if !tt.is_empty() && !loose_name(&tt, &js_string(get(vt, "title").unwrap_or(&Value::Null)))
        {
            return Err(pb("INVALID_AUDIO", "音频标签与目标歌曲不符，已拒绝"));
        }
        if !ta.is_empty()
            && artist_set(&ta) != artist_set(&js_string(get(vt, "artist").unwrap_or(&Value::Null)))
        {
            return Err(pb("INVALID_AUDIO", "音频标签歌手与目标不符，已拒绝"));
        }
    }
    match decodes {
        Some((full, tail)) => {
            if !full {
                return Err(pb("INVALID_AUDIO", "ffmpeg 音频核验失败: 整文件解码失败"));
            }
            if !tail {
                return Err(pb("INVALID_AUDIO", "ffmpeg 音频核验失败: 尾段解码失败"));
            }
        }
        None => {
            let full_args: Vec<String> = [
                "-v", "error", "-xerror", "-i", &file_s, "-vn", "-f", "null", "-",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect();
            command("ffmpeg", &full_args).await?;
            let tail_args: Vec<String> = [
                "-v", "error", "-xerror", "-sseof", "-8", "-i", &file_s, "-t", "5", "-vn", "-f",
                "null", "-",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect();
            command("ffmpeg", &tail_args).await?;
        }
    }

    let mime = match codec.as_str() {
        "mp3" => "audio/mpeg",
        "flac" => "audio/flac",
        _ => "audio/mp4",
    };
    let size = bytes.len() as u64;
    if let Ok(mut media) = e.media.lock() {
        media.insert(
            token.clone(),
            Media {
                file: file_s.clone(),
                size,
                mime: mime.to_string(),
            },
        );
    }

    let name_v = get(meta, "name").cloned().unwrap_or_else(undefined);
    let artist_v = get(meta, "artist").cloned().unwrap_or_else(undefined);
    let album_v = or_empty(get(meta, "album"));
    let substituted = get(meta, "substituted").is_some_and(truthy);
    let substituted_artist = get(meta, "substitutedArtist").is_some_and(truthy);
    let ck = canon_key(&js_string(&name_v), &js_string(&artist_v));
    let mut entry = Map::new();
    entry.insert("file".into(), Value::String(file_s));
    entry.insert("size".into(), num_value(size as f64));
    entry.insert("mime".into(), Value::String(mime.to_string()));
    entry.insert("duration".into(), num_value(duration));
    if !is_undefined(&expected_v) {
        entry.insert("expectedDuration".into(), num_value(exp_num));
    }
    for (key, val) in [
        (
            "source",
            get(meta, "source").cloned().unwrap_or_else(undefined),
        ),
        ("id", get(meta, "id").cloned().unwrap_or_else(undefined)),
        ("name", name_v.clone()),
        ("artist", artist_v.clone()),
    ] {
        if !is_undefined(&val) {
            entry.insert(key.into(), val);
        }
    }
    entry.insert("album".into(), Value::String(album_v.clone()));
    entry.insert("codec".into(), Value::String(codec.clone()));
    entry.insert("substituted".into(), Value::Bool(substituted));
    entry.insert("substitutedArtist".into(), Value::Bool(substituted_artist));
    if let Ok(mut manifest) = e.manifest.lock() {
        manifest.insert(ck, Value::Object(entry));
    }
    let _ = e.save_manifest().await;

    let mut out = Map::new();
    for (key, val) in [
        (
            "source",
            get(meta, "source").cloned().unwrap_or_else(undefined),
        ),
        ("id", get(meta, "id").cloned().unwrap_or_else(undefined)),
        ("name", name_v),
        ("artist", artist_v),
    ] {
        if !is_undefined(&val) {
            out.insert(key.into(), val);
        }
    }
    out.insert("album".into(), Value::String(album_v));
    out.insert("duration".into(), num_value(duration));
    if !is_undefined(&expected_v) {
        out.insert("expectedDuration".into(), num_value(exp_num));
    }
    out.insert("size".into(), num_value(size as f64));
    out.insert("codec".into(), Value::String(codec));
    out.insert("verifiedFull".into(), Value::Bool(true));
    out.insert("fullDecoded".into(), Value::Bool(true));
    out.insert("tailDecoded".into(), Value::Bool(true));
    out.insert("url".into(), Value::String(format!("/media/{token}")));
    out.insert("substituted".into(), Value::Bool(substituted));
    if substituted_artist {
        out.insert("substitutedArtist".into(), Value::Bool(true));
    }
    Ok(Value::Object(out))
}

/// `serveFromCache(entry)`.
fn serve_from_cache(e: &Engine, entry: &Value) -> Value {
    let token = new_token();
    let file = js_string(get(entry, "file").unwrap_or(&Value::Null));
    let size = js_number(get(entry, "size").unwrap_or(&Value::Null));
    let mime = js_string(get(entry, "mime").unwrap_or(&Value::Null));
    if let Ok(mut media) = e.media.lock() {
        media.insert(
            token.clone(),
            Media {
                file,
                size: size as u64,
                mime: mime.clone(),
            },
        );
    }
    let mut out = Map::new();
    out.insert(
        "source".into(),
        Value::String(str_or(get(entry, "source"), "cache")),
    );
    out.insert("id".into(), Value::String(str_or(get(entry, "id"), "")));
    out.insert(
        "name".into(),
        get(entry, "name").cloned().unwrap_or(Value::Null),
    );
    out.insert(
        "artist".into(),
        get(entry, "artist").cloned().unwrap_or(Value::Null),
    );
    out.insert(
        "album".into(),
        Value::String(str_or(get(entry, "album"), "")),
    );
    out.insert(
        "duration".into(),
        num_value(js_number(get(entry, "duration").unwrap_or(&Value::Null))),
    );
    if let Some(v) = get(entry, "expectedDuration")
        && !is_undefined(v)
    {
        out.insert("expectedDuration".into(), num_value(js_number(v)));
    }
    out.insert("size".into(), num_value(size));
    out.insert(
        "codec".into(),
        Value::String(str_or(get(entry, "codec"), "mp3")),
    );
    out.insert("verifiedFull".into(), Value::Bool(true));
    out.insert("fullDecoded".into(), Value::Bool(true));
    out.insert("tailDecoded".into(), Value::Bool(true));
    out.insert("url".into(), Value::String(format!("/media/{token}")));
    out.insert(
        "substituted".into(),
        Value::Bool(get(entry, "substituted").is_some_and(truthy)),
    );
    if get(entry, "substitutedArtist").is_some_and(truthy) {
        out.insert("substitutedArtist".into(), Value::Bool(true));
    }
    out.insert("cached".into(), Value::Bool(true));
    Value::Object(out)
}

// ---------------------------------------------------------------------------------------------
// Cross-source fallbacks
// ---------------------------------------------------------------------------------------------

#[rustfmt::skip]
fn dur_of(row: &Value) -> f64 { js_number(get(row, "dur").unwrap_or(&Value::Null)) }

/// `durationHint(name, artist)`: the longest matching Kuwo candidate's duration, else 0.
async fn duration_hint(ep: &Endpoints, client: &reqwest::Client, name: &str, artist: &str) -> f64 {
    let rows = kuwo_search_impl(
        ep,
        client,
        &Value::String(name.to_string()),
        &Value::String(artist.to_string()),
        None,
        None,
    )
    .await;
    let first_tok = artist_set(artist)
        .split('|')
        .find(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or_default();
    let mut cand: Vec<&Value> = rows
        .iter()
        .filter(|r| {
            let rname = js_string(get(r, "name").unwrap_or(&Value::Null));
            let rartist = js_string(get(r, "artist").unwrap_or(&Value::Null));
            truthy(&num_value(dur_of(r)))
                && !kuwo_bad(&rname)
                && loose_name(&rname, name)
                && (first_tok.is_empty() || artist_set(&rartist).split('|').any(|t| t == first_tok))
        })
        .collect();
    if cand.is_empty() {
        return 0.0;
    }
    cand.sort_by(|a, b| {
        dur_of(b)
            .partial_cmp(&dur_of(a))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    dur_of(cand[0])
}

fn meting_search_url(ep: &Endpoints, server: &str, query: &str) -> String {
    format!(
        "{}?{}",
        ep.meting_hosts[0],
        form_encode(&[
            ("server", server),
            ("type", "search"),
            ("id", query),
            ("limit", "8"),
            ("page", "1")
        ])
    )
}

fn meting_url(base: &str, id: &str) -> String {
    format!(
        "{}?{}",
        base,
        form_encode(&[("server", "netease"), ("type", "url"), ("id", id)])
    )
}

/// `alternative(meta, input)`: netease exact match → QQ/Kugou → JOOX → Kuwo.
async fn alternative(
    ep: &Endpoints,
    e: &Engine,
    meta: &Value,
    input: &Value,
) -> Result<Option<Value>, String> {
    let Some(name_v) = get(meta, "name")
        .filter(|v| truthy(v))
        .cloned()
        .or_else(|| get(input, "name").filter(|v| truthy(v)).cloned())
    else {
        return Ok(None);
    };
    let Some(artist_v) = get(meta, "artist")
        .filter(|v| truthy(v))
        .cloned()
        .or_else(|| get(input, "artist").filter(|v| truthy(v)).cloned())
    else {
        return Ok(None);
    };
    let exp_v = get(meta, "expectedDuration")
        .cloned()
        .unwrap_or_else(undefined);
    if !truthy(&exp_v) {
        return Ok(None);
    }
    let name = js_string(&name_v);
    let artist = js_string(&artist_v);
    let exp = js_number(&exp_v);
    let query = format!("{name} {artist}");

    // 1. NetEase search (direct API, then the Meting mirror).
    let mut candidates: Vec<(String, Value, Value)> = Vec::new();
    if let Ok(d) = json_get(
        &e.client,
        &format!(
            "{}?{}",
            ep.netease_search,
            form_encode(&[("s", &query), ("type", "1"), ("limit", "8")])
        ),
    )
    .await
        && let Some(songs) = get(&d, "result")
            .and_then(|r| get(r, "songs"))
            .and_then(|s| s.as_array())
    {
        for t in songs {
            let id = js_string(get(t, "id").unwrap_or(&Value::Null));
            let artist_s = match get(t, "artists").and_then(|a| a.as_array()) {
                Some(list) => list
                    .iter()
                    .map(|a| {
                        get(a, "name")
                            .map(js_string)
                            .unwrap_or_else(|| "undefined".to_string())
                    })
                    .collect::<Vec<_>>()
                    .join("/"),
                None => String::new(),
            };
            candidates.push((
                id,
                get(t, "name").cloned().unwrap_or_else(undefined),
                Value::String(artist_s),
            ));
        }
    }
    if candidates.is_empty()
        && let Ok(Value::Array(rows)) =
            json_get(&e.client, &meting_search_url(ep, "netease", &query)).await
    {
        for t in rows {
            let url_s = js_string(get(&t, "url").unwrap_or(&Value::Null));
            let id = get(&t, "id")
                .filter(|v| truthy(v))
                .map(js_string)
                .or_else(|| {
                    Url::parse(&url_s).ok().and_then(|u| {
                        u.query_pairs()
                            .find(|(k, _)| k == "id")
                            .map(|(_, v)| v.into_owned())
                    })
                });
            if let Some(id) = id {
                candidates.push((
                    id,
                    get(&t, "name").cloned().unwrap_or_else(undefined),
                    get(&t, "artist").cloned().unwrap_or_else(undefined),
                ));
            }
        }
    }
    for (cid, cname, cartist) in &candidates {
        if normalize_str(&js_string(cname)) != normalize_str(&name)
            || artist_set(&js_string(cartist)) != artist_set(&artist)
        {
            continue;
        }
        for host in &ep.meting_hosts {
            let mut m = Map::new();
            m.insert("source".into(), Value::String("netease".into()));
            m.insert("id".into(), Value::String(cid.clone()));
            m.insert("name".into(), cname.clone());
            m.insert("artist".into(), cartist.clone());
            m.insert("url".into(), Value::String(meting_url(host, cid)));
            m.insert("expectedDuration".into(), num_value(exp));
            m.insert("substituted".into(), Value::Bool(true));
            if let Ok(v) = download(e, &Value::Object(m)).await {
                return Ok(Some(v));
            }
        }
    }

    // 2. QQ and Kugou through the Meting search, resolved with their official APIs.
    let meta_source = js_string(get(meta, "source").unwrap_or(&Value::Null));
    for source in ["tencent", "kugou"] {
        if source == meta_source {
            continue;
        }
        let rows: Vec<Value> =
            match json_get(&e.client, &meting_search_url(ep, source, &query)).await {
                Ok(Value::Array(a)) => a,
                _ => Vec::new(),
            };
        for row in &rows {
            let rname = js_string(get(row, "name").unwrap_or(&Value::Null));
            let rartist = js_string(get(row, "artist").unwrap_or(&Value::Null));
            if normalize_str(&rname) != normalize_str(&name)
                || artist_set(&rartist) != artist_set(&artist)
            {
                continue;
            }
            let row_url = js_string(get(row, "url").unwrap_or(&Value::Null));
            let id = get(row, "id")
                .filter(|v| truthy(v))
                .map(js_string)
                .or_else(|| {
                    Url::parse(&row_url).ok().and_then(|u| {
                        u.query_pairs()
                            .find(|(k, _)| k == "id")
                            .map(|(_, v)| v.into_owned())
                    })
                });
            let Some(id) = id else {
                continue;
            };
            let Ok(candidate) = official_impl(
                ep,
                e,
                &Value::String(source.to_string()),
                &Value::String(id),
            )
            .await
            else {
                continue;
            };
            if truthy(get(&candidate, "unavailable").unwrap_or(&Value::Null)) {
                continue;
            }
            if normalize_str(&js_string(get(&candidate, "name").unwrap_or(&Value::Null)))
                != normalize_str(&name)
            {
                continue;
            }
            if artist_set(&js_string(
                get(&candidate, "artist").unwrap_or(&Value::Null),
            )) != artist_set(&artist)
            {
                continue;
            }
            let cexp = js_number(get(&candidate, "expectedDuration").unwrap_or(&Value::Null));
            if (cexp - exp).abs() > f64::max(4.0, exp * 0.025) {
                continue;
            }
            let mut m = candidate.as_object().cloned().unwrap_or_default();
            m.insert("expectedDuration".into(), num_value(exp));
            m.insert("substituted".into(), Value::Bool(true));
            if let Ok(v) = download(e, &Value::Object(m)).await {
                return Ok(Some(v));
            }
        }
    }

    // 3. JOOX through GD Studio.
    let in_tok: Vec<String> = artist_set(&artist)
        .split('|')
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect();
    if !in_tok.is_empty()
        && let Some(Value::Array(list)) = gd(
            ep,
            &e.client,
            &[
                ("types", "search"),
                ("source", "joox"),
                ("name", &query),
                ("count", "30"),
                ("pages", "1"),
            ],
        )
        .await
    {
        let cand: Vec<&Value> = list
            .iter()
            .filter(|r| {
                let rname = js_string(get(r, "name").unwrap_or(&Value::Null));
                if !get(r, "id").is_some_and(truthy) || !loose_name(&rname, &name) {
                    return false;
                }
                let rartist = match get(r, "artist").and_then(|a| a.as_array()) {
                    Some(a) => a
                        .iter()
                        .map(|x| {
                            if x.is_null() || is_undefined(x) {
                                String::new()
                            } else {
                                js_string(x)
                            }
                        })
                        .collect::<Vec<_>>()
                        .join("/"),
                    None => String::new(),
                };
                let rt: Vec<String> = artist_set(&rartist).split('|').map(String::from).collect();
                if !in_tok.iter().all(|t| rt.contains(t)) {
                    return false;
                }
                !joox_bad(&rname)
            })
            .collect();
        for row in cand.iter().take(3) {
            let rid = js_string(get(row, "id").unwrap_or(&Value::Null));
            for br in ["320", "128"] {
                let Some(u) = gd(
                    ep,
                    &e.client,
                    &[
                        ("types", "url"),
                        ("source", "joox"),
                        ("id", &rid),
                        ("br", br),
                    ],
                )
                .await
                else {
                    continue;
                };
                let Some(uurl) = get(&u, "url").filter(|v| truthy(v)).map(js_string) else {
                    continue;
                };
                let rartist = match get(row, "artist").and_then(|a| a.as_array()) {
                    Some(a) => a
                        .iter()
                        .map(|x| {
                            if x.is_null() {
                                String::new()
                            } else {
                                js_string(x)
                            }
                        })
                        .collect::<Vec<_>>()
                        .join("/"),
                    None => String::new(),
                };
                let mut m = Map::new();
                m.insert("source".into(), Value::String("joox".into()));
                m.insert("id".into(), Value::String(rid.clone()));
                m.insert(
                    "name".into(),
                    get(row, "name").cloned().unwrap_or(Value::Null),
                );
                m.insert("artist".into(), Value::String(rartist));
                m.insert("album".into(), Value::String(str_or(get(row, "album"), "")));
                m.insert("url".into(), Value::String(uurl));
                m.insert(
                    "headers".into(),
                    json!({"User-Agent": "Mozilla/5.0", "Referer": "https://www.joox.com/"}),
                );
                m.insert("expectedDuration".into(), num_value(exp));
                m.insert(
                    "durationTolerance".into(),
                    num_value(f64::max(10.0, exp * 0.05)),
                );
                m.insert(
                    "verifyTags".into(),
                    json!({"title": name, "artist": artist}),
                );
                m.insert("substituted".into(), Value::Bool(true));
                if let Ok(v) = download(e, &Value::Object(m)).await {
                    return Ok(Some(v));
                }
                break;
            }
        }
    }

    // 4. Kuwo: the DES `convert_url2` fallback.
    let rows = kuwo_search_impl(
        ep,
        &e.client,
        &Value::String(name.clone()),
        &Value::String(artist.clone()),
        None,
        None,
    )
    .await;
    let exp0 = {
        let n = exp;
        if truthy(&num_value(n)) { n } else { 0.0 }
    };
    let ktol = if exp0 != 0.0 {
        f64::max(8.0, exp0 * 0.05)
    } else {
        0.0
    };
    let first_tok = artist_set(&artist)
        .split('|')
        .find(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or_default();
    let mut cand: Vec<&Value> = rows
        .iter()
        .filter(|r| {
            let rname = js_string(get(r, "name").unwrap_or(&Value::Null));
            if !get(r, "id").is_some_and(truthy) || kuwo_bad(&rname) || !loose_name(&rname, &name) {
                return false;
            }
            let rartist = js_string(get(r, "artist").unwrap_or(&Value::Null));
            if !first_tok.is_empty() && !artist_set(&rartist).split('|').any(|t| t == first_tok) {
                return false;
            }
            let rdur = dur_of(r);
            exp0 == 0.0 || (rdur != 0.0 && (rdur - exp0).abs() <= ktol)
        })
        .collect();
    cand.sort_by(|a, b| {
        let da = dur_of(a);
        let db = dur_of(b);
        if exp0 != 0.0 {
            (da - exp0)
                .abs()
                .partial_cmp(&(db - exp0).abs())
                .unwrap_or(std::cmp::Ordering::Equal)
        } else {
            db.partial_cmp(&da).unwrap_or(std::cmp::Ordering::Equal)
        }
    });
    for row in cand.iter().take(3) {
        let rid = js_string(get(row, "id").unwrap_or(&Value::Null));
        let Some(u) = kuwo_url(ep, &e.client, &rid).await else {
            continue;
        };
        let rdur = dur_of(row);
        let mut m = Map::new();
        m.insert("source".into(), Value::String("kuwo".into()));
        m.insert("id".into(), Value::String(rid));
        m.insert(
            "name".into(),
            get(row, "name").cloned().unwrap_or(Value::Null),
        );
        m.insert(
            "artist".into(),
            get(row, "artist").cloned().unwrap_or(Value::Null),
        );
        m.insert("album".into(), Value::String(String::new()));
        m.insert("url".into(), Value::String(u));
        m.insert("headers".into(), json!({"User-Agent": KUWO_UA}));
        m.insert(
            "expectedDuration".into(),
            num_value(if exp0 != 0.0 { exp0 } else { rdur }),
        );
        m.insert(
            "durationTolerance".into(),
            num_value(if ktol != 0.0 { ktol } else { 8.0 }),
        );
        m.insert("substituted".into(), Value::Bool(true));
        if let Ok(v) = download(e, &Value::Object(m)).await {
            return Ok(Some(v));
        }
    }

    // 5. Last resort: the requested track is gone at its source (e.g. a taken-down cover upload),
    //    and no same-name/same-artist copy exists anywhere. Some uploads carry the original
    //    singer in brackets in the title, like `迟来的情话 (抖音完整版) (张家旺)` uploaded by `奶酒`.
    //    Treat such a bracket group as an artist hint: look for the same title (brackets folded)
    //    by that singer whose duration matches the requested track, and flag the substitute as a
    //    different artist so the page can label it truthfully.
    let base = title_without_groups(&name);
    if !base.is_empty() && base != name && exp0 != 0.0 {
        let requested = artist_set(&artist);
        for hint in bracket_groups(&name) {
            let hint_set = artist_set(&hint);
            if hint_set.is_empty() || hint_set == requested {
                continue;
            }
            let hint_tok = hint_set.split('|').next().unwrap_or("").to_string();
            let rows = kuwo_search_impl(
                ep,
                &e.client,
                &Value::String(base.clone()),
                &Value::String(hint.clone()),
                None,
                None,
            )
            .await;
            let mut cand: Vec<&Value> = rows
                .iter()
                .filter(|r| {
                    let rname = js_string(get(r, "name").unwrap_or(&Value::Null));
                    if !get(r, "id").is_some_and(truthy)
                        || kuwo_bad(&rname)
                        || !loose_name(&rname, &base)
                    {
                        return false;
                    }
                    let rartist = js_string(get(r, "artist").unwrap_or(&Value::Null));
                    if !artist_set(&rartist).split('|').any(|t| t == hint_tok) {
                        return false;
                    }
                    let rdur = dur_of(r);
                    rdur != 0.0 && (rdur - exp0).abs() <= ktol
                })
                .collect();
            cand.sort_by(|a, b| {
                (dur_of(a) - exp0)
                    .abs()
                    .partial_cmp(&(dur_of(b) - exp0).abs())
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
            for row in cand.iter().take(3) {
                let rid = js_string(get(row, "id").unwrap_or(&Value::Null));
                let Some(u) = kuwo_url(ep, &e.client, &rid).await else {
                    continue;
                };
                let mut m = Map::new();
                m.insert("source".into(), Value::String("kuwo".into()));
                m.insert("id".into(), Value::String(rid));
                m.insert(
                    "name".into(),
                    get(row, "name").cloned().unwrap_or(Value::Null),
                );
                m.insert(
                    "artist".into(),
                    get(row, "artist").cloned().unwrap_or(Value::Null),
                );
                m.insert("album".into(), Value::String(String::new()));
                m.insert("url".into(), Value::String(u));
                m.insert("headers".into(), json!({"User-Agent": KUWO_UA}));
                m.insert("expectedDuration".into(), num_value(exp0));
                m.insert("durationTolerance".into(), num_value(ktol));
                m.insert("substituted".into(), Value::Bool(true));
                m.insert("substitutedArtist".into(), Value::Bool(true));
                if let Ok(v) = download(e, &Value::Object(m)).await {
                    return Ok(Some(v));
                }
            }
        }
    }
    Ok(None)
}

// ---------------------------------------------------------------------------------------------
// resolve(input) and getMedia(token)
// ---------------------------------------------------------------------------------------------

async fn resolve_with(ep: &Endpoints, e: &Arc<Engine>, input: &Value) -> Result<Value, String> {
    if input.is_null() || is_undefined(input) {
        return Err(
            "TypeError: Cannot destructure property 'source' of 'input' as it is null.".to_string(),
        );
    }
    let source = get(input, "source").cloned().unwrap_or_else(undefined);
    let id = get(input, "id").cloned().unwrap_or_else(undefined);
    let key = format!("{}:{}", js_string(&source), js_string(&id));
    let name_v = get(input, "name").cloned().unwrap_or_else(undefined);
    let artist_v = get(input, "artist").cloned().unwrap_or_else(undefined);
    let has_na = truthy(&name_v) && truthy(&artist_v);
    let ck = if has_na {
        canon_key(&js_string(&name_v), &js_string(&artist_v))
    } else {
        String::new()
    };

    if !ck.is_empty()
        && let Some(entry) = e.manifest.lock().ok().and_then(|m| m.get(&ck).cloned())
        && get(&entry, "file").is_some_and(truthy)
    {
        let file = js_string(get(&entry, "file").unwrap_or(&Value::Null));
        if tokio::fs::metadata(&file).await.is_ok() {
            return Ok(serve_from_cache(e, &entry));
        }
    }
    {
        let results = e.results.lock().await;
        if let Some(v) = results.get(&key) {
            return Ok(v.clone());
        }
    }

    // Join an in-flight resolve of the same key, or become the one running it.
    let existing = {
        let mut pending = e.pending.lock().await;
        if let Some(tx) = pending.get(&key) {
            Some(tx.subscribe())
        } else {
            let (tx, _rx) = watch::channel(None::<Outcome>);
            pending.insert(key.clone(), Arc::new(tx));
            None
        }
    };
    if let Some(mut rx) = existing {
        if let Ok(guard) = rx
            .wait_for(|v: &Option<Result<Value, String>>| v.is_some())
            .await
            && let Some(outcome) = guard.as_ref()
        {
            return outcome.clone();
        }
        return Err(pb("UNAVAILABLE", "未找到可用音源"));
    }

    let tx = e.pending.lock().await.get(&key).cloned();
    let ep = ep.clone();
    let input = input.clone();
    let engine = e.clone();
    let key2 = key.clone();
    let task = tokio::spawn(async move {
        let outcome = resolve_task(&ep, &engine, &input, &key2).await;
        if let Some(tx) = tx {
            tx.send_replace(Some(outcome.clone()));
        }
        engine.pending.lock().await.remove(&key2);
        outcome
    });
    match task.await {
        Ok(outcome) => outcome,
        Err(err) => Err(format!("Error: {err}")),
    }
}

/// The async IIFE of `resolve`: official source first, then the cross-source fallbacks.
async fn resolve_task(
    ep: &Endpoints,
    e: &Engine,
    input: &Value,
    key: &str,
) -> Result<Value, String> {
    let source = get(input, "source").cloned().unwrap_or_else(undefined);
    let id = get(input, "id").cloned().unwrap_or_else(undefined);
    let name_v = get(input, "name").cloned().unwrap_or_else(undefined);
    let artist_v = get(input, "artist").cloned().unwrap_or_else(undefined);
    let has_na = truthy(&name_v) && truthy(&artist_v);
    let name_s = js_string(&name_v);
    let artist_s = js_string(&artist_v);
    let client = &e.client;

    let mut meta: Map<String, Value>;
    let mut failure: Option<String> = None;
    match official_impl(ep, e, &source, &id).await {
        Ok(m) => meta = m.as_object().cloned().unwrap_or_default(),
        Err(err) => {
            let hint = if has_na {
                duration_hint(ep, client, &name_s, &artist_s).await
            } else {
                0.0
            };
            let reason: String = slice_utf16(&error_message(&err), 80);
            meta = Map::new();
            meta.insert("source".into(), source.clone());
            meta.insert("id".into(), id.clone());
            meta.insert("name".into(), Value::String(or_empty(Some(&name_v))));
            meta.insert("artist".into(), Value::String(or_empty(Some(&artist_v))));
            meta.insert("album".into(), Value::String(String::new()));
            meta.insert("expectedDuration".into(), num_value(hint));
            meta.insert("urls".into(), Value::Array(Vec::new()));
            meta.insert("unavailable".into(), Value::Bool(true));
            meta.insert("reason".into(), Value::String(reason));
            failure = Some(err);
        }
    }
    if has_na {
        let hint = duration_hint(ep, client, &name_s, &artist_s).await;
        if hint != 0.0 {
            let cur = meta
                .get("expectedDuration")
                .cloned()
                .unwrap_or_else(undefined);
            // Replace the official duration only when it is missing or is clearly a preview
            // clip (under 60 s with a much longer candidate). A longer extended/remixed upload
            // must not override a plausible official duration: `时光背面的我` is 181 s officially
            // while Kuwo also lists a 352 s Bon Entertainment version.
            let cur_n = js_number(&cur);
            let short_preview = truthy(&cur) && cur_n < 60.0 && hint > cur_n * 1.5;
            if !truthy(&cur) || short_preview {
                meta.insert("expectedDuration".into(), num_value(hint));
            }
        }
    }
    let unavailable = meta.get("unavailable").is_some_and(truthy);
    if !unavailable {
        let urls: Vec<Value> = match meta.get("urls") {
            Some(Value::Array(a)) => a.clone(),
            _ => vec![meta.get("url").cloned().unwrap_or(Value::Null)],
        };
        for url in urls {
            let mut m = meta.clone();
            m.insert("url".into(), url);
            match download(e, &Value::Object(m)).await {
                Ok(v) => {
                    e.results.lock().await.insert(key.to_string(), v.clone());
                    return Ok(v);
                }
                Err(er) => failure = Some(er),
            }
        }
    }
    let alt = alternative(ep, e, &Value::Object(meta.clone()), input)
        .await
        .unwrap_or(None);
    if let Some(v) = alt {
        e.results.lock().await.insert(key.to_string(), v.clone());
        return Ok(v);
    }
    if let Some(f) = failure {
        return Err(f);
    }
    let reason = str_or(meta.get("reason"), "未找到可用音源");
    Err(pb(
        "RIGHTS_REQUIRED",
        format!("{reason}；未找到歌手、曲名和时长一致的免费完整音源"),
    ))
}

/// JavaScript `.slice(0, n)` on UTF-16 code units.
fn slice_utf16(s: &str, n: usize) -> String {
    let units: Vec<u16> = s.encode_utf16().take(n).collect();
    String::from_utf16_lossy(&units)
}

fn get_media_with(e: &Engine, token: &Value) -> Value {
    let t = js_string(token);
    let valid = t.len() == 36 && t.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    if !valid {
        // The original: `/^[a-f0-9]{36}$/.test(token) ? media.get(token) : null`.
        return Value::Null;
    }
    let found = e
        .media
        .lock()
        .ok()
        .and_then(|m| m.get(&t).map(|x| (x.file.clone(), x.size, x.mime.clone())));
    match found {
        Some((file, size, mime)) => {
            let mut m = Map::new();
            m.insert("file".into(), Value::String(file));
            m.insert("size".into(), num_value(size as f64));
            m.insert("mime".into(), Value::String(mime));
            Value::Object(m)
        }
        None => undefined(),
    }
}

// ---------------------------------------------------------------------------------------------
// Kuwo `convert_url2` encryption (the original imports `encryptQuery` from `kwDES.mjs`, ported and
// gated in `rust/kwdes-rs`). This crate carries the encrypt path for a UTF-8 query string: a napi
// cdylib that links another napi crate re-exports that crate's `#[napi]` symbols, and the two
// `rustAnythingWireInit` exports collide, so the dependency is not linked.
// ---------------------------------------------------------------------------------------------

mod kwdes {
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

    fn base64(data: &[u8]) -> String {
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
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

    /// `encryptQuery(query)`: UTF-8 bytes of the query, one DES block per 8 bytes plus the padded
    /// tail block (mode 0 always appends it), base64.
    pub fn encrypt_query(query: &str) -> String {
        let msg = query.as_bytes();
        let mut l: Long = 0;
        for (i, &b) in SECRET_KEY.iter().enumerate() {
            l |= Long::from(b) << (i * 8);
        }
        let mut arr_long1: [Long; 16] = [0; 16];
        sub_keys(l, &mut arr_long1, 0);
        let j = msg.len() / 8;
        let mut arr_long2: Vec<Long> = vec![0; j];
        for (m, slot) in arr_long2.iter_mut().enumerate() {
            for n in 0..8 {
                *slot |= Long::from(msg[n + m * 8]) << (n * 8);
            }
        }
        let mut arr_long3: Vec<Long> = vec![0; j + 1];
        for (i1, block) in arr_long2.iter().enumerate() {
            arr_long3[i1] = des64(&arr_long1, *block);
        }
        let tail = &msg[j * 8..];
        let mut l2: Long = 0;
        for (i1, &b) in tail.iter().enumerate() {
            l2 |= Long::from(b) << (i1 * 8);
        }
        arr_long3[j] = des64(&arr_long1, l2);
        let mut out = Vec::with_capacity(8 * arr_long3.len());
        for l3 in arr_long3 {
            for i6 in 0..8 {
                out.push(((l3 >> (i6 * 8)) & 255) as u8);
            }
        }
        base64(&out)
    }

    // ---------------------------------------------------------------------------------------------
    // Tables (copied from kwDES.mjs)
    // ---------------------------------------------------------------------------------------------

    const SECRET_KEY: &[u8; 8] = b"ylzsxkwm";

    #[rustfmt::skip]
    const ARRAY_E: [i32; 64] = [31, 0, 1, 2, 3, 4, -1, -1, 3, 4, 5, 6, 7, 8, -1, -1, 7, 8, 9, 10, 11, 12, -1, -1, 11, 12, 13, 14, 15, 16, -1, -1, 15, 16, 17, 18, 19, 20, -1, -1, 19, 20, 21, 22, 23, 24, -1, -1, 23, 24, 25, 26, 27, 28, -1, -1, 27, 28, 29, 30, 31, 30, -1, -1];
    #[rustfmt::skip]
    const ARRAY_IP: [i32; 64] = [57, 49, 41, 33, 25, 17, 9, 1, 59, 51, 43, 35, 27, 19, 11, 3, 61, 53, 45, 37, 29, 21, 13, 5, 63, 55, 47, 39, 31, 23, 15, 7, 56, 48, 40, 32, 24, 16, 8, 0, 58, 50, 42, 34, 26, 18, 10, 2, 60, 52, 44, 36, 28, 20, 12, 4, 62, 54, 46, 38, 30, 22, 14, 6];
    #[rustfmt::skip]
    const ARRAY_IP_1: [i32; 64] = [39, 7, 47, 15, 55, 23, 63, 31, 38, 6, 46, 14, 54, 22, 62, 30, 37, 5, 45, 13, 53, 21, 61, 29, 36, 4, 44, 12, 52, 20, 60, 28, 35, 3, 43, 11, 51, 19, 59, 27, 34, 2, 42, 10, 50, 18, 58, 26, 33, 1, 41, 9, 49, 17, 57, 25, 32, 0, 40, 8, 48, 16, 56, 24];
    #[rustfmt::skip]
    const ARRAY_P: [i32; 32] = [15, 6, 19, 20, 28, 11, 27, 16, 0, 14, 22, 25, 4, 17, 30, 9, 1, 7, 23, 13, 31, 26, 2, 8, 18, 12, 29, 5, 21, 10, 3, 24];
    #[rustfmt::skip]
    const ARRAY_PC_1: [i32; 56] = [56, 48, 40, 32, 24, 16, 8, 0, 57, 49, 41, 33, 25, 17, 9, 1, 58, 50, 42, 34, 26, 18, 10, 2, 59, 51, 43, 35, 62, 54, 46, 38, 30, 22, 14, 6, 61, 53, 45, 37, 29, 21, 13, 5, 60, 52, 44, 36, 28, 20, 12, 4, 27, 19, 11, 3];
    #[rustfmt::skip]
    const ARRAY_PC_2: [i32; 64] = [13, 16, 10, 23, 0, 4, -1, -1, 2, 27, 14, 5, 20, 9, -1, -1, 22, 18, 11, 3, 25, 7, -1, -1, 15, 6, 26, 19, 12, 1, -1, -1, 40, 51, 30, 36, 46, 54, -1, -1, 29, 39, 50, 44, 32, 47, -1, -1, 43, 48, 38, 55, 33, 52, -1, -1, 45, 41, 49, 35, 28, 31, -1, -1];
    #[rustfmt::skip]
    const ARRAY_LS: [i32; 16] = [1, 1, 2, 2, 2, 2, 2, 2, 1, 2, 2, 2, 2, 2, 2, 1];
    #[rustfmt::skip]
    const ARRAY_LS_MASK: [i128; 3] = [0, 0x100001, 0x300003];

    #[rustfmt::skip]
    const MATRIX_NS_BOX: [[u8; 64]; 8] = [
        [14, 4, 3, 15, 2, 13, 5, 3, 13, 14, 6, 9, 11, 2, 0, 5, 4, 1, 10, 12, 15, 6, 9, 10, 1, 8, 12, 7, 8, 11, 7, 0, 0, 15, 10, 5, 14, 4, 9, 10, 7, 8, 12, 3, 13, 1, 3, 6, 15, 12, 6, 11, 2, 9, 5, 0, 4, 2, 11, 14, 1, 7, 8, 13],
        [15, 0, 9, 5, 6, 10, 12, 9, 8, 7, 2, 12, 3, 13, 5, 2, 1, 14, 7, 8, 11, 4, 0, 3, 14, 11, 13, 6, 4, 1, 10, 15, 3, 13, 12, 11, 15, 3, 6, 0, 4, 10, 1, 7, 8, 4, 11, 14, 13, 8, 0, 6, 2, 15, 9, 5, 7, 1, 10, 12, 14, 2, 5, 9],
        [10, 13, 1, 11, 6, 8, 11, 5, 9, 4, 12, 2, 15, 3, 2, 14, 0, 6, 13, 1, 3, 15, 4, 10, 14, 9, 7, 12, 5, 0, 8, 7, 13, 1, 2, 4, 3, 6, 12, 11, 0, 13, 5, 14, 6, 8, 15, 2, 7, 10, 8, 15, 4, 9, 11, 5, 9, 0, 14, 3, 10, 7, 1, 12],
        [7, 10, 1, 15, 0, 12, 11, 5, 14, 9, 8, 3, 9, 7, 4, 8, 13, 6, 2, 1, 6, 11, 12, 2, 3, 0, 5, 14, 10, 13, 15, 4, 13, 3, 4, 9, 6, 10, 1, 12, 11, 0, 2, 5, 0, 13, 14, 2, 8, 15, 7, 4, 15, 1, 10, 7, 5, 6, 12, 11, 3, 8, 9, 14],
        [2, 4, 8, 15, 7, 10, 13, 6, 4, 1, 3, 12, 11, 7, 14, 0, 12, 2, 5, 9, 10, 13, 0, 3, 1, 11, 15, 5, 6, 8, 9, 14, 14, 11, 5, 6, 4, 1, 3, 10, 2, 12, 15, 0, 13, 2, 8, 5, 11, 8, 0, 15, 7, 14, 9, 4, 12, 7, 10, 9, 1, 13, 6, 3],
        [12, 9, 0, 7, 9, 2, 14, 1, 10, 15, 3, 4, 6, 12, 5, 11, 1, 14, 13, 0, 2, 8, 7, 13, 15, 5, 4, 10, 8, 3, 11, 6, 10, 4, 6, 11, 7, 9, 0, 6, 4, 2, 13, 1, 9, 15, 3, 8, 15, 3, 1, 14, 12, 5, 11, 0, 2, 12, 14, 7, 5, 10, 8, 13],
        [4, 1, 3, 10, 15, 12, 5, 0, 2, 11, 9, 6, 8, 7, 6, 9, 11, 4, 12, 15, 0, 3, 10, 5, 14, 13, 7, 8, 13, 14, 1, 2, 13, 6, 14, 9, 4, 1, 2, 14, 11, 13, 5, 0, 1, 10, 8, 3, 0, 11, 3, 5, 9, 4, 15, 2, 7, 8, 12, 15, 10, 7, 6, 12],
        [13, 7, 10, 0, 6, 9, 5, 15, 8, 4, 3, 10, 11, 14, 12, 5, 2, 11, 9, 6, 15, 12, 0, 3, 4, 1, 14, 13, 1, 2, 7, 8, 1, 2, 12, 15, 10, 4, 0, 3, 13, 14, 6, 9, 7, 8, 9, 6, 15, 1, 5, 12, 3, 10, 14, 5, 8, 7, 11, 0, 4, 13, 2, 11],
    ];
}

// ---------------------------------------------------------------------------------------------
// Exported functions of playback.mjs
// ---------------------------------------------------------------------------------------------

/// Port of `official` (`playback.mjs:13`).
pub async fn official(source: Value, id: Value) -> Result<Value, String> {
    let e = engine()?.clone();
    official_impl(&Endpoints::default(), &e, &source, &id).await
}

/// Port of `kuwoLyric` (`playback.mjs:55`).
pub async fn kuwo_lyric(id: Value) -> Result<Value, String> {
    let e = engine()?;
    Ok(Value::String(
        kuwo_lyric_impl(&Endpoints::default(), &e.client, &id).await?,
    ))
}

/// Port of `kuwoSearch` (`playback.mjs:117`).
pub async fn kuwo_search(
    name: Value,
    artist: Value,
    pagesize: Option<f64>,
    pn: Option<f64>,
) -> Result<Value, String> {
    let e = engine()?;
    Ok(Value::Array(
        kuwo_search_impl(
            &Endpoints::default(),
            &e.client,
            &name,
            &artist,
            pagesize,
            pn,
        )
        .await,
    ))
}

/// Port of `resolve` (`playback.mjs:233`).
pub async fn resolve(input: Value) -> Result<Value, String> {
    let e = engine()?.clone();
    resolve_with(&Endpoints::default(), &e, &input).await
}

/// Port of `getMedia` (`playback.mjs:263`).
pub fn get_media(token: Value) -> Result<Value, String> {
    let e = engine()?;
    Ok(get_media_with(e, &token))
}

// The characterization tests and the mock-upstream tests live in `tests/` (as a child module
// with `#[path]`, so they keep access to the private helpers; an integration test in its own
// crate could only reach the exported functions).
#[cfg(test)]
#[path = "../tests/unit/port_tests.rs"]
mod tests;
