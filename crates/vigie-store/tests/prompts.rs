//! The three prompts and their overrides: what runs, what an override remembers of the default it was written against,
//! and what a template must keep.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use vigie_store::prompts::{
    self, DEFS, State, TEXT_MAX, default_sha, effective, find, ids, list, set, state_of, unset,
};
use vigie_testkit::db::{T0, base_db, refusal};

#[test]
fn the_three_prompts_ship_in_settings_order_with_a_default_each() {
    assert_eq!(ids(), ["reply-draft", "scout-scan", "calendar-order"]);
    for def in DEFS {
        assert!(!def.default.trim().is_empty(), "{}", def.id);
        // The shipped default passes its own check: a release never ships a prompt it would refuse as an override.
        def.check(def.default)
            .unwrap_or_else(|e| panic!("{}: {e}", def.id));
    }
    let db = base_db();
    let all = list(&db).unwrap();
    assert_eq!(all.len(), 3);
    assert!(
        all.iter()
            .all(|p| p.state == State::Default && p.set_ts.is_none() && !p.default_changed)
    );
}

#[test]
fn an_override_runs_until_reverted_and_the_default_text_reverts_it() {
    let db = base_db();
    let default = find("scout-scan").unwrap().default;
    let mine = format!("{default}\nOne more rule.");
    assert_eq!(effective(&db, "scout-scan").unwrap(), default);
    let set_state = set(&db, "scout-scan", &mine, T0).unwrap();
    assert_eq!(
        (set_state.state, set_state.text.as_str(), set_state.set_ts),
        (State::Overridden, mine.as_str(), Some(1_800_000_000))
    );
    assert_eq!(effective(&db, "scout-scan").unwrap(), mine);
    assert!(unset(&db, "scout-scan").unwrap());
    assert!(!unset(&db, "scout-scan").unwrap());
    assert_eq!(effective(&db, "scout-scan").unwrap(), default);
    set(&db, "scout-scan", &mine, T0).unwrap();
    assert_eq!(
        set(&db, "scout-scan", default, T0).unwrap().state,
        State::Default
    );
}

#[test]
fn an_override_older_than_the_shipped_default_says_so() {
    let db = base_db();
    let mine = format!("{}\nOne more rule.", find("scout-scan").unwrap().default);
    set(&db, "scout-scan", &mine, T0).unwrap();
    assert!(!state_of(&db, "scout-scan").unwrap().default_changed);
    db.conn()
        .execute(
            "UPDATE prompt_overrides SET default_sha='of-an-older-default' WHERE id='scout-scan'",
            [],
        )
        .unwrap();
    assert!(state_of(&db, "scout-scan").unwrap().default_changed);
    assert_eq!(default_sha(find("scout-scan").unwrap()).len(), 64);
}

#[test]
fn a_prompt_that_is_not_one_of_the_three_is_not_found_and_a_bad_text_is_refused_with_its_reason() {
    let db = base_db();
    assert!(matches!(
        effective(&db, "common"),
        Err(vigie_core::Error::NotFound(_))
    ));
    assert!(matches!(
        unset(&db, "watcher-state"),
        Err(vigie_core::Error::NotFound(_))
    ));
    assert!(refusal(set(&db, "scout-scan", " ", T0)).contains("cannot be empty"));
    assert!(
        refusal(set(&db, "scout-scan", &"a".repeat(TEXT_MAX + 1), T0))
            .contains("the longest override is 65536")
    );
    assert!(
        refusal(set(&db, "scout-scan", "no data", T0))
            .contains("must keep {{ OPEN }}, {{ CLOSE }}, {{ MESSAGES }}")
    );
    assert!(
        refusal(set(
            &db,
            "calendar-order",
            "{{ SERVER }} {{ STEPS }} {{ OPEN }} {{ CLOSE }} {{ ORDER }} {{ MORE }}",
            T0
        ))
        .contains("does not render")
    );
    // The voice is Overlord's setting: Vigie has no prompt of that name.
    assert!(matches!(
        prompts::def("voice"),
        Err(vigie_core::Error::NotFound(_))
    ));
}
