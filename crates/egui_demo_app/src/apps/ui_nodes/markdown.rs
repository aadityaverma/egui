//! The markdown subset the model may use inside `text` and `heading` nodes.
//!
//! `**bold**`, `*italic*`, `==highlight==`, `` `code` ``, `~~strike~~`. Emoji and
//! everything else pass through as literal text, so a model that wanders off
//! into links or lists degrades to plain characters rather than breaking.
//! Markers do not nest: inside a span the text is literal.

use egui::text::{LayoutJob, TextFormat};
use egui::{Color32, FontId, Stroke, TextStyle, Ui};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Span {
    pub text: String,
    pub bold: bool,
    pub italic: bool,
    pub strike: bool,
    pub highlight: bool,
    pub code: bool,
}

impl Span {
    fn plain(text: &str) -> Self {
        Self {
            text: text.to_owned(),
            ..Self::default()
        }
    }
    fn is_plain(&self) -> bool {
        !(self.bold || self.italic || self.strike || self.highlight || self.code)
    }
}

const MARKERS: &[(&str, Kind)] = &[
    // Longest first: `**` must win over `*`.
    ("**", Kind::Bold),
    ("==", Kind::Highlight),
    ("~~", Kind::Strike),
    ("`", Kind::Code),
    ("*", Kind::Italic),
];

#[derive(Clone, Copy)]
enum Kind {
    Bold,
    Italic,
    Strike,
    Highlight,
    Code,
}

pub fn parse_spans(md: &str) -> Vec<Span> {
    let mut spans: Vec<Span> = Vec::new();
    let mut plain = String::new();
    let mut i = 0;

    let flush = |plain: &mut String, spans: &mut Vec<Span>| {
        if !plain.is_empty() {
            spans.push(Span::plain(plain));
            plain.clear();
        }
    };

    while i < md.len() {
        let rest = &md[i..];
        if let Some((marker, kind)) = MARKERS.iter().find(|(m, _)| rest.starts_with(m)) {
            match closing(&rest[marker.len()..], marker) {
                Some(len) => {
                    flush(&mut plain, &mut spans);
                    let mut span = Span::plain(&rest[marker.len()..marker.len() + len]);
                    match kind {
                        Kind::Bold => span.bold = true,
                        Kind::Italic => span.italic = true,
                        Kind::Strike => span.strike = true,
                        Kind::Highlight => span.highlight = true,
                        Kind::Code => span.code = true,
                    }
                    spans.push(span);
                    i += marker.len() * 2 + len;
                }
                None => {
                    // Unmatched: the marker is ordinary text.
                    plain.push_str(marker);
                    i += marker.len();
                }
            }
        } else {
            let ch = rest.chars().next().expect("non-empty");
            plain.push(ch);
            i += ch.len_utf8();
        }
    }
    flush(&mut plain, &mut spans);

    // Merge neighbouring plain runs (an unmatched marker splits them).
    let mut merged: Vec<Span> = Vec::new();
    for s in spans {
        match merged.last_mut() {
            Some(last) if last.is_plain() && s.is_plain() => last.text.push_str(&s.text),
            _ => merged.push(s),
        }
    }
    merged
}

/// Length in bytes of the span body, if `rest` closes `marker` validly.
///
/// The body must be non-empty and neither start nor end with whitespace, which
/// keeps `2 * 3 * 4` and a lone `*` from becoming italics. Code is exempt from
/// the whitespace rule so `` ` ` `` style spans stay literal-friendly.
fn closing(rest: &str, marker: &str) -> Option<usize> {
    let end = rest.find(marker)?;
    let body = &rest[..end];
    if body.is_empty() {
        return None;
    }
    if marker != "`"
        && (body.starts_with(char::is_whitespace) || body.ends_with(char::is_whitespace))
    {
        return None;
    }
    // A lone `*` must not close on the first half of a `**`.
    if marker == "*" && rest[end..].starts_with("**") {
        return None;
    }
    Some(end)
}

/// Spans -> a `LayoutJob` in the current theme.
///
/// egui ships no bold face, so bold uses the theme's strong colour; highlight is
/// a background fill; code is the monospace face on the code background.
pub fn to_layout_job(md: &str, ui: &Ui, style: TextStyle) -> LayoutJob {
    let font = style.resolve(ui.style());
    let visuals = ui.visuals();
    let base = visuals.text_color();
    let mut job = LayoutJob::default();
    for span in parse_spans(md) {
        job.append(&span.text, 0.0, format_for(&span, &font, base, ui));
    }
    job
}

fn format_for(span: &Span, font: &FontId, base: Color32, ui: &Ui) -> TextFormat {
    let visuals = ui.visuals();
    let mut f = TextFormat {
        font_id: font.clone(),
        color: base,
        ..TextFormat::default()
    };
    if span.bold {
        f.color = visuals.strong_text_color();
    }
    if span.italic {
        f.italics = true;
    }
    if span.strike {
        f.strikethrough = Stroke::new(1.0, base);
    }
    if span.highlight {
        f.background = Color32::from_rgb(255, 224, 102);
        f.color = Color32::from_rgb(30, 30, 30);
    }
    if span.code {
        f.font_id = FontId::monospace(font.size * 0.95);
        f.background = visuals.code_bg_color;
    }
    f
}

#[cfg(test)]
mod tests {
    use super::*;

    fn only(md: &str) -> Span {
        let spans = parse_spans(md);
        assert_eq!(spans.len(), 1, "{spans:?}");
        spans.into_iter().next().unwrap()
    }

    #[test]
    fn each_marker_makes_its_span() {
        assert!(only("**hi**").bold);
        assert!(only("*hi*").italic);
        assert!(only("~~hi~~").strike);
        assert!(only("==hi==").highlight);
        assert!(only("`hi`").code);
        assert_eq!(only("**hi**").text, "hi");
    }

    #[test]
    fn mixed_line_keeps_order_and_plain_text() {
        let s = parse_spans("Pack **sunscreen**, ==passport== and `cash` 🏖️");
        let texts: Vec<_> = s.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(
            texts,
            [
                "Pack ",
                "sunscreen",
                ", ",
                "passport",
                " and ",
                "cash",
                " 🏖️"
            ]
        );
        assert!(s[1].bold && s[3].highlight && s[5].code);
    }

    #[test]
    fn unmatched_markers_are_literal() {
        assert_eq!(only("**oops").text, "**oops");
        assert_eq!(only("a * b").text, "a * b");
        assert_eq!(only("==x").text, "==x");
        assert_eq!(only("trailing `").text, "trailing `");
        assert!(only("**oops").is_plain());
    }

    #[test]
    fn spaces_inside_markers_do_not_make_a_span() {
        assert!(only("2 * 3 * 4").is_plain());
        assert!(only("** not bold **").is_plain());
    }

    #[test]
    fn markers_do_not_nest() {
        let s = only("**a *b* c**");
        assert!(s.bold && !s.italic);
        assert_eq!(s.text, "a *b* c");
    }

    #[test]
    fn code_is_literal() {
        let s = only("`**x**`");
        assert!(s.code && !s.bold);
        assert_eq!(s.text, "**x**");
    }

    #[test]
    fn emoji_and_newlines_pass_through() {
        let s = only("héllo 🚀\nline two");
        assert_eq!(s.text, "héllo 🚀\nline two");
    }

    #[test]
    fn bold_does_not_split_into_two_italics() {
        let s = parse_spans("**x**");
        assert_eq!(s.len(), 1);
        assert!(s[0].bold && !s[0].italic);
    }

    #[test]
    fn layout_job_carries_the_formatting() {
        let ctx = egui::Context::default();
        let _ = ctx.run_ui(Default::default(), |ui| {
            let job = to_layout_job("a **b** ==c== `d` *e* ~~f~~", ui, TextStyle::Body);
            let by_text = |t: &str| {
                job.sections
                    .iter()
                    .find(|s| &job.text[s.byte_range.start.0..s.byte_range.end.0] == t)
                    .unwrap_or_else(|| panic!("no section {t:?}"))
                    .format
                    .clone()
            };
            assert_eq!(by_text("b").color, ui.visuals().strong_text_color());
            assert_ne!(by_text("c").background, Color32::TRANSPARENT);
            assert_eq!(by_text("d").font_id.family, egui::FontFamily::Monospace);
            assert!(by_text("e").italics);
            assert_ne!(by_text("f").strikethrough, Stroke::NONE);
        });
    }
}
