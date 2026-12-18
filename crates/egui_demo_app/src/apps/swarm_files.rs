//! "📁 My swarm files": the UI of the private shared library (`swarm/files.rs`).
//! Files stay on this device; peers' questions are answered from them locally and
//! only the model's (quote-capped) answer is sent.

use super::swarm::files::{self, FileLibrary};
use super::ui_nodes::request::Attachment;

fn lib_id() -> egui::Id {
    egui::Id::new("swarm_private_files_v1")
}

/// Load the saved library into the tab's shared one, once per context. Call
/// every frame from any screen that can run the swarm.
pub fn ensure_loaded(ctx: &egui::Context) {
    let loaded = ctx.data_mut(|d| d.get_temp::<bool>(lib_id()).unwrap_or(false));
    if loaded {
        return;
    }
    ctx.data_mut(|d| d.insert_temp(lib_id(), true));
    if let Some(saved) = ctx.data_mut(|d| d.get_persisted::<FileLibrary>(lib_id())) {
        let lib = files::shared_library();
        if lib.borrow().is_empty() {
            *lib.borrow_mut() = saved;
        }
    }
}

fn save(ctx: &egui::Context) {
    let copy = files::shared_library().borrow().persisted();
    ctx.data_mut(|d| d.insert_persisted(lib_id(), copy));
}

/// The collapsible panel. `offer` are files the user already attached (chat) that
/// can be added to the library with one click.
pub fn show(ui: &mut egui::Ui, offer: &[Attachment]) {
    let ctx = ui.ctx().clone();
    ensure_loaded(&ctx);
    let lib = files::shared_library();
    let count = lib.borrow().len();
    egui::CollapsingHeader::new(format!("📁 My swarm files ({count})"))
        .id_salt("swarm_files_panel")
        .show(ui, |ui| {
            ui.weak(
                "Stay on this device. When a swarm question needs files, your browser searches \
                 these locally and sends back only an answer (long quotes are cut). \
                 It cannot stop a model paraphrasing what it reads: share only what you accept \
                 being summarised.",
            );
            let mut changed = false;
            let mut remove = None;
            for (i, f) in lib.borrow().files().to_vec().iter().enumerate() {
                ui.horizontal(|ui| {
                    ui.label(&f.name);
                    ui.weak(if f.content_dropped {
                        "(too big to keep: re-add)".to_owned()
                    } else {
                        format!("{} B", f.size)
                    });
                    let mut name_ok = f.share_name;
                    if ui
                        .checkbox(&mut name_ok, "name ok")
                        .on_hover_text("Allow this file's name to appear in answers (off: never)")
                        .changed()
                    {
                        lib.borrow_mut().set_share_name(i, name_ok);
                        changed = true;
                    }
                    if ui.small_button("✖").on_hover_text("Remove from the library").clicked() {
                        remove = Some(i);
                    }
                });
            }
            if let Some(i) = remove {
                lib.borrow_mut().remove(i);
                changed = true;
            }
            for a in offer.iter().filter(|a| !a.content_dropped) {
                if ui.small_button(format!("＋ share {}", a.name)).clicked() {
                    match lib.borrow_mut().add_text(&a.name, &a.content) {
                        Ok(()) => changed = true,
                        Err(why) => {
                            ui.ctx().data_mut(|d| d.insert_temp(lib_id().with("err"), why.to_owned()));
                        }
                    }
                }
            }
            let name_id = lib_id().with("name");
            let text_id = lib_id().with("text");
            let mut name: String = ui.data_mut(|d| d.get_temp(name_id)).unwrap_or_default();
            let mut text: String = ui.data_mut(|d| d.get_temp(text_id)).unwrap_or_default();
            ui.horizontal(|ui| {
                ui.label("name:");
                ui.add(egui::TextEdit::singleline(&mut name).desired_width(120.0));
            });
            ui.add(
                egui::TextEdit::multiline(&mut text)
                    .desired_rows(2)
                    .desired_width(f32::INFINITY)
                    .hint_text("Paste text to share privately"),
            );
            if ui.add_enabled(!text.trim().is_empty(), egui::Button::new("Add text")).clicked() {
                let n = if name.trim().is_empty() { format!("note{}.txt", count + 1) } else { name.trim().to_owned() };
                match lib.borrow_mut().add_text(&n, &text) {
                    Ok(()) => {
                        changed = true;
                        text.clear();
                        name.clear();
                    }
                    Err(why) => {
                        ui.ctx().data_mut(|d| d.insert_temp(lib_id().with("err"), why.to_owned()));
                    }
                }
            }
            ui.data_mut(|d| {
                d.insert_temp(name_id, name);
                d.insert_temp(text_id, text);
            });
            if let Some(err) = ui.data_mut(|d| d.get_temp::<String>(lib_id().with("err"))) {
                ui.colored_label(egui::Color32::from_rgb(0xb5, 0x4d, 0x00), err);
            }
            if changed {
                ui.data_mut(|d| d.remove::<String>(lib_id().with("err")));
                save(&ctx);
            }
        });
}
