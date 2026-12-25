//! Locks view: who holds which file.

use super::LoreTab;
use super::dialogs::{self, LoreDialog};
use crate::app::Shared;
use crate::icons::{Colors, Icon};
use crate::views::history::{cell_style, table};
use egui::{Id, Rangef, Rect, RichText, Ui, pos2, vec2};
use gk_lore::{Lock, LoreSnapshot, Refresh};

pub struct LocksState {
    filter: String,
    /// Only the locks of the current branch.
    this_branch: bool,
    /// Selected lock: branch id and path.
    selected: Option<(String, String)>,
    cols: table::Columns,
}

impl Default for LocksState {
    fn default() -> Self {
        Self {
            filter: String::new(),
            this_branch: false,
            selected: None,
            cols: table::Columns {
                commit: 140.0,
                ..Default::default()
            },
        }
    }
}

/// Name of a lock's branch, or its id while the branch is not known.
fn branch_name<'a>(snap: &'a LoreSnapshot, l: &'a Lock) -> &'a str {
    snap.remote
        .branches
        .iter()
        .chain(snap.branches.iter())
        .find(|b| b.id == l.branch_id)
        .map_or(&l.branch_id, |b| &b.name)
}

/// Locks to list: `filter` looks in paths and owners.
fn listed<'a>(snap: &'a LoreSnapshot, filter: &str, this_branch: bool) -> Vec<&'a Lock> {
    let needle = filter.trim().to_lowercase();
    let r = &snap.remote;
    r.locks
        .iter()
        .filter(|l| !this_branch || l.branch_id == snap.info.branch_id)
        .filter(|l| {
            needle.is_empty()
                || l.path.to_lowercase().contains(&needle)
                || r.owner_name(l).to_lowercase().contains(&needle)
        })
        .collect()
}

pub fn show(ui: &mut Ui, tab: &mut LoreTab, snap: &LoreSnapshot, shared: &mut Shared) {
    let p = shared.palette;
    let r = &snap.remote;
    let st = &mut tab.locks;
    let mut unlock = false;
    let is_selected = |st: &LocksState, l: &Lock| {
        st.selected
            .as_ref()
            .is_some_and(|(b, f)| *b == l.branch_id && *f == l.path)
    };
    let selected = r.locks.iter().find(|l| is_selected(st, l));
    // Lore unlocks on the branch the working copy is on.
    let here = selected.is_some_and(|l| l.branch_id == snap.info.branch_id);
    ui.horizontal(|ui| {
        if ui
            .add_enabled(here, egui::Button::new("Unlock"))
            .on_disabled_hover_text(match selected {
                None => "Select a lock",
                Some(_) => "Switch to the lock's branch to remove it",
            })
            .clicked()
        {
            unlock = true;
        }
        if ui.button("Refresh").clicked() {
            tab.session.refresh(Refresh::REMOTE);
        }
        ui.add(
            egui::TextEdit::singleline(&mut st.filter)
                .hint_text("Filter files and owners")
                .desired_width(220.0),
        );
        ui.checkbox(&mut st.this_branch, "Only this branch");
        if snap.remote_loading {
            ui.spinner();
        }
    });
    ui.label(
        RichText::new(
            "A lock tells the others that you are working on a file. Lore does not enforce it: \
             a locked file can still be committed and pushed by anybody.",
        )
        .color(p.muted),
    );
    if let Some(e) = &r.error {
        ui.colored_label(p.conflict, format!("{e}. The list may be out of date."));
    }
    ui.add_space(4.0);

    let rows = listed(snap, &st.filter, st.this_branch);
    if rows.is_empty() {
        let text = if !r.locks.is_empty() {
            "No locks match the filter"
        } else if r.status.is_none() && r.error.is_none() {
            "Asking the server…"
        } else {
            "No files are locked. Lock one from its menu in File Status."
        };
        ui.label(RichText::new(text).color(p.muted));
        return;
    }
    let id = Id::new(("lore-locks", &tab.path));
    let left = ui.max_rect().left();
    let rects = table::layout_columns(left, left + ui.available_width(), 0.0, &st.cols);
    table::header_titled(
        ui,
        id.with("header"),
        &mut st.cols,
        &rects,
        ["", "File", "Locked", "Owner", "Branch"],
    );
    let style = cell_style(ui, shared);
    let row_h = crate::theme::Density::of(shared.settings.compact).history_row(
        shared.settings.history.row_height,
        crate::theme::text_scale(ui.style()),
    );
    let relative = shared.settings.history.relative_dates;
    let visuals = ui.visuals().clone();
    let focused = ui.memory(|m| m.has_focus(id));
    let cur = rows.iter().position(|l| is_selected(st, l));
    let mut select = None;
    let mut scroll = None;
    if focused {
        for (key, _) in table::nav_keys(ui) {
            if let Some(t) = crate::views::history::selection::nav_target(key, cur, rows.len(), 10)
            {
                select = Some(t);
                scroll = Some(table::ScrollTo::Reveal(t));
            }
        }
    }
    let cols = st.cols;
    let out = table::virtual_list(ui, id, rows.len(), row_h, scroll, |f, range| {
        let c = table::layout_columns(f.x.min, f.x.max, 0.0, &cols);
        for row in range {
            let l = rows[row];
            let mine = r.is_mine(l);
            let rect = f.row_rect(row);
            let bg = table::paint_row_bg(f, row, rect, cur == Some(row), focused, &p, &visuals);
            let s = style.on(bg);
            let cell = |x: Rangef| Rect::from_x_y_ranges(x, rect.y_range());
            let side = (s.font.size * 1.15).round();
            let color = if mine { p.added_fg } else { p.conflict };
            crate::icons::paint(
                f.painter,
                Icon::Lock,
                Rect::from_center_size(
                    pos2(rect.left() + 6.0 + side / 2.0, rect.center().y),
                    vec2(side, side),
                ),
                Colors::mono(crate::contrast::secondary_on(color, bg)),
            );
            let mut file = cell(c.desc);
            file.min.x += side + 6.0;
            table::cell_text(f.painter, file, l.path.clone(), &s.font, s.text);
            if l.locked_ms > 0 {
                let date = crate::util::format_time(l.locked_ms / 1000, 0, relative);
                table::cell_text(f.painter, cell(c.date), date, &s.font, s.muted);
            }
            let owner = if mine { "You" } else { r.owner_name(l) };
            table::cell_text(f.painter, cell(c.author), owner.into(), &s.font, s.text);
            let branch = branch_name(snap, l).to_string();
            table::cell_text(f.painter, cell(c.commit), branch, &s.font, s.muted);
        }
    });
    if let Some((row, _)) = out.clicked {
        select = Some(row);
    }
    if out.secondary.is_some() {
        select = out.secondary;
    }
    if let Some(l) = select.and_then(|i| rows.get(i)) {
        st.selected = Some((l.branch_id.clone(), l.path.clone()));
    }
    if let Some(l) = selected {
        out.response.context_menu(|ui| {
            if ui.add_enabled(here, egui::Button::new("Unlock")).clicked() {
                unlock = true;
                ui.close();
            }
            if ui.button("Copy path").clicked() {
                ui.ctx().copy_text(l.path.clone());
                ui.close();
            }
        });
        if unlock && here {
            if r.is_mine(l) {
                dialogs::unlock(&tab.session, vec![l.path.clone()]);
            } else {
                let owner = r.owner_name(l).to_string();
                tab.dialog = Some(LoreDialog::Unlock(vec![(l.path.clone(), owner)]));
            }
        }
    }
}
