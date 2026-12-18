//! Aditya Verma's CV, rendered from `pocagi/cv/cv.json`.
//!
//! The JSON is the single source of truth: the Word/PDF CV and this tab are both
//! generated from it, so they cannot drift apart. The phone number lives in a
//! separate, untracked `cv/private.json` and is deliberately never read here —
//! this tab is the public landing page of adityav.dev.

use egui::text::{LayoutJob, TextFormat};
use egui::{Align, Color32, FontId, Layout, RichText, TextStyle, Ui};
use serde::Deserialize;

const CV_JSON: &str = include_str!("../../../../../pocagi/cv/cv.json");

/// Widest the résumé column gets, so lines stay readable on big screens.
const MAX_WIDTH: f32 = 820.0;

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct Contact {
    pub email: String,
    pub site: String,
    pub linkedin: String,
    pub github: String,
    pub scholar: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct Bullet {
    pub lead: String,
    pub text: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct Job {
    pub org: String,
    pub role: String,
    pub dates: String,
    pub tagline: String,
    pub bullets: Vec<Bullet>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct Project {
    pub name: String,
    pub links: Vec<String>,
    pub bullets: Vec<Bullet>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct Education {
    pub school: String,
    pub degree: String,
    pub dates: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct SkillRow {
    pub label: String,
    pub items: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct Cv {
    pub name: String,
    pub headline: String,
    pub contact: Contact,
    pub summary: String,
    pub experience: Vec<Job>,
    pub projects: Vec<Project>,
    pub research: Vec<Bullet>,
    pub education: Vec<Education>,
    pub skills: Vec<SkillRow>,
    pub certifications: Vec<String>,
}

impl Cv {
    /// The CV compiled into the binary. A malformed file is a build-time
    /// mistake caught by the tests, so at runtime it degrades to an empty CV
    /// instead of panicking.
    pub fn bundled() -> Self {
        serde_json::from_str(&displayable(CV_JSON)).unwrap_or_default()
    }
}

/// egui's bundled fonts have no glyph for some typographic characters the
/// Word/PDF CV uses (seen in the browser as a box: "STEP□GLB"). Swap them for
/// characters the fonts do have; cv.json itself stays the typographic source.
fn displayable(s: &str) -> String {
    s.replace('→', "->")
}

/// Should this host open on the CV tab? `adityav.dev` and its subdomains do;
/// everything else (pocagi.com, localhost, the tailnet name) keeps its default.
#[cfg_attr(not(any(test, target_arch = "wasm32")), expect(dead_code))]
pub fn host_lands_on_cv(hostname: &str) -> bool {
    let h = hostname.trim().trim_end_matches('.').to_ascii_lowercase();
    h == "adityav.dev" || h.ends_with(".adityav.dev")
}

/// Turns a bare "linkedin.com/in/x" into a clickable https URL.
fn url_for(s: &str) -> String {
    if s.starts_with("http://") || s.starts_with("https://") {
        s.to_owned()
    } else {
        format!("https://{s}")
    }
}

/// Looks like something a browser can open (has a dot and no spaces).
fn is_link(s: &str) -> bool {
    s.contains('.') && !s.contains(' ')
}

#[derive(Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(default))]
pub struct CvApp {
    /// Case-insensitive keyword highlight across bullets and skills.
    filter: String,
    #[cfg_attr(feature = "serde", serde(skip))]
    cv: Option<Cv>,
}

impl CvApp {
    fn cv(&mut self) -> &Cv {
        self.cv.get_or_insert_with(Cv::bundled)
    }

    pub fn ui(&mut self, ui: &mut Ui) {
        let filter = self.filter.trim().to_lowercase();
        let cv = self.cv().clone();
        let accent = ui.visuals().hyperlink_color;

        egui::ScrollArea::vertical()
            .id_salt("cv_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.vertical_centered(|ui| {
                    let width = ui.available_width().min(MAX_WIDTH);
                    ui.allocate_ui_with_layout(
                        egui::vec2(width, 0.0),
                        Layout::top_down(Align::Min),
                        |ui| {
                            ui.set_width(width);
                            self.top_bar(ui);
                            ui.add_space(6.0);
                            header(ui, &cv);
                            body(ui, &cv, &filter, accent);
                            ui.add_space(24.0);
                        },
                    );
                });
            });
    }

    fn top_bar(&mut self, ui: &mut Ui) {
        ui.horizontal_wrapped(|ui| {
            ui.hyperlink_to("⬇ Download PDF", "cv.pdf");
            ui.weak("·");
            ui.weak("Live:");
            ui.hyperlink_to("pocagi.com", "https://pocagi.com");
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if !self.filter.is_empty() && ui.small_button("✖").clicked() {
                    self.filter.clear();
                }
                ui.add(
                    egui::TextEdit::singleline(&mut self.filter)
                        .hint_text("filter skills/keywords")
                        .desired_width(200.0),
                );
            });
        });
    }
}

fn header(ui: &mut Ui, cv: &Cv) {
    ui.label(RichText::new(&cv.name).size(30.0).strong());
    ui.label(RichText::new(&cv.headline).size(15.0));
    ui.add_space(2.0);
    ui.horizontal_wrapped(|ui| {
        let c = &cv.contact;
        let mut first = true;
        let mut sep = |ui: &mut Ui| {
            if !std::mem::take(&mut first) {
                ui.weak("|");
            }
        };
        if !c.email.is_empty() {
            sep(ui);
            ui.hyperlink_to(&c.email, format!("mailto:{}", c.email));
        }
        for s in [&c.site, &c.linkedin, &c.github] {
            if !s.is_empty() {
                sep(ui);
                ui.hyperlink_to(s.as_str(), url_for(s));
            }
        }
        if !c.scholar.is_empty() {
            sep(ui);
            if is_link(&c.scholar) {
                ui.hyperlink_to(&c.scholar, url_for(&c.scholar));
            } else {
                ui.label(&c.scholar);
            }
        }
    });
}

fn body(ui: &mut Ui, cv: &Cv, filter: &str, accent: Color32) {
    if !cv.summary.is_empty() {
        section(ui, "SUMMARY", accent);
        ui.label(highlighted(ui, "", &cv.summary, filter));
    }

    if !cv.experience.is_empty() {
        section(ui, "EXPERIENCE", accent);
        for job in &cv.experience {
            dated_row(ui, &format!("{} — {}", job.org, job.role), &job.dates);
            if !job.tagline.is_empty() {
                ui.label(RichText::new(&job.tagline).italics().weak());
            }
            bullets(ui, &job.bullets, filter);
            ui.add_space(6.0);
        }
    }

    if !cv.projects.is_empty() {
        section(ui, "SELECTED PROJECTS", accent);
        for p in &cv.projects {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new(&p.name).strong());
                for link in &p.links {
                    ui.weak("·");
                    ui.hyperlink_to(link.as_str(), url_for(link));
                }
            });
            bullets(ui, &p.bullets, filter);
            ui.add_space(6.0);
        }
    }

    if !cv.research.is_empty() {
        section(ui, "RESEARCH & ACADEMIC PROJECTS", accent);
        bullets(ui, &cv.research, filter);
    }

    if !cv.education.is_empty() {
        section(ui, "EDUCATION", accent);
        for e in &cv.education {
            dated_row(ui, &e.school, &e.dates);
            ui.label(RichText::new(&e.degree).italics());
            ui.add_space(4.0);
        }
    }

    if !cv.skills.is_empty() {
        section(ui, "SKILLS", accent);
        for row in &cv.skills {
            ui.label(highlighted(
                ui,
                &format!("{}: ", row.label),
                &row.items,
                filter,
            ));
        }
    }

    if !cv.certifications.is_empty() {
        section(ui, "CERTIFICATIONS & ACTIVITIES", accent);
        for c in &cv.certifications {
            bullet_row(ui, highlighted(ui, "", c, filter));
        }
    }
}

fn section(ui: &mut Ui, title: &str, accent: Color32) {
    ui.add_space(10.0);
    ui.label(RichText::new(title).strong().color(accent).size(14.0));
    ui.separator();
}

/// Bold left text with the dates right-aligned on the same row.
fn dated_row(ui: &mut Ui, left: &str, dates: &str) {
    ui.horizontal(|ui| {
        ui.label(RichText::new(left).strong());
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.weak(dates);
        });
    });
}

fn bullets(ui: &mut Ui, items: &[Bullet], filter: &str) {
    for b in items {
        let lead = if b.lead.is_empty() {
            String::new()
        } else {
            format!("{}: ", b.lead)
        };
        bullet_row(ui, highlighted(ui, &lead, &b.text, filter));
    }
}

fn bullet_row(ui: &mut Ui, job: LayoutJob) {
    ui.horizontal_top(|ui| {
        ui.label("•");
        ui.add(egui::Label::new(job).wrap());
    });
}

/// `lead` in bold then `text`, with every case-insensitive occurrence of
/// `filter` given a highlight background. Matching happens on the lowercased
/// string, but byte offsets are only used when lowercasing preserved the
/// length, so multi-byte case changes can never split a character.
fn highlighted(ui: &Ui, lead: &str, text: &str, filter: &str) -> LayoutJob {
    let font = TextStyle::Body.resolve(ui.style());
    let color = ui.visuals().text_color();
    let strong = ui.visuals().strong_text_color();
    let hl_bg = ui.visuals().selection.bg_fill;

    let mut job = LayoutJob::default();
    job.wrap.max_width = f32::INFINITY;
    if !lead.is_empty() {
        append(&mut job, lead, &font, strong, None);
    }

    let lower = text.to_lowercase();
    if filter.is_empty() || lower.len() != text.len() {
        append(&mut job, text, &font, color, None);
        return job;
    }

    let mut pos = 0;
    while let Some(found) = lower[pos..].find(filter) {
        let start = pos + found;
        let end = start + filter.len();
        if !text.is_char_boundary(start) || !text.is_char_boundary(end) {
            break;
        }
        append(&mut job, &text[pos..start], &font, color, None);
        append(&mut job, &text[start..end], &font, strong, Some(hl_bg));
        pos = end;
    }
    append(&mut job, &text[pos..], &font, color, None);
    job
}

fn append(job: &mut LayoutJob, s: &str, font: &FontId, color: Color32, bg: Option<Color32>) {
    if s.is_empty() {
        return;
    }
    let mut fmt = TextFormat::simple(font.clone(), color);
    if let Some(bg) = bg {
        fmt.background = bg;
    }
    job.append(s, 0.0, fmt);
}

impl crate::DemoApp for CvApp {
    fn demo_ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        egui::CentralPanel::default().show(ui, |ui| self.ui(ui));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui_kittest::Harness;
    use egui_kittest::kittest::Queryable as _;

    #[test]
    fn the_bundled_cv_parses_with_the_expected_shape() {
        let cv: Cv = serde_json::from_str(CV_JSON).expect("cv.json must parse");
        // Every glyph the widget shows must exist in egui's bundled fonts.
        let shown = format!("{:?}", Cv::bundled());
        assert!(
            !shown.contains('→'),
            "arrows are swapped for '->' before display"
        );
        assert!(shown.contains("STEP->GLB"));
        assert_eq!(cv.name, "Aditya Verma");
        assert_eq!(cv.experience.len(), 5);
        assert_eq!(cv.experience[0].org, "Futurecraft Technologies");
        assert_eq!(cv.experience[0].bullets.len(), 9);
        assert_eq!(cv.projects.len(), 1);
        assert_eq!(cv.skills.len(), 8);
    }

    #[test]
    fn the_public_cv_never_carries_a_phone_number() {
        assert!(
            !CV_JSON.contains("+91"),
            "cv.json must not hold the phone number"
        );
        assert!(!CV_JSON.contains("phone"));
    }

    #[test]
    fn only_adityav_dev_lands_on_the_cv() {
        assert!(host_lands_on_cv("adityav.dev"));
        assert!(host_lands_on_cv("www.adityav.dev"));
        assert!(host_lands_on_cv("ADITYAV.DEV."));
        assert!(!host_lands_on_cv("pocagi.com"));
        assert!(!host_lands_on_cv("localhost"));
        assert!(!host_lands_on_cv("notadityav.dev"));
        assert!(!host_lands_on_cv("adityav.dev.evil.com"));
    }

    #[test]
    fn links_become_urls() {
        assert_eq!(url_for("linkedin.com/in/x"), "https://linkedin.com/in/x");
        assert_eq!(url_for("https://a.b"), "https://a.b");
        assert!(!is_link("Google Scholar"));
    }

    fn text_of(job: &LayoutJob) -> String {
        job.text.clone()
    }

    #[test]
    fn highlight_keeps_the_text_and_marks_every_match() {
        let ctx = egui::Context::default();
        let mut seen = None;
        let _ = ctx.run_ui(Default::default(), |ui| {
            let job = highlighted(ui, "Lead: ", "Rust and rust and RUST", "rust");
            seen = Some(job);
        });
        let job = seen.unwrap();
        assert_eq!(text_of(&job), "Lead: Rust and rust and RUST");
        let marked = job
            .sections
            .iter()
            .filter(|s| s.format.background != Color32::TRANSPARENT)
            .count();
        assert_eq!(marked, 3);
    }

    #[test]
    fn highlight_is_safe_with_multibyte_text() {
        let ctx = egui::Context::default();
        let _ = ctx.run_ui(Default::default(), |ui| {
            // 'İ' lowercases to two chars, changing the byte length: must not panic.
            let job = highlighted(ui, "", "İstanbul — 59,665 parts → fusion", "parts");
            assert!(job.text.contains("parts"));
            let job = highlighted(ui, "", "text→B-Rep top-10", "→");
            assert!(job.text.contains("→"));
        });
    }

    #[test]
    fn the_cv_tab_renders_the_key_content_and_no_phone() {
        let mut app = CvApp::default();
        let mut harness = Harness::builder()
            .with_size(egui::vec2(900.0, 6000.0))
            .build_ui(move |ui| app.ui(ui));
        harness.run();

        for label in [
            "Aditya Verma",
            "Futurecraft Technologies — AI/ML Engineer, AI Team",
            "pocagi — in-browser LLM with generative UI",
            "EXPERIENCE",
            "SKILLS",
        ] {
            assert!(
                harness.query_by_label(label).is_some(),
                "missing label {label:?}"
            );
        }
        assert!(
            harness
                .query_all_by_label_contains("BAL — Blockchain Abstraction Layer")
                .next()
                .is_some(),
            "BAL bullet missing"
        );
        assert!(
            harness.query_all_by_label_contains("+91").next().is_none(),
            "a phone number reached the public CV"
        );
    }
}
