//! The widget DSL: parsing and validating what the model emits.
//!
//! This is where the model's unreliability is absorbed. A 360M model produced
//! clean output in roughly 5 of 10 spike runs, so every rule here exists because
//! a real generation broke it -- see the design spec. The module is pure: no
//! egui, no wasm, no LLM, so all of it runs under plain `cargo test`.

/// Hard cap per message. The model pads when unsure -- asked for a volume
/// control it emitted a slider plus nearly every other widget type.
pub const MAX_WIDGETS: usize = 8;

/// Labels the model copies verbatim out of any schema it is shown. A tag
/// carrying one of these is a echoed placeholder, not a real widget.
const PLACEHOLDER_LABELS: &[&str] = &["TEXT", "NAME", "LABEL", "VALUE", "OPTIONS"];

/// One `[...]` span lifted from the reply, before any interpretation.
#[derive(Clone, Debug, PartialEq)]
pub struct RawTag {
    pub kind: String,
    pub attrs: Vec<(String, String)>,
    /// Exactly what the model wrote, kept so the UI can show the source beside
    /// the widget it produced.
    pub source: String,
}

impl RawTag {
    fn attr(&self, key: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Parsed {
    /// Text before the first `[`. Always safe to show while streaming.
    pub prose: String,
    /// Complete, closed tags only.
    pub tags: Vec<RawTag>,
    /// A `[` is open with no `]` yet -- the stream is mid-tag.
    pub pending: bool,
}

/// Split a (possibly partial) reply into prose and complete tags.
///
/// A tag is returned only once its closing `]` has arrived, so a caller can
/// render incrementally without ever showing `[slider label="Tem`.
pub fn parse(text: &str) -> Parsed {
    let first = text.find('[');
    let prose = match first {
        Some(i) => text[..i].to_owned(),
        None => text.to_owned(),
    };

    let mut tags = Vec::new();
    let mut pending = false;
    let mut rest = first.map_or("", |i| &text[i..]);

    while let Some(open) = rest.find('[') {
        let after = &rest[open..];
        let Some(close) = after.find(']') else {
            // Unclosed: the stream has not finished this tag.
            pending = true;
            break;
        };
        let source = &after[..=close];
        if let Some(tag) = parse_tag(source) {
            tags.push(tag);
        }
        rest = &after[close + 1..];
    }

    Parsed {
        prose: prose.trim_end().to_owned(),
        tags,
        pending,
    }
}

fn parse_tag(source: &str) -> Option<RawTag> {
    let inner = source.strip_prefix('[')?.strip_suffix(']')?;
    let mut chars = inner.char_indices().peekable();

    // Leading word is the tag kind.
    let mut kind_end = inner.len();
    for (i, c) in inner.char_indices() {
        if c.is_whitespace() {
            kind_end = i;
            break;
        }
    }
    let kind = inner[..kind_end].trim().to_ascii_lowercase();
    if kind.is_empty() {
        return None;
    }

    let mut attrs = Vec::new();
    let mut i = kind_end;
    let bytes = inner.as_bytes();

    while i < inner.len() {
        while i < inner.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= inner.len() {
            break;
        }
        let key_start = i;
        while i < inner.len() && bytes[i] != b'=' && !bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let key = inner[key_start..i].trim().to_ascii_lowercase();
        if key.is_empty() {
            break;
        }
        // A bare word with no '=' carries no value; skip it rather than choke.
        if i >= inner.len() || bytes[i] != b'=' {
            continue;
        }
        i += 1; // consume '='

        let value = if i < inner.len() && bytes[i] == b'"' {
            i += 1;
            let start = i;
            while i < inner.len() && bytes[i] != b'"' {
                i += 1;
            }
            let v = inner[start..i.min(inner.len())].to_owned();
            if i < inner.len() {
                i += 1; // closing quote
            }
            v
        } else {
            let start = i;
            while i < inner.len() && !bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            inner[start..i].to_owned()
        };
        attrs.push((key, value));
    }

    let _ = &mut chars;
    Some(RawTag {
        kind,
        attrs,
        source: source.to_owned(),
    })
}

#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Deserialize, serde::Serialize))]
pub enum WidgetSpec {
    Slider {
        label: String,
        min: f32,
        max: f32,
        value: f32,
    },
    Checkbox {
        label: String,
        value: bool,
    },
    Button {
        label: String,
    },
    Text {
        label: String,
        value: String,
    },
    Color {
        label: String,
        rgb: [u8; 3],
    },
    Combo {
        label: String,
        options: Vec<String>,
        value: String,
    },
    Progress {
        label: String,
        value: f32,
    },
}

impl WidgetSpec {
    pub fn label(&self) -> &str {
        match self {
            Self::Slider { label, .. }
            | Self::Checkbox { label, .. }
            | Self::Button { label }
            | Self::Text { label, .. }
            | Self::Color { label, .. }
            | Self::Combo { label, .. }
            | Self::Progress { label, .. } => label,
        }
    }

    /// Colour key for the source view: colour carries the widget type rather
    /// than decorating it, matching the flow-graph convention.
    pub fn type_name(&self) -> &'static str {
        match self {
            Self::Slider { .. } => "slider",
            Self::Checkbox { .. } => "checkbox",
            Self::Button { .. } => "button",
            Self::Text { .. } => "text",
            Self::Color { .. } => "color",
            Self::Combo { .. } => "combo",
            Self::Progress { .. } => "progress",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Deserialize, serde::Serialize))]
pub struct Accepted {
    /// Derived from the label; the model is never asked for an id, because
    /// every id it was ever asked for came back as the literal placeholder.
    pub id: String,
    pub spec: WidgetSpec,
    pub source: String,
}

#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Deserialize, serde::Serialize))]
pub struct RejectedTag {
    pub raw: String,
    pub reason: Reason,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Deserialize, serde::Serialize))]
pub enum Reason {
    UnknownKind,
    MissingLabel,
    PlaceholderLabel,
    MissingOptions,
    ValueOutOfRange,
    TooMany,
}

fn parse_num(raw: Option<&str>) -> Option<f32> {
    raw?.trim().parse::<f32>().ok()
}

fn parse_bool(raw: Option<&str>) -> Option<bool> {
    match raw?.trim().to_ascii_lowercase().as_str() {
        "true" => Some(true),
        "false" => Some(false),
        // "true|false" is the schema alternation echoed back verbatim.
        _ => None,
    }
}

fn parse_color(raw: Option<&str>) -> Option<[u8; 3]> {
    let hex = raw?.trim().trim_start_matches('#');
    if hex.len() != 6 {
        return None;
    }
    let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
    let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
    let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
    Some([r, g, b])
}

/// `"Small, Medium , Large"` -> three trimmed, non-empty options.
fn parse_options(raw: Option<&str>) -> Vec<String> {
    raw.map(|s| {
        s.split(',')
            .map(str::trim)
            .filter(|o| !o.is_empty())
            .map(ToOwned::to_owned)
            .collect()
    })
    .unwrap_or_default()
}

/// Validate one tag. Numeric slider bounds are *repaired* rather than rejected,
/// because a slider with a bad range is still the widget the user asked for.
pub fn validate(tag: &RawTag) -> Result<WidgetSpec, RejectedTag> {
    let reject = |reason| {
        Err(RejectedTag {
            raw: tag.source.clone(),
            reason,
        })
    };

    let label = tag.attr("label").map(str::trim).unwrap_or_default();
    // `button` is the one tag whose label is its entire content, so a missing
    // label is fatal for every kind alike.
    if label.is_empty() {
        return reject(Reason::MissingLabel);
    }
    if PLACEHOLDER_LABELS.contains(&label.to_ascii_uppercase().as_str()) {
        return reject(Reason::PlaceholderLabel);
    }
    let label = label.to_owned();

    match tag.kind.as_str() {
        "slider" => {
            // Repair, do not reject: `min=SMALL max=LARGE` was a real output.
            let min = parse_num(tag.attr("min")).unwrap_or(0.0);
            let max = parse_num(tag.attr("max")).unwrap_or(1.0);
            let (min, max) = if min < max { (min, max) } else { (0.0, 1.0) };
            let value = parse_num(tag.attr("value")).unwrap_or((min + max) / 2.0);
            Ok(WidgetSpec::Slider {
                label,
                min,
                max,
                value: value.clamp(min, max),
            })
        }
        "checkbox" => Ok(WidgetSpec::Checkbox {
            label,
            value: parse_bool(tag.attr("value")).unwrap_or(false),
        }),
        "button" => Ok(WidgetSpec::Button { label }),
        "text" => Ok(WidgetSpec::Text {
            label,
            value: tag.attr("value").unwrap_or_default().to_owned(),
        }),
        "color" => Ok(WidgetSpec::Color {
            label,
            rgb: parse_color(tag.attr("value")).unwrap_or([0x33, 0x66, 0xFF]),
        }),
        "combo" => {
            let options = parse_options(tag.attr("options"));
            if options.is_empty() {
                return reject(Reason::MissingOptions);
            }
            let value = tag
                .attr("value")
                .map(str::trim)
                .filter(|v| options.iter().any(|o| o == v))
                .unwrap_or(&options[0])
                .to_owned();
            Ok(WidgetSpec::Combo {
                label,
                options,
                value,
            })
        }
        "progress" => match parse_num(tag.attr("value")) {
            // Clamping a slightly-out-of-range number is a repair; a
            // non-numeric progress value is not recoverable.
            Some(v) if v.is_finite() => Ok(WidgetSpec::Progress {
                label,
                value: v.clamp(0.0, 1.0),
            }),
            _ => reject(Reason::ValueOutOfRange),
        },
        _ => reject(Reason::UnknownKind),
    }
}

/// `"Dark mode"` -> `"dark_mode"`.
pub fn slug(label: &str) -> String {
    let mut out = String::with_capacity(label.len());
    let mut prev_sep = false;
    for c in label.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
            prev_sep = false;
        } else if !prev_sep && !out.is_empty() {
            out.push('_');
            prev_sep = true;
        }
    }
    let trimmed = out.trim_end_matches('_').to_owned();
    if trimmed.is_empty() {
        "widget".to_owned()
    } else {
        trimmed
    }
}

/// Validate a whole message: per-tag rules, the widget cap, and id derivation.
pub fn validate_all(tags: &[RawTag]) -> (Vec<Accepted>, Vec<RejectedTag>) {
    let mut accepted: Vec<Accepted> = Vec::new();
    let mut rejected = Vec::new();
    let mut used: std::collections::HashMap<String, usize> = std::collections::HashMap::new();

    for tag in tags {
        match validate(tag) {
            Ok(spec) => {
                // The cap applies after validation, so invalid padding does not
                // consume the budget that real widgets need.
                if accepted.len() >= MAX_WIDGETS {
                    rejected.push(RejectedTag {
                        raw: tag.source.clone(),
                        reason: Reason::TooMany,
                    });
                    continue;
                }
                let base = slug(spec.label());
                let id = match used.entry(base.clone()) {
                    std::collections::hash_map::Entry::Occupied(mut e) => {
                        *e.get_mut() += 1;
                        format!("{base}_{}", e.get())
                    }
                    std::collections::hash_map::Entry::Vacant(e) => {
                        e.insert(0);
                        base
                    }
                };
                accepted.push(Accepted {
                    id,
                    spec,
                    source: tag.source.clone(),
                });
            }
            Err(r) => rejected.push(r),
        }
    }

    (accepted, rejected)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tags_of(text: &str) -> Vec<RawTag> {
        parse(text).tags
    }

    #[test]
    fn parses_prose_then_tags() {
        let p = parse("Here you go:\n[button label=\"Regenerate\"]");
        assert_eq!(p.prose, "Here you go:");
        assert_eq!(p.tags.len(), 1);
        assert_eq!(p.tags[0].kind, "button");
        assert!(!p.pending);
    }

    #[test]
    fn a_half_written_tag_is_never_returned() {
        // The single most important streaming guarantee: no partial tag escapes.
        let p = parse("Sure!\n[slider label=\"Tem");
        assert!(p.tags.is_empty());
        assert!(p.pending, "caller must know to keep showing the indicator");
        assert_eq!(p.prose, "Sure!");
    }

    #[test]
    fn complete_tags_before_a_partial_one_are_still_returned() {
        let p = parse("[button label=\"Go\"]\n[slider label=\"Te");
        assert_eq!(p.tags.len(), 1);
        assert!(p.pending);
    }

    #[test]
    fn parses_quoted_and_bare_attributes() {
        let t = &tags_of(r#"[slider label="Temperature" min=0 max=1 value=0.5]"#)[0];
        assert_eq!(t.attr("label"), Some("Temperature"));
        assert_eq!(t.attr("min"), Some("0"));
        assert_eq!(t.attr("value"), Some("0.5"));
    }

    #[test]
    fn quoted_values_may_contain_spaces_and_commas() {
        let t = &tags_of(r#"[combo label="Size" options="Small, Medium, Large"]"#)[0];
        assert_eq!(t.attr("options"), Some("Small, Medium, Large"));
    }

    // --- fixtures taken from real spike output -------------------------------

    #[test]
    fn echoed_id_placeholder_is_ignored_not_fatal() {
        // All 10 run-3 outputs emitted `id=NAME` literally. We never ask for an
        // id, so its presence must not cost the user a widget.
        let t = &tags_of(r#"[checkbox id=NAME label="Dark mode" value=true]"#)[0];
        let spec = validate(t).expect("id=NAME must not reject the tag");
        assert_eq!(
            spec,
            WidgetSpec::Checkbox {
                label: "Dark mode".into(),
                value: true
            }
        );
    }

    #[test]
    fn checkbox_value_alternation_repairs_to_false() {
        let t = &tags_of(r#"[checkbox label="Dark mode" value=true|false]"#)[0];
        assert_eq!(
            validate(t),
            Ok(WidgetSpec::Checkbox {
                label: "Dark mode".into(),
                value: false
            })
        );
    }

    #[test]
    fn non_numeric_slider_bounds_repair_to_unit_range() {
        let t = &tags_of(r#"[slider label="Volume" min=SMALL max=LARGE]"#)[0];
        assert_eq!(
            validate(t),
            Ok(WidgetSpec::Slider {
                label: "Volume".into(),
                min: 0.0,
                max: 1.0,
                value: 0.5
            })
        );
    }

    #[test]
    fn inverted_slider_bounds_repair_rather_than_reject() {
        let t = &tags_of(r#"[slider label="Zoom" min=10 max=2 value=5]"#)[0];
        let Ok(WidgetSpec::Slider { min, max, .. }) = validate(t) else {
            panic!("expected a repaired slider");
        };
        assert!(min < max, "a slider with min >= max cannot be dragged");
    }

    #[test]
    fn combo_without_options_is_rejected() {
        let t = &tags_of(r#"[combo label="Size" value="Small"]"#)[0];
        assert_eq!(validate(t).unwrap_err().reason, Reason::MissingOptions);
    }

    #[test]
    fn combo_value_outside_its_options_falls_back_to_the_first() {
        let t = &tags_of(r#"[combo label="Size" options="S,M,L" value="XL"]"#)[0];
        let Ok(WidgetSpec::Combo { value, .. }) = validate(t) else {
            panic!("expected a combo");
        };
        assert_eq!(value, "S", "a value not in the list would render as blank");
    }

    #[test]
    fn placeholder_labels_are_rejected() {
        for label in ["TEXT", "NAME", "LABEL"] {
            let src = format!("[text label=\"{label}\"]");
            let t = &tags_of(&src)[0];
            assert_eq!(
                validate(t).unwrap_err().reason,
                Reason::PlaceholderLabel,
                "{label} is an echoed placeholder, not a real label"
            );
        }
    }

    #[test]
    fn missing_label_is_rejected() {
        let t = &tags_of("[slider min=0 max=1]")[0];
        assert_eq!(validate(t).unwrap_err().reason, Reason::MissingLabel);
    }

    #[test]
    fn invented_tag_names_are_rejected() {
        let t = &tags_of(r#"[dropdown label="Size"]"#)[0];
        assert_eq!(validate(t).unwrap_err().reason, Reason::UnknownKind);
    }

    #[test]
    fn progress_clamps_but_rejects_non_numeric() {
        let over = &tags_of(r#"[progress label="Download" value=4]"#)[0];
        assert_eq!(
            validate(over),
            Ok(WidgetSpec::Progress {
                label: "Download".into(),
                value: 1.0
            })
        );
        let bad = &tags_of(r#"[progress label="Download" value=lots]"#)[0];
        assert_eq!(validate(bad).unwrap_err().reason, Reason::ValueOutOfRange);
    }

    #[test]
    fn color_falls_back_when_not_six_hex_digits() {
        let t = &tags_of(r#"[color label="Accent" value=blue]"#)[0];
        let Ok(WidgetSpec::Color { rgb, .. }) = validate(t) else {
            panic!("expected a colour");
        };
        assert_eq!(rgb, [0x33, 0x66, 0xFF]);
    }

    #[test]
    fn padded_reply_is_capped_at_eight_widgets() {
        // "Give me a volume control" produced a slider plus one of nearly
        // every other widget type.
        let mut src = String::new();
        for i in 0..12 {
            src.push_str(&format!("[checkbox label=\"Option {i}\" value=false]\n"));
        }
        let (accepted, rejected) = validate_all(&tags_of(&src));
        assert_eq!(accepted.len(), MAX_WIDGETS);
        assert_eq!(rejected.len(), 4);
        assert!(rejected.iter().all(|r| r.reason == Reason::TooMany));
    }

    #[test]
    fn invalid_tags_do_not_consume_the_widget_budget() {
        let mut src = String::new();
        for _ in 0..5 {
            src.push_str("[dropdown label=\"nope\"]\n"); // invalid
        }
        for i in 0..8 {
            src.push_str(&format!("[button label=\"Real {i}\"]\n"));
        }
        let (accepted, _) = validate_all(&tags_of(&src));
        assert_eq!(
            accepted.len(),
            8,
            "junk before the real widgets must not starve them"
        );
    }

    #[test]
    fn duplicate_labels_get_distinct_ids() {
        // The degenerate reply: the same slider emitted several times.
        let src = r#"[slider label="Temperature" min=0 max=1]
[slider label="Temperature" min=0 max=1]
[slider label="Temperature" min=0 max=1]"#;
        let (accepted, _) = validate_all(&tags_of(src));
        let ids: Vec<&str> = accepted.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(ids, vec!["temperature", "temperature_1", "temperature_2"]);
    }

    #[test]
    fn ids_are_slugs_of_labels() {
        assert_eq!(slug("Dark mode"), "dark_mode");
        assert_eq!(slug("  Temperature  "), "temperature");
        assert_eq!(slug("A/B test!"), "a_b_test");
        assert_eq!(slug("!!!"), "widget", "an id must never be empty");
    }

    #[test]
    fn source_is_preserved_for_the_side_by_side_view() {
        let src = r#"[slider label="Temperature" min=0 max=1 value=0.5]"#;
        let (accepted, _) = validate_all(&tags_of(src));
        assert_eq!(
            accepted[0].source, src,
            "the left column shows this verbatim"
        );
    }

    #[test]
    fn a_reply_with_no_tags_is_not_an_error() {
        let p = parse("I can't help with that, sorry.");
        assert!(p.tags.is_empty());
        assert!(!p.pending);
        assert_eq!(p.prose, "I can't help with that, sorry.");
    }
}
