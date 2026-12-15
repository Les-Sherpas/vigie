//! `hooks-vectors.json` (spec §10.2 item 4): the bytes both repositories sign and check. Each case's signature is
//! what `sign::signature` writes for a genuine one, and `sign::verify` takes exactly the valid cases, refusing a stale
//! time as stale and every other case as a bad signature.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use serde_json::Value;
use vigie_core::digest::hex;
use vigie_hooks::sign::{Key, Rejected, TOLERANCE, seconds, signature, verify};

fn vectors() -> Value {
    serde_json::from_str(include_str!("hooks-vectors.json")).unwrap()
}

#[test]
fn the_vectors_have_the_contract_shape_and_the_required_cases() {
    let doc = vectors();
    let keys: Vec<&String> = doc.as_object().unwrap().keys().collect();
    assert_eq!(keys, ["key", "cases"]);
    assert_eq!(doc["key"].as_str().unwrap().len(), 64);
    let order = [
        "name",
        "timestamp",
        "id",
        "body",
        "signature",
        "now",
        "valid",
        "why",
    ];
    let mut whys = std::collections::BTreeSet::new();
    for case in doc["cases"].as_array().unwrap() {
        let keys: Vec<&String> = case.as_object().unwrap().keys().collect();
        assert_eq!(keys, order, "{case}");
        assert!(case["timestamp"].is_i64() && case["now"].is_i64(), "{case}");
        let why = case["why"].as_str().unwrap();
        assert_eq!(case["valid"].as_bool().unwrap(), why == "ok", "{case}");
        whys.insert(why.to_owned());
    }
    assert_eq!(
        whys.into_iter().collect::<Vec<_>>(),
        ["bad_signature", "ok", "stale", "tampered"]
    );
    let names: Vec<&str> = doc["cases"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    for required in [
        "valid",
        "valid_non_ascii_body",
        "valid_at_300_s_behind",
        "stale_301_s_behind",
        "tampered_body",
        "wrong_key",
    ] {
        assert!(names.contains(&required), "{required} missing");
    }
}

#[test]
fn verify_takes_exactly_the_valid_cases() {
    let doc = vectors();
    let key = Key::from_hex(doc["key"].as_str().unwrap()).unwrap();
    for case in doc["cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let timestamp = case["timestamp"].as_i64().unwrap().to_string();
        let got = verify(
            &key,
            case["id"].as_str(),
            Some(&timestamp),
            case["signature"].as_str(),
            case["body"].as_str().unwrap().as_bytes(),
            case["now"].as_f64().unwrap(),
        );
        match case["why"].as_str().unwrap() {
            "ok" => assert_eq!(got, Ok(()), "{name}"),
            "stale" => assert!(
                matches!(got, Err(Rejected::Stale { .. })),
                "{name}: {got:?}"
            ),
            _ => assert_eq!(got, Err(Rejected::BadSignature), "{name}"),
        }
    }
}

#[test]
fn signature_writes_each_genuine_cases_signature() {
    let doc = vectors();
    let key = Key::from_hex(doc["key"].as_str().unwrap()).unwrap();
    let mut genuine = 0;
    for case in doc["cases"].as_array().unwrap() {
        if !matches!(case["why"].as_str().unwrap(), "ok" | "stale") {
            continue;
        }
        genuine += 1;
        let timestamp = case["timestamp"].as_i64().unwrap().to_string();
        assert_eq!(
            signature(
                &key,
                &timestamp,
                case["id"].as_str().unwrap(),
                case["body"].as_str().unwrap().as_bytes()
            ),
            case["signature"].as_str().unwrap(),
            "{}",
            case["name"]
        );
    }
    assert!(genuine >= 7);
}

#[test]
fn the_key_is_the_32_bytes_its_hex_spells() {
    let doc = vectors();
    let text = doc["key"].as_str().unwrap();
    assert!(Key::from_hex(&format!("  {text}\n")).is_ok());
    assert!(Key::from_hex(&text[..62]).is_err());
    assert!(Key::from_hex(&format!("{text}00")).is_err());
    assert!(Key::from_hex(&"zz".repeat(32)).is_err());
    // Not the hex text's ASCII: a key built from those 64 bytes signs otherwise.
    let case = &doc["cases"][0];
    let ascii = Key::from_hex(&hex(text.as_bytes())[..64]).unwrap();
    let timestamp = case["timestamp"].as_i64().unwrap().to_string();
    assert_ne!(
        signature(
            &ascii,
            &timestamp,
            case["id"].as_str().unwrap(),
            case["body"].as_str().unwrap().as_bytes()
        ),
        case["signature"].as_str().unwrap()
    );
}

#[test]
fn a_missing_or_unparsable_header_is_malformed() {
    let doc = vectors();
    let key = Key::from_hex(doc["key"].as_str().unwrap()).unwrap();
    let case = &doc["cases"][0];
    let body = case["body"].as_str().unwrap().as_bytes();
    let id = case["id"].as_str();
    let sig = case["signature"].as_str();
    let now = case["now"].as_f64().unwrap();
    let ts = case["timestamp"].as_i64().unwrap().to_string();
    assert!(matches!(
        verify(&key, None, Some(&ts), sig, body, now),
        Err(Rejected::Malformed(_))
    ));
    assert!(matches!(
        verify(&key, id, None, sig, body, now),
        Err(Rejected::Malformed(_))
    ));
    assert!(matches!(
        verify(&key, id, Some(&ts), None, body, now),
        Err(Rejected::Malformed(_))
    ));
    assert!(matches!(
        verify(&key, id, Some("soon"), sig, body, now),
        Err(Rejected::Malformed(_))
    ));
    // The tolerance is inclusive, and a fractional now counts its whole seconds.
    assert_eq!(TOLERANCE, 300);
    assert_eq!(seconds(1_796_000_000.9), 1_796_000_000);
    assert_eq!(verify(&key, id, Some(&ts), sig, body, now + 300.9), Ok(()));
}

#[test]
fn a_rejection_reads_as_the_reason_a_receiver_answers() {
    assert_eq!(
        Rejected::Malformed("missing Vigie-Timestamp header".into()).to_string(),
        "missing Vigie-Timestamp header"
    );
    assert_eq!(Rejected::BadSignature.to_string(), "bad signature");
    assert_eq!(
        Rejected::Stale { skew: -301 }.to_string(),
        "stale timestamp: -301 s off this clock (at most 300)"
    );
}

#[test]
fn a_key_never_prints_its_bytes() {
    let key = Key::from_hex(vectors()["key"].as_str().unwrap()).unwrap();
    assert_eq!(format!("{key:?}"), "Key { .. }");
}

#[test]
fn a_key_file_is_refused_naming_the_file_and_what_to_do() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("webhook-key");
    let missing = Key::read(&path).unwrap_err();
    assert_eq!(
        missing.message(),
        format!("{} is missing: run `vigie init` first", path.display())
    );
    std::fs::write(&path, "abcd").unwrap();
    let short = Key::read(&path).unwrap_err();
    assert_eq!(
        short.message(),
        format!(
            "{} is not 32 bytes in hex: write the key `vigie init` printed",
            path.display()
        )
    );
    std::fs::write(&path, format!("{}\n", vectors()["key"].as_str().unwrap())).unwrap();
    assert!(Key::read(&path).is_ok());
}

#[test]
fn a_signature_without_the_v1_prefix_or_hex_is_a_bad_signature() {
    let doc = vectors();
    let key = Key::from_hex(doc["key"].as_str().unwrap()).unwrap();
    let case = &doc["cases"][0];
    let ts = case["timestamp"].as_i64().unwrap().to_string();
    let id = case["id"].as_str();
    let body = case["body"].as_str().unwrap().as_bytes();
    let now = case["now"].as_f64().unwrap();
    let genuine = case["signature"].as_str().unwrap();
    for given in [genuine.trim_start_matches("v1="), "v1=zz", "v2=00"] {
        assert_eq!(
            verify(&key, id, Some(&ts), Some(given), body, now),
            Err(Rejected::BadSignature),
            "{given}"
        );
    }
}

#[test]
fn a_key_path_that_cannot_be_read_is_an_io_error_not_a_missing_key() {
    let dir = tempfile::tempdir().unwrap();
    let err = Key::read(dir.path()).unwrap_err();
    assert!(!err.message().contains("vigie init"), "{}", err.message());
    assert!(
        err.message().contains(&dir.path().display().to_string()),
        "{}",
        err.message()
    );
}
