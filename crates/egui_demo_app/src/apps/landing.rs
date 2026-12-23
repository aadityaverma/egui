//! The spreadsheet-first landing screen (pocagi.com's first screen).
//!
//! A big drop zone, three sample workbooks aimed at finance teams and small
//! businesses, and the privacy meter chip ("Sent from your files: 0 B").
//! Files go straight to the documents bridge (`pocagiDocs`), the same
//! store the LLM chat's Documents panel lists, then the app switches to the LLM
//! Chat tab so the user sees them arrive.

use crate::apps::docs_panel::handles_name;

/// A sample workbook shipped under `samples/` next to `index.html`.
pub struct Sample {
    #[cfg_attr(not(any(test, target_arch = "wasm32")), expect(dead_code))]
    pub file: &'static str,
    pub title: &'static str,
    pub blurb: &'static str,
}

pub const SAMPLES: [Sample; 3] = [
    Sample {
        file: "gst_invoice_register.xlsx",
        title: "GST invoice register",
        blurb: "20 invoices with CGST and SGST. Has a planted error: an audit finds it.",
    },
    Sample {
        file: "monthly_budget_vs_actual.xlsx",
        title: "Monthly budget vs actual",
        blurb: "Twelve months, eight cost lines, variance and percent. Ask what-ifs.",
    },
    Sample {
        file: "loan_emi_schedule.xlsx",
        title: "Loan EMI schedule",
        blurb: "Amount, rate and tenure drive a 60-month schedule. Try a lower rate.",
    },
];

/// "0 B", "512 B", "1.5 KB", "3.2 MB".
pub fn format_bytes(n: u64) -> String {
    const KB: f64 = 1024.0;
    let f = n as f64;
    if n < 1024 {
        format!("{n} B")
    } else if f < KB * KB {
        format!("{:.1} KB", f / KB)
    } else if f < KB * KB * KB {
        format!("{:.1} MB", f / (KB * KB))
    } else {
        format!("{:.1} GB", f / (KB * KB * KB))
    }
}

/// Bytes sent from the user's files, out of a `pocagiMeter.snapshot()` JSON string.
#[cfg_attr(not(any(test, target_arch = "wasm32")), expect(dead_code))]
pub fn files_sent_from_snapshot(json: &str) -> Option<u64> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    let n = v.get("files")?.get("sent")?.as_f64()?;
    (n.is_finite() && n >= 0.0).then_some(n as u64)
}

/// "Sent from your files: 0 B".
pub fn meter_text(sent: Option<u64>) -> String {
    match sent {
        Some(n) => format!("Sent from your files: {}", format_bytes(n)),
        None => "Sent from your files: 0 B".to_owned(),
    }
}

/// Current `files` bytes sent, from `globalThis.pocagiMeter.snapshot()`.
/// `None` when the meter is missing (or off the web).
pub fn files_sent_bytes() -> Option<u64> {
    files_sent_from_snapshot(&meter_snapshot()?)
}

/// `globalThis.pocagiMeter.snapshot()` as JSON. `None` when the meter is missing
/// (or off the web).
pub fn meter_snapshot() -> Option<String> {
    #[cfg(target_arch = "wasm32")]
    {
        use wasm_bindgen::JsCast as _;
        let g = js_sys::global();
        let meter = js_sys::Reflect::get(&g, &"pocagiMeter".into()).ok()?;
        if meter.is_undefined() || meter.is_null() {
            return None;
        }
        let snap_fn: js_sys::Function = js_sys::Reflect::get(&meter, &"snapshot".into())
            .ok()?
            .dyn_into()
            .ok()?;
        let snap = snap_fn.call0(&meter).ok()?;
        js_sys::JSON::stringify(&snap).ok()?.as_string()
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        None
    }
}

#[cfg(test)]
thread_local! {
    static MARKED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Bytes recorded by [`mark_files_sent`] on this thread (host tests only).
#[cfg(test)]
pub fn marked_files_bytes() -> u64 {
    MARKED.with(std::cell::Cell::get)
}

/// Tell the privacy meter that `bytes` derived from the user's files left this device
/// (`pocagiMeter.mark("files", n)`). A no-op when the meter is missing or off the web.
pub fn mark_files_sent(bytes: usize) {
    if bytes == 0 {
        return;
    }
    #[cfg(test)]
    MARKED.with(|m| m.set(m.get() + bytes as u64));
    #[cfg(target_arch = "wasm32")]
    {
        use wasm_bindgen::JsCast as _;
        let g = js_sys::global();
        let Ok(meter) = js_sys::Reflect::get(&g, &"pocagiMeter".into()) else {
            return;
        };
        if meter.is_undefined() || meter.is_null() {
            return;
        }
        let Ok(mark) = js_sys::Reflect::get(&meter, &"mark".into()) else {
            return;
        };
        if let Ok(f) = mark.dyn_into::<js_sys::Function>() {
            let _ = f.call2(&meter, &"files".into(), &(bytes as f64).into());
        }
    }
}

/// The privacy chip: green at zero, amber otherwise.
pub fn meter_chip(ui: &mut egui::Ui) {
    let sent = files_sent_bytes();
    let zero = sent.unwrap_or(0) == 0;
    let color = if zero {
        egui::Color32::from_rgb(40, 160, 80)
    } else {
        egui::Color32::from_rgb(220, 150, 30)
    };
    ui.label(
        egui::RichText::new(format!("🔒 {}", meter_text(sent)))
            .color(color)
            .small(),
    )
    .on_hover_text(
        "Counts bytes derived from your documents that left this browser. \
         Files are read and analysed on this device.",
    );
    ui.ctx()
        .request_repaint_after(std::time::Duration::from_secs(1));
}

#[derive(Default)]
pub struct LandingApp {
    /// Set when the user added files or a sample: the wrapper switches to the chat.
    open_chat: bool,
    status: Option<String>,
}

impl LandingApp {
    /// True once, after files or a sample were handed to the documents store.
    pub fn take_open_chat(&mut self) -> bool {
        std::mem::take(&mut self.open_chat)
    }

    fn open_sample(&mut self, index: usize) {
        let Some(s) = SAMPLES.get(index) else { return };
        self.status = Some(format!("Opening {}...", s.title));
        self.open_chat = true;
        #[cfg(target_arch = "wasm32")]
        {
            let (file, url) = (s.file, format!("samples/{}", s.file));
            wasm_bindgen_futures::spawn_local(async move {
                match fetch_bytes(&url).await {
                    Ok(bytes) => {
                        let _ = crate::apps::docs_bridge::js::text(
                            crate::apps::docs_bridge::js::add(file, &bytes),
                        )
                        .await;
                    }
                    Err(e) => log::warn!("sample {url}: {e}"),
                }
            });
        }
    }

    fn take_drops(&mut self, ctx: &egui::Context) {
        let dropped = ctx.input(|i| i.raw.dropped_files.clone());
        for f in dropped {
            if !handles_name(&f.name) {
                self.status = Some(format!("{}: not a supported file type", f.name));
                continue;
            }
            if let Some(_bytes) = &f.bytes {
                #[cfg(target_arch = "wasm32")]
                {
                    let (name, bytes) = (f.name.clone(), _bytes.to_vec());
                    wasm_bindgen_futures::spawn_local(async move {
                        let _ = crate::apps::docs_bridge::js::text(
                            crate::apps::docs_bridge::js::add(&name, &bytes),
                        )
                        .await;
                    });
                }
                self.open_chat = true;
            }
        }
    }

    /// Test hook: `window.__landingCmd = "sample:0"` acts as clicking that sample.
    #[cfg(target_arch = "wasm32")]
    fn poll_hook(&mut self) {
        let g = js_sys::global();
        let Ok(v) = js_sys::Reflect::get(&g, &"__landingCmd".into()) else { return };
        let Some(cmd) = v.as_string() else { return };
        let _ = js_sys::Reflect::set(&g, &"__landingCmd".into(), &wasm_bindgen::JsValue::NULL);
        if let Some(i) = cmd.strip_prefix("sample:").and_then(|n| n.parse::<usize>().ok()) {
            self.open_sample(i);
        }
    }
}

#[cfg(target_arch = "wasm32")]
async fn fetch_bytes(url: &str) -> Result<Vec<u8>, String> {
    use wasm_bindgen::JsCast as _;
    use wasm_bindgen_futures::JsFuture;
    let err = |e: wasm_bindgen::JsValue| format!("{e:?}");
    let g = js_sys::global();
    let fetch: js_sys::Function = js_sys::Reflect::get(&g, &"fetch".into())
        .map_err(err)?
        .dyn_into()
        .map_err(|_| "no fetch".to_owned())?;
    let p: js_sys::Promise = fetch
        .call1(&g, &url.into())
        .map_err(err)?
        .dyn_into()
        .map_err(|_| "fetch gave no promise".to_owned())?;
    let resp = JsFuture::from(p).await.map_err(err)?;
    let ok = js_sys::Reflect::get(&resp, &"ok".into()).map_err(err)?;
    if ok.as_bool() != Some(true) {
        return Err("HTTP error".to_owned());
    }
    let ab_fn: js_sys::Function = js_sys::Reflect::get(&resp, &"arrayBuffer".into())
        .map_err(err)?
        .dyn_into()
        .map_err(|_| "no arrayBuffer".to_owned())?;
    let p: js_sys::Promise = ab_fn
        .call0(&resp)
        .map_err(err)?
        .dyn_into()
        .map_err(|_| "no promise".to_owned())?;
    let ab = JsFuture::from(p).await.map_err(err)?;
    Ok(js_sys::Uint8Array::new(&ab).to_vec())
}

impl crate::DemoApp for LandingApp {
    fn demo_ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        #[cfg(target_arch = "wasm32")]
        self.poll_hook();
        self.take_drops(ui.ctx());

        egui::CentralPanel::default().show(ui, |ui| {
            egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
                ui.vertical_centered(|ui| {
                    ui.set_max_width(720.0);
                    ui.add_space(28.0);
                    ui.label(
                        egui::RichText::new("Drop in any spreadsheet.")
                            .size(34.0)
                            .strong(),
                    );
                    ui.label(
                        egui::RichText::new("Get answers, an audit and what-ifs. Nothing is uploaded.")
                            .size(22.0),
                    );
                    ui.add_space(8.0);
                    meter_chip(ui);
                    ui.add_space(18.0);

                    let hovering = ui.ctx().input(|i| !i.raw.hovered_files.is_empty());
                    let stroke_color = if hovering {
                        ui.visuals().selection.stroke.color
                    } else {
                        ui.visuals().widgets.noninteractive.fg_stroke.color
                    };
                    egui::Frame::new()
                        .stroke(egui::Stroke::new(2.0, stroke_color))
                        .corner_radius(12)
                        .inner_margin(egui::Margin::symmetric(24, 36))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.vertical_centered(|ui| {
                                ui.label(
                                    egui::RichText::new("⬇ Drop spreadsheets here (.xlsx, .csv)")
                                        .size(22.0),
                                );
                                ui.label("PDFs and Word files work too. They stay on this device.");
                                ui.add_space(8.0);
                                if ui.button("Choose files...").clicked() {
                                    #[cfg(target_arch = "wasm32")]
                                    wasm_bindgen_futures::spawn_local(async {
                                        let _ = crate::apps::docs_bridge::js::text(
                                            crate::apps::docs_bridge::js::pick_files(),
                                        )
                                        .await;
                                    });
                                    self.open_chat = true;
                                }
                            });
                        });

                    ui.add_space(22.0);
                    ui.label(egui::RichText::new("No file handy? Try a sample.").size(18.0));
                    ui.add_space(6.0);
                    for (i, s) in SAMPLES.iter().enumerate() {
                        ui.group(|ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal(|ui| {
                                ui.vertical(|ui| {
                                    ui.label(egui::RichText::new(s.title).strong().size(16.0));
                                    ui.label(s.blurb);
                                });
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if ui.button("Try a sample").clicked() {
                                            self.open_sample(i);
                                        }
                                    },
                                );
                            });
                        });
                    }
                    if let Some(status) = &self.status {
                        ui.add_space(8.0);
                        ui.label(status);
                    }
                });
            });
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bytes_format() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(1023), "1023 B");
        assert_eq!(format_bytes(1536), "1.5 KB");
        assert_eq!(format_bytes(5 * 1024 * 1024), "5.0 MB");
    }

    #[test]
    fn meter_snapshot_parse() {
        let j = r#"{"model":{"sent":9,"received":5},"files":{"sent":2048,"received":0}}"#;
        assert_eq!(files_sent_from_snapshot(j), Some(2048));
        assert_eq!(files_sent_from_snapshot("{}"), None);
        assert_eq!(files_sent_from_snapshot("nope"), None);
        assert_eq!(meter_text(Some(0)), "Sent from your files: 0 B");
        assert_eq!(meter_text(Some(2048)), "Sent from your files: 2.0 KB");
        assert_eq!(meter_text(None), "Sent from your files: 0 B");
    }

    #[test]
    fn samples_are_spreadsheets_the_docs_feature_handles() {
        for s in &SAMPLES {
            assert!(handles_name(s.file), "{}", s.file);
        }
    }
}
