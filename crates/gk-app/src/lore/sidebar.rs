//! Sidebar of a Lore tab: views, local branches, branches only the server
//! has.

use super::{Entry, LoreCmd, LoreTab, LoreView};
use crate::app::Shared;
use crate::icons::{self, Colors, Icon};
use egui::{Rect, RichText, Sense, Ui, pos2, vec2};
use gk_lore::{Branch, LoreSnapshot, session::HistoryQuery};

/// Branches the server has and this working copy does not.
fn server_only(snap: &LoreSnapshot) -> Vec<&Branch> {
    let r = &snap.remote.branches;
    r.iter()
        .filter(|b| {
            !snap
                .branches
                .iter()
                .any(|l| l.id == b.id || l.name == b.name)
        })
        .collect()
}

/// Every branch that can be switched to or merged, local ones first.
pub fn all_branches(snap: &LoreSnapshot) -> Vec<Branch> {
    let server = server_only(snap);
    snap.branches
        .iter()
        .chain(server)
        .map(|b| Branch {
            current: b.name == snap.info.branch,
            ..b.clone()
        })
        .collect()
}

/// What can be done with a branch besides switching and merging.
pub fn branch_entries(snap: &LoreSnapshot, b: &Branch) -> Vec<Entry> {
    let current = b.name == snap.info.branch;
    let protected = snap.remote.protected.contains(&b.name);
    let server = snap.remote.branches.iter().any(|r| r.name == b.name);
    let mut v = Vec::new();
    let mut add = |label: String, cmd| {
        v.push(Entry {
            label,
            act: None,
            cmd,
            enabled: true,
        })
    };
    if !current {
        add(
            format!("Compare {} with {}", b.name, snap.info.branch),
            LoreCmd::Compare(Some(b.name.clone())),
        );
    }
    // Protection is kept on the server.
    if server {
        let verb = if protected { "Unprotect" } else { "Protect" };
        add(
            format!("{verb} {}…", b.name),
            LoreCmd::Protect(b.name.clone(), !protected),
        );
    }
    if !current && !protected {
        add(
            format!("Archive {}…", b.name),
            LoreCmd::Archive(b.name.clone()),
        );
    }
    v
}

/// One row: icon, name, right-aligned note. Painted, so long names are cut.
#[allow(clippy::too_many_arguments)]
fn row(
    ui: &mut Ui,
    id: egui::Id,
    icon: Icon,
    text: &str,
    note: &str,
    selected: bool,
    bold: bool,
    shared: &Shared,
) -> egui::Response {
    let p = shared.palette;
    let h = crate::theme::Density::of(shared.settings.compact)
        .sidebar_row(crate::theme::text_scale(ui.style()));
    let (_, rect) = ui.allocate_space(vec2(ui.available_width(), h));
    let r = ui.interact(rect, id, Sense::click());
    if !ui.is_rect_visible(rect) {
        return r;
    }
    let base = ui.visuals().panel_fill;
    let fill = if selected {
        p.selection
    } else if r.hovered() {
        let f = ui.visuals().widgets.hovered.weak_bg_fill;
        f.gamma_multiply(0.5)
    } else {
        egui::Color32::TRANSPARENT
    };
    ui.painter().rect_filled(rect, 3.0, fill);
    let bg = crate::contrast::over(fill, base);
    let font = egui::TextStyle::Body.resolve(ui.style());
    let side = (font.size * 1.15).round();
    icons::paint(
        ui.painter(),
        icon,
        Rect::from_center_size(
            pos2(rect.left() + 6.0 + side / 2.0, rect.center().y),
            vec2(side, side),
        ),
        Colors::theme(),
    );
    use crate::views::history::table::{cell_text, text_right_at};
    let mut right = rect.right() - 6.0;
    if !note.is_empty() {
        let color = crate::contrast::secondary_on(p.muted, bg);
        let w = ui
            .painter()
            .layout_no_wrap(note.into(), font.clone(), color)
            .size()
            .x;
        text_right_at(
            ui.painter(),
            right,
            rect.center().y,
            note.into(),
            &font,
            color,
        );
        right -= w + 4.0;
    }
    let left = rect.left() + 6.0 + side;
    let cell = Rect::from_min_max(pos2(left, rect.top()), pos2(right.max(left), rect.bottom()));
    let color = crate::contrast::text_on(
        if bold {
            ui.visuals().strong_text_color()
        } else {
            ui.visuals().text_color()
        },
        bg,
    );
    if bold {
        // Faux bold, as for the current branch of a git repository.
        cell_text(
            ui.painter(),
            cell.translate(vec2(0.5, 0.0)),
            text.into(),
            &font,
            color,
        );
    }
    cell_text(ui.painter(), cell, text.into(), &font, color);
    r
}

fn title(ui: &mut Ui, text: &str, shared: &Shared) {
    ui.add_space(6.0);
    ui.label(
        RichText::new(text)
            .small()
            .strong()
            .color(shared.palette.muted),
    );
}

pub fn show(ui: &mut Ui, tab: &mut LoreTab, snap: &LoreSnapshot, shared: &mut Shared) {
    let mut cmd = None;
    let mut history: Option<HistoryQuery> = None;
    let id = egui::Id::new(("lore-side", &tab.path));
    egui::ScrollArea::vertical()
        .auto_shrink(false)
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            title(ui, "WORKSPACE", shared);
            let count = |n: usize| if n == 0 { String::new() } else { n.to_string() };
            for (v, icon, label, note) in [
                (
                    LoreView::FileStatus,
                    Icon::Commit,
                    "File Status",
                    count(snap.files.len()),
                ),
                (LoreView::History, Icon::List, "History", String::new()),
                (
                    LoreView::Locks,
                    Icon::Lock,
                    "Locks",
                    count(snap.remote.locks.len()),
                ),
            ] {
                let r = row(
                    ui,
                    id.with(label),
                    icon,
                    label,
                    &note,
                    tab.view == v,
                    false,
                    shared,
                );
                if r.clicked() {
                    cmd = Some(LoreCmd::View(v));
                }
            }
            let server = server_only(snap);
            let shown = &snap.history_query;
            for (head, list, on_server) in [
                ("BRANCHES", snap.branches.iter().collect(), false),
                ("ON THE SERVER", server, true),
            ] {
                let list: Vec<&Branch> = list;
                if list.is_empty() {
                    continue;
                }
                title(ui, head, shared);
                for b in list {
                    let current = b.name == snap.info.branch;
                    let note = match snap.ahead_behind() {
                        Some((a, d)) if current && (a, d) != (0, 0) => {
                            let mut v = Vec::new();
                            if a > 0 {
                                v.push(format!("{a}↑"));
                            }
                            if d > 0 {
                                v.push(format!("{d}↓"));
                            }
                            v.join(" ")
                        }
                        _ => String::new(),
                    };
                    let protected = snap.remote.protected.contains(&b.name);
                    let note = match (protected, note.is_empty()) {
                        (false, _) => note,
                        (true, true) => "protected".into(),
                        (true, false) => format!("protected  {note}"),
                    };
                    let selected = tab.view == LoreView::History
                        && shown.branch.as_deref().unwrap_or(&snap.info.branch) == b.name;
                    let r = row(
                        ui,
                        id.with((head, &b.name)),
                        Icon::Branch,
                        &b.name,
                        &note,
                        selected,
                        current,
                        shared,
                    )
                    .on_hover_text(
                        if current {
                            format!("{} (current branch)", b.name)
                        } else {
                            format!("{}\nDouble click to switch to it", b.name)
                        } + if protected {
                            "\nProtected: the server refuses pushes to it"
                        } else {
                            ""
                        },
                    );
                    let query = || HistoryQuery {
                        branch: (!current).then(|| b.name.clone()),
                        remote: on_server,
                        limit: gk_lore::session::HISTORY_STEP,
                    };
                    if r.double_clicked() && !current {
                        cmd = Some(LoreCmd::Switch(b.name.clone()));
                    } else if r.clicked() {
                        history = Some(query());
                    }
                    r.context_menu(|ui| {
                        let free = !current && !snap.info.merging();
                        if ui
                            .add_enabled(free, egui::Button::new(format!("Switch to {}", b.name)))
                            .clicked()
                        {
                            cmd = Some(LoreCmd::Switch(b.name.clone()));
                            ui.close();
                        }
                        let merge = format!("Merge {} into {}…", b.name, snap.info.branch);
                        if ui.add_enabled(free, egui::Button::new(merge)).clicked() {
                            cmd = Some(LoreCmd::Merge(Some(b.name.clone())));
                            ui.close();
                        }
                        ui.separator();
                        for e in branch_entries(snap, b) {
                            if ui.button(&e.label).clicked() {
                                cmd = Some(e.cmd);
                                ui.close();
                            }
                        }
                        ui.separator();
                        if ui.button("Show history").clicked() {
                            history = Some(query());
                            ui.close();
                        }
                        if ui.button("Copy branch name").clicked() {
                            ui.ctx().copy_text(b.name.clone());
                            ui.close();
                        }
                    });
                }
            }
        });
    if let Some(q) = history {
        tab.pages.clear();
        tab.view = LoreView::History;
        tab.session.set_history(q);
    }
    if let Some(c) = cmd {
        tab.exec(&ui.ctx().clone(), c, shared);
    }
}
