//! Resolving a choice link's branch from a model reply.
//!
//! Measured over ten prompts: 2/10 replies are a clean label, 3/10 contain
//! exactly one label inside prose, 5/10 contain none or several. Exact matching
//! alone would stall half of all branches, so a permissive matcher lifts 20% to
//! 50% routable and a deterministic fallback covers the rest. A wrong branch is
//! recoverable; a stalled flow is not.

// Built and unit-tested but not (fully) wired into the running app yet.
#![expect(dead_code)]

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChoiceOutcome {
    /// The reply was exactly one option.
    Exact(String),
    /// Exactly one option appeared inside prose.
    Recovered(String),
    /// None or several matched; the first option keeps the flow moving.
    Fallback(String),
}

impl ChoiceOutcome {
    pub fn label(&self) -> &str {
        match self {
            Self::Exact(l) | Self::Recovered(l) | Self::Fallback(l) => l,
        }
    }
}

fn contains_word(haystack: &str, needle: &str) -> bool {
    let h = haystack.to_ascii_lowercase();
    let n = needle.to_ascii_lowercase();
    h.split(|c: char| !c.is_ascii_alphanumeric())
        .any(|w| w == n)
}

pub fn resolve_choice(reply: &str, options: &[String]) -> ChoiceOutcome {
    debug_assert!(!options.is_empty(), "a choice link needs options");
    let fallback = || ChoiceOutcome::Fallback(options[0].clone());
    if options.is_empty() {
        return ChoiceOutcome::Fallback(String::new());
    }

    let bare: String = reply
        .trim()
        .to_ascii_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || c.is_whitespace())
        .collect();
    let bare = bare.trim();

    if let Some(exact) = options.iter().find(|o| o.to_ascii_lowercase() == bare) {
        return ChoiceOutcome::Exact(exact.clone());
    }

    let hits: Vec<&String> = options.iter().filter(|o| contains_word(reply, o)).collect();
    match hits.len() {
        1 => ChoiceOutcome::Recovered(hits[0].clone()),
        _ => fallback(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opts() -> Vec<String> {
        vec!["yes".to_owned(), "no".to_owned()]
    }

    #[test]
    fn a_clean_label_is_exact() {
        assert_eq!(
            resolve_choice("yes", &opts()),
            ChoiceOutcome::Exact("yes".into())
        );
    }

    #[test]
    fn a_label_inside_prose_is_recovered() {
        // Observed: "Yes, you should take an umbrella."
        assert_eq!(
            resolve_choice("Yes, you should take an umbrella.", &opts()),
            ChoiceOutcome::Recovered("yes".into())
        );
    }

    #[test]
    fn an_echoed_prompt_falls_back_to_the_first_option() {
        // Observed: the model echoed the user's input verbatim.
        assert_eq!(
            resolve_choice("The food was cold and late.", &opts()),
            ChoiceOutcome::Fallback("yes".into())
        );
    }

    #[test]
    fn several_labels_are_ambiguous_and_fall_back() {
        assert_eq!(
            resolve_choice("yes and no", &opts()),
            ChoiceOutcome::Fallback("yes".into())
        );
    }

    #[test]
    fn matching_ignores_case_and_punctuation() {
        assert_eq!(
            resolve_choice("NO.", &opts()),
            ChoiceOutcome::Exact("no".into())
        );
    }

    #[test]
    fn a_substring_of_a_longer_word_does_not_count_as_a_match() {
        // "nobody" must not match the option "no".
        assert_eq!(
            resolve_choice("nobody knows", &opts()),
            ChoiceOutcome::Fallback("yes".into())
        );
    }
}
