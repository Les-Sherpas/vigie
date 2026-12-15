//! `JSON.stringify(v, null, 2)` byte for byte, and Python's `repr()` of a str.
//!
//! `serde_json::Value` holds what a TS `Json` holds: integers stay `u64`/`i64` (printed as their exact digits, where a
//! TS number above 2^53 would already have been rounded), floats are `f64` spelled as JS `Number#toString` spells
//! them. `Value` cannot hold NaN or ±Infinity, which `JSON.stringify` prints as `null`.

use std::fmt::Write as _;
use std::io::Write as _;

use serde_json::{Map, Value};

/// `json.dumps(value, indent=2, ensure_ascii=False)`, as TS prints it: `JSON.stringify(value, null, 2)`.
pub fn dumps(value: &Value) -> String {
    let mut out = String::new();
    write_value(&mut out, value, 0);
    out
}

/// One line on stdout. A closed stdout (a reader that went away) is not an error worth crashing on.
pub fn print_line(text: &str) {
    let mut stdout = std::io::stdout().lock();
    let _ = writeln!(stdout, "{text}").and_then(|()| stdout.flush());
}

/// Python's `repr()` of a str, as error messages quote names and keys.
pub fn repr(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::with_capacity(text.len() + 2);
    out.push(quote);
    for ch in text.chars() {
        match ch {
            _ if ch == quote => {
                out.push('\\');
                out.push(ch);
            }
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{0}'..='\u{1f}' | '\u{7f}' => {
                let _ = write!(out, "\\x{:02x}", u32::from(ch));
            }
            _ => out.push(ch),
        }
    }
    out.push(quote);
    out
}

/// `JSON.stringify` of one string: `"` and `\` escaped, `\b \f \n \r \t` by name, every other code point below
/// 0x20 as a lowercase `\u00xx`; nothing else.
pub(crate) fn quote(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    push_quoted(&mut out, text);
    out
}

/// `String.prototype.trim`: JS `WhiteSpace` and `LineTerminator`, which is not Rust's `White_Space` (U+0085 is not JS
/// whitespace, U+FEFF is).
pub fn js_trim(text: &str) -> &str {
    text.trim_matches(is_js_space)
}

/// One JS `\s` code point (`WhiteSpace` or `LineTerminator`).
pub fn is_js_space(ch: char) -> bool {
    matches!(
        ch,
        '\t' | '\n' | '\u{b}' | '\u{c}' | '\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200a}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202f}'
                | '\u{205f}'
                | '\u{3000}'
                | '\u{feff}'
    )
}

/// `text.slice(0, max)` in UTF-16 units; a cut that would split a surrogate pair keeps the pair out (where JS would
/// keep a lone high surrogate, which a Rust string cannot hold).
pub fn slice_utf16(text: &str, max: usize) -> &str {
    let mut units = 0;
    for (at, c) in text.char_indices() {
        units += c.len_utf16();
        if units > max {
            return text.get(..at).unwrap_or(text);
        }
    }
    text
}

/// JS `StringToNumber`, i.e. `Number(text)`: JS whitespace trimmed, empty → 0, an unsigned `0x`/`0o`/`0b` literal, a
/// `StrDecimalLiteral` (optional sign, fraction and exponent, `Infinity` included); anything else is NaN.
pub fn js_number_of(text: &str) -> f64 {
    let t = js_trim(text);
    if t.is_empty() {
        return 0.0;
    }
    for (letter, radix) in [('x', 16), ('o', 8), ('b', 2)] {
        if let Some(digits) = radix_digits(t, letter) {
            return radix_value(digits, radix);
        }
    }
    match t.strip_prefix(['+', '-']).unwrap_or(t) {
        "Infinity" if t.starts_with('-') => f64::NEG_INFINITY,
        "Infinity" => f64::INFINITY,
        _ if is_decimal(t) => t.parse().unwrap_or(f64::NAN),
        _ => f64::NAN,
    }
}

/// JS `Number(text)` when it is an integer (`Number.isInteger`) inside `i64`, else `None`.
pub fn js_integer(text: &str) -> Option<i64> {
    let n = js_number_of(text);
    // 2^63: the first value past `i64`, exactly a double.
    let bound = 9_223_372_036_854_775_808.0_f64;
    if !n.is_finite() || n.fract() != 0.0 || n < -bound || n >= bound {
        return None;
    }
    format!("{n:.0}").parse().ok()
}

/// The digits after `0<letter>` or `0<LETTER>`.
fn radix_digits(text: &str, letter: char) -> Option<&str> {
    let rest = text.strip_prefix('0')?;
    rest.strip_prefix(letter)
        .or_else(|| rest.strip_prefix(letter.to_ascii_uppercase()))
}

/// The value of `digits` in `radix`, rounded to a double as JS does; NaN when empty or for a bad digit.
fn radix_value(digits: &str, radix: u32) -> f64 {
    if digits.is_empty() || !digits.chars().all(|c| c.is_digit(radix)) {
        return f64::NAN;
    }
    match u128::from_str_radix(digits, radix) {
        // The decimal spelling of the exact value parses to the nearest double.
        Ok(exact) => exact.to_string().parse().unwrap_or(f64::NAN),
        // Past 128 bits: far beyond any integer a caller takes; summed in doubles.
        Err(_) => digits
            .chars()
            .filter_map(|c| c.to_digit(radix))
            .fold(0.0, |n, d| n * f64::from(radix) + f64::from(d)),
    }
}

/// JS `StrDecimalLiteral` but `Infinity`: `[+-]?(digits(.digits?)?|.digits)([eE][+-]?digits)?`.
fn is_decimal(text: &str) -> bool {
    let unsigned = text.strip_prefix(['+', '-']).unwrap_or(text);
    let (mantissa, exponent) = match unsigned.split_once(['e', 'E']) {
        Some((m, e)) => (m, Some(e)),
        None => (unsigned, None),
    };
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let mantissa_ok = match mantissa.split_once('.') {
        Some((int, frac)) => {
            (digits(int) && (frac.is_empty() || digits(frac))) || (int.is_empty() && digits(frac))
        }
        None => digits(mantissa),
    };
    let exponent_ok = exponent.is_none_or(|e| digits(e.strip_prefix(['+', '-']).unwrap_or(e)));
    mantissa_ok && exponent_ok
}

/// JS `String(n)`, i.e. `Number#toString` (ECMAScript `Number::toString`, radix 10), through ryu-js: the shortest
/// round-trip digits (a tie between two takes the even one), plain from 1e-6 up to (excluding) 1e21, exponent form
/// (`1e+21`, `1.5e-7`) outside; `-0` is `0`; `NaN`, `Infinity` and `-Infinity` spelled out.
pub fn js_number(value: f64) -> String {
    ryu_js::Buffer::new().format(value).to_owned()
}

/// The shortest round-trip decimal digits of a finite positive `value` and its decimal exponent: `value` =
/// `d.ddd × 10^exponent`, read off [`js_number`]'s spelling (`0.000123`, `100`, `1.5e-7`). A tie between two shortest
/// spellings takes the even digit (`1585801538504796.25` → `…796.2`), as ECMAScript and Python's `repr` both do.
pub(crate) fn shortest_digits(value: f64) -> (String, i64) {
    let mut buffer = ryu_js::Buffer::new();
    let text = buffer.format_finite(value);
    let (mantissa, exponent) = text.split_once('e').unwrap_or((text, "0"));
    let point = mantissa.find('.').unwrap_or(mantissa.len());
    let figures: String = mantissa.chars().filter(|c| *c != '.').collect();
    let significant = figures.trim_start_matches('0');
    let leading = figures.len() - significant.len();
    let count = |n: usize| i64::try_from(n).unwrap_or(i64::MAX);
    let exponent = exponent.parse::<i64>().unwrap_or(0) + count(point) - 1 - count(leading);
    (significant.trim_end_matches('0').to_owned(), exponent)
}

fn write_value(out: &mut String, value: &Value, depth: usize) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(number) => out.push_str(&number_text(number)),
        Value::String(text) => push_quoted(out, text),
        Value::Array(items) => {
            if items.is_empty() {
                out.push_str("[]");
                return;
            }
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                newline(out, depth + 1);
                write_value(out, item, depth + 1);
            }
            newline(out, depth);
            out.push(']');
        }
        Value::Object(map) => {
            if map.is_empty() {
                out.push_str("{}");
                return;
            }
            out.push('{');
            for (i, (key, item)) in js_entries(map).into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                newline(out, depth + 1);
                push_quoted(out, key);
                out.push_str(": ");
                write_value(out, item, depth + 1);
            }
            newline(out, depth);
            out.push('}');
        }
    }
}

/// A JSON number as JS prints it; an integer prints its exact digits.
pub(crate) fn number_text(number: &serde_json::Number) -> String {
    if number.is_f64() {
        number.as_f64().map_or_else(|| "null".to_owned(), js_number)
    } else {
        number.to_string()
    }
}

/// `JSON.stringify(value)`: compact, keys in JS property order, strings escaped as JS does, numbers spelled as JS
/// does.
pub fn stringify(value: &Value) -> String {
    let mut out = String::new();
    write_compact(&mut out, value);
    out
}

/// JS `String(value)` of a parsed JSON value; `None` is `undefined`. An array joins its items with `,` (a `null`
/// item as nothing), an object is `[object Object]`, a scalar is spelled as JS spells it.
pub fn js_string(value: Option<&Value>) -> String {
    match value {
        None => "undefined".to_owned(),
        Some(Value::String(text)) => text.clone(),
        Some(Value::Object(_)) => "[object Object]".to_owned(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| match item {
                Value::Null => String::new(),
                other => js_string(Some(other)),
            })
            .collect::<Vec<_>>()
            .join(","),
        Some(other) => stringify(other),
    }
}

fn write_compact(out: &mut String, value: &Value) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(number) => out.push_str(&number_text(number)),
        Value::String(text) => push_quoted(out, text),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_compact(out, item);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            for (i, (key, item)) in js_entries(map).into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                push_quoted(out, key);
                out.push(':');
                write_compact(out, item);
            }
            out.push('}');
        }
    }
}

fn newline(out: &mut String, depth: usize) {
    out.push('\n');
    for _ in 0..depth {
        out.push_str("  ");
    }
}

fn push_quoted(out: &mut String, text: &str) {
    out.push('"');
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{0}'..='\u{1f}' => {
                let _ = write!(out, "\\u{:04x}", u32::from(ch));
            }
            _ => out.push(ch),
        }
    }
    out.push('"');
}

/// An object's entries in JS property order: keys that are array indices (canonical decimal below 2^32 − 1) first,
/// ascending, then the rest in insertion order.
pub(crate) fn js_entries(map: &Map<String, Value>) -> Vec<(&String, &Value)> {
    let mut indices: Vec<(u32, &String, &Value)> = Vec::new();
    let mut rest: Vec<(&String, &Value)> = Vec::with_capacity(map.len());
    for (key, value) in map {
        match array_index(key) {
            Some(index) => indices.push((index, key, value)),
            None => rest.push((key, value)),
        }
    }
    indices.sort_by_key(|(index, _, _)| *index);
    indices
        .into_iter()
        .map(|(_, key, value)| (key, value))
        .chain(rest)
        .collect()
}

/// The array index `key` spells: digits, no leading zero but `0` itself, below 2^32 − 1.
fn array_index(key: &str) -> Option<u32> {
    if key.is_empty()
        || !key.bytes().all(|b| b.is_ascii_digit())
        || (key.len() > 1 && key.starts_with('0'))
    {
        return None;
    }
    key.parse::<u32>().ok().filter(|index| *index != u32::MAX)
}

/// The TS suite's `dumps` cases (its float half is in `pyfloat.rs`) plus the plan's own `dumps`/`repr` cases, each
/// checked against `bun` (`JSON.stringify(v, null, 2)` and the TS `repr`).
#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
mod tests {
    use super::{
        dumps, js_integer, js_number, js_number_of, js_string, js_trim, repr, slice_utf16,
        stringify,
    };
    use serde_json::{Value, json};

    fn obj(text: &str) -> Value {
        serde_json::from_str(text).unwrap()
    }

    #[test]
    fn nests_with_two_spaces_and_keeps_empties_short() {
        let v = json!({"e": [], "o": {}, "n": [1, [], {"x": null, "y": true, "z": "s"}]});
        assert_eq!(
            dumps(&v),
            "{\n  \"e\": [],\n  \"o\": {},\n  \"n\": [\n    1,\n    [],\n    {\n      \"x\": null,\n      \"y\": true,\n      \"z\": \"s\"\n    }\n  ]\n}"
        );
        assert_eq!(dumps(&json!([])), "[]");
        assert_eq!(dumps(&json!({})), "{}");
        assert_eq!(dumps(&json!("s")), "\"s\"");
        assert_eq!(dumps(&Value::Null), "null");
    }

    #[test]
    fn puts_array_index_keys_first() {
        let v = obj(r#"{"b":1,"2":0,"a":2,"1":0}"#);
        assert_eq!(
            dumps(&v),
            "{\n  \"1\": 0,\n  \"2\": 0,\n  \"b\": 1,\n  \"a\": 2\n}"
        );
        let v = obj(
            r#"{"b":1,"4294967295":4,"01":5,"4294967294":3,"9007199254740991":6,"-1":7,"0":8}"#,
        );
        assert_eq!(
            dumps(&v),
            "{\n  \"0\": 8,\n  \"4294967294\": 3,\n  \"b\": 1,\n  \"4294967295\": 4,\n  \"01\": 5,\n  \"9007199254740991\": 6,\n  \"-1\": 7\n}"
        );
    }

    #[test]
    fn spells_numbers_as_js() {
        let cases: &[(f64, &str)] = &[
            (1.0, "1"),
            (1e21, "1e+21"),
            (1.5e-7, "1.5e-7"),
            (1e-7, "1e-7"),
            (0.000_001, "0.000001"),
            (-0.0, "0"),
            (0.1, "0.1"),
            (1.0 / 3.0, "0.3333333333333333"),
            (5e-324, "5e-324"),
            (f64::MAX, "1.7976931348623157e+308"),
            (100.0, "100"),
            (1e20, "100000000000000000000"),
            (123_456_789_012_345_680_000.0, "123456789012345680000"),
            (0.1 + 0.2, "0.30000000000000004"),
            (-1.5e300, "-1.5e+300"),
            (123.456, "123.456"),
            // A tie between two shortest spellings: ECMAScript takes the even digit, Rust's `{:e}` the upper one.
            (1_585_801_538_504_796.2, "1585801538504796.2"),
            (642_575_778_261_944.2, "642575778261944.2"),
        ];
        for (value, text) in cases {
            assert_eq!(js_number(*value), *text, "{value:e}");
            assert_eq!(dumps(&json!(value)), *text);
        }
        assert_eq!(dumps(&json!(1u64 << 60)), "1152921504606846976");
        assert_eq!(dumps(&json!(-7)), "-7");
    }

    #[test]
    fn escapes_as_json_stringify() {
        let v = json!("\u{1}\u{7f} é👍\"\\\u{8}\u{c}\n\r\t\u{1f}");
        assert_eq!(
            dumps(&v),
            "\"\\u0001\u{7f} é👍\\\"\\\\\\b\\f\\n\\r\\t\\u001f\""
        );
    }

    #[test]
    fn repr_picks_its_quote_and_escapes() {
        assert_eq!(repr("it's"), "\"it's\"");
        assert_eq!(repr("say \"hi\""), "'say \"hi\"'");
        assert_eq!(repr("both ' \""), "'both \\' \"'");
        assert_eq!(repr("a\nb\u{1}\u{7f}\t\\"), "'a\\nb\\x01\\x7f\\t\\\\'");
    }

    #[test]
    fn trims_js_whitespace() {
        assert_eq!(js_trim("\u{feff} x\u{2028}"), "x");
        assert_eq!(js_trim("\u{85}x"), "\u{85}x");
    }

    #[test]
    fn reads_text_as_js_number_does() {
        assert_eq!(js_number_of(""), 0.0);
        assert_eq!(js_number_of(" \u{feff}12\u{2028}"), 12.0);
        assert_eq!(js_number_of("0x80000000"), 2_147_483_648.0);
        assert_eq!(js_number_of("0O17"), 15.0);
        assert_eq!(js_number_of("0b101"), 5.0);
        assert_eq!(js_number_of(".5e1"), 5.0);
        assert_eq!(js_number_of("-Infinity"), f64::NEG_INFINITY);
        for nan in [
            "\u{85}1",
            "inf",
            "nan",
            "Infinityx",
            "0x",
            "-0x10",
            "1e",
            "--5",
            "0x1g",
            "1.2.3",
        ] {
            assert!(js_number_of(nan).is_nan(), "{nan:?}");
        }
    }

    #[test]
    fn js_integer_is_number_is_integer() {
        assert_eq!(js_integer("12"), Some(12));
        assert_eq!(js_integer(""), Some(0));
        assert_eq!(js_integer("1e3"), Some(1000));
        assert_eq!(js_integer("90.0"), Some(90));
        assert_eq!(js_integer("0x10"), Some(16));
        assert_eq!(js_integer(" -7 "), Some(-7));
        assert_eq!(js_integer("-9223372036854775808"), Some(i64::MIN));
        for bad in [
            "1.5",
            "x",
            "Infinity",
            "inf",
            "-0x10",
            "9223372036854775808",
        ] {
            assert_eq!(js_integer(bad), None, "{bad}");
        }
    }

    #[test]
    fn js_string_is_string_of_a_value() {
        assert_eq!(js_string(None), "undefined");
        assert_eq!(js_string(Some(&json!("a b"))), "a b");
        assert_eq!(js_string(Some(&json!(null))), "null");
        assert_eq!(js_string(Some(&json!(true))), "true");
        assert_eq!(js_string(Some(&json!(1.0))), "1");
        assert_eq!(js_string(Some(&json!(1.5))), "1.5");
        assert_eq!(js_string(Some(&json!([1, null, "x"]))), "1,,x");
        assert_eq!(js_string(Some(&json!([1, [2, [null, 3]]]))), "1,2,,3");
        assert_eq!(js_string(Some(&json!({"a": 1}))), "[object Object]");
        assert_eq!(js_string(Some(&json!([{"a": 1}]))), "[object Object]");
    }

    #[test]
    fn slices_in_utf16_units_keeping_a_pair_whole() {
        assert_eq!(slice_utf16("abc", 2), "ab");
        assert_eq!(slice_utf16("abc", 5), "abc");
        assert_eq!(slice_utf16("a😀b", 2), "a");
        assert_eq!(slice_utf16("a😀b", 3), "a😀");
    }

    #[test]
    fn stringify_is_compact_json_stringify() {
        assert_eq!(
            stringify(
                &serde_json::json!({"agent": "Zoë", "project": "/k", "id": "ab", "cursor": 7})
            ),
            r#"{"agent":"Zoë","project":"/k","id":"ab","cursor":7}"#
        );
        assert_eq!(
            stringify(
                &serde_json::json!({"/a": {"at": 1_764_000_000.0, "error": null, "u": ["B", "\n"]}})
            ),
            r#"{"/a":{"at":1764000000,"error":null,"u":["B","\n"]}}"#
        );
        assert_eq!(
            stringify(&serde_json::json!({"at": 1.5, "x": [], "y": {}})),
            r#"{"at":1.5,"x":[],"y":{}}"#
        );
    }
}
