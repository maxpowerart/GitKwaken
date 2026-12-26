//! History of a Lore tab: one numbered line of revisions per branch, and the
//! selected revision with its files and their diffs. Everything is loaded in
//! the background: contents of old revisions may come from the server.

use super::LoreTab;
use super::pages::FileAct;
use crate::app::Shared;
use crate::views::diff::DiffView;
use crate::views::history::{cell_style, in_rect, split, table};
use egui::{Id, Rangef, Rect, RichText, Ui, pos2, vec2};
use gk_core::content::DiffTarget;
use gk_core::{Load, ObjectId};
use gk_lore::client::DiffOptions;
use gk_lore::session::{HISTORY_STEP, HistoryQuery};
use gk_lore::{LoreSnapshot, LoreTarget, Revision, RevisionDetails, RevisionFile};

#[derive(Default)]
pub struct HistoryState {
    /// Hash of the selected revision.
    pub selected: Option<String>,
    /// The newest revision last frame.
    newest: Option<String>,
    file: Option<String>,
    filter: String,
    cols: table::Columns,
    diff: DiffView,
    page_rows: usize,
    /// Scroll to the selection.
    reveal: bool,
}

impl HistoryState {
    /// Selects a revision and takes the filter away.
    pub fn show(&mut self, hash: String) {
        self.filter.clear();
        self.selected = Some(hash);
        self.reveal = true;
    }
}

/// The list: what is here and, by number, what only the server has.
fn listed(snap: &LoreSnapshot) -> Vec<&Revision> {
    let mut there = snap.incoming.iter().peekable();
    let mut out = Vec::with_capacity(snap.history.len() + there.len());
    for r in snap.history.iter() {
        while let Some(t) = there.next_if(|t| t.number >= r.number) {
            out.push(t);
        }
        out.push(r);
    }
    out.extend(there);
    out
}

/// Rows whose text, author, hash or number (`#12`) contains `filter`.
fn matching(history: &[&Revision], filter: &str) -> Vec<usize> {
    let f = filter.trim().to_lowercase();
    let number = f.strip_prefix('#').and_then(|n| n.parse::<i64>().ok());
    history
        .iter()
        .enumerate()
        .filter(|(_, r)| match number {
            Some(n) => r.number == n,
            None => {
                f.is_empty()
                    || r.message.to_lowercase().contains(&f)
                    || r.author.to_lowercase().contains(&f)
                    || r.git.as_ref().is_some_and(|g| {
                        g.author.to_lowercase().contains(&f) || g.commit.starts_with(&f)
                    })
                    || r.hash.starts_with(&f)
                    || r.number.to_string() == f
            }
        })
        .map(|(i, _)| i)
        .collect()
}

/// Display name of a revision's author (an id on servers with login).
pub(super) fn author<'a>(snap: &'a LoreSnapshot, r: &'a Revision) -> &'a str {
    snap.remote.names.get(&r.author).unwrap_or(&r.author)
}

/// Labels on a revision: where the working copy is, where the server is.
fn chips(snap: &LoreSnapshot, r: &Revision) -> Vec<(String, bool)> {
    let mut v = Vec::new();
    let h = Some(&r.hash);
    if snap.info.revision.as_ref() == h {
        v.push((snap.info.branch.clone(), true));
    }
    if snap
        .remote
        .status
        .as_ref()
        .is_some_and(|s| s.remote.as_ref() == h)
    {
        v.push(("server".into(), false));
    }
    v
}

pub fn show(ui: &mut Ui, tab: &mut LoreTab, snap: &LoreSnapshot, shared: &mut Shared) {
    top_row(ui, tab, snap, shared);
    if let Some(e) = &snap.history_error {
        ui.colored_label(shared.palette.removed_fg, e);
    }
    let all = listed(snap);
    let rows = matching(&all, &tab.history.filter);
    // Always a selection, so that the details show something.
    let st = &mut tab.history;
    let known = st
        .selected
        .as_ref()
        .is_some_and(|s| snap.revision(s).is_some());
    // The newest one stays selected when a commit or sync brings a newer one.
    let newest = snap.history.first().map(|r| r.hash.clone());
    let follow = st.newest != newest && st.selected == st.newest;
    st.newest = newest;
    if (!known || follow) && !snap.history_loading {
        let here = rows.iter().find(|&&i| !snap.is_incoming(&all[i].hash));
        st.selected = here.or(rows.first()).map(|&i| all[i].hash.clone());
    }

    let id = Id::new(("lore-history-split", &tab.path));
    let share = &mut tab.state.layout.list_split;
    let (top, bottom) = split(ui, id, share, true, 80.0);
    in_rect(ui, top, "lore-history-table", |ui| {
        revisions(ui, tab, snap, shared, &all, &rows)
    });
    in_rect(ui, bottom, "lore-history-details", |ui| {
        details(ui, tab, snap, shared)
    });
}

fn top_row(ui: &mut Ui, tab: &mut LoreTab, snap: &LoreSnapshot, shared: &Shared) {
    ui.horizontal(|ui| {
        let q = &snap.history_query;
        let name = q.branch.as_deref().unwrap_or(&snap.info.branch);
        let shown = if q.remote {
            format!("{name} on the server")
        } else {
            name.to_string()
        };
        let mut pick: Option<HistoryQuery> = None;
        egui::ComboBox::from_id_salt(("lore-history-branch", &tab.path))
            .selected_text(shown)
            .width(230.0)
            .show_ui(ui, |ui| {
                let mut entry = |ui: &mut Ui, b: &str, remote: bool| {
                    let label = if remote {
                        format!("{b} on the server")
                    } else {
                        b.to_string()
                    };
                    let on = b == name && remote == q.remote;
                    if ui.selectable_label(on, label).clicked() {
                        pick = Some(HistoryQuery {
                            branch: (b != snap.info.branch).then(|| b.to_string()),
                            remote,
                            limit: HISTORY_STEP,
                        });
                    }
                };
                for b in snap.branches.iter() {
                    entry(ui, &b.name, false);
                }
                ui.separator();
                for b in &snap.remote.branches {
                    entry(ui, &b.name, true);
                }
            })
            .response
            .on_hover_text("Branch to show; the server's copy may have newer revisions");
        if let Some(q) = pick {
            tab.session.set_history(q);
        }
        ui.add(
            egui::TextEdit::singleline(&mut tab.history.filter)
                .hint_text("Filter: text, author, #number or hash")
                .desired_width(260.0),
        );
        if snap.history_loading {
            ui.spinner();
        }
        if snap.history_more {
            ui.label(
                RichText::new(format!("newest {} revisions", snap.history.len()))
                    .color(shared.palette.muted),
            );
            if ui
                .add_enabled(!snap.history_loading, egui::Button::new("Load more"))
                .clicked()
            {
                // Lore always lists from the newest one: grow in larger steps.
                let q = HistoryQuery {
                    limit: q.limit.max(HISTORY_STEP) * 4,
                    ..q.clone()
                };
                tab.session.set_history(q);
            }
        }
    });
}

fn revisions(
    ui: &mut Ui,
    tab: &mut LoreTab,
    snap: &LoreSnapshot,
    shared: &mut Shared,
    history: &[&Revision],
    rows: &[usize],
) {
    let id = Id::new(("lore-history-list", &tab.path));
    let st = &mut tab.history;
    let n = rows.len();
    let cur = rows
        .iter()
        .position(|&i| Some(&history[i].hash) == st.selected.as_ref());
    let focused = ui.memory(|m| m.has_focus(id));
    let mut scroll = std::mem::take(&mut st.reveal)
        .then_some(cur)
        .flatten()
        .map(table::ScrollTo::Reveal);
    let mut select = None;
    if focused {
        for (key, _) in table::nav_keys(ui) {
            let page = st.page_rows.saturating_sub(1);
            if let Some(t) = crate::views::history::selection::nav_target(key, cur, n, page) {
                select = Some(t);
                scroll = Some(table::ScrollTo::Reveal(t));
            }
        }
    }
    let row_h = crate::theme::Density::of(shared.settings.compact).history_row(
        shared.settings.history.row_height,
        crate::theme::text_scale(ui.style()),
    );
    let style = cell_style(ui, shared);
    // "#" column, wide enough for the largest number.
    let widest = history.iter().map(|r| r.number).max().unwrap_or(0);
    let number_w = 18.0
        + ui.painter()
            .layout_no_wrap(format!("#{widest}"), style.font.clone(), style.text)
            .size()
            .x;
    let number_w = st.cols.graph_max.unwrap_or(number_w);
    let left = ui.max_rect().left();
    let right = left + ui.available_width();
    let rects = table::layout_columns(left, right, number_w, &st.cols);
    table::header_titled(
        ui,
        id.with("header"),
        &mut st.cols,
        &rects,
        ["#", "Description", "Date", "Author", "Revision"],
    );
    if n == 0 {
        ui.add_space(8.0);
        let text = if snap.history_loading {
            "Reading history…"
        } else if history.is_empty() {
            "No revisions yet"
        } else {
            "No revisions match the filter"
        };
        ui.label(RichText::new(text).color(shared.palette.muted));
        return;
    }
    let cols = st.cols;
    let visuals = ui.visuals().clone();
    let relative = shared.settings.history.relative_dates;
    let head = snap.info.revision.as_deref();
    let out = table::virtual_list(ui, id, n, row_h, scroll, |f, range| {
        let c = table::layout_columns(f.x.min, f.x.max, number_w, &cols);
        for row in range {
            let r = history[rows[row]];
            let rect = f.row_rect(row);
            let bg = table::paint_row_bg(
                f,
                row,
                rect,
                cur == Some(row),
                focused,
                style.palette,
                &visuals,
            );
            let mut s = style.on(bg);
            // Only on the server: faded, as in a git history.
            if snap.is_incoming(&r.hash) {
                s = s.faded(bg);
            }
            let cell = |x: Rangef| Rect::from_x_y_ranges(x, rect.y_range());
            let p = f.painter;
            table::cell_text(p, cell(c.graph), format!("#{}", r.number), &s.font, s.muted);
            let desc = cell(c.desc);
            let mut x = desc.left() + 6.0;
            let clip = p.with_clip_rect(desc.intersect(p.clip_rect()));
            for (text, here) in chips(snap, r) {
                let color = if here {
                    s.palette.head
                } else {
                    s.palette.remote
                };
                x = table::paint_chip(
                    &clip,
                    x,
                    rect.center().y,
                    desc.right(),
                    text,
                    color,
                    here,
                    &s.small,
                );
            }
            let text = Rect::from_min_max(pos2(x - 6.0, desc.top()), desc.max);
            let summary = match r.summary() {
                "" => "(no message)",
                t => t,
            };
            table::cell_text(p, text, summary.into(), &s.font, s.text);
            if head == Some(&r.hash) {
                let bold = text.translate(vec2(0.5, 0.0));
                table::cell_text(p, bold, summary.into(), &s.font, s.text);
            }
            let date = crate::util::format_local_ms(r.date_ms(), relative);
            table::cell_text(p, cell(c.date), date, &s.font, s.muted);
            table::cell_text(p, cell(c.author), author(snap, r).into(), &s.font, s.text);
            let short = crate::util::short_id(&r.hash).to_string();
            table::cell_text(p, cell(c.commit), short, &s.mono, s.muted);
        }
    });
    st.page_rows = out.visible.len().max(1);
    if let Some((row, _)) = out.clicked {
        select = Some(row);
    }
    if out.secondary.is_some() {
        select = out.secondary;
    }
    if let Some(row) = select.and_then(|t| rows.get(t)) {
        st.selected = Some(history[*row].hash.clone());
    }
    let mut act = None;
    let mut reset = false;
    if let Some(r) = st
        .selected
        .as_ref()
        .and_then(|h| history.iter().find(|r| &r.hash == h))
    {
        if focused && ui.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::C)) {
            ui.ctx().copy_text(r.hash.clone());
        }
        out.response.context_menu(|ui| {
            act = super::revision_ops::menu(ui, &tab.ops, snap, r);
            ui.separator();
            for (label, text) in [
                ("Copy revision hash", r.hash.clone()),
                ("Copy revision number", r.number.to_string()),
                ("Copy message", r.message.clone()),
            ] {
                if ui.button(label).clicked() {
                    ui.ctx().copy_text(text);
                    ui.close();
                }
            }
            if !snap.history_query.remote {
                ui.separator();
                let q = &snap.history_query;
                let branch = q.branch.as_ref().unwrap_or(&snap.info.branch);
                let label = format!("Reset {branch} to this revision…");
                let newest = snap.history.first().is_some_and(|n| n.hash == r.hash);
                let on = !newest && !snap.is_incoming(&r.hash);
                if ui.add_enabled(on, egui::Button::new(label)).clicked() {
                    reset = true;
                    ui.close();
                }
            }
        });
    }
    if let Some(a) = act {
        super::revision_ops::run(ui.ctx(), tab, snap, a);
    }
    if reset {
        ask_reset(tab, snap);
    }
}

/// Asks before the shown branch ends at the selected revision.
pub fn ask_reset(tab: &mut LoreTab, snap: &LoreSnapshot) {
    let q = &snap.history_query;
    let target = tab
        .history
        .selected
        .as_ref()
        .and_then(|h| snap.history.iter().find(|r| &r.hash == h));
    if let Some(r) = target.filter(|_| !q.remote) {
        let branch = q.branch.as_ref().unwrap_or(&snap.info.branch).clone();
        let d = super::branches::Reset::new(branch, r.clone());
        tab.dialog = Some(super::LoreDialog::Reset(d));
    }
}

fn details(ui: &mut Ui, tab: &mut LoreTab, snap: &LoreSnapshot, shared: &mut Shared) {
    let p = shared.palette;
    let Some(hash) = tab.history.selected.clone() else {
        return;
    };
    let d = match tab.session.revision_details(&hash) {
        Load::Ready(d) => d,
        Load::Loading => {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(RichText::new("Loading revision…").color(p.muted));
            });
            return;
        }
        Load::Failed(e) => {
            ui.colored_label(p.removed_fg, format!("Cannot show the revision: {e}"));
            return;
        }
    };
    let max_h =
        (ui.available_height() * 0.45).clamp(60.0, 200.0 * crate::theme::text_scale(ui.style()));
    egui::ScrollArea::vertical()
        .id_salt(("lore-details", &hash))
        .max_height(max_h)
        .auto_shrink([false, true])
        .show(ui, |ui| header(ui, snap, shared, &d));
    ui.separator();
    if d.files.is_empty() {
        ui.label(RichText::new("No files changed").color(p.muted));
        return;
    }
    let st = &mut tab.history;
    let i = st
        .file
        .as_ref()
        .and_then(|f| d.files.iter().position(|x| &x.path == f))
        .unwrap_or(0);

    let id = Id::new(("lore-details-split", &tab.path));
    let share = &mut tab.state.layout.detail_split;
    let (left, right) = split(ui, id, share, false, 140.0);
    let act = in_rect(ui, left, "lore-details-files", |ui| {
        files(ui, &mut st.file, &d.files, i, shared)
    });
    in_rect(ui, right, "lore-details-diff", |ui| {
        let f = &d.files[i];
        let target = LoreTarget::revision(&d, f);
        let session = &tab.session;
        st.diff.show_loaded(
            ui,
            &DiffTarget::Blobs {
                path: f.path.clone(),
                old: d.revision.parents.first().and_then(|h| id_of(h)),
                new: id_of(&d.revision.hash),
            },
            f.size,
            |ignore_whitespace, context| {
                let o = DiffOptions {
                    context,
                    ignore_whitespace,
                };
                session.diff(&target, 0, o)
            },
            shared,
        );
    });
    let before = d.revision.parents.first();
    if let Some((f, act)) = act.map(|(i, a)| (&d.files[i], a)) {
        super::pages::open(ui.ctx(), tab, snap, f, before, &d.revision.hash, act);
    }
}

/// The diff view tells targets apart by git object ids; the first 40 digits
/// of a revision's hash do as well.
pub(super) fn id_of(hash: &str) -> Option<ObjectId> {
    ObjectId::from_hex(hash.get(..40)?.as_bytes()).ok()
}

fn header(ui: &mut Ui, snap: &LoreSnapshot, shared: &Shared, d: &RevisionDetails) {
    let r = &d.revision;
    let muted = shared.palette.muted;
    let msg = r.message.trim();
    let (first, body) = msg.split_once('\n').unwrap_or((msg, ""));
    ui.add(egui::Label::new(RichText::new(first).strong()).selectable(true));
    if !body.trim().is_empty() {
        ui.add(egui::Label::new(body.trim()).selectable(true));
    }
    ui.add_space(4.0);
    egui::Grid::new(("lore-details-grid", &r.hash))
        .num_columns(2)
        .spacing([10.0, 3.0])
        .show(ui, |ui| {
            ui.label(RichText::new("Revision:").color(muted));
            ui.horizontal(|ui| {
                ui.label(RichText::new(format!("#{}", r.number)).strong());
                ui.add(egui::Label::new(RichText::new(&r.hash).monospace()).truncate());
            })
            .response
            .on_hover_text("Right click in the list to copy the hash");
            ui.end_row();
            if !r.parents.is_empty() {
                ui.label(RichText::new("Parents:").color(muted));
                ui.horizontal(|ui| {
                    for p in &r.parents {
                        let n = snap.revision(p);
                        let short = crate::util::short_id(p);
                        let text = match n {
                            Some(x) => format!("#{} {short}", x.number),
                            None => short.to_string(),
                        };
                        ui.label(RichText::new(text).monospace()).on_hover_text(p);
                    }
                });
                ui.end_row();
            }
            ui.label(RichText::new("Author:").color(muted));
            ui.label(match author(snap, r) {
                "" => "(not recorded)",
                a => a,
            });
            ui.end_row();
            let date = |ui: &mut Ui, label: &str, ms: i64| {
                ui.label(RichText::new(label).color(muted));
                ui.label(format!(
                    "{} ({})",
                    crate::util::format_local_ms(ms, false),
                    crate::util::relative(ms.div_euclid(1000))
                ));
                ui.end_row();
            };
            date(ui, "Date:", r.date_ms());
            if let Some(g) = &r.git {
                // The date above is the original one.
                if g.time_ms.is_some() {
                    date(ui, "Added to Lore:", r.time_ms);
                }
                for (label, text) in [("Git author:", &g.author), ("Git commit:", &g.commit)] {
                    if !text.is_empty() {
                        ui.label(RichText::new(label).color(muted));
                        ui.add(egui::Label::new(text).selectable(true).truncate());
                        ui.end_row();
                    }
                }
            }
        });
}

/// The files of a revision; returns what to open of which one.
pub(super) fn files(
    ui: &mut Ui,
    selected: &mut Option<String>,
    files: &[RevisionFile],
    current: usize,
    shared: &Shared,
) -> Option<(usize, FileAct)> {
    let p = shared.palette;
    let n = files.len();
    ui.label(
        RichText::new(match n {
            1 => "1 file changed".to_string(),
            n => format!("{n} files changed"),
        })
        .color(p.muted),
    );
    let id = ui.id().with("lore-files");
    let focused = ui.memory(|m| m.has_focus(id));
    let mut scroll = None;
    let mut select = None;
    if focused {
        for (key, _) in table::nav_keys(ui) {
            if let Some(t) = crate::views::history::selection::nav_target(key, Some(current), n, 10)
            {
                select = Some(t);
                scroll = Some(table::ScrollTo::Reveal(t));
            }
        }
    }
    let k = crate::theme::text_scale(ui.style());
    let font = egui::TextStyle::Body.resolve(ui.style());
    let row_h = (ui.ctx().fonts_mut(|f| f.row_height(&font))
        + crate::theme::Density::of(shared.settings.compact).file_row_pad())
    .round();
    let visuals = ui.visuals().clone();
    let out = table::virtual_list(ui, id, n, row_h, scroll, |f, range| {
        for row in range {
            let file = &files[row];
            let rect = f.row_rect(row);
            let bg = table::paint_row_bg(f, row, rect, row == current, focused, &p, &visuals);
            let kind = file.kind();
            crate::views::file_status::badge::paint(
                f.painter,
                pos2(rect.left() + 4.0, rect.center().y),
                kind,
                crate::util::status_color(&p, kind),
                bg,
                p.dark,
                k,
            );
            let text = match &file.from {
                Some(o) => format!("{}  ← {o}", file.path),
                None => file.path.clone(),
            };
            let cell = Rect::from_min_max(pos2(rect.left() + 18.0 * k, rect.top()), rect.max);
            let color = crate::contrast::text_on(visuals.text_color(), bg);
            table::cell_text(f.painter, cell, text, &font, color);
        }
    });
    if let Some((row, _)) = out.clicked {
        select = Some(row);
    }
    if out.secondary.is_some() {
        select = out.secondary;
    }
    if let Some(row) = select {
        *selected = Some(files[row].path.clone());
    }
    let mut act = None;
    out.response.context_menu(|ui| {
        act = super::pages::file_menu(ui, &files[current]);
    });
    let hovered = out
        .response
        .hover_pos()
        .map(|p| (p.y - out.top) / out.row_h);
    if let Some(file) = hovered.and_then(|r| files.get(r.max(0.0) as usize)) {
        out.response
            .on_hover_text_at_pointer(format!("{}\n{}", file.path, kind_text(file)));
    }
    act.map(|a| (current, a))
}

fn kind_text(f: &RevisionFile) -> &'static str {
    use gk_lore::Action;
    match f.action {
        Action::Modify => "changed",
        Action::Add => "added",
        Action::Delete => "deleted",
        Action::Move => "moved",
        Action::Copy => "copied",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filter_finds_text_author_hash_and_number() {
        let rev = |n: i64, m: &str, a: &str| Revision {
            hash: format!("{n:x}abc").repeat(8),
            number: n,
            message: m.into(),
            author: a.into(),
            ..Default::default()
        };
        let h = [
            rev(12, "Fix the lamp", "Ann"),
            rev(2, "Add 12 trees", "Bob"),
            rev(1, "First", "Ann"),
        ];
        let h: Vec<&Revision> = h.iter().collect();
        assert_eq!(matching(&h, " "), [0, 1, 2]);
        assert_eq!(matching(&h, "LAMP"), [0]);
        assert_eq!(matching(&h, "ann"), [0, 2]);
        assert_eq!(matching(&h, "#12"), [0]);
        assert_eq!(matching(&h, "12"), [0, 1], "the number, and text with it");
        assert_eq!(matching(&h, "2abc"), [1]);
        assert!(matching(&h, "#99").is_empty());
    }

    #[test]
    fn ids_come_from_revision_hashes() {
        assert!(id_of(&"ab".repeat(32)).is_some());
        assert_eq!(id_of("ab"), None);
        assert_eq!(id_of("é".repeat(40).as_str()), None);
    }
}
