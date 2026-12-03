//! A gallery of every node type, rendered from `pocagi/test/fixtures/gallery.json`.
//!
//! It needs no model, so it works on the host (kittest) and in the browser
//! before anything is downloaded: it is how a node's look is checked without
//! coaxing a 360M model into emitting it.

use super::model::Issue;
use super::render::{NodeInstance, show_nodes};
use super::validate::parse_and_validate;

/// The same file the JS harness and its tests read, so the two cannot drift.
const GALLERY_JSON: &str = include_str!("../../../../../../pocagi/test/fixtures/gallery.json");

pub struct GalleryPage {
    pub title: String,
    pub nodes: Vec<NodeInstance>,
    /// Anything the validator repaired; empty for a well-formed gallery.
    pub issues: Vec<Issue>,
}

pub struct Gallery {
    pub pages: Vec<GalleryPage>,
    /// Start every page expanded (tests; the app leaves them collapsed).
    pub open_all: bool,
}

impl Gallery {
    /// Parse and validate every page. Panics on a malformed gallery file, which
    /// is a build-time fixture, not user input.
    pub fn load() -> Self {
        Self::from_json(GALLERY_JSON).expect("gallery.json is a valid gallery")
    }

    pub fn from_json(json: &str) -> Result<Self, serde_json::Error> {
        let doc: serde_json::Value = serde_json::from_str(json)?;
        let pages = doc["pages"].as_array().cloned().unwrap_or_default();
        let pages = pages
            .iter()
            .map(|page| {
                let title = page["title"].as_str().unwrap_or("Untitled").to_owned();
                // Go through the real pipeline: raw JSON text in, validated nodes out.
                let validated = parse_and_validate(&page["nodes"].to_string());
                GalleryPage {
                    title,
                    nodes: NodeInstance::from_nodes(validated.nodes),
                    issues: validated.issues,
                }
            })
            .collect();
        Ok(Self {
            pages,
            open_all: false,
        })
    }

    /// Each page under its own sub-header.
    pub fn ui(&mut self, ui: &mut egui::Ui) {
        let open_all = self.open_all;
        for (i, page) in self.pages.iter_mut().enumerate() {
            egui::CollapsingHeader::new(page.title.as_str())
                .id_salt(("ui_gallery_page", i))
                .default_open(open_all)
                .show(ui, |ui| {
                    if !page.issues.is_empty() {
                        let codes: Vec<_> = page.issues.iter().map(|i| i.code()).collect();
                        ui.weak(format!("repaired: {}", codes.join(", ")));
                    }
                    show_nodes(ui, &mut page.nodes);
                });
        }
    }

    /// Every node type present anywhere in the gallery, including section children.
    #[cfg(test)]
    pub fn type_names(&self) -> std::collections::BTreeSet<&'static str> {
        use super::model::Node;
        fn walk(n: &Node, out: &mut std::collections::BTreeSet<&'static str>) {
            out.insert(n.type_name());
            if let Node::Section { children, .. } = n {
                for c in children {
                    walk(c, out);
                }
            }
        }
        let mut out = std::collections::BTreeSet::new();
        for p in &self.pages {
            for n in &p.nodes {
                walk(&n.node, &mut out);
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui_kittest::Harness;
    use egui_kittest::kittest::Queryable as _;

    /// Every `type` string in the contract.
    const ALL_TYPES: [&str; 37] = [
        "text",
        "heading",
        "badge",
        "checklist",
        "checkbox",
        "slider",
        "combo",
        "button",
        "progress",
        "link",
        "section",
        "switch",
        "radio",
        "number",
        "input",
        "color",
        "date",
        "rating",
        "sortable",
        "divider",
        "spinner",
        "callout",
        "stat",
        "kv",
        "table",
        "tabs",
        "tree",
        "code",
        "chart",
        "bars",
        "boxplot",
        "band",
        "heatmap",
        "timeline",
        "graph",
        "cfg",
        "bubbles",
    ];

    #[test]
    fn the_gallery_validates_cleanly_and_covers_every_node_type() {
        let g = Gallery::load();
        for page in &g.pages {
            assert!(
                page.issues.is_empty(),
                "{:?} needed repairs: {:?}",
                page.title,
                page.issues
            );
        }
        let present = g.type_names();
        for t in ALL_TYPES {
            assert!(present.contains(t), "the gallery has no `{t}` node");
        }
        assert_eq!(
            present.len(),
            ALL_TYPES.len(),
            "unexpected extra types: {present:?}"
        );
    }

    #[test]
    fn a_missing_gallery_page_is_an_error_not_a_panic_in_from_json() {
        assert!(Gallery::from_json("not json").is_err());
        assert!(Gallery::from_json("{}").unwrap().pages.is_empty());
    }

    fn has(h: &Harness<'_, Gallery>, label: &str) -> bool {
        h.query_all_by_label(label).next().is_some()
    }

    fn has_part(h: &Harness<'_, Gallery>, part: &str) -> bool {
        h.query_all_by_label_contains(part).next().is_some()
    }

    #[test]
    fn the_whole_gallery_renders_the_key_labels_of_all_37_types() {
        let mut gallery = Gallery::load();
        gallery.open_all = true;
        let mut h = Harness::builder()
            .with_size(egui::vec2(700.0, 8000.0))
            .build_ui_state(|ui, g: &mut Gallery| g.ui(ui), gallery);
        // A spinner repaints forever, so settle with a fixed number of frames.
        for _ in 0..6 {
            h.step();
        }

        // (type, label that proves it rendered)
        let exact: [(&str, &str); 31] = [
            ("heading", "A heading"),
            ("badge", "On track"),
            ("spinner", "Syncing files"),
            ("checkbox", "Dark mode"),
            ("switch", "Notifications"),
            ("radio", "Medium"),
            ("combo", "Theme"),
            ("checklist", "Write tests"),
            ("slider", "Volume"),
            ("number", "Angle"),
            ("rating", "Quality"),
            ("stat", "Revenue"),
            ("input", "Full name"),
            ("date", "Start date"),
            ("color", "Accent"),
            ("kv", "db-1.internal"),
            ("table", "Flat white"),
            ("tree", "fix-login"),
            ("sortable", "Stage files"),
            ("section", "More options"),
            ("link", "Docs"),
            ("button", "Run"),
            // Visualisations draw their title as a strong label above the plot.
            ("chart", "Trig functions"),
            ("bars", "Visits by source"),
            ("boxplot", "Page load time"),
            ("band", "Temperature"),
            ("heatmap", "Sensor correlation"),
            ("timeline", "Machine states"),
            ("graph", "Services (tree layout)"),
            ("cfg", "validate_cart()"),
            ("bubbles", "Traffic share"),
        ];
        for (ty, label) in exact {
            assert!(has(&h, label), "{ty}: no node labelled {label:?}");
        }
        // Rendered through markdown or a layout job, so match on a fragment.
        for (ty, part) in [
            ("text", "every control here keeps its own state"),
            ("callout", "warning callout"),
            ("progress", "Upload"),
            ("tabs", "git add"),
            ("code", "println!"),
        ] {
            assert!(has_part(&h, part), "{ty}: nothing contains {part:?}");
        }
        // Table headers, a tab title, an input hint and the divider-free page titles.
        for label in [
            "Drink",
            "Sold",
            "Save",
            "Share",
            "Branches",
            "Order the steps",
        ] {
            assert!(has(&h, label), "missing {label:?}");
        }
        // `divider` has no text: the page that holds it must still render around it.
        assert!(has(&h, "Syncing files"));
    }

    #[test]
    fn the_app_leaves_gallery_pages_collapsed_until_opened() {
        let g = Gallery::load();
        assert!(!g.open_all);
        let mut h = Harness::new_ui_state(|ui, g: &mut Gallery| g.ui(ui), g);
        h.run();
        assert!(has(&h, "Choices"), "page titles are shown");
        assert!(!has(&h, "Dark mode"), "page contents stay hidden");
    }
}
