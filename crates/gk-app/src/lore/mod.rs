//! A Lore repository tab. It looks and works like a git one ([`crate::tab`]),
//! but is a separate, smaller set of views: Lore has no index content, no
//! tags, stashes, remotes or rebase, and its history is one numbered line
//! per branch. Shared widgets (file list, diff, table, toolbar buttons) are
//! the same code as for git.

mod branches;
mod commit;
mod compare;
mod dependencies;
pub mod dialogs;
mod files;
pub mod folders;
mod history;
pub mod keep;
mod locks;
mod pages;
mod revision_ops;
mod sidebar;
pub mod signin;
mod statusbar;
#[cfg(test)]
pub(crate) mod tests;
pub mod tool;
mod toolbar;
pub mod unmergeable;
pub mod workspaces;

use crate::app::{Action, Shared};
use crate::dialogs::GlobalDialog;
use crate::keymap::{Act, Keymap};
use dialogs::LoreDialog;
use gk_core::MessageKind;
use gk_lore::{LoreRepo, LoreSession, LoreSnapshot, Refresh};
use parking_lot::Mutex;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoreView {
    FileStatus,
    History,
    Locks,
    /// Two branches.
    Compare,
    /// Of one file.
    Dependencies,
}

pub struct LoreTab {
    pub session: LoreSession,
    /// Folder of the working copy.
    pub root: PathBuf,
    /// Path that opens this tab again: `root`, or its `.lore` folder when
    /// the folder is also a git working copy (which opens by itself).
    pub path: PathBuf,
    pub view: LoreView,
    pub state: gk_settings::RepoState,
    pub files: files::FilesState,
    pub history: history::HistoryState,
    locks: locks::LocksState,
    /// Opened over the view, the last one on top.
    pages: Vec<pages::Page>,
    ops: revision_ops::Ops,
    compare: compare::CompareState,
    dependencies: dependencies::DependenciesState,
    pub dialog: Option<LoreDialog>,
    /// The window had the keyboard focus last frame.
    focused: bool,
    /// The lore version warning was dismissed.
    version_ok: bool,
    /// Copies of lore installed when this tab last looked.
    tool_seen: u64,
    /// What dialogs want from the application.
    requests: Vec<Action>,
    /// A new workspace, to be opened in a tab.
    ready: Arc<Mutex<Option<PathBuf>>>,
}

/// What the menus, the command palette and the shortcuts can do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoreCmd {
    View(LoreView),
    Refresh,
    Commit,
    StageAll,
    UnstageAll,
    DiscardAll,
    Sync,
    Push,
    NewBranch,
    Merge(Option<String>),
    AbortMerge,
    Switch(String),
    Login,
    Folders,
    KeepFiles,
    /// Compares a branch with the current one.
    Compare(Option<String>),
    Archive(String),
    Protect(String, bool),
    /// Lets the shown branch end at the selected revision.
    Reset,
    Workspaces,
    NewWorkspace,
    Verify,
    FreeSpace,
    CopyHash,
    Bisect,
    /// From an older revision to the newest one of the branch.
    Newest,
    Terminal,
    Explorer,
}

/// A command as menus and the palette list it.
pub struct Entry {
    pub label: String,
    pub act: Option<Act>,
    pub cmd: LoreCmd,
    pub enabled: bool,
}

pub fn remote_interval(minutes: u32) -> Option<Duration> {
    (minutes > 0).then(|| Duration::from_secs(minutes as u64 * 60))
}

impl LoreTab {
    pub fn open(
        root: &Path,
        ctx: &egui::Context,
        log: gk_cli::CommandLog,
        settings: &gk_settings::Settings,
    ) -> anyhow::Result<Self> {
        let repo = LoreRepo::open(root)?;
        let every = remote_interval(settings.auto_fetch_minutes);
        let c = ctx.clone();
        let session = LoreSession::open(repo, log, every, move || c.request_repaint());
        Ok(Self::with_session(session))
    }

    /// Path of the tab for the working copy in `root`.
    pub fn path_of(root: &Path) -> PathBuf {
        if root.join(".git").exists() {
            root.join(".lore")
        } else {
            root.to_path_buf()
        }
    }

    pub(crate) fn with_session(session: LoreSession) -> Self {
        let root = session.repo().root.clone();
        let path = Self::path_of(&root);
        let state = gk_settings::RepoState::load(&path);
        let mut tab = Self {
            view: match state.last_view.as_str() {
                "history" => LoreView::History,
                "locks" => LoreView::Locks,
                _ => LoreView::FileStatus,
            },
            session,
            root,
            path,
            files: Default::default(),
            history: Default::default(),
            locks: Default::default(),
            pages: Vec::new(),
            ops: Default::default(),
            compare: Default::default(),
            dependencies: Default::default(),
            dialog: None,
            focused: true,
            version_ok: false,
            tool_seen: tool::installer().installed(),
            requests: Vec::new(),
            ready: Arc::default(),
            state,
        };
        tab.files.commit.message = tab.state.commit_message_draft.clone();
        // Screenshot and test aids, as for git tabs.
        match std::env::var("GITKWAKEN_START_VIEW").as_deref() {
            Ok("status") => tab.view = LoreView::FileStatus,
            Ok("history") => tab.view = LoreView::History,
            Ok("locks") => tab.view = LoreView::Locks,
            _ => {}
        }
        if let Ok(p) = std::env::var("GITKWAKEN_SELECT")
            && !p.is_empty()
        {
            tab.files.preselect(p);
        }
        tab
    }

    pub fn save_state(&mut self) {
        self.state.commit_message_draft = self.files.commit.message.clone();
        self.state.last_view = match self.view {
            LoreView::FileStatus => "status",
            LoreView::History => "history",
            LoreView::Locks => "locks",
            // They need a choice that is not kept.
            LoreView::Compare | LoreView::Dependencies => "status",
        }
        .into();
        let _ = self.state.save(&self.path);
    }

    fn login(&mut self, waiting: Option<String>, shared: &Shared) {
        let url = self.session.repo().remote_url.clone();
        self.dialog = Some(LoreDialog::Login(signin::SignIn::new(
            url,
            waiting,
            shared.log.clone(),
        )));
    }

    fn info(&self, text: impl Into<String>) {
        self.session.push_message(MessageKind::Info, text);
    }

    /// Runs `cmd`, or opens the dialog that asks first.
    pub fn exec(&mut self, ctx: &egui::Context, cmd: LoreCmd, shared: &mut Shared) {
        let snap = self.session.snapshot();
        match cmd {
            LoreCmd::View(v) => {
                self.pages.clear();
                self.view = v;
            }
            LoreCmd::Refresh => self.session.refresh(Refresh::ALL),
            LoreCmd::Commit => {
                self.pages.clear();
                self.view = LoreView::FileStatus;
                self.files.commit.request_focus();
            }
            LoreCmd::StageAll => files::stage_all(self, &snap),
            LoreCmd::UnstageAll => files::unstage_all(self, &snap),
            LoreCmd::DiscardAll => {
                let tracked: Vec<String> = snap
                    .files
                    .unstaged
                    .iter()
                    .filter(|f| f.kind() != gk_status::Kind::Untracked && !f.unresolved)
                    .map(|f| f.path.clone())
                    .collect();
                if tracked.is_empty() {
                    self.info("There are no unstaged changes to discard. Unstage files first.");
                } else {
                    self.dialog = Some(LoreDialog::discard(tracked, Vec::new()));
                }
            }
            LoreCmd::Sync => {
                if snap.info.working_revision_orphaned() {
                    self.dialog = Some(LoreDialog::SyncOrphaned);
                } else {
                    dialogs::sync(&self.session);
                }
            }
            LoreCmd::Push => dialogs::push(&self.session),
            LoreCmd::NewBranch => self.dialog = Some(LoreDialog::new_branch()),
            LoreCmd::Merge(from) => self.dialog = Some(LoreDialog::merge(from)),
            LoreCmd::AbortMerge => self.dialog = Some(LoreDialog::AbortMerge),
            LoreCmd::Switch(b) => dialogs::switch(&self.session, b),
            LoreCmd::Login => self.login(None, shared),
            LoreCmd::Folders => {
                let d = folders::FoldersDialog::new(&self.session, &snap);
                self.dialog = Some(LoreDialog::Folders(d));
            }
            LoreCmd::KeepFiles => {
                let d = keep::KeepDialog::new(&snap);
                self.dialog = Some(LoreDialog::KeepFiles(d));
            }
            LoreCmd::Compare(source) => {
                if let Some(s) = source {
                    self.compare.target = (s != snap.info.branch).then(|| snap.info.branch.clone());
                    self.compare.source = Some(s);
                }
                self.view = LoreView::Compare;
            }
            LoreCmd::Archive(b) => {
                self.dialog = Some(LoreDialog::Archive(branches::Archive::new(b)));
            }
            LoreCmd::Protect(branch, on) => {
                self.dialog = Some(LoreDialog::Protect { branch, on });
            }
            LoreCmd::Reset => history::ask_reset(self, &snap),
            LoreCmd::Workspaces => {
                let d = workspaces::Workspaces::new(ctx, &self.session);
                self.dialog = Some(LoreDialog::Workspaces(d));
            }
            LoreCmd::NewWorkspace => {
                let d = workspaces::NewWorkspace::new(&self.root);
                self.dialog = Some(LoreDialog::NewWorkspace(d));
            }
            LoreCmd::Verify => dialogs::verify(&self.session),
            LoreCmd::FreeSpace => dialogs::free_space(&self.session),
            LoreCmd::CopyHash => match &self.history.selected {
                Some(h) => ctx.copy_text(h.clone()),
                None => self.info("Select a revision in History first."),
            },
            LoreCmd::Bisect => revision_ops::ask_bisect(self, &snap, None),
            LoreCmd::Newest => revision_ops::newest(self, &snap),
            LoreCmd::Terminal => crate::views::toolbar::open_terminal(&self.root, shared),
            LoreCmd::Explorer => {
                let _ = open::that(&self.root);
            }
        }
    }

    fn shortcuts(&mut self, ctx: &egui::Context, shared: &mut Shared) {
        let Some(km) = crate::keymap::active(ctx) else {
            return;
        };
        let map = [
            (Act::Refresh, LoreCmd::Refresh),
            (Act::ViewStatus, LoreCmd::View(LoreView::FileStatus)),
            (Act::ViewHistory, LoreCmd::View(LoreView::History)),
            (Act::Commit, LoreCmd::Commit),
            (Act::StageAll, LoreCmd::StageAll),
            (Act::UnstageAll, LoreCmd::UnstageAll),
            (Act::Fetch, LoreCmd::Refresh),
            (Act::Pull, LoreCmd::Sync),
            (Act::Push, LoreCmd::Push),
            (Act::NewBranch, LoreCmd::NewBranch),
        ];
        for (act, cmd) in map {
            if ctx.input_mut(|i| km.consume(i, act)) {
                self.exec(ctx, cmd, shared);
            }
        }
    }

    pub fn show(&mut self, ui: &mut egui::Ui, shared: &mut Shared) {
        if self.dialog.is_none() {
            self.shortcuts(ui.ctx(), shared);
        }
        // Back from another program: commands run there (`lore commit`)
        // only change Lore's own folder, which is not watched.
        let focused = ui.input(|i| i.raw.focused);
        if focused && !self.focused {
            self.session.refresh(Refresh::FILES);
        }
        self.focused = focused;
        self.session
            .set_remote_interval(remote_interval(shared.settings.auto_fetch_minutes));
        self.session.set_live(shared.settings.lore_live);

        let installed = tool::installer().installed();
        if std::mem::replace(&mut self.tool_seen, installed) != installed {
            self.version_ok = false;
            self.session.tool_changed();
        }

        let snap = self.session.snapshot();
        self.ops.poll(&snap);
        if self.dialog.is_none()
            && let Some(op) = &snap.waits_for_login
        {
            self.login(Some(op.clone()), shared);
        }
        toolbar::show(ui, self, &snap, shared);
        banner(ui, self, &snap, shared);
        statusbar::show(ui, self, &snap, shared);
        use crate::views::panel_size::{Axis, remember, restore};
        let side_id = egui::Id::new(("sidebar", &self.path));
        let limit = ui.available_width().min(480.0);
        let want = self.state.layout.sidebar_width;
        restore(ui.ctx(), side_id, Axis::Width, want, limit);
        let side = egui::Panel::left(side_id)
            .resizable(true)
            .default_size(want.min(ui.available_width() * 0.2).max(160.0))
            .size_range(140.0..=480.0)
            .show(ui, |ui| sidebar::show(ui, self, &snap, shared));
        remember(
            side.response.rect,
            Axis::Width,
            limit,
            &mut self.state.layout.sidebar_width,
        );
        egui::CentralPanel::default().show(ui, |ui| {
            if let Some(e) = snap.status_error.as_ref().filter(|_| !snap.loaded) {
                ui.add_space(12.0);
                ui.colored_label(shared.palette.removed_fg, e);
                ui.add_space(6.0);
                if snap.tool_missing {
                    tool::installer().show(ui, shared.log);
                    ui.add_space(12.0);
                    ui.label("Have one already? Name it in Settings › General, or put it on PATH.");
                }
                if ui.button("Try again").clicked() {
                    self.session.refresh(Refresh::ALL);
                }
                return;
            }
            if !self.pages.is_empty() {
                return pages::show(ui, self, &snap, shared);
            }
            match self.view {
                LoreView::FileStatus => files::show(ui, self, &snap, shared),
                LoreView::History => history::show(ui, self, &snap, shared),
                LoreView::Locks => locks::show(ui, self, &snap, shared),
                LoreView::Compare => compare::show(ui, self, &snap, shared),
                LoreView::Dependencies => dependencies::show(ui, self, &snap, shared),
            }
        });
        if let Some(mut d) = self.dialog.take()
            && d.show(ui.ctx(), self, &snap)
        {
            self.dialog = Some(d);
        }
        if let Some(p) = self.ready.lock().take() {
            self.requests.push(Action::OpenRepo(p));
        }
        shared.actions.append(&mut self.requests);
    }

    /// Commands of the Repository menu; `None` is a separator.
    pub fn repository_menu(&self, snap: &LoreSnapshot) -> Vec<Option<Entry>> {
        let e = |label: &str, act: Option<Act>, cmd: LoreCmd, enabled: bool| {
            Some(Entry {
                label: label.to_string(),
                act,
                cmd,
                enabled,
            })
        };
        let merging = snap.unfinished();
        let abort = format!("Abort {}…", self.ops.unfinished(snap));
        vec![
            e("Check the server", Some(Act::Fetch), LoreCmd::Refresh, true),
            e("Sync", Some(Act::Pull), LoreCmd::Sync, !merging),
            e("Push", Some(Act::Push), LoreCmd::Push, !merging),
            None,
            e(
                "New branch…",
                Some(Act::NewBranch),
                LoreCmd::NewBranch,
                !merging,
            ),
            e("Merge…", None, LoreCmd::Merge(None), !merging),
            e(&abort, None, LoreCmd::AbortMerge, merging),
            e(
                "Compare branches…",
                None,
                LoreCmd::Compare(None),
                snap.loaded,
            ),
            None,
            e("Folders on disk…", None, LoreCmd::Folders, snap.loaded),
            e(
                "Keep only some files…",
                None,
                LoreCmd::KeepFiles,
                snap.loaded,
            ),
            e(
                "File dependencies…",
                None,
                LoreCmd::View(LoreView::Dependencies),
                snap.loaded,
            ),
            e("Workspaces…", None, LoreCmd::Workspaces, true),
            e(
                "New workspace from this one…",
                None,
                LoreCmd::NewWorkspace,
                snap.loaded && workspaces::possible(self.session.repo()),
            ),
            e("Verify repository", None, LoreCmd::Verify, true),
            e("Free up space", None, LoreCmd::FreeSpace, true),
            None,
            e("Log in to Lore server…", None, LoreCmd::Login, true),
        ]
    }

    pub fn actions_menu(&self, snap: &LoreSnapshot) -> Vec<Option<Entry>> {
        let e = |label: &str, act: Option<Act>, cmd: LoreCmd, enabled: bool| {
            Some(Entry {
                label: label.to_string(),
                act,
                cmd,
                enabled,
            })
        };
        vec![
            e("Commit…", Some(Act::Commit), LoreCmd::Commit, true),
            e(
                "Stage all",
                Some(Act::StageAll),
                LoreCmd::StageAll,
                !snap.files.unstaged.is_empty(),
            ),
            e(
                "Unstage all",
                Some(Act::UnstageAll),
                LoreCmd::UnstageAll,
                !snap.files.staged.is_empty(),
            ),
            e(
                "Discard unstaged changes…",
                None,
                LoreCmd::DiscardAll,
                !snap.files.unstaged.is_empty(),
            ),
            None,
            e(
                "Copy hash of the selected revision",
                None,
                LoreCmd::CopyHash,
                self.history.selected.is_some(),
            ),
            e(
                "Bisect…",
                None,
                LoreCmd::Bisect,
                self.ops.bisect.is_none() && !snap.unfinished() && snap.info.number > 1,
            ),
            e(
                "Reset the branch to the selected revision…",
                None,
                LoreCmd::Reset,
                !snap.history_query.remote
                    && snap
                        .history
                        .iter()
                        .skip(1)
                        .any(|r| Some(&r.hash) == self.history.selected.as_ref()),
            ),
        ]
    }

    pub fn view_menu(&self) -> Vec<Entry> {
        [
            ("File Status", Some(Act::ViewStatus), LoreView::FileStatus),
            ("History", Some(Act::ViewHistory), LoreView::History),
            ("Locks", None, LoreView::Locks),
        ]
        .into_iter()
        .map(|(label, act, v)| Entry {
            label: format!("{}{label}", if self.view == v { "● " } else { "    " }),
            act,
            cmd: LoreCmd::View(v),
            enabled: true,
        })
        .collect()
    }

    /// Everything of this tab for the command palette.
    pub fn palette_entries(&self, snap: &LoreSnapshot) -> Vec<Entry> {
        let mut v: Vec<Entry> = self
            .view_menu()
            .into_iter()
            .map(|e| Entry {
                label: format!("View: {}", e.label.trim_start_matches(['●', ' '])),
                ..e
            })
            .collect();
        v.extend(
            self.repository_menu(snap)
                .into_iter()
                .chain(self.actions_menu(snap))
                .flatten()
                .filter(|e| e.enabled),
        );
        for (label, cmd) in [
            ("Open terminal", LoreCmd::Terminal),
            ("Show in Explorer", LoreCmd::Explorer),
        ] {
            v.push(Entry {
                label: label.into(),
                act: None,
                cmd,
                enabled: true,
            });
        }
        for b in sidebar::all_branches(snap) {
            if !b.current {
                v.push(Entry {
                    label: format!("Switch to {}", b.name),
                    act: None,
                    cmd: LoreCmd::Switch(b.name.clone()),
                    enabled: true,
                });
                v.push(Entry {
                    label: format!("Merge {} into {}…", b.name, snap.info.branch),
                    act: None,
                    cmd: LoreCmd::Merge(Some(b.name.clone())),
                    enabled: true,
                });
            }
            v.extend(sidebar::branch_entries(snap, &b));
        }
        v
    }
}

/// Shows one menu entry; returns its command when clicked.
pub fn menu_entry(ui: &mut egui::Ui, km: &Keymap, e: &Entry) -> Option<LoreCmd> {
    let mut b = egui::Button::new(&e.label);
    let sc = e.act.map(|a| km.text(a)).unwrap_or_default();
    if !sc.is_empty() {
        b = b.shortcut_text(egui::RichText::new(sc).weak());
    }
    ui.add_enabled(e.enabled, b).clicked().then(|| {
        ui.close();
        e.cmd.clone()
    })
}

/// The state of the working copy that needs the user: a merge to finish, a
/// login, an untested lore version.
fn banner(ui: &mut egui::Ui, tab: &mut LoreTab, snap: &LoreSnapshot, shared: &mut Shared) {
    let p = shared.palette;
    let row = |ui: &mut egui::Ui, key: &str, text: &str, buttons: &mut dyn FnMut(&mut egui::Ui)| {
        egui::Panel::top(egui::Id::new(("lore-banner", key, &tab.path)))
            .frame(
                egui::Frame::new()
                    .fill(p.conflict.gamma_multiply(0.18))
                    .inner_margin(egui::Margin::symmetric(8, 4)),
            )
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    crate::icons::show(
                        ui,
                        crate::icons::Icon::Warning,
                        1.0,
                        crate::icons::Colors::mono(p.conflict),
                    );
                    ui.label(text);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        buttons(ui)
                    });
                });
            });
    };
    let mut cmd = None;
    if snap.unfinished() {
        let what = tab.ops.unfinished(snap);
        let name = what[..1].to_uppercase() + &what[1..];
        let text = match snap.files.unresolved() {
            0 => format!("{name} in progress: all conflicts are resolved, commit to finish it."),
            1 => format!("{name} in progress: 1 file has conflicts. Resolve it, then commit."),
            n => {
                format!("{name} in progress: {n} files have conflicts. Resolve them, then commit.")
            }
        };
        row(ui, "merge", &text, &mut |ui| {
            if ui.button(format!("Abort {what}…")).clicked() {
                cmd = Some(LoreCmd::AbortMerge);
            }
        });
    }
    let mut step = None;
    if let Some((text, state)) = tab.ops.bisect_text(snap) {
        row(ui, "bisect", &text, &mut |ui| {
            step = revision_ops::bisect_buttons(ui, state);
        });
    } else if let Some((_, n)) = snap.newer_here() {
        let text = format!(
            "The working copy is on revision #{}; the newest one of {} is #{n}.",
            snap.info.number, snap.info.branch
        );
        row(ui, "older", &text, &mut |ui| {
            if ui.button("Go to the newest").clicked() {
                cmd = Some(LoreCmd::Newest);
            }
        });
    }
    if snap.remote.login_needed {
        row(
            ui,
            "login",
            "The Lore server wants you to log in.",
            &mut |ui| {
                if ui.button("Log in…").clicked() {
                    cmd = Some(LoreCmd::Login);
                }
            },
        );
    }
    if let Some(w) = snap.version_warning.as_ref().filter(|_| !tab.version_ok) {
        let mut hide = false;
        row(ui, "version", w, &mut |ui| {
            hide = ui.small_button("Dismiss").clicked();
            // Not over the user's own choice in Settings.
            if snap.tool_source == Some(gk_lore::tool::Source::System)
                && ui
                    .button(format!("Use Lore {}…", gk_lore::tool::VERSION))
                    .clicked()
            {
                tab.dialog = Some(LoreDialog::Tool);
            }
        });
        tab.version_ok = hide;
    }
    if let Some(s) = step {
        revision_ops::bisect_step(tab, s);
    }
    if let Some(c) = cmd {
        tab.exec(&ui.ctx().clone(), c, shared);
    }
}

/// Settings button of the toolbar.
fn open_settings(shared: &mut Shared) {
    shared
        .actions
        .push(Action::Global(GlobalDialog::settings()));
}

/// "" for one, "s" for any other number.
fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}

/// "3 files" / the single name.
fn what(paths: &[String]) -> String {
    match paths {
        [one] => one.clone(),
        _ => format!("{} files", paths.len()),
    }
}
