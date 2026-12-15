//! The epoch renderings the channels and the scout's tracker share; plus `date_parse`, the
//! `Date.parse` the todo verbs read instants with.

use vigie_core::iso::{iso_millis, parse_ts};
use vigie_core::pyfloat::py_float_repr;

fn leap(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

/// The days of `month` (1–12) in `year`.
fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        2 if leap(year) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Days from 1970-01-01 to a proleptic Gregorian date, `month` 1–12 (`Date.UTC(y, m - 1, d) / 86 400 000`): past
/// jiff's ±9999 years, as a JS date reaches.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// `str(float)`: the tracker stores cursors as this text and compares them numerically (§10 risk).
pub fn cursor_of(epoch: f64) -> String {
    py_float_repr(epoch)
}

/// `datetime.fromtimestamp(ts, timezone.utc).strftime("%Y-%m-%d")`, for Slack's day-granular `after:`. A timestamp
/// no `Date` holds (where `toISOString` throws) is the empty string.
pub fn utc_day(ts: f64) -> String {
    iso_millis(ts)
        .ok()
        .and_then(|text| text.get(..10).map(str::to_owned))
        .unwrap_or_default()
}

/// `datetime.fromtimestamp(ts, timezone.utc).isoformat()`, with `Z` for `+00:00`. A timestamp no `Date` holds is the
/// empty string.
pub fn utc_iso(ts: f64) -> String {
    let mut whole = ts.floor();
    let mut micros = ((ts - whole) * 1e6).round();
    // A fraction a hair under the next second rounds up to it.
    if micros >= 1e6 {
        whole += 1.0;
        micros = 0.0;
    }
    let Some(base) = iso_millis(whole)
        .ok()
        .and_then(|text| text.get(..19).map(str::to_owned))
    else {
        return String::new();
    };
    if micros == 0.0 {
        format!("{base}Z")
    } else {
        format!("{base}.{micros:06.0}Z")
    }
}

/// The most milliseconds from the epoch a `Date` holds (ECMAScript's `TimeClip`).
const MAX_MS: u64 = 8_640_000_000_000_000;

/// `Date.parse(text) / 1000` for the ECMAScript date-time string format: `YYYY`, `YYYY-MM`, `YYYY-MM-DD` (UTC), each
/// optionally followed by `THH:mm`, `THH:mm:ss` or `THH:mm:ss.sss` and `Z` or `±HH:mm` (none: local time, the system
/// zone, ), with `±YYYYYY` for an extended year. Anything else, a field out of range included, is `None`
/// (the non-ISO forms are refused). A local time is resolved by `parse_ts`, which holds
/// years 100 to 9999 only: an extended or two-digit year with no offset is `None`.
pub fn date_parse(text: &str) -> Option<f64> {
    let mut rest = Scan(text);
    let year = match rest.peek() {
        Some(sign @ ('+' | '-')) => {
            rest.bump();
            let digits = rest.digits(6)?;
            if sign == '-' && digits == 0 {
                return None;
            }
            if sign == '-' { -digits } else { digits }
        }
        _ => rest.digits(4)?,
    };
    let mut month = 1;
    let mut day = 1;
    if rest.eat('-') {
        month = rest.digits(2)?;
        if rest.eat('-') {
            day = rest.digits(2)?;
        }
    }
    if !(1..=12).contains(&month) || day < 1 || day > days_in_month(year, month) {
        return None;
    }
    let days = days_from_civil(year, month, day);
    if rest.done() {
        return clip(days * 86_400_000);
    }
    if !rest.eat('T') {
        return None;
    }
    let hour = rest.digits(2)?;
    if !rest.eat(':') {
        return None;
    }
    let minute = rest.digits(2)?;
    let mut second = 0;
    let mut millis = 0;
    if rest.eat(':') {
        second = rest.digits(2)?;
        if rest.eat('.') {
            millis = rest.fraction_millis()?;
        }
    }
    if hour > 24
        || minute > 59
        || second > 59
        || (hour == 24 && (minute, second, millis) != (0, 0, 0))
    {
        return None;
    }
    let offset = match rest.peek() {
        None => None,
        Some('Z') => {
            rest.bump();
            Some(0)
        }
        Some(sign @ ('+' | '-')) => {
            rest.bump();
            let hours = rest.digits(2)?;
            if !rest.eat(':') {
                return None;
            }
            let minutes = rest.digits(2)?;
            if hours > 23 || minutes > 59 {
                return None;
            }
            let minutes = hours * 60 + minutes;
            Some(if sign == '-' { -minutes } else { minutes })
        }
        Some(_) => return None,
    };
    if !rest.done() {
        return None;
    }
    let wall = ((days * 24 + hour) * 60 + minute) * 60_000 + second * 1000 + millis;
    let Some(minutes) = offset else {
        if !(100..=9999).contains(&year) {
            return None;
        }
        let local =
            format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}");
        return parse_ts(&local).ok();
    };
    clip(wall - minutes * 60_000)
}

/// Epoch milliseconds → seconds, `None` past what a `Date` holds.
fn clip(ms: i64) -> Option<f64> {
    if ms.unsigned_abs() > MAX_MS {
        return None;
    }
    // Within ±8.64e15 both halves fit an i32 and the sum is exact (< 2^53).
    let high = f64::from(i32::try_from(ms / 1_000_000_000).ok()?);
    let low = f64::from(i32::try_from(ms % 1_000_000_000).ok()?);
    Some((high * 1e9 + low) / 1000.0)
}

/// A cursor over the text `date_parse` reads.
struct Scan<'a>(&'a str);

impl Scan<'_> {
    fn peek(&self) -> Option<char> {
        self.0.chars().next()
    }

    fn bump(&mut self) {
        let mut chars = self.0.chars();
        chars.next();
        self.0 = chars.as_str();
    }

    fn eat(&mut self, c: char) -> bool {
        if self.peek() == Some(c) {
            self.bump();
            return true;
        }
        false
    }

    fn done(&self) -> bool {
        self.0.is_empty()
    }

    /// Exactly `n` ASCII digits, as a number.
    fn digits(&mut self, n: usize) -> Option<i64> {
        let head = self.0.get(..n)?;
        if !head.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        self.0 = self.0.get(n..)?;
        head.parse().ok()
    }

    /// One or more fraction digits, the first three read as milliseconds (the rest is ignored).
    fn fraction_millis(&mut self) -> Option<i64> {
        let end = self
            .0
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(self.0.len());
        if end == 0 {
            return None;
        }
        let (digits, rest) = self.0.split_at(end);
        self.0 = rest;
        let three: String = digits
            .chars()
            .chain(std::iter::repeat('0'))
            .take(3)
            .collect();
        three.parse().ok()
    }
}
