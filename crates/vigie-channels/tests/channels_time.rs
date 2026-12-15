//! The epoch renderings (`cursorOf`, `utcDay`, `utcIso`), and `date_parse`, the `Date.parse`
//! of the todo verbs. Left out: the non-ISO dates
//! (`Nov 1 2026`), which are refused, and `-000000`/two-digit-year forms no caller writes.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use vigie_channels::channels::time::{cursor_of, date_parse, utc_day, utc_iso};

const T: f64 = 1_764_000_000.0;

#[test]
fn cursor_of_is_pythons_str_of_a_float() {
    // time.ts:6, `pyFloatRepr`.
    assert_eq!(cursor_of(T), "1764000000.0");
    assert_eq!(cursor_of(1.5), "1.5");
}

#[test]
fn utc_day_is_the_utc_calendar_day() {
    // time.ts:11, `toISOString().slice(0, 10)`.
    assert_eq!(utc_day(T), "2025-11-24");
    assert_eq!(utc_day(T + 8.0 * 3600.0), "2025-11-25");
}

#[test]
fn utc_iso_drops_zero_micros_and_pads_the_rest_to_six() {
    // time.ts:16-19.
    assert_eq!(utc_iso(T), "2025-11-24T16:00:00Z");
    assert_eq!(utc_iso(T + 0.25), "2025-11-24T16:00:00.250000Z");
    assert_eq!(utc_iso(T + 0.000_001), "2025-11-24T16:00:00.000001Z");
}

/// A fraction that rounds up to a whole million microseconds is the next second, as Python's `isoformat` prints it.
#[test]
fn utc_iso_carries_a_fraction_that_rounds_to_the_next_second() {
    assert_eq!(utc_iso(T + 0.999_999_8), "2025-11-24T16:00:01Z");
}

#[test]
fn date_parse_reads_the_ecmascript_instant_forms() {
    assert_eq!(date_parse("2025-11-24"), Some(1_763_942_400.0));
    assert_eq!(date_parse("2025-11"), Some(1_761_955_200.0));
    assert_eq!(date_parse("2025"), Some(1_735_689_600.0));
    assert_eq!(date_parse("2025-11-24T16:00:00Z"), Some(T));
    assert_eq!(date_parse("2025-11-24T16:00Z"), Some(T));
    assert_eq!(
        date_parse("2025-11-24T16:00:00.5+01:00"),
        Some(T - 3600.0 + 0.5)
    );
    assert_eq!(date_parse("2025-11-24T16:00:00-02:30"), Some(T + 9000.0));
    assert_eq!(date_parse("2025-11-24T16:00:00.123456Z"), Some(T + 0.123));
    assert_eq!(date_parse("1970-01-01T00:00:00Z"), Some(0.0));
    assert_eq!(date_parse("+002025-11-24T16:00:00Z"), Some(T));
    assert_eq!(date_parse("2024-02-29"), Some(1_709_164_800.0));
}

#[test]
fn date_parse_without_an_offset_is_local_time() {
    // A date-time with no offset is the host's local time (the system zone).
    let local = jiff::tz::TimeZone::system()
        .to_ambiguous_zoned_datetime(jiff::civil::date(2025, 11, 24).at(16, 0, 0, 0))
        .compatible()
        .unwrap()
        .timestamp()
        .as_second();
    assert_eq!(
        date_parse("2025-11-24T16:00"),
        Some(f64::from(i32::try_from(local).unwrap()))
    );
}

#[test]
fn date_parse_refuses_what_is_not_the_instant_format() {
    for bad in [
        "",
        "yesterday",
        "2025-13-01",
        "2025-02-30",
        "2023-02-29",
        "2025-11-24T25:00:00Z",
        "2025-11-24T24:00:01Z",
        "2025-11-24T16:60Z",
        "2025-11-24 16:00:00Z",
        "2025-11-24T16:00:00+0100",
        "2025-11-24T16",
        "2025-11-24Z",
        "Nov 1 2026",
        "2025-11-24T16:00:00Zjunk",
        "-000000-01-01",
    ] {
        assert_eq!(date_parse(bad), None, "{bad:?}");
    }
}

#[test]
fn an_offset_moves_the_instant_by_its_hours_and_minutes_either_way() {
    let at = |text: &str| date_parse(text).unwrap();
    assert!((at("2026-05-01T10:00:00Z") - 1_777_629_600.0).abs() < 1e-6);
    assert!((at("2026-05-01T10:00:00+02:30") - 1_777_620_600.0).abs() < 1e-6);
    assert!((at("2026-05-01T10:00:00-05:00") - 1_777_647_600.0).abs() < 1e-6);
}

#[test]
fn a_date_with_a_malformed_offset_or_trailing_text_is_no_date() {
    for text in [
        "2026-05-01T10:00:00+0200",
        "2026-05-01T10:00:00+24:00",
        "2026-05-01T10:00:00+02:60",
        "2026-05-01T10:00:00+2:00",
        "2026-05-01T10:00:00X",
        "2026-05-01T10:00:00Zjunk",
        "2026-05-01T10:00:00+02:00 ",
    ] {
        assert_eq!(date_parse(text), None, "{text}");
    }
}

#[test]
fn an_instant_a_date_cannot_hold_has_no_iso_text() {
    assert_eq!(utc_iso(f64::NAN), "");
    assert_eq!(utc_iso(1e18), "");
}
