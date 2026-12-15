//! The pure half of the ids: base64url digits of Vigie's one sequence (`id_seq`), shortest form, no padding,
//! case-sensitive. No id starts with `-` or `_` (one would read as a CLI flag), so the allocator skips those numbers.
//! The db half (`next_id`, `find_id`, `near_ids`, `require_id`) is `vigie_db::ids`.

use crate::Error;

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

/// `Number.MAX_SAFE_INTEGER`: the largest id number TS can hold exactly.
const MAX_SAFE: u64 = (1 << 53) - 1;

/// The cells an id takes in a line or a panel row; a longer one overflows rather than being cut.
pub(crate) const ID_SLOT: usize = 3;

/// The id spelling `n`; above `2^53 − 1` it is not an id number (TS's `RangeError`).
pub fn encode(n: u64) -> Result<String, Error> {
    if n > MAX_SAFE {
        return Err(Error::Internal(format!("not an id number: {n}")));
    }
    let mut digits = Vec::new();
    let mut rest = n;
    loop {
        let digit = usize::try_from(rest % 64).unwrap_or(0);
        digits.push(ALPHABET.get(digit).copied().map_or('A', char::from));
        rest /= 64;
        if rest == 0 {
            break;
        }
    }
    Ok(digits.iter().rev().collect())
}

/// The number `s` spells, or `None` when it is not one canonical id (empty, a leading `A` before more digits, a
/// character outside the alphabet, above `2^53 − 1`).
pub fn decode(s: &str) -> Option<u64> {
    if s.is_empty() || (s.len() > 1 && s.starts_with('A')) {
        return None;
    }
    let mut n: u64 = 0;
    for c in s.bytes() {
        let v = ALPHABET.iter().position(|a| *a == c)?;
        n = n.checked_mul(64)?.checked_add(u64::try_from(v).ok()?)?;
    }
    (n <= MAX_SAFE).then_some(n)
}

/// The number after `after` whose id starts with neither `-` nor `_`. (TS throws past `2^53 − 1`; this saturates.)
pub fn next_seq(after: u64) -> u64 {
    let n = after.saturating_add(1);
    // The id's width: the number of base-64 digits of n, and 64^(width − 1), the weight of its first digit.
    let mut width: u32 = 1;
    let mut weight: u64 = 1;
    while n / weight >= 64 {
        weight *= 64;
        width += 1;
    }
    if n / weight >= 62 {
        64u64.saturating_pow(width)
    } else {
        n
    }
}

/// `id` padded with spaces to `ID_SLOT` UTF-16 units (`padEnd`), never cut.
pub fn pad_id(id: &str) -> String {
    let len = id.encode_utf16().count();
    format!("{id}{}", " ".repeat(ID_SLOT.saturating_sub(len)))
}

/// A refusal's tail naming the case near-misses, or nothing when there are none.
pub fn did_you_mean(near: &[String]) -> String {
    if near.is_empty() {
        String::new()
    } else {
        format!(
            ": ids are case-sensitive, did you mean {}?",
            near.join(" or ")
        )
    }
}

/// Cases of the TS test suite this crate was ported from: `encode/decode` (3 cases), `nextSeq` (1), `pads to the slot`
/// (1). The `nextId` block needs the db: it is `crates/vigie-db/tests/ids.rs`.
#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
mod tests {
    use super::{ID_SLOT, MAX_SAFE, decode, did_you_mean, encode, next_seq, pad_id};
    use crate::Error;

    #[test]
    fn is_base64url_shortest_form_no_padding() {
        let ids: Vec<String> = [0, 1, 25, 26, 52, 62, 63, 64, 4096]
            .into_iter()
            .map(|n| encode(n).unwrap())
            .collect();
        assert_eq!(ids, ["A", "B", "Z", "a", "0", "-", "_", "BA", "BAA"]);
    }

    #[test]
    fn round_trips_every_n_up_to_70_000_and_the_safe_integer_edge() {
        for n in 0..=70_000 {
            assert_eq!(decode(&encode(n).unwrap()), Some(n));
        }
        assert_eq!(decode(&encode(MAX_SAFE).unwrap()), Some(MAX_SAFE));
        assert_eq!(decode(&encode(1 << 47).unwrap()), Some(1 << 47));
        assert_eq!(
            encode(MAX_SAFE + 1),
            Err(Error::Internal(
                "not an id number: 9007199254740992".to_owned()
            ))
        );
    }

    #[test]
    fn refuses_empty_foreign_characters_a_non_canonical_leading_a_and_overflow() {
        for s in ["", "a b", "x!", "AB", "é", "1795432787937-0"] {
            assert_eq!(decode(s), None, "{s}");
        }
        assert_eq!(decode("A"), Some(0));
        // 2^53 is one past the safe edge.
        assert_eq!(decode("gAAAAAAAA"), None);
    }

    #[test]
    fn next_seq_counts_up_and_never_yields_an_id_starting_with_dash_or_underscore() {
        let mut n = 0;
        let mut seen = Vec::new();
        for _ in 0..9000 {
            let next = next_seq(n);
            assert!(next > n);
            n = next;
            seen.push(encode(n).unwrap());
        }
        assert!(
            !seen
                .iter()
                .any(|id| id.starts_with('-') || id.starts_with('_'))
        );
        assert_eq!(next_seq(0), 1);
        // After `9` comes `BA`; after `9_` comes `BAA`.
        assert_eq!(next_seq(61), 64);
        assert_eq!(next_seq(61 * 64 + 63), 4096);
    }

    #[test]
    fn pads_to_the_slot_and_never_cuts() {
        assert_eq!(pad_id("B"), "B  ");
        assert_eq!(pad_id("BAAA"), "BAAA");
        assert_eq!(ID_SLOT, 3);
        assert_eq!(did_you_mean(&[]), "");
        assert_eq!(
            did_you_mean(&["Ab".to_owned(), "aB".to_owned()]),
            ": ids are case-sensitive, did you mean Ab or aB?"
        );
    }
}
