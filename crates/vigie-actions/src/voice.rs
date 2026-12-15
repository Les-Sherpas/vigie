//! The voice a draft is written in: the user's voice text, sent by Overlord with every draft request (`voice` in the
//! body of `/v1/followups/{id}/draft|accept` and of `/v1/verb`). Vigie keeps no copy and no default of it: a draft
//! request without one is refused before any model call.

use vigie_core::Error;

/// The user's voice text: never blank.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Voice(String);

impl Voice {
    /// The voice a draft request carried; refused when the request sent none or only whitespace.
    pub fn required(sent: Option<&str>) -> Result<Voice, Error> {
        match sent.filter(|text| !text.trim().is_empty()) {
            Some(text) => Ok(Voice(text.to_owned())),
            None => Err(Error::refused(
                "no voice was sent with this draft request, so no draft was written: Overlord sends its voice setting \
                 (Settings \u{2192} Prompts \u{2192} Voice) with every draft; draft through Overlord",
            )),
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::Voice;

    #[test]
    fn a_sent_voice_is_kept_as_it_came() {
        assert_eq!(
            Voice::required(Some(" Plain.\n")).unwrap().as_str(),
            " Plain.\n"
        );
    }

    #[test]
    fn a_missing_or_blank_voice_is_refused_naming_the_cause_and_the_way_out() {
        for sent in [None, Some(""), Some(" \n\t")] {
            let error = Voice::required(sent).unwrap_err();
            let message = error.message();
            assert!(message.contains("no voice was sent"), "{message}");
            assert!(message.contains("draft through Overlord"), "{message}");
        }
    }
}
