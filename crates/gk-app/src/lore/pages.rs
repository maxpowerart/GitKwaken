//! What opens over the views of a Lore tab: the history of a file, its blame
//! and the difference of two revisions. "Back" goes to the page below, or to
//! the view.

use super::{LoreTab, LoreView, history};
use crate::app::Shared;
use crate::dialogs::common::Task;
use crate::icons::{Icon, IconButton};
use crate::views::blame::{self, BlameState};
use crate::views::diff::DiffView;
use crate::views::history::{cell_style, in_rect, split, table};
use egui::{Context, Id, Rangef, Rect, RichText, Ui};
use gk_cli::CancelToken;
use gk_core::blame::{BlameCommit, BlameGroup, SharedBlameFeed, UNCOMMITTED_ID, split_lines};
use gk_core::content::DiffTarget;
use gk_lore::client::DiffOptions;
use gk_lore::{
    Action, FileRevision, Lore, LoreSession, LoreSnapshot, LoreTarget, Origin, Revision,
    RevisionFile,
};
use std::collections::HashMap;

/// Revisions of a file read at first; "Load more" goes on.
const FILE_STEP: usize = 100;

pub enum Page {
    File(Box<FilePage>),
    Blame(Box<BlameState>),
    Compare(Box<ComparePage>),
}

/// What the menu of a file in a revision opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileAct {
    History,
    Blame,
    BlameHere,
}

type Loaded<T> = Result<T, String>;

/// Ends the command when the page closes.
struct CancelOnDrop(CancelToken);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

pub struct FilePage {
    path: String,
    /// The history as seen from here; `None` = the working copy's revision.
    from: Option<String>,
    limit: usize,
    /// The working copy's revision when it was read.
    head: Option<String>,
    task: Task<Loaded<Vec<FileRevision>>>,
    _cancel: CancelOnDrop,
    rows: Option<Loaded<Vec<FileRevision>>>,
    selected: usize,
    page_rows: usize,
    cols: table::Columns,
    diff: DiffView,
}

pub struct ComparePage {
    a: Revision,
    b: Revision,
    task: Task<Loaded<Vec<RevisionFile>>>,
    files: Option<Loaded<Vec<RevisionFile>>>,
    file: Option<String>,
    diff: DiffView,
}

pub fn file_menu(ui: &mut Ui, f: &RevisionFile) -> Option<FileAct> {
    let mut act = None;
    let there = f.action != Action::Delete;
    for (label, on, a) in [
        ("File history", true, FileAct::History),
        ("Blame at this revision", there, FileAct::Blame),
        ("Blame the working copy", there, FileAct::BlameHere),
    ] {
        if ui.add_enabled(on, egui::Button::new(label)).clicked() {
            act = Some(a);
            ui.close();
        }
    }
    if ui.button("Copy path").clicked() {
        ui.ctx().copy_text(f.path.clone());
        ui.close();
    }
    act
}

/// Runs a [`file_menu`] entry for a file of `revision`; `before` is the
/// revision a deleted file was still in.
pub fn open(
    ctx: &Context,
    tab: &mut LoreTab,
    snap: &LoreSnapshot,
    f: &RevisionFile,
    before: Option<&String>,
    revision: &str,
    act: FileAct,
) {
    let path = f.path.clone();
    match act {
        FileAct::History => {
            let from = match before {
                Some(b) if f.action == Action::Delete => b.as_str(),
                _ => revision,
            };
            open_file(ctx, tab, path, Some(from.to_string()));
        }
        FileAct::Blame => open_blame(ctx, tab, snap, path, Some(revision.to_string())),
        FileAct::BlameHere => open_blame(ctx, tab, snap, path, None),
    }
}

pub fn open_file(ctx: &Context, tab: &mut LoreTab, path: String, from: Option<String>) {
    let head = tab.session.snapshot().info.revision.clone();
    let p = FilePage::new(ctx, &tab.session, path, from, FILE_STEP, head);
    tab.pages.push(Page::File(Box::new(p)));
}

pub fn open_compare(ctx: &Context, tab: &mut LoreTab, a: Revision, b: Revision) {
    let p = ComparePage::new(ctx, &tab.session, a, b);
    tab.pages.push(Page::Compare(Box::new(p)));
}

pub fn open_blame(
    ctx: &Context,
    tab: &mut LoreTab,
    snap: &LoreSnapshot,
    path: String,
    revision: Option<String>,
) {
    let feed = SharedBlameFeed::default();
    let cancel = CancelToken::new();
    let (f, c) = (feed.clone(), cancel.clone());
    let lore = tab.session.lore().clone();
    let names = snap.remote.names.clone();
    let (p, r, ctx) = (path.clone(), revision.clone(), ctx.clone());
    std::thread::spawn(move || {
        if let Err(e) = load_blame(&lore, &p, r.as_deref(), &names, &c, &f) {
            f.lock().error = Some(format!("Cannot blame {p}: {e:#}"));
        }
        f.lock().done = true;
        ctx.request_repaint();
    });
    let st = BlameState::lore(path, revision, feed, cancel);
    tab.pages.push(Page::Blame(Box::new(st)));
}

/// Lore names only the revisions; what they are is in the file's history.
fn load_blame(
    lore: &Lore,
    path: &str,
    revision: Option<&str>,
    names: &HashMap<String, String>,
    c: &CancelToken,
    feed: &SharedBlameFeed,
) -> anyhow::Result<()> {
    let data = match revision {
        Some(r) => lore.file_at(path, r)?,
        None => std::fs::read(lore.cwd().join(path))?,
    };
    anyhow::ensure!(!gk_diff::is_binary(&data), "it is not a text file");
    feed.lock().text = Some(std::sync::Arc::new(split_lines(&data)));
    let runs = lore.line_origins(path, revision, c)?;
    let history = lore.file_history(path, revision, 1000, c)?;
    let mut commits: Vec<BlameCommit> = Vec::new();
    let mut groups = Vec::new();
    for run in runs {
        let id = match &run.origin {
            Origin::Revision(h) => h.as_str(),
            Origin::Uncommitted => UNCOMMITTED_ID,
            Origin::Unknown => continue,
        };
        let commit = match commits.iter().position(|c| c.id == id) {
            Some(i) => i,
            None => {
                let known = history.iter().find(|h| h.revision.hash == id);
                commits.push(match known {
                    _ if run.origin == Origin::Uncommitted => {
                        blamed(&Revision::default(), id, None, names)
                    }
                    Some(h) => blamed(&h.revision, id, h.before(), names),
                    None => blamed(&lore.revision(id)?, id, None, names),
                });
                commits.len() - 1
            }
        };
        groups.push(BlameGroup {
            commit,
            orig_start: run.first,
            final_start: run.first,
            count: run.last - run.first + 1,
        });
    }
    let mut f = feed.lock();
    f.commits = commits;
    f.groups = groups;
    Ok(())
}

fn blamed(
    r: &Revision,
    id: &str,
    before: Option<(&str, &str)>,
    names: &HashMap<String, String>,
) -> BlameCommit {
    BlameCommit {
        id: id.to_string(),
        author: names.get(&r.author).unwrap_or(&r.author).clone(),
        author_time: r.date_ms().div_euclid(1000),
        summary: format!("#{} {}", r.number, r.summary()),
        previous: before.map(|(h, p)| (h.to_string(), p.to_string())),
        boundary: false,
    }
}

/// What a page wants; run after it is drawn.
enum Want {
    Back,
    Jump(String),
    File {
        file: RevisionFile,
        before: Option<String>,
        revision: String,
        act: FileAct,
    },
    BlameAt(String, String),
}

pub fn show(ui: &mut Ui, tab: &mut LoreTab, snap: &LoreSnapshot, shared: &mut Shared) {
    let Some(mut page) = tab.pages.pop() else {
        return;
    };
    let want = match &mut page {
        Page::File(p) => p.show(ui, tab, snap, shared),
        Page::Compare(p) => p.show(ui, tab, snap, shared),
        Page::Blame(st) => blame::frame(ui, &tab.path, st, shared).map(|a| match a {
            blame::Act::Back => Want::Back,
            blame::Act::Jump(id) => Want::Jump(id),
            blame::Act::Previous(id, path) => Want::BlameAt(path, id),
        }),
    };
    if !matches!(want, Some(Want::Back)) {
        tab.pages.push(page);
    }
    match want {
        None | Some(Want::Back) => {}
        Some(Want::Jump(hash)) => jump(tab, snap, hash),
        Some(Want::File {
            file,
            before,
            revision,
            act,
        }) => open(ui.ctx(), tab, snap, &file, before.as_ref(), &revision, act),
        Some(Want::BlameAt(path, rev)) => open_blame(ui.ctx(), tab, snap, path, Some(rev)),
    }
}

/// Shows a revision in the history, if it is in the loaded part.
pub fn jump(tab: &mut LoreTab, snap: &LoreSnapshot, hash: String) {
    if snap.history.iter().any(|r| r.hash == hash) {
        tab.pages.clear();
        tab.view = LoreView::History;
        tab.history.show(hash);
    } else {
        tab.info(format!(
            "Revision {} is not in the history that is loaded: choose its branch, or load more.",
            crate::util::short_id(&hash)
        ));
    }
}

/// "Back", the title and what it is about.
fn head(ui: &mut Ui, title: &str, about: &str, more: impl FnOnce(&mut Ui)) -> bool {
    let mut back = false;
    ui.horizontal(|ui| {
        back = ui.add(IconButton::new(Icon::Back).text("Back")).clicked();
        ui.label(RichText::new(title).strong());
        more(ui);
        ui.add(egui::Label::new(about).truncate());
    });
    back
}

fn failed_or_loading<T>(ui: &mut Ui, r: &Option<Loaded<T>>, shared: &Shared) {
    match r {
        Some(Err(e)) => {
            ui.colored_label(shared.palette.removed_fg, e);
        }
        _ => {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Asking Lore…");
            });
        }
    }
}

/// What happened to `f` between two revisions.
fn show_diff(
    ui: &mut Ui,
    view: &mut DiffView,
    session: &LoreSession,
    f: &RevisionFile,
    old: Option<&String>,
    new: &str,
    shared: &mut Shared,
) {
    let target = LoreTarget::Revision {
        path: f.path.clone(),
        from: f.from.clone(),
        old: old.cloned(),
        new: new.to_string(),
        deleted: f.action == Action::Delete,
    };
    view.show_loaded(
        ui,
        &DiffTarget::Blobs {
            path: f.path.clone(),
            old: old.and_then(|h| history::id_of(h)),
            new: history::id_of(new),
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
}

impl FilePage {
    fn new(
        ctx: &Context,
        session: &LoreSession,
        path: String,
        from: Option<String>,
        limit: usize,
        head: Option<String>,
    ) -> Self {
        let cancel = CancelToken::new();
        let lore = session.lore().clone();
        let (p, r, c) = (path.clone(), from.clone(), cancel.clone());
        Self {
            task: Task::spawn(ctx, move || {
                lore.file_history(&p, r.as_deref(), limit, &c)
                    .map_err(|e| format!("Cannot read the history of {p}: {e:#}"))
            }),
            _cancel: CancelOnDrop(cancel),
            path,
            from,
            limit,
            head,
            rows: None,
            selected: 0,
            page_rows: 0,
            cols: Default::default(),
            diff: DiffView::default(),
        }
    }

    fn show(
        &mut self,
        ui: &mut Ui,
        tab: &mut LoreTab,
        snap: &LoreSnapshot,
        shared: &mut Shared,
    ) -> Option<Want> {
        // A commit or sync may have brought new ones.
        if self.from.is_none() && self.head != snap.info.revision {
            let head = snap.info.revision.clone();
            let path = self.path.clone();
            *self = Self::new(ui.ctx(), &tab.session, path, None, self.limit, head);
        }
        if let Some(r) = self.task.take() {
            self.rows = Some(r);
        }
        let n = match &self.rows {
            Some(Ok(r)) => r.len(),
            _ => 0,
        };
        let mut more = false;
        if head(ui, "File history", &self.path, |ui| {
            more = n >= self.limit && ui.button("Load more").clicked();
        }) {
            return Some(Want::Back);
        }
        if more {
            let (path, from, head) = (self.path.clone(), self.from.clone(), self.head.clone());
            *self = Self::new(ui.ctx(), &tab.session, path, from, self.limit * 4, head);
        }
        let Some(Ok(rows)) = &self.rows else {
            failed_or_loading(ui, &self.rows, shared);
            return None;
        };
        if rows.is_empty() {
            ui.label("Lore knows no revision that changed this file.");
            return None;
        }
        self.selected = self.selected.min(n - 1);
        let mut want = None;
        let id = Id::new(("lore-file-split", &tab.path));
        let (top, bottom) = split(ui, id, &mut tab.state.layout.list_split, true, 80.0);
        let id = Id::new(("lore-file-list", &tab.path));
        in_rect(ui, top, "lore-file-table", |ui| {
            let mut scroll = None;
            if ui.memory(|m| m.has_focus(id)) {
                for (key, _) in table::nav_keys(ui) {
                    let (cur, page) = (Some(self.selected), self.page_rows.saturating_sub(1));
                    if let Some(t) = crate::views::history::selection::nav_target(key, cur, n, page)
                    {
                        self.selected = t;
                        scroll = Some(table::ScrollTo::Reveal(t));
                    }
                }
            }
            let out = list(
                ui,
                id,
                rows,
                self.selected,
                &mut self.cols,
                scroll,
                snap,
                shared,
            );
            self.page_rows = out.visible.len().max(1);
            if let Some(row) = out.clicked.map(|c| c.0).or(out.secondary) {
                self.selected = row;
            }
            let r = &rows[self.selected];
            out.response.context_menu(|ui| {
                let hash = &r.revision.hash;
                if ui.button("Show in History").clicked() {
                    want = Some(Want::Jump(hash.clone()));
                    ui.close();
                }
                if ui.button("Copy revision hash").clicked() {
                    ui.ctx().copy_text(hash.clone());
                    ui.close();
                }
                ui.separator();
                if let Some(act) = file_menu(ui, &r.file) {
                    want = Some(Want::File {
                        file: r.file.clone(),
                        before: r.revision.parents.first().cloned(),
                        revision: hash.clone(),
                        act,
                    });
                }
            });
        });
        let r = &rows[self.selected];
        in_rect(ui, bottom, "lore-file-diff", |ui| {
            let old = r.revision.parents.first();
            let new = &r.revision.hash;
            show_diff(ui, &mut self.diff, &tab.session, &r.file, old, new, shared);
        });
        want
    }
}

#[allow(clippy::too_many_arguments)]
fn list(
    ui: &mut Ui,
    id: Id,
    rows: &[FileRevision],
    selected: usize,
    cols: &mut table::Columns,
    scroll: Option<table::ScrollTo>,
    snap: &LoreSnapshot,
    shared: &Shared,
) -> table::ListOutput {
    let row_h = crate::theme::Density::of(shared.settings.compact).history_row(
        shared.settings.history.row_height,
        crate::theme::text_scale(ui.style()),
    );
    let style = cell_style(ui, shared);
    let widest = rows.iter().map(|r| r.revision.number).max().unwrap_or(0);
    let text = format!("#{widest}");
    let galley = ui
        .painter()
        .layout_no_wrap(text, style.font.clone(), style.text);
    let number_w = cols.graph_max.unwrap_or(18.0 + galley.size().x);
    let left = ui.max_rect().left();
    let rects = table::layout_columns(left, left + ui.available_width(), number_w, cols);
    let titles = ["#", "Description", "Date", "Author", "Revision"];
    table::header_titled(ui, id.with("header"), cols, &rects, titles);
    let cols = *cols;
    let visuals = ui.visuals().clone();
    let relative = shared.settings.history.relative_dates;
    let focused = ui.memory(|m| m.has_focus(id));
    table::virtual_list(ui, id, rows.len(), row_h, scroll, |f, range| {
        let c = table::layout_columns(f.x.min, f.x.max, number_w, &cols);
        for row in range {
            let FileRevision { revision: r, file } = &rows[row];
            let rect = f.row_rect(row);
            let on = row == selected;
            let bg = table::paint_row_bg(f, row, rect, on, focused, style.palette, &visuals);
            let s = style.on(bg);
            let cell = |x: Rangef| Rect::from_x_y_ranges(x, rect.y_range());
            let p = f.painter;
            table::cell_text(p, cell(c.graph), format!("#{}", r.number), &s.font, s.muted);
            let what = match (&file.from, file.action) {
                (Some(o), _) => format!("  (was {o})"),
                (None, Action::Add) => "  (added)".into(),
                (None, Action::Delete) => "  (deleted)".into(),
                _ => String::new(),
            };
            let text = match r.summary() {
                "" => "(no message)",
                t => t,
            };
            table::cell_text(p, cell(c.desc), format!("{text}{what}"), &s.font, s.text);
            let date = crate::util::format_local_ms(r.date_ms(), relative);
            table::cell_text(p, cell(c.date), date, &s.font, s.muted);
            let author = history::author(snap, r).to_string();
            table::cell_text(p, cell(c.author), author, &s.font, s.text);
            let short = crate::util::short_id(&r.hash).to_string();
            table::cell_text(p, cell(c.commit), short, &s.mono, s.muted);
        }
    })
}

impl ComparePage {
    fn new(ctx: &Context, session: &LoreSession, a: Revision, b: Revision) -> Self {
        let lore = session.lore().clone();
        let (x, y) = (a.hash.clone(), b.hash.clone());
        Self {
            task: Task::spawn(ctx, move || {
                lore.compare(&x, &y)
                    .map_err(|e| format!("Cannot compare the revisions: {e:#}"))
            }),
            a,
            b,
            files: None,
            file: None,
            diff: DiffView::default(),
        }
    }

    fn show(
        &mut self,
        ui: &mut Ui,
        tab: &mut LoreTab,
        snap: &LoreSnapshot,
        shared: &mut Shared,
    ) -> Option<Want> {
        if let Some(r) = self.task.take() {
            self.files = Some(r);
        }
        let name = |r: &Revision| format!("#{} {}", r.number, r.summary());
        let about = format!("{}  →  {}", name(&self.a), name(&self.b));
        let mut swap = false;
        if head(ui, "Compare", &about, |ui| {
            swap = ui
                .button("Swap")
                .on_hover_text("Show the difference the other way round")
                .clicked();
        }) {
            return Some(Want::Back);
        }
        if swap {
            let (a, b) = (self.b.clone(), self.a.clone());
            *self = Self::new(ui.ctx(), &tab.session, a, b);
        }
        if snap.view.is_partial() {
            ui.label(
                RichText::new("Only the folders this copy has on disk are compared.")
                    .color(shared.palette.muted),
            );
        }
        let Some(Ok(files)) = &self.files else {
            failed_or_loading(ui, &self.files, shared);
            return None;
        };
        if files.is_empty() {
            ui.label("No file differs.");
            return None;
        }
        let i = self
            .file
            .as_ref()
            .and_then(|f| files.iter().position(|x| &x.path == f))
            .unwrap_or(0);
        let id = Id::new(("lore-compare-split", &tab.path));
        let (left, right) = split(ui, id, &mut tab.state.layout.detail_split, false, 140.0);
        let act = in_rect(ui, left, "lore-compare-files", |ui| {
            history::files(ui, &mut self.file, files, i, shared)
        });
        in_rect(ui, right, "lore-compare-diff", |ui| {
            let (a, b) = (&self.a.hash, &self.b.hash);
            show_diff(
                ui,
                &mut self.diff,
                &tab.session,
                &files[i],
                Some(a),
                b,
                shared,
            );
        });
        act.map(|(i, act)| Want::File {
            file: files[i].clone(),
            before: Some(self.a.hash.clone()),
            revision: self.b.hash.clone(),
            act,
        })
    }
}

#[cfg(test)]
impl Page {
    /// Loaded pages for UI tests.
    pub fn sample_file(ctx: &Context, s: &LoreSession, rows: Vec<FileRevision>) -> Self {
        let mut p = FilePage::new(ctx, s, "src/new.txt".into(), None, FILE_STEP, None);
        (p.task, p.rows) = (Task::pending(), Some(Ok(rows)));
        p.head = s.snapshot().info.revision.clone();
        Page::File(Box::new(p))
    }

    pub fn sample_compare(
        ctx: &Context,
        s: &LoreSession,
        (a, b): (Revision, Revision),
        files: Vec<RevisionFile>,
    ) -> Self {
        let mut p = ComparePage::new(ctx, s, a, b);
        (p.task, p.files) = (Task::pending(), Some(Ok(files)));
        Page::Compare(Box::new(p))
    }
}
