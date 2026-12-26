//! File Status of a Lore tab: the git view's file lists, diff and commit
//! box, without what needs an index (hunk staging, stash, ignore).

use super::commit::{self, CommitBox};
use super::dialogs::{self, LoreDialog};
use super::{LoreTab, what};
use crate::app::Shared;
use crate::views::diff::DiffView;
use crate::views::file_status::dnd::{self, DragFiles};
use crate::views::file_status::list::{self, Ev, ListCtx, ListState, LockMark, LoreMarks, Side};
use crate::views::file_status::{HeaderAct, list_header, reveal, top_row};
use egui::{Id, RichText, Sense, Ui};
use gk_core::MessageKind;
use gk_core::content::DiffTarget;
use gk_lore::client::DiffOptions;
use gk_lore::{FileEntry, LoreSnapshot, LoreTarget, Refresh};
use gk_status::Entry;

/// Rows of one list, in the form the shared list widget takes.
#[derive(Default)]
struct Rows {
    paths: Vec<String>,
    entries: Vec<Entry>,
}

impl Rows {
    fn of(files: &[FileEntry]) -> Self {
        Self {
            paths: files.iter().map(|f| f.path.clone()).collect(),
            entries: files
                .iter()
                .map(|f| {
                    let mut e = Entry::new(f.path.as_str(), f.kind());
                    e.orig_path = f.from.as_deref().map(Into::into);
                    e
                })
                .collect(),
        }
    }
}

#[derive(Default)]
struct Lane {
    rows: Rows,
    list: ListState,
}

#[derive(Default)]
pub struct FilesState {
    pub commit: CommitBox,
    pub rules: super::unmergeable::Rules,
    diff: DiffView,
    staged: Lane,
    unstaged: Lane,
    active: Side,
    filter: String,
    kinds: u8,
    kind_counts: [usize; 8],
    files_gen: Option<u64>,
    preselect: Option<String>,
}

impl FilesState {
    /// Focuses `path` as soon as it shows up in the status.
    pub fn preselect(&mut self, path: String) {
        self.preselect = Some(path);
    }

    fn lane(&mut self, side: Side) -> &mut Lane {
        match side {
            Side::Staged => &mut self.staged,
            Side::Unstaged => &mut self.unstaged,
        }
    }

    fn sync(&mut self, snap: &LoreSnapshot, tree: bool) {
        let g = snap.files_gen;
        if self.files_gen != Some(g) {
            self.files_gen = Some(g);
            self.staged.rows = Rows::of(&snap.files.staged);
            self.unstaged.rows = Rows::of(&snap.files.unstaged);
            self.kind_counts = [0; 8];
            for e in self
                .staged
                .rows
                .entries
                .iter()
                .chain(&self.unstaged.rows.entries)
            {
                self.kind_counts[list::kind_bit(e.kind).trailing_zeros() as usize] += 1;
            }
        }
        for side in [Side::Unstaged, Side::Staged] {
            let (filter, kinds) = (self.filter.clone(), self.kinds);
            let l = self.lane(side);
            if l.list
                .sync(g, &l.rows.paths, &l.rows.entries, &filter, kinds, tree)
            {
                l.list.repair_cursor(&l.rows.paths);
            }
            if let Some(p) = self.preselect.clone() {
                let l = self.lane(side);
                if let Some(row) = l.list.row_of(&p, &l.rows.paths) {
                    l.list.select_only(p, row);
                    self.active = side;
                    self.preselect = None;
                }
            }
        }
    }
}

/// So many deleted files are more likely a copy without them than a decision.
const MANY_DELETIONS: usize = 50;

pub fn stage_all(tab: &mut LoreTab, snap: &LoreSnapshot) {
    let gone: Vec<String> = snap
        .files
        .unstaged
        .iter()
        .filter(|f| f.action == gk_lore::Action::Delete)
        .map(|f| f.path.clone())
        .collect();
    if gone.len() >= MANY_DELETIONS {
        tab.dialog = Some(LoreDialog::StageDeletions(gone));
    } else {
        stage_everything(tab, snap);
    }
}

pub fn stage_everything(tab: &LoreTab, snap: &LoreSnapshot) {
    // Lore refuses files with conflicts; those are resolved, not staged.
    let paths: Vec<String> = snap
        .files
        .unstaged
        .iter()
        .filter(|f| !f.unresolved)
        .map(|f| f.path.clone())
        .collect();
    stage(tab, snap, paths, "Stage all".into());
}

pub fn unstage_all(tab: &LoreTab, snap: &LoreSnapshot) {
    let paths = snap.files.staged.iter().map(|f| f.path.clone()).collect();
    unstage(tab, snap, paths, "Unstage all".into());
}

/// Takes the folders out of `paths` that are gone from a copy with only some
/// folders. Lore would delete everything in them, also what this copy never
/// had on disk.
fn unsafe_folders(snap: &LoreSnapshot, paths: &mut Vec<String>) -> Vec<String> {
    if !snap.view.is_partial() {
        return Vec::new();
    }
    let gone = |p: &String| {
        let f = &snap.files.unstaged;
        f.binary_search_by(|f| f.path.cmp(p))
            .is_ok_and(|i| f[i].dir && f[i].action == gk_lore::Action::Delete)
    };
    paths.extract_if(.., |p| gone(p)).collect()
}

fn stage(tab: &LoreTab, snap: &LoreSnapshot, mut paths: Vec<String>, label: String) {
    let folders = unsafe_folders(snap, &mut paths);
    if !folders.is_empty() {
        tab.info(format!(
            "{} not staged: this copy has only some folders on disk, and deleting a whole \
             folder would also delete the files in it that are not here.",
            folders.join(", ")
        ));
    }
    if !paths.is_empty() {
        tab.session.run_op(label, Refresh::FILES, move |l, c, e| {
            l.stage(&paths, c, e).map(|_| String::new())
        });
    }
}

fn unstage(tab: &LoreTab, snap: &LoreSnapshot, mut paths: Vec<String>, label: String) {
    // Lore would forget what belongs to the revert, and aborting it would
    // leave these files behind.
    if snap.applying() {
        let f = &snap.files.staged;
        let part = |p: &mut String| {
            f.binary_search_by(|f| f.path.as_str().cmp(p))
                .is_ok_and(|i| f[i].merged)
        };
        let kept: Vec<String> = paths.extract_if(.., part).collect();
        if !kept.is_empty() {
            tab.info(format!(
                "{} not unstaged: part of the {} in progress. Commit or abort it.",
                what(&kept),
                tab.ops.unfinished(snap)
            ));
        }
    }
    if !paths.is_empty() {
        tab.session.run_op(label, Refresh::FILES, move |l, c, e| {
            l.unstage(&paths, c, e).map(|_| String::new())
        });
    }
}

fn resolve(tab: &LoreTab, paths: Vec<String>, side: gk_lore::Side) {
    let label = match side {
        gk_lore::Side::Mine => "Resolve using mine",
        gk_lore::Side::Theirs => "Resolve using theirs",
        gk_lore::Side::AsIs => "Mark resolved",
    };
    tab.session.run_op(label, Refresh::FILES, move |l, c, e| {
        l.resolve(&paths, side, c, e).map(|_| String::new())
    });
}

/// The lock on `path` as the lists show it.
pub fn lock_mark(snap: &LoreSnapshot, path: &str) -> Option<LockMark> {
    let r = &snap.remote;
    let l = r.lock_of(&snap.info.branch_id, path)?;
    let mine = r.is_mine(l);
    let mut text = if mine {
        "Locked by you".to_string()
    } else {
        format!("Locked by {}", r.owner_name(l))
    };
    if l.locked_ms > 0 {
        text += &format!(" since {}", crate::util::relative(l.locked_ms / 1000));
    }
    if !mine {
        text += "\nA lock only informs: Lore still lets you commit and push this file.";
    }
    if r.error.is_some() {
        text += "\n(as last seen; the server does not answer now)";
    }
    Some(LockMark { mine, text })
}

pub fn show(ui: &mut Ui, tab: &mut LoreTab, snap: &LoreSnapshot, shared: &mut Shared) {
    tab.files.sync(snap, tab.state.file_view_tree);
    tab.files.rules.sync(&tab.session, snap);
    let key = tab.path.clone();
    egui::Panel::top(Id::new(("fs-top", &key)))
        .frame(egui::Frame::new().inner_margin(egui::Margin {
            left: 0,
            right: 0,
            top: 2,
            bottom: 4,
        }))
        .show(ui, |ui| {
            let st = &mut tab.files;
            top_row(
                ui,
                &key,
                &mut st.kinds,
                &st.kind_counts,
                &mut st.filter,
                &mut tab.state.file_view_tree,
                shared.palette,
            )
        });
    // Rebuild immediately so the filter / mode change shows this frame.
    tab.files.sync(snap, tab.state.file_view_tree);

    use crate::views::panel_size::{Axis, remember, restore};
    let layout = tab.state.layout;
    let commit_id = Id::new(("fs-commit", &key));
    let commit_limit = ui.available_height().min(520.0);
    restore(
        ui.ctx(),
        commit_id,
        Axis::Height,
        layout.commit_height,
        commit_limit,
    );
    let shown = egui::Panel::bottom(commit_id)
        .resizable(true)
        .default_size(170.0)
        .size_range(120.0..=520.0)
        .show(ui, |ui| commit::show(ui, tab, snap, shared));
    remember(
        shown.response.rect,
        Axis::Height,
        commit_limit,
        &mut tab.state.layout.commit_height,
    );
    super::unmergeable::strip(ui, tab, snap, shared);

    let mut events: Vec<(Side, Ev)> = Vec::new();
    let lists_id = Id::new(("fs-lists", &key));
    let lists_limit = ui.available_width().min(1200.0);
    restore(
        ui.ctx(),
        lists_id,
        Axis::Width,
        layout.file_list_width,
        lists_limit,
    );
    let shown = egui::Panel::left(lists_id)
        .resizable(true)
        .default_size((ui.available_width() * 0.42).clamp(220.0, 400.0))
        .size_range(220.0..=1200.0)
        .show(ui, |ui| lists(ui, tab, snap, shared, &mut events));
    remember(
        shown.response.rect,
        Axis::Width,
        lists_limit,
        &mut tab.state.layout.file_list_width,
    );
    for (side, ev) in events {
        handle(ui, tab, snap, side, ev);
    }

    egui::CentralPanel::default().show(ui, |ui| {
        let files = match tab.files.active {
            Side::Staged => &snap.files.staged,
            Side::Unstaged => &snap.files.unstaged,
        };
        let active = tab.files.active;
        let cursor = tab.files.lane(active).list.cursor.clone();
        let file = cursor.and_then(|c| {
            let i = files.binary_search_by(|f| f.path.cmp(&c)).ok()?;
            files.get(i)
        });
        match file {
            Some(f) => {
                let target = LoreTarget::Worktree {
                    path: f.path.clone(),
                };
                let session = &tab.session;
                tab.files.diff.show_loaded(
                    ui,
                    &DiffTarget::Unstaged {
                        path: f.path.clone(),
                    },
                    f.size,
                    |ignore_whitespace, context| {
                        let o = DiffOptions {
                            context,
                            ignore_whitespace,
                        };
                        session.diff(&target, snap.files_gen, o)
                    },
                    shared,
                );
            }
            None => {
                tab.files.diff.reset();
                ui.centered_and_justified(|ui| {
                    let text = if !snap.files.is_clean() {
                        "Select a file to see its changes"
                    } else if snap.scanning {
                        "Reading status…"
                    } else {
                        "Nothing to commit, no files changed"
                    };
                    ui.label(RichText::new(text).color(shared.palette.muted));
                });
            }
        }
    });
}

fn lists(
    ui: &mut Ui,
    tab: &mut LoreTab,
    snap: &LoreSnapshot,
    shared: &mut Shared,
    events: &mut Vec<(Side, Ev)>,
) {
    let p = shared.palette;
    let tree = tab.state.file_view_tree;
    let row_pad = crate::theme::Density::of(shared.settings.compact).file_row_pad();
    let avail = ui.available_height();
    let key = tab.path.clone();
    let dnd_scope = Id::new(("fs-dnd", &key));
    let lock = |path: &str| lock_mark(snap, path);
    let rules = tab.files.rules.map.clone();

    let one = |ui: &mut Ui, st: &mut FilesState, side: Side, out: &mut Vec<(Side, Ev)>| {
        let zone = ui.max_rect();
        let filtered = !st.filter.trim().is_empty() || st.kinds != 0;
        let active = st.active == side;
        let l = st.lane(side);
        let mut evs: Vec<Ev> = Vec::new();
        list_header(
            ui,
            p,
            side,
            (filtered.then_some(l.list.model.files), l.rows.paths.len()),
            l.list.target_count(),
            snap.scanning && side == Side::Unstaged,
            |act| match act {
                HeaderAct::All => evs.push(Ev::All),
                HeaderAct::Selected => evs.push(Ev::Toggle(l.list.targets())),
            },
        );
        let ctx = ListCtx {
            side,
            entries: &l.rows.entries,
            paths: &l.rows.paths,
            palette: p,
            tree,
            active,
            pending: &|_| false,
            has_merge_tool: false,
            dnd_scope,
            has_diff_tool: false,
            row_pad,
            lore: Some(LoreMarks {
                lock: &lock,
                rules: &rules,
            }),
        };
        list::show(ui, &mut l.list, &ctx, &mut evs);
        out.extend(evs.into_iter().map(|e| (side, e)));

        let zone_resp = ui.interact(zone, Id::new(("fs-drop", &key, side)), Sense::hover());
        let accepting = zone_resp
            .dnd_hover_payload::<DragFiles>()
            .is_some_and(|pl| dnd::accepts(&pl, dnd_scope, side));
        if accepting {
            dnd::paint_target(ui, zone, p);
        }
        if let Some(pl) = zone_resp.dnd_release_payload::<DragFiles>()
            && let source = &st.lane(pl.from).rows.paths
            && let Some(paths) = dnd::drop_paths(&pl, dnd_scope, side, source)
        {
            out.push((pl.from, Ev::Toggle(paths)));
        }
        accepting
    };

    let (first, second) = if shared.settings.staged_first {
        (Side::Staged, Side::Unstaged)
    } else {
        (Side::Unstaged, Side::Staged)
    };
    use crate::views::panel_size::{Axis, remember, restore};
    let first_id = Id::new(("fs-first", &key, first));
    let first_limit = (avail - 90.0).max(90.0);
    let saved = tab.state.layout.file_split_height;
    restore(ui.ctx(), first_id, Axis::Height, saved, first_limit);
    let panel = egui::Panel::top(first_id)
        .resizable(true)
        .default_size((avail * 0.4).max(90.0))
        .size_range(70.0..=first_limit)
        .frame(egui::Frame::new().inner_margin(egui::Margin {
            bottom: 4,
            ..Default::default()
        }))
        .show(ui, |ui| one(ui, &mut tab.files, first, events));
    remember(
        panel.response.rect,
        Axis::Height,
        first_limit,
        &mut tab.state.layout.file_split_height,
    );
    let over_first = panel.inner;
    let over_second = egui::CentralPanel::no_frame()
        .show(ui, |ui| {
            ui.add_space(4.0);
            one(ui, &mut tab.files, second, events)
        })
        .inner;
    if let Some(pl) = egui::DragAndDrop::payload::<DragFiles>(ui.ctx())
        && pl.scope == dnd_scope
    {
        let over = match (over_first, over_second) {
            (true, _) => Some(first),
            (_, true) => Some(second),
            _ => None,
        };
        dnd::paint_ghost(ui, &pl, over, p);
    }
}

/// The name of a changed file in the working revision.
fn committed_path(snap: &LoreSnapshot, path: &str) -> Option<String> {
    let f = &snap.files;
    let f = f
        .staged
        .iter()
        .chain(&f.unstaged)
        .find(|f| f.path == path)?;
    match f.action {
        gk_lore::Action::Add | gk_lore::Action::Copy => None,
        _ => Some(f.from.clone().unwrap_or_else(|| path.to_string())),
    }
}

fn handle(ui: &Ui, tab: &mut LoreTab, snap: &LoreSnapshot, side: Side, ev: Ev) {
    let unresolved = |p: &String| {
        let f = &snap.files.unstaged;
        f.binary_search_by(|f| f.path.cmp(p))
            .is_ok_and(|i| f[i].unresolved)
    };
    match ev {
        Ev::Activate => {
            tab.files.active = side;
            let other = match side {
                Side::Staged => Side::Unstaged,
                Side::Unstaged => Side::Staged,
            };
            tab.files.lane(other).list.clear();
        }
        Ev::FocusDiff => tab.files.diff.request_focus(),
        Ev::Toggle(paths) => match side {
            Side::Staged => {
                let label = format!("Unstage {}", what(&paths));
                unstage(tab, snap, paths, label);
            }
            Side::Unstaged => {
                let (conflicts, paths): (Vec<_>, Vec<_>) = paths.into_iter().partition(unresolved);
                if !conflicts.is_empty() {
                    tab.info(format!(
                        "{} not staged: resolve the conflict first (right click).",
                        what(&conflicts)
                    ));
                }
                let label = format!("Stage {}", what(&paths));
                stage(tab, snap, paths, label);
            }
        },
        Ev::All => match side {
            Side::Unstaged => stage_all(tab, snap),
            Side::Staged => unstage_all(tab, snap),
        },
        Ev::Discard { tracked, untracked } => {
            let tracked: Vec<String> = tracked.into_iter().filter(|p| !unresolved(p)).collect();
            if !tracked.is_empty() || !untracked.is_empty() {
                tab.dialog = Some(LoreDialog::discard(tracked, untracked));
            }
        }
        Ev::Open(p) => {
            if let Err(e) = open::that(tab.session.repo().abs(&p)) {
                tab.session
                    .push_message(MessageKind::Error, format!("Cannot open {p}: {e}"));
            }
        }
        Ev::Reveal(p) => reveal(&tab.session.repo().abs(&p)),
        Ev::Copy(text) => ui.ctx().copy_text(text),
        Ev::ResolveOurs(p) => resolve(tab, p, gk_lore::Side::Mine),
        Ev::ResolveTheirs(p) => resolve(tab, p, gk_lore::Side::Theirs),
        Ev::MarkResolved(p) => resolve(tab, p, gk_lore::Side::AsIs),
        Ev::MergeEditor(p) => tab.info(format!(
            "{p} has conflicts: edit it, then right click › Mark resolved, or take mine or theirs."
        )),
        Ev::Dependencies(p) => {
            tab.dependencies.open(p);
            tab.view = super::LoreView::Dependencies;
        }
        Ev::Lock(paths) => dialogs::lock(&tab.session, paths),
        Ev::Unlock(paths) => dialogs::ask_unlock(tab, snap, paths),
        Ev::History(p) => match committed_path(snap, &p) {
            Some(p) => super::pages::open_file(ui.ctx(), tab, p, None),
            None => tab.info(format!("{p} is new: it has no history yet.")),
        },
        Ev::Blame(p) => match committed_path(snap, &p) {
            Some(q) if q == p => super::pages::open_blame(ui.ctx(), tab, snap, p, None),
            Some(q) => super::pages::open_blame(ui.ctx(), tab, snap, q, snap.info.revision.clone()),
            None => tab.info(format!("{p} is new: all of it is from you.")),
        },
        Ev::Unmergeable(paths, d) => super::unmergeable::decide(&tab.session, paths, d),
        Ev::Stash(_)
        | Ev::Ignore(_)
        | Ev::IgnoreCustom(_)
        | Ev::MergeTool(_)
        // Keyboard shortcuts of git-only actions.
        | Ev::ExternalDiff(_) => {}
    }
}
