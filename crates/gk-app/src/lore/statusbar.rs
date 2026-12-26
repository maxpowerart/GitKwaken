//! Bottom bar of a Lore tab: branch, revision numbers here and on the
//! server, the running operation.

use super::LoreTab;
use crate::app::Shared;
use crate::icons::{Colors, Icon};
use egui::RichText;
use gk_lore::LoreSnapshot;

/// "↑ 2  ↓ 0   server #7", or why the server is not known.
pub fn server_text(snap: &LoreSnapshot) -> String {
    let r = &snap.remote;
    if r.login_needed {
        return "not logged in".into();
    }
    if r.error.is_some() {
        return "server not reachable".into();
    }
    let Some(s) = &r.status else {
        return if snap.remote_loading {
            "asking the server…".into()
        } else {
            String::new()
        };
    };
    if !s.remote_branch_exists || s.remote.is_none() {
        return "not on the server yet".into();
    }
    let (a, b) = snap.ahead_behind().unwrap_or_default();
    format!("↑ {a}  ↓ {b}   server #{}", s.remote_number)
}

pub fn show(ui: &mut egui::Ui, tab: &mut LoreTab, snap: &LoreSnapshot, shared: &mut Shared) {
    let p = shared.palette;
    if crate::views::statusbar::messages(ui, &tab.path, &snap.messages, p) {
        tab.session.dismiss_messages();
    }
    egui::Panel::bottom(egui::Id::new(("statusbar", &tab.path)))
        .exact_size((24.0 * crate::theme::text_scale(ui.style())).round())
        .show(ui, |ui| {
            ui.horizontal_centered(|ui| {
                if snap.loaded {
                    crate::icons::show(ui, Icon::Branch, 1.0, Colors::theme());
                    ui.label(RichText::new(&snap.info.branch).strong());
                    ui.label(if snap.info.revision.is_some() {
                        format!("#{}", snap.info.number)
                    } else {
                        "(no revisions yet)".into()
                    })
                    .on_hover_text("Revision of the working copy");
                    let r = ui.label(RichText::new(server_text(snap)).color(p.muted));
                    if let Some(e) = &snap.remote.error {
                        r.on_hover_text(e);
                    } else if snap.live {
                        r.on_hover_text("Pushes and locks of others show up here at once");
                    }
                }
                if snap.view.is_partial() {
                    let r = ui
                        .add(egui::Button::new("Partial copy").small())
                        .on_hover_text(format!(
                            "{}\nThe rest is only in the repository. Click to change.",
                            super::folders::describe(&snap.view)
                        ));
                    if r.clicked() && tab.dialog.is_none() {
                        let d = super::folders::FoldersDialog::new(&tab.session, snap);
                        tab.dialog = Some(super::LoreDialog::Folders(d));
                    }
                }
                if snap.unfinished() {
                    let text = if snap.info.merging() {
                        "Merging"
                    } else {
                        "Not finished"
                    };
                    ui.label(RichText::new(text).strong().color(p.conflict));
                }
                ui.separator();
                if let Some(op) = &snap.op {
                    ui.spinner();
                    ui.label(format!("{}…", op.label));
                    if !op.last_line.is_empty() {
                        ui.label(RichText::new(&op.last_line).color(p.muted));
                    }
                    if ui.small_button("Cancel").clicked() {
                        tab.session.cancel_op();
                    }
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if snap.scanning || snap.history_loading || snap.remote_loading {
                        ui.spinner();
                    }
                    let v = snap.version.as_deref().unwrap_or("");
                    ui.label(RichText::new(format!("Lore {v}")).color(p.muted))
                        .on_hover_text(&tab.session.repo().remote_url);
                    if let Some(e) = snap.status_error.as_ref().filter(|_| snap.loaded) {
                        ui.colored_label(p.removed_fg, "status is out of date")
                            .on_hover_text(e);
                    }
                });
            });
        });
}
