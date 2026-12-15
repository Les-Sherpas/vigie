//! Python's `float` as text.
//!
//! `str(float)` and `repr(float)` are one algorithm, and `json.dumps` prints a float with it, so `1797410160.0` and
//! `1002.0` keep the `.0` a JS number would drop. Scout cursors are stored as `str(float)` and compared numerically:
//! the stored text must keep that spelling.

use crate::json::{js_trim, shortest_digits};

/// `text` after its leading ASCII digits, `None` when there are fewer than `min`.
fn skip_digits(text: &str, min: usize) -> Option<&str> {
    let rest = text.trim_start_matches(|c: char| c.is_ascii_digit());
    (text.len() - rest.len() >= min).then_some(rest)
}

/// `repr(float)`: the shortest round-tripping digits, fixed notation for a decimal point in `(-4, 16]` and exponent
/// notation outside it, always at least one fractional digit and a two-digit exponent.
pub fn py_float_repr(value: f64) -> String {
    if value.is_nan() {
        return "nan".to_owned();
    }
    if value == f64::INFINITY {
        return "inf".to_owned();
    }
    if value == f64::NEG_INFINITY {
        return "-inf".to_owned();
    }
    let sign = if value.is_sign_negative() { "-" } else { "" };
    let abs = value.abs();
    if abs == 0.0 {
        return format!("{sign}0.0");
    }
    let (digits, exponent) = shortest_digits(abs);
    let point = exponent + 1;
    let len = i64::try_from(digits.len()).unwrap_or(i64::MAX);
    if point > -4 && point <= 16 {
        if point <= 0 {
            return format!("{sign}0.{}{digits}", "0".repeat(to_usize(-point)));
        }
        if point >= len {
            return format!("{sign}{digits}{}.0", "0".repeat(to_usize(point - len)));
        }
        let (head, tail) = digits.split_at(to_usize(point));
        return format!("{sign}{head}.{tail}");
    }
    let (first, rest) = digits.split_at(1);
    let head = if rest.is_empty() {
        first.to_owned()
    } else {
        format!("{first}.{rest}")
    };
    let tail_sign = if exponent < 0 { '-' } else { '+' };
    format!("{sign}{head}e{tail_sign}{:02}", exponent.abs())
}

fn to_usize(n: i64) -> usize {
    usize::try_from(n).unwrap_or(0)
}

/// `float(text)`, `None` where Python raises `ValueError`/`TypeError`.
pub fn float_or_null(text: Option<&str>) -> Option<f64> {
    let trimmed = js_trim(text?);
    if trimmed.is_empty() {
        return None;
    }
    let (negative, word) = match trimmed.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, trimmed.strip_prefix('+').unwrap_or(trimmed)),
    };
    if word.eq_ignore_ascii_case("nan") {
        return Some(f64::NAN);
    }
    if word.eq_ignore_ascii_case("inf") || word.eq_ignore_ascii_case("infinity") {
        return Some(if negative {
            f64::NEG_INFINITY
        } else {
            f64::INFINITY
        });
    }
    if !is_decimal(trimmed) {
        return None;
    }
    trimmed.replace('_', "").parse().ok()
}

/// `^[+-]?(?:\d[\d_]*(?:\.\d*)?|\.\d+)(?:e[+-]?\d+)?$` (case-insensitive).
fn is_decimal(text: &str) -> bool {
    let unsigned = text.strip_prefix(['+', '-']).unwrap_or(text);
    let rest = if let Some(fraction) = unsigned.strip_prefix('.') {
        match skip_digits(fraction, 1) {
            Some(rest) => rest,
            None => return false,
        }
    } else {
        if !unsigned.starts_with(|c: char| c.is_ascii_digit()) {
            return false;
        }
        let rest = unsigned.trim_start_matches(|c: char| c.is_ascii_digit() || c == '_');
        match rest.strip_prefix('.') {
            Some(fraction) => fraction.trim_start_matches(|c: char| c.is_ascii_digit()),
            None => rest,
        }
    };
    match rest.strip_prefix(['e', 'E']) {
        Some(exponent) => {
            skip_digits(exponent.strip_prefix(['+', '-']).unwrap_or(exponent), 1) == Some("")
        }
        None => rest.is_empty(),
    }
}

/// The plan's `py_float_repr` and `float_or_null` cases, each checked against the TS implementation run under `bun`.
#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
mod tests {
    use super::{float_or_null, py_float_repr};

    #[test]
    fn repr_spells_floats_as_python() {
        let cases: &[(f64, &str)] = &[
            (1e16, "1e+16"),
            (1e15, "1000000000000000.0"),
            (0.0001, "0.0001"),
            (0.00001, "1e-05"),
            (-0.0, "-0.0"),
            (0.0, "0.0"),
            (1.5, "1.5"),
            (1_585_801_538_504_796.2, "1585801538504796.2"),
            (12_345_678_901_234_567.0, "1.2345678901234568e+16"),
            (9_007_199_254_740_994.0, "9007199254740994.0"),
            (1.5e-7, "1.5e-07"),
            (1e21, "1e+21"),
            (5e-324, "5e-324"),
            (f64::MAX, "1.7976931348623157e+308"),
            (f64::INFINITY, "inf"),
            (f64::NEG_INFINITY, "-inf"),
            (f64::NAN, "nan"),
        ];
        for (value, text) in cases {
            assert_eq!(py_float_repr(*value), *text, "{value:e}");
        }
    }

    #[test]
    fn float_or_null_is_python_float() {
        assert_eq!(float_or_null(Some(" 1_0 ")), Some(10.0));
        assert_eq!(float_or_null(Some("inf")), Some(f64::INFINITY));
        assert_eq!(float_or_null(Some("-Infinity")), Some(f64::NEG_INFINITY));
        assert!(float_or_null(Some("nan")).unwrap().is_nan());
        assert!(float_or_null(Some("+NaN")).unwrap().is_nan());
        assert_eq!(float_or_null(Some("abc")), None);
        assert_eq!(float_or_null(Some("")), None);
        assert_eq!(float_or_null(None), None);
        assert_eq!(float_or_null(Some("+.5")), Some(0.5));
        assert_eq!(float_or_null(Some("1.")), Some(1.0));
        assert_eq!(float_or_null(Some("1.e5")), Some(100_000.0));
        assert_eq!(float_or_null(Some("1E2")), Some(100.0));
        assert_eq!(float_or_null(Some("\u{85}1")), None);
        assert_eq!(float_or_null(Some("\u{feff}1")), Some(1.0));
        assert_eq!(float_or_null(Some("1__0")), Some(10.0));
        assert_eq!(float_or_null(Some("_1")), None);
        assert_eq!(float_or_null(Some("1e")), None);
        assert_eq!(float_or_null(Some("1e400")), Some(f64::INFINITY));
        assert!(float_or_null(Some("-0")).unwrap().is_sign_negative());
    }
}
