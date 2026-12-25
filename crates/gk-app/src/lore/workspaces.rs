//! Workspaces: Lore's instances, several working copies over one shared
//! store. A new one takes seconds where the volume can share data blocks.

use super::LoreTab;
use crate::app::{Action, Shared};
use crate::dialogs::common::{Ctl, Outcome, Task, error, hint, modal, warning};
use crate::dialogs::{AppDialog, GlobalDialog, check_folder_name, folder_picker};
use egui::{Context, RichText, Ui};
use gk_lore::event::size;
use gk_lore::{
    CopyPlan, Instance, Lore, LoreRepo, LoreSession, LoreSnapshot, Refresh, RemoteInfo, Store,
};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

type Found<T> = Result<T, String>;

const OWN_STORE: &str = "This working copy keeps its data in its own .lore folder. Workspaces \
     need a shared store: clone the repository again with the option \"Share downloaded data \
     with other clones\".";

fn same(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| {
        let t = p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
        t.to_string_lossy().to_lowercase()
    };
    norm(a) == norm(b)
}

// ---------------------------------------------------------------- new

/// Asks lore what a workspace would cost once the user stops typing.
struct Preflight {
    target: PathBuf,
    since: Instant,
    task: Option<Task<Found<CopyPlan>>>,
    answer: Option<Found<CopyPlan>>,
}

pub struct NewWorkspace {
    parent: String,
    name: String,
    full_copy: bool,
    plan: Option<Preflight>,
}

const TYPING: Duration = Duration::from_millis(500);

impl NewWorkspace {
    pub fn new(root: &Path) -> Self {
        let parent = root.parent().unwrap_or(root);
        let base = root
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "workspace".into());
        let name = (2..100)
            .map(|n| format!("{base}-{n}"))
            .find(|n| !parent.join(n).exists())
            .unwrap_or_default();
        Self {
            parent: parent.display().to_string(),
            name,
            full_copy: false,
            plan: None,
        }
    }

    fn target(&self) -> PathBuf {
        Path::new(self.parent.trim()).join(self.name.trim())
    }

    fn check(&self, root: &Path) -> Result<(), String> {
        if self.name.trim().is_empty() {
            return Err("Enter a folder name.".into());
        }
        check_folder_name(self.name.trim())?;
        if !Path::new(self.parent.trim()).is_dir() {
            return Err("The parent folder does not exist.".into());
        }
        let t = self.target();
        if t.exists() {
            return Err(format!("{} already exists.", t.display()));
        }
        if t.starts_with(root) {
            return Err("Choose a folder outside this working copy.".into());
        }
        Ok(())
    }

    fn ask(&mut self, ctx: &Context, lore: &Lore) -> Option<&Found<CopyPlan>> {
        let target = self.target();
        if self.plan.as_ref().is_none_or(|p| p.target != target) {
            // The first question needs no typing pause.
            let since = match &self.plan {
                Some(_) => Instant::now(),
                None => {
                    let now = Instant::now();
                    now.checked_sub(TYPING).unwrap_or(now)
                }
            };
            self.full_copy = false;
            self.plan = Some(Preflight {
                target,
                since,
                task: None,
                answer: None,
            });
        }
        let p = self.plan.as_mut()?;
        if p.answer.is_none() {
            match &mut p.task {
                Some(t) => p.answer = t.take(),
                None if p.since.elapsed() >= TYPING => {
                    let (l, to) = (lore.clone(), p.target.clone());
                    p.task = Some(Task::spawn(ctx, move || {
                        l.plan_instance(&to).map_err(|e| format!("{e:#}"))
                    }));
                }
                None => ctx.request_repaint_after(TYPING),
            }
        }
        p.answer.as_ref()
    }

    fn body(&mut self, ui: &mut Ui, ctl: &mut Ctl, root: &Path, lore: &Lore, snap: &LoreSnapshot) {
        ui.label(format!(
            "A second working copy with its own folder, starting where this one is: branch {}, \
             revision #{}, with your uncommitted changes.",
            snap.info.branch, snap.info.number
        ));
        ui.add_space(4.0);
        egui::Grid::new("lore-new-workspace")
            .num_columns(2)
            .spacing([12.0, 6.0])
            .show(ui, |ui| {
                ui.label("Parent folder:");
                ui.vertical(|ui| {
                    ui.set_width(400.0);
                    folder_picker(ui, &mut self.parent, "New workspace in folder");
                });
                ui.end_row();
                ui.label("Folder name:");
                let r = ui.add(egui::TextEdit::singleline(&mut self.name).desired_width(400.0));
                ctl.focus(&r);
                ui.end_row();
            });
        ui.add_space(4.0);
        if let Err(e) = self.check(root) {
            error(ui, e);
            ctl.invalid();
            return;
        }
        let answer = self.ask(ui.ctx(), lore).cloned();
        match answer {
            None => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Asking Lore what it takes…");
                });
                ctl.invalid();
            }
            Some(Err(e)) => {
                error(ui, e);
                ctl.invalid();
            }
            Some(Ok(p)) => self.costs(ui, ctl, &p),
        }
    }

    fn costs(&mut self, ui: &mut Ui, ctl: &mut Ctl, p: &CopyPlan) {
        if p.shares {
            ui.label(format!(
                "The files share their data with this copy on {}: it takes seconds and almost \
                 no space, until files change.",
                p.filesystem
            ));
            return;
        }
        let mut reason = p.reason.trim().trim_end_matches('.').to_string();
        if reason.is_empty() {
            reason = format!("{} cannot share data between files", p.filesystem);
        }
        warning(ui, format!("Files cannot be shared here: {reason}."));
        ui.checkbox(
            &mut self.full_copy,
            format!("Make a full copy: {} files, {}", p.files, size(p.size)),
        );
        hint(
            ui,
            format!(
                "It takes as long as writing all of these files, and other Lore commands on the \
                 shared store may wait for it. {} are free there.",
                size(p.available)
            ),
        );
        if p.size > p.available {
            error(ui, "There is not enough free space.");
            ctl.invalid();
        }
        if !self.full_copy {
            ctl.invalid();
        }
    }

    /// Closes on OK; the finished workspace opens in a tab.
    pub fn show(&mut self, ctx: &Context, tab: &LoreTab, snap: &LoreSnapshot) -> Outcome {
        let (s, root) = (&tab.session, &tab.root);
        let (out, ()) = modal(
            ctx,
            "lore-new-workspace",
            "New workspace",
            540.0,
            "Create",
            |ui, ctl| self.body(ui, ctl, root, s.lore(), snap),
        );
        if out == Outcome::Ok {
            let (to, copy, ready, ctx) = (
                self.target(),
                self.full_copy,
                tab.ready.clone(),
                ctx.clone(),
            );
            let label = format!("New workspace {}", self.name.trim());
            s.run_op(label, Refresh::default(), move |l, c, e| {
                if let Err(e) = l.new_instance(&to, copy, c, e) {
                    // It did not exist before: nothing of the user's is in it.
                    let _ = std::fs::remove_dir_all(&to);
                    return Err(e);
                }
                *ready.lock() = Some(to.clone());
                ctx.request_repaint();
                Ok(String::new())
            });
        }
        out
    }
}

// ---------------------------------------------------------------- list

pub struct Workspaces {
    list: Task<Found<(Vec<Instance>, Option<PathBuf>)>>,
}

impl Workspaces {
    pub fn new(ctx: &Context, s: &LoreSession) -> Self {
        let (l, repo) = (s.lore().clone(), s.repo().clone());
        Self {
            list: Task::spawn(ctx, move || {
                let mut all = l.instances().map_err(|e| format!("{e:#}"))?;
                all.sort_by_cached_key(|i| (!same(&i.path, &repo.root), i.path.clone()));
                let store = match &repo.store {
                    Store::Own => None,
                    Store::Shared(Some(p)) => Some(p.clone()),
                    Store::Shared(None) => l.default_store(&repo.remote_url),
                };
                Ok((all, store))
            }),
        }
    }

    /// Returns false when it should close.
    pub fn show(&mut self, ctx: &Context, tab: &mut LoreTab) -> bool {
        let shared_store = tab.session.repo().store != Store::Own;
        let mut open = None;
        let mut ask = None;
        let mut forget = false;
        let (out, ()) = modal(
            ctx,
            "lore-workspaces",
            "Workspaces",
            760.0,
            "New workspace…",
            |ui, ctl| {
                ctl.cancel_label = "Close";
                ctl.show_ok = shared_store;
                ctl.enter_ok = false;
                if !shared_store {
                    ui.label(OWN_STORE);
                    return;
                }
                let (all, store) = match self.list.poll() {
                    None => {
                        ui.spinner();
                        return;
                    }
                    Some(Err(e)) => {
                        error(ui, e.clone());
                        return;
                    }
                    Some(Ok(r)) => r,
                };
                egui::Grid::new("lore-workspaces-grid")
                    .num_columns(4)
                    .spacing([16.0, 6.0])
                    .show(ui, |ui| {
                        for h in ["Folder", "Branch", "", ""] {
                            ui.label(RichText::new(h).strong());
                        }
                        ui.end_row();
                        for i in all.iter() {
                            let here = same(&i.path, &tab.root);
                            let p = i.path.display().to_string();
                            ui.vertical(|ui| {
                                ui.set_width(400.0);
                                ui.spacing_mut().item_spacing.y = 0.0;
                                let name = i.path.file_name().map(|n| n.to_string_lossy());
                                ui.label(RichText::new(name.unwrap_or_default()).strong());
                                let at = RichText::new(&p).small().weak();
                                ui.add(egui::Label::new(at).truncate()).on_hover_text(&p);
                            });
                            ui.label(&i.branch);
                            ui.label(match (here, i.stale) {
                                (true, _) => "this one",
                                (_, true) => "folder is gone",
                                _ => "",
                            });
                            ui.horizontal(|ui| {
                                if i.stale {
                                    return;
                                }
                                if !here && ui.button("Open").clicked() {
                                    open = Some(i.path.clone());
                                }
                                if ui.button("Move…").clicked() {
                                    ask = Some((i.path.clone(), true));
                                }
                                if ui.button("Delete…").clicked() {
                                    ask = Some((i.path.clone(), false));
                                }
                            });
                            ui.end_row();
                        }
                    });
                if all.iter().any(|i| i.stale) {
                    ui.add_space(4.0);
                    forget = ui
                        .button("Forget workspaces whose folder is gone…")
                        .clicked();
                }
                ui.add_space(4.0);
                if let Some(s) = store {
                    hint(ui, format!("Shared store: {}", s.display()));
                }
            },
        );
        if out == Outcome::Ok {
            tab.dialog = Some(super::LoreDialog::NewWorkspace(NewWorkspace::new(
                &tab.root,
            )));
        } else if let Some(p) = open {
            tab.requests.push(Action::OpenRepo(p));
        } else if let Some((p, moving)) = ask {
            let lore = tab.session.lore().clone();
            let d = if moving {
                Change::moving(p, lore)
            } else {
                Change::deleting(ctx, p, lore)
            };
            tab.requests
                .push(Action::Global(GlobalDialog::lore_workspace(d)));
        } else if forget {
            if let Some(Ok((all, _))) = self.list.poll() {
                let gone = all.iter().filter(|i| i.stale);
                tab.dialog = Some(super::LoreDialog::Forget(
                    gone.map(|i| i.path.clone()).collect(),
                ));
            }
        } else {
            return out == Outcome::None;
        }
        false
    }
}

/// Asks before lore forgets the workspaces in `gone`.
pub fn forget(ctx: &Context, s: &LoreSession, gone: &[PathBuf]) -> Outcome {
    let (out, ()) = modal(
        ctx,
        "lore-forget",
        "Forget workspaces",
        560.0,
        "Forget",
        |ui, ctl| {
            ctl.enter_ok = false;
            ui.label("These folders are gone, or are something else now:");
            super::dialogs::file_list(ui, gone.iter().map(|p| p.display().to_string()));
            warning(
                ui,
                "A folder on a drive that is not connected now is listed too. Once forgotten, \
                 that workspace no longer works with the shared store.",
            );
        },
    );
    if out == Outcome::Ok {
        s.run_op("Forget workspaces", Refresh::default(), |l, _, _| {
            let n = l.prune_instances(false)?.len();
            Ok(format!("Forgot {n} workspace{}", super::plural(n)))
        });
    }
    out
}

// ---------------------------------------------------------------- move, delete

/// What a workspace holds that is nowhere else.
#[derive(Clone, Default)]
struct Left {
    branch: String,
    changes: Vec<String>,
    /// Revisions to push; `None` when the server did not answer.
    unpushed: Option<i64>,
}

fn look(lore: &Lore) -> Found<Left> {
    let (info, files) = lore.status(true).map_err(|e| format!("{e:#}"))?;
    let branch = info.branch.clone();
    let changes = files
        .staged
        .iter()
        .chain(&files.unstaged)
        .map(|f| f.path.clone())
        .collect();
    let snap = LoreSnapshot {
        info: Arc::new(info),
        remote: Arc::new(RemoteInfo {
            status: lore.remote_status().ok(),
            ..Default::default()
        }),
        ..Default::default()
    };
    Ok(Left {
        branch,
        changes,
        unpushed: snap.ahead_behind().map(|a| a.0),
    })
}

enum What {
    Move { parent: String, name: String },
    Delete(Task<Found<Left>>),
}

/// Moves or deletes a workspace. Belongs to the application, because its own
/// tab has to close first.
pub struct Change {
    root: PathBuf,
    lore: Lore,
    what: What,
    /// The tab was told to close.
    closing: bool,
    running: Option<Task<Found<()>>>,
    failed: Option<String>,
}

impl Change {
    fn moving(root: PathBuf, lore: Lore) -> Self {
        let part = |p: Option<&Path>| p.map(|p| p.display().to_string()).unwrap_or_default();
        Self {
            what: What::Move {
                parent: part(root.parent()),
                name: part(root.file_name().map(Path::new)),
            },
            root,
            lore,
            closing: false,
            running: None,
            failed: None,
        }
    }

    fn deleting(ctx: &Context, root: PathBuf, lore: Lore) -> Self {
        let there = lore.at(&root);
        Self {
            what: What::Delete(Task::spawn(ctx, move || look(&there))),
            root,
            lore,
            closing: false,
            running: None,
            failed: None,
        }
    }

    fn target(&self) -> Option<PathBuf> {
        match &self.what {
            What::Move { parent, name } => Some(Path::new(parent.trim()).join(name.trim())),
            What::Delete(_) => None,
        }
    }

    fn body(&mut self, ui: &mut Ui, ctl: &mut Ctl) {
        if self.closing || self.running.is_some() {
            ctl.show_ok = false;
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Working. This cannot be interrupted.");
            });
            return;
        }
        if let Some(e) = &self.failed {
            error(ui, e.clone());
            ctl.show_ok = false;
            ctl.cancel_label = "Close";
            return;
        }
        ui.label(RichText::new(self.root.display().to_string()).monospace());
        let to = self.target();
        match &mut self.what {
            What::Move { parent, name } => {
                egui::Grid::new("lore-move-workspace")
                    .num_columns(2)
                    .spacing([12.0, 6.0])
                    .show(ui, |ui| {
                        ui.label("New parent folder:");
                        ui.vertical(|ui| {
                            ui.set_width(380.0);
                            folder_picker(ui, parent, "Move the workspace into folder");
                        });
                        ui.end_row();
                        ui.label("Folder name:");
                        let r = ui.add(egui::TextEdit::singleline(name).desired_width(380.0));
                        ctl.focus(&r);
                        ui.end_row();
                    });
                let Some(to) = to else { return };
                let bad = if name.trim().is_empty() {
                    Some("Enter a folder name.".to_string())
                } else if let Err(e) = check_folder_name(name.trim()) {
                    Some(e)
                } else if !Path::new(parent.trim()).is_dir() {
                    Some("The parent folder does not exist.".into())
                } else if to.starts_with(&self.root) && to != self.root {
                    Some("Choose a folder outside this workspace.".into())
                } else {
                    (to != self.root && to.exists())
                        .then(|| format!("{} already exists.", to.display()))
                };
                if let Some(e) = bad {
                    error(ui, e);
                    ctl.invalid();
                } else if to == self.root {
                    ctl.invalid();
                } else {
                    hint(
                        ui,
                        "Its tab closes first. Close programs that use the folder.",
                    );
                }
            }
            What::Delete(left) => {
                ctl.danger = true;
                ctl.enter_ok = false;
                ui.label("The folder is deleted with everything in it, ignored files too.");
                match left.poll() {
                    None => {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label("Looking for work that is only here…");
                        });
                        ctl.invalid();
                    }
                    Some(Err(e)) => {
                        warning(ui, format!("Cannot tell what is only here: {e}"));
                    }
                    Some(Ok(l)) => show_left(ui, l),
                }
                warning(ui, "This cannot be undone.");
            }
        }
    }

    fn start(&mut self, ctx: &Context) {
        let (root, lore, to) = (self.root.clone(), self.lore.clone(), self.target());
        self.running = Some(Task::spawn(ctx, move || {
            // The tab has closed: its lore processes end now.
            if !gk_lore::client::wait_idle(&root, Duration::from_secs(30)) {
                return Err("GitKwaken still runs a Lore command there. Try again later.".into());
            }
            match to {
                Some(to) => lore.move_instance(&root, &to),
                None => lore.delete_instance(&root),
            }
            .map_err(|e| format!("{e:#}"))
        }));
    }
}

fn show_left(ui: &mut Ui, l: &Left) {
    if l.changes.is_empty() {
        ui.label("It has no uncommitted changes.");
    } else {
        let n = l.changes.len();
        warning(
            ui,
            format!("{n} uncommitted file{} would be lost:", super::plural(n)),
        );
        super::dialogs::file_list(ui, l.changes.iter().cloned());
    }
    match l.unpushed {
        Some(0) => {
            ui.label("Its revisions are all on the server.");
        }
        Some(n) => {
            let n = n as usize;
            warning(
                ui,
                format!(
                    "{n} revision{} of branch {} not pushed. They stay in the shared store, for \
                     the other workspaces on this computer.",
                    if n == 1 { " is" } else { "s are" },
                    l.branch
                ),
            );
        }
        None => {
            ui.label("The server does not answer: some revisions may not be pushed yet.");
        }
    }
}

impl AppDialog for Change {
    fn show(&mut self, ctx: &Context, shared: &mut Shared) -> bool {
        if std::mem::take(&mut self.closing) {
            self.start(ctx);
        }
        if let Some(r) = self.running.as_mut().and_then(Task::take) {
            self.running = None;
            match r {
                Ok(()) => {
                    if let Some(to) = self.target() {
                        shared.actions.push(Action::OpenRepo(to));
                    }
                    return false;
                }
                Err(e) => self.failed = Some(e),
            }
        }
        let (title, ok) = match self.what {
            What::Move { .. } => ("Move workspace", "Move"),
            What::Delete(_) => ("Delete workspace", "Delete workspace"),
        };
        let (out, ()) = modal(ctx, "lore-workspace", title, 560.0, ok, |ui, ctl| {
            self.body(ui, ctl)
        });
        match out {
            Outcome::None => true,
            // The task ends by itself; its result must not get lost.
            Outcome::Cancel => self.running.is_some(),
            Outcome::Ok => {
                shared.actions.push(Action::CloseTabAt(self.root.clone()));
                self.closing = true;
                ctx.request_repaint();
                true
            }
        }
    }
}

/// Whether a workspace can be made from this copy at all.
pub fn possible(repo: &LoreRepo) -> bool {
    repo.store != Store::Own
}

/// For UI tests: a dialog with the answer of lore already there.
#[cfg(test)]
pub fn planned(root: &Path, plan: Found<CopyPlan>) -> NewWorkspace {
    let mut n = NewWorkspace::new(root);
    n.plan = Some(Preflight {
        target: n.target(),
        since: Instant::now(),
        task: None,
        answer: Some(plan),
    });
    n
}

/// For UI tests: the question before deleting.
#[cfg(test)]
pub fn delete_question(root: &Path, changes: &[&str], unpushed: Option<i64>) -> Change {
    let left = Left {
        branch: "main".into(),
        changes: changes.iter().map(|c| c.to_string()).collect(),
        unpushed,
    };
    let ctx = Context::default();
    Change {
        what: What::Delete(Task::spawn(&ctx, move || Ok(left))),
        root: root.into(),
        lore: Lore::new(root, gk_cli::CommandLog::default()),
        closing: false,
        running: None,
        failed: None,
    }
}
