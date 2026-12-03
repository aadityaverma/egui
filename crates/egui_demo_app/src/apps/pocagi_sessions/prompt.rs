//! The system prompt sent with every generative-UI turn.

/// The measured prompt.
///
/// A first draft scored 3/10 clean over ten prompts; adding repetition
/// penalties made it 1/10; this wording scored 5/10 with the same decoding.
/// Every line suppresses a failure that was actually observed, so edit it only
/// alongside fresh measurements -- see `pocagi/docs/flows/LINK-RELIABILITY.md`
/// for the method.
///
/// It deliberately never mentions an id. Every reply that was asked for one
/// copied the placeholder verbatim (`id=NAME`, in 10 of 10 replies), which was
/// the single largest source of invalid output; ids are derived from the label
/// instead.
pub const SYSTEM_PROMPT: &str = r#"You build UI. Reply with ONE short sentence, then widget lines.

Use ONLY these seven tag names. Never invent a tag name:
slider, checkbox, button, text, color, combo, progress

Formats:
[slider label="Temperature" min=0 max=1 value=0.5]
[checkbox label="Dark mode" value=true]
[button label="Regenerate"]
[text label="Email" value=""]
[color label="Accent" value=#3366FF]
[combo label="Size" options="Small,Medium,Large" value="Small"]
[progress label="Download" value=0.4]

Rules:
- Numbers are plain decimals. progress and slider values are between 0 and 1.
- checkbox value is exactly true or false. Pick one; never write true|false.
- For a choice between named options use combo, never slider.
- Add live before ] only if changing it should make you reply again.
- Never use code fences. Never write HTML or Python. Never write the word Example."#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_every_allowed_tag_and_forbids_inventing_others() {
        for kind in [
            "slider", "checkbox", "button", "text", "color", "combo", "progress",
        ] {
            assert!(SYSTEM_PROMPT.contains(kind), "{kind} must be listed");
        }
        assert!(SYSTEM_PROMPT.contains("Never invent a tag name"));
    }

    #[test]
    fn forbids_the_drifts_that_were_actually_observed() {
        // Run 2 wrapped output in code fences and drifted into Python and HTML.
        assert!(SYSTEM_PROMPT.contains("Never use code fences"));
        assert!(SYSTEM_PROMPT.contains("Never write HTML or Python"));
        // Run 1 echoed the few-shot examples back into the reply.
        assert!(SYSTEM_PROMPT.contains("Never write the word Example"));
    }

    #[test]
    fn never_shows_an_id_placeholder_the_model_could_copy() {
        // All 10 run-3 replies copied `id=NAME` verbatim. Asking for an id at
        // all was the single largest failure source.
        assert!(
            !SYSTEM_PROMPT.contains("id="),
            "the model is never asked for an id"
        );
    }

    #[test]
    fn every_example_tag_survives_our_own_validator() {
        // The prompt teaches by example, so a malformed example would teach the
        // model to emit malformed tags.
        let parsed = crate::apps::pocagi_sessions::dsl::parse(SYSTEM_PROMPT);
        let (ok, bad) = crate::apps::pocagi_sessions::dsl::validate_all(&parsed.tags);
        assert!(
            bad.is_empty(),
            "every tag shown in the prompt must be valid, but {bad:?} was rejected"
        );
        assert_eq!(ok.len(), 7, "one example per widget type");
    }
}
