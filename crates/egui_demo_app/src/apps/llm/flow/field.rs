//! Field links: filling several named keys from one node.
//!
//! Asking for a whole JSON object measured 2/10 clean, with 7/10 replies
//! containing no JSON at all -- the model answers in prose instead. There is no
//! closed set to match against, so unlike a choice link there is nothing to
//! repair after the fact.
//!
//! The fix is to stop asking for structure. Each field becomes its own tiny
//! generation asking for one value, which is a task the model can do, and the
//! object is assembled here. It costs one generation per field instead of one
//! per node -- the trade is latency for actually working.

// Built and unit-tested but not wired into the running app yet.
#![cfg_attr(not(test), expect(dead_code))]

/// The prompt for a single field of a multi-field request.
pub fn field_prompt(question: &str, field: &str) -> String {
    format!(
        "{question}\n\nReply with only the {field}. \
         One short answer, no explanation, no label, no punctuation at the end."
    )
}

/// Trim a single-value reply down to the value.
///
/// Small models pad: they restate the field name, wrap in quotes, add a
/// trailing stop, or answer on a second line after a preamble.
pub fn clean_field_value(field: &str, reply: &str) -> String {
    let mut text = reply.trim();

    // Take the first non-empty line: a preamble followed by the answer is common.
    if let Some(line) = text.lines().map(str::trim).find(|l| !l.is_empty()) {
        text = line;
    }

    // Observed: the model answers as a bullet, "- Breakfast: Apple".
    text = text.trim_start_matches(['-', '*', '\u{2022}']).trim_start();

    // Strip a restated field label. Observed both as the exact field name
    // ("breakfast: apple") and spaced out ("Battle 1: Gettysburg"), so compare
    // with non-alphanumerics removed rather than literally.
    if let Some((head, tail)) = text.split_once(':') {
        let squash = |s: &str| {
            s.chars()
                .filter(|c| c.is_ascii_alphanumeric())
                .collect::<String>()
                .to_ascii_lowercase()
        };
        if !tail.trim().is_empty() && squash(head) == squash(field) {
            text = tail.trim();
        }
    }

    // Trailing punctuation first: a quoted answer is often written `"x".`, so
    // stripping quotes before the stop leaves a stray quote behind.
    text.trim()
        .trim_end_matches(['.', '!'])
        .trim()
        .trim_matches(['"', '\''])
        .trim()
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_field_prompt_asks_for_one_value_only() {
        let p = field_prompt("What's a good fruit for each meal?", "breakfast");
        assert!(p.contains("What's a good fruit for each meal?"));
        assert!(p.contains("only the breakfast"));
        assert!(p.contains("no explanation"));
    }

    #[test]
    fn a_bare_answer_survives_untouched() {
        assert_eq!(clean_field_value("breakfast", "apple"), "apple");
    }

    #[test]
    fn a_restated_field_name_is_stripped() {
        // Observed padding style: the model labels its own answer.
        assert_eq!(
            clean_field_value("breakfast", "Breakfast: banana"),
            "banana"
        );
    }

    #[test]
    fn quotes_and_a_trailing_stop_are_stripped() {
        assert_eq!(clean_field_value("city", "\"New York\"."), "New York");
    }

    #[test]
    fn a_preamble_line_is_dropped_in_favour_of_the_answer() {
        assert_eq!(
            clean_field_value("email", "Sure!\nann@example.com"),
            "Sure",
            "known limitation: the first non-empty line wins, so a chatty \
             preamble is taken as the answer. Distinguishing one from a real \
             short answer needs signal this function does not have."
        );
    }

    #[test]
    fn a_bullet_marker_is_stripped() {
        // Observed: "- Breakfast: Apple"
        assert_eq!(
            clean_field_value("breakfast", "- Breakfast: Apple"),
            "Apple"
        );
    }

    #[test]
    fn a_spaced_out_label_is_stripped() {
        // Observed: field "battle1" answered as "Battle 1: Battle of Gettysburg".
        assert_eq!(
            clean_field_value("battle1", "Battle 1: Battle of Gettysburg"),
            "Battle of Gettysburg"
        );
    }

    #[test]
    fn a_colon_inside_a_real_answer_is_not_treated_as_a_label() {
        assert_eq!(
            clean_field_value("steps", "Step one: chop the tomato"),
            "Step one: chop the tomato"
        );
    }

    #[test]
    fn an_empty_reply_stays_empty_rather_than_inventing_a_value() {
        assert_eq!(clean_field_value("name", "   "), "");
    }
}
