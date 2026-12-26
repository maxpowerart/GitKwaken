//! Application dialogs: clone, init, bookmark, about.

use super::AppDialog;
use super::common::*;
use crate::app::{Action, Shared};
use crate::lore::folders::Picker;
use crate::lore::keep::KeepClone;
use crate::lore::signin::{SignIn, Step};
use egui::{Context, RichText};
use gk_cli::{CancelToken, Line};
use parking_lot::Mutex;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

fn default_parent(shared: &Shared) -> String {
    shared
        .settings
        .recent_repos
        .first()
        // A repository opened from a relative command-line path is stored
        // relative: its parent may be "" (seen with `gitkwaken repo`).
        .and_then(|p| std::path::absolute(p).ok())
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .filter(|p| !p.as_os_str().is_empty())
        .or_else(|| {
            std::env::var_os("USERPROFILE")
                .or_else(|| std::env::var_os("HOME"))
                .map(PathBuf::from)
        })
        .map(|p| p.display().to_string())
        .unwrap_or_default()
}

pub(crate) fn folder_picker(ui: &mut egui::Ui, value: &mut String, title: &str) {
    ui.horizontal(|ui| {
        ui.add(egui::TextEdit::singleline(value).desired_width(ui.available_width() - 90.0));
        if ui.button("Browse…").clicked() {
            let mut d = rfd::FileDialog::new().set_title(title);
            if Path::new(value.as_str()).is_dir() {
                d = d.set_directory(value.as_str());
            }
            if let Some(p) = d.pick_folder() {
                *value = p.display().to_string();
            }
        }
    });
}

/// A single folder name: no separators, not "." or "..".
pub fn check_folder_name(name: &str) -> Result<(), String> {
    if name == "." || name == ".." {
        return Err(format!("\"{name}\" is not a valid folder name."));
    }
    if name.contains(['/', '\\']) {
        return Err("The folder name cannot contain '/' or '\\'.".into());
    }
    Ok(())
}

fn dir_is_empty(p: &Path) -> bool {
    std::fs::read_dir(p)
        .map(|mut d| d.next().is_none())
        .unwrap_or(false)
}

// ---------------------------------------------------------------- clone

/// What a Lore clone was asked to do, to do it again after a login.
#[derive(Clone)]
struct LoreClone {
    url: String,
    dest: PathBuf,
    options: gk_lore::CloneOptions,
}

struct LoreRetry {
    clone: LoreClone,
    /// The server refused it for want of a login.
    refused: Arc<AtomicBool>,
    /// The user was asked to log in.
    asked: bool,
}

impl LoreClone {
    /// `again` = after a login: a server that still refuses gets reported.
    fn start(self, ctx: &Context, log: gk_cli::CommandLog, again: bool) -> CloneJob {
        let created = !self.dest.exists();
        let parent = self.dest.parent().unwrap_or(&self.dest);
        let lore = gk_lore::Lore::new(parent, log);
        let cancel = CancelToken::new();
        let lines: Arc<Mutex<Vec<String>>> = Arc::default();
        let refused = Arc::new(AtomicBool::new(false));
        let (c2, l2, r2, ctx2, me) = (
            cancel.clone(),
            lines.clone(),
            refused.clone(),
            ctx.clone(),
            self.clone(),
        );
        let task = Task::spawn(ctx, move || {
            let mut progress = gk_lore::event::Progress::default();
            lore.clone_repo(&me.url, &me.dest, &me.options, &c2, &mut |e| {
                if let Some(t) = progress.text(e, std::time::Instant::now()) {
                    // Only the latest progress line is of interest.
                    *l2.lock() = vec![t];
                    ctx2.request_repaint();
                }
            })
            .map_err(|e| {
                let login = e
                    .downcast_ref::<gk_lore::LoreError>()
                    .is_some_and(gk_lore::LoreError::not_authenticated);
                r2.store(login, Ordering::SeqCst);
                format!("{e:#}")
            })
        });
        CloneJob {
            url: self.url.clone(),
            dest: self.dest.clone(),
            created,
            cancel,
            lines,
            task,
            lore: Some(LoreRetry {
                clone: self,
                refused,
                asked: again,
            }),
            error: None,
            finished: false,
        }
    }
}

/// The login a clone waits for.
pub struct CloneLogin {
    signin: SignIn,
    clone: LoreClone,
}

impl AppDialog for CloneLogin {
    fn show(&mut self, ctx: &Context, shared: &mut Shared) -> bool {
        match self.signin.show(ctx) {
            Step::Open => true,
            Step::Cancelled => false,
            Step::Done(_) => {
                let job = self.clone.clone().start(ctx, shared.log.clone(), true);
                shared.actions.push(Action::StartClone(Box::new(job)));
                false
            }
        }
    }
}

/// A clone running in the background (not a modal): the app shows its
/// progress in a floating panel, the user keeps working, and the new
/// repository opens as a tab when it finishes.
pub struct CloneJob {
    pub url: String,
    pub dest: PathBuf,
    /// The destination folder did not exist before this run.
    created: bool,
    cancel: CancelToken,
    lines: Arc<Mutex<Vec<String>>>,
    task: Task<Result<(), String>>,
    /// lore keeps a clone it could not finish; git removes it, unless killed.
    lore: Option<LoreRetry>,
    /// Final error (or "cancelled"), once failed.
    pub error: Option<String>,
    finished: bool,
}

impl CloneJob {
    /// Picks up the outcome once: `Some(Ok(dest))` on success, `Some(Err(e))` on failure.
    pub fn poll(&mut self) -> Option<Result<PathBuf, String>> {
        if self.finished {
            return None;
        }
        let r = self.task.take()?;
        self.finished = true;
        Some(match r {
            Ok(()) => Ok(self.dest.clone()),
            Err(e) => {
                let cancelled = self.cancel.is_cancelled();
                if (cancelled || self.lore.is_some()) && self.created && self.dest.is_dir() {
                    let _ = std::fs::remove_dir_all(&self.dest);
                }
                let e = if cancelled {
                    "Clone cancelled.".to_string()
                } else {
                    e
                };
                self.error = Some(e.clone());
                Err(e)
            }
        })
    }

    /// Failed for want of a login the user was not asked for yet.
    pub fn wants_login(&self) -> bool {
        self.login_refused() && self.lore.as_ref().is_some_and(|l| !l.asked)
    }

    /// Failed for want of a login.
    pub fn login_refused(&self) -> bool {
        self.finished
            && self
                .lore
                .as_ref()
                .is_some_and(|l| l.refused.load(Ordering::SeqCst))
    }

    pub fn ask_login_again(&mut self) {
        if let Some(l) = &mut self.lore {
            l.asked = false;
        }
    }

    /// The dialog for [`CloneJob::wants_login`], once.
    pub fn login_dialog(&mut self, log: &gk_cli::CommandLog) -> Option<CloneLogin> {
        let l = self.lore.as_mut()?;
        l.asked = true;
        let what = format!("Cloning {}", l.clone.dest.file_name()?.to_string_lossy());
        Some(CloneLogin {
            signin: SignIn::new(&l.clone.url, Some(what), log.clone()),
            clone: l.clone.clone(),
        })
    }

    pub fn running(&self) -> bool {
        !self.finished
    }

    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    /// The latest progress line.
    pub fn last_line(&self) -> String {
        self.lines.lock().last().cloned().unwrap_or_default()
    }

    /// The whole (bounded) output, for the details of a failure.
    pub fn output(&self) -> String {
        self.lines.lock().join("\n")
    }

    /// Folder name of the destination.
    pub fn name(&self) -> String {
        self.dest
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.dest.display().to_string())
    }
}

/// Initial cone directories of a sparse clone: one per line or separated by spaces.
pub fn parse_sparse_dirs(text: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for d in text.split_whitespace() {
        let d = d.trim_matches('/').replace('\\', "/");
        if d.is_empty() {
            continue;
        }
        if d.starts_with('-') {
            return Err(format!("\"{d}\": a directory cannot start with '-'."));
        }
        if d.split('/').any(|c| c == ".." || c == ".") {
            return Err(format!("\"{d}\": use plain repository-relative paths."));
        }
        if d.contains(['*', '?', '[', '!']) {
            return Err(format!(
                "\"{d}\": cone mode takes directories, not patterns."
            ));
        }
        if !out.contains(&d) {
            out.push(d);
        }
    }
    Ok(out)
}

/// Options only a Lore clone has.
#[derive(Default)]
struct LoreChoices {
    some_folders: bool,
    /// Only some files and what they need, instead.
    keep: KeepClone,
    /// The folders of a URL and branch.
    picker: Option<((String, String), Picker)>,
    signin: Option<SignIn>,
    shared_store: bool,
    /// Whether the volume of a parent folder can share data between files.
    volume: Option<(String, Option<bool>)>,
}

impl LoreChoices {
    fn view(&self) -> gk_lore::View {
        if let Some(v) = self.keep.view() {
            return v;
        }
        match &self.picker {
            Some((_, p)) if self.some_folders => gk_lore::View::Folders(p.folders.clone()),
            _ => gk_lore::View::All,
        }
    }

    /// The login the list of folders waits for; false when there is none.
    fn login(&mut self, ctx: &Context) -> bool {
        let Some(s) = &mut self.signin else {
            return false;
        };
        match s.show(ctx) {
            Step::Open => return true,
            Step::Cancelled => (self.some_folders, self.keep.on) = (false, false),
            // Asks the server again.
            Step::Done(_) => {}
        }
        self.picker = None;
        self.signin = None;
        false
    }

    fn show(
        &mut self,
        ui: &mut egui::Ui,
        ctl: &mut Ctl,
        source: (String, String),
        parent: &str,
        log: &gk_cli::CommandLog,
    ) {
        if !self.keep.on {
            ui.checkbox(&mut self.some_folders, "Only some folders")
                .on_hover_text(
                    "The rest stays in the repository. You can change the choice later.",
                );
        }
        if !self.some_folders {
            self.keep.show(ui, ctl, &source, log);
            if self.keep.picker.take_wants_login() {
                let what = Some("Reading the files".to_string());
                self.signin = Some(SignIn::new(&source.0, what, log.clone()));
            }
        }
        if self.some_folders {
            let known = gk_lore::repo::url_name(&source.0).is_some();
            if self.picker.as_ref().is_some_and(|(s, _)| *s != source) {
                // Not while the address is being typed.
                if ui.button("List the folders").clicked() {
                    self.picker = None;
                }
                ctl.invalid();
            }
            if self.picker.is_none() && known {
                let p = Picker::remote(ui.ctx(), &source.0, &source.1, log.clone());
                self.picker = Some((source.clone(), p));
            }
            match &mut self.picker {
                Some((s, p)) if *s == source => {
                    p.show(ui);
                    if p.wants_login() {
                        let what = Some("Reading the folders".to_string());
                        self.signin = Some(SignIn::new(&source.0, what, log.clone()));
                    }
                    if !p.ready() {
                        ctl.invalid();
                    } else if !p.any() {
                        hint(ui, "Choose at least one folder.");
                        ctl.invalid();
                    }
                }
                Some(_) => {}
                None => ctl.invalid(),
            }
        }
        ui.checkbox(
            &mut self.shared_store,
            "Share downloaded data with other clones (shared store)",
        );
        if self.volume.as_ref().is_none_or(|(p, _)| p != parent) {
            let shares = gk_lore::volume::shares_blocks(Path::new(parent));
            self.volume = Some((parent.to_string(), shares));
        }
        let shares = self.volume.as_ref().and_then(|v| v.1);
        hint(
            ui,
            if shares == Some(true) {
                "Recommended here: this volume can share data between files, so more workspaces \
                 of this repository take seconds and almost no space."
            } else {
                "Clones of the same server download everything once, and one can become the \
                 source of more workspaces."
            },
        );
        if self.shared_store {
            hint(
                ui,
                "Push first what you committed in another clone on this store: a new clone moves \
                 the branch they share back to the server's revision.",
            );
        }
    }
}

pub struct CloneRepo {
    url: String,
    parent: Option<String>,
    name: String,
    /// Folder name typed by the user (stops deriving it from the URL).
    name_edited: bool,
    shallow: bool,
    depth: u32,
    partial: bool,
    sparse: bool,
    sparse_dirs: String,
    submodules: bool,
    branch: String,
    /// Lore: the name revisions are committed with.
    identity: String,
    lore: LoreChoices,
    /// Whether there is a lore program, as of so many copies installed.
    lore_found: Option<(u64, bool)>,
}

impl CloneRepo {
    pub fn new() -> Self {
        Self {
            url: String::new(),
            parent: None,
            name: String::new(),
            name_edited: false,
            shallow: false,
            depth: 1,
            partial: false,
            sparse: false,
            sparse_dirs: String::new(),
            submodules: true,
            branch: String::new(),
            identity: String::new(),
            lore: LoreChoices::default(),
            lore_found: None,
        }
    }

    fn start_lore(&self, ctx: &Context, shared: &Shared) -> CloneJob {
        let some = |s: &str| Some(s.trim().to_string()).filter(|s| !s.is_empty());
        let parent = PathBuf::from(self.parent.clone().unwrap_or_default().trim());
        LoreClone {
            url: self.url.trim().to_string(),
            dest: parent.join(self.name.trim()),
            options: gk_lore::CloneOptions {
                branch: some(&self.branch),
                identity: some(&self.identity),
                view: self.lore.view(),
                shared_store: self.lore.shared_store,
            },
        }
        .start(ctx, shared.log.clone(), false)
    }

    fn start(&self, ctx: &Context, shared: &Shared) -> CloneJob {
        let parent = PathBuf::from(self.parent.clone().unwrap_or_default().trim());
        let dest = parent.join(self.name.trim());
        // Checked before git starts: only a folder this run created may be deleted.
        let created = !dest.exists();
        let mut args: Vec<String> = vec!["clone".into(), "--progress".into()];
        if self.shallow {
            args.push(format!("--depth={}", self.depth.max(1)));
        }
        if self.partial {
            args.push("--filter=blob:none".into());
        }
        if self.sparse {
            args.push("--sparse".into());
        }
        if self.submodules {
            args.push("--recurse-submodules".into());
        }
        if !self.branch.trim().is_empty() {
            args.push("--branch".into());
            args.push(self.branch.trim().into());
        }
        args.push("--".into());
        args.push(self.url.trim().into());
        args.push(dest.display().to_string());
        let cone = if self.sparse {
            parse_sparse_dirs(&self.sparse_dirs).unwrap_or_default()
        } else {
            Vec::new()
        };
        let mut git = gk_cli::Git::new(&parent, shared.log.clone());
        for (k, v) in askpass_env() {
            git = git.env(k, v);
        }
        let cancel = CancelToken::new();
        let lines: Arc<Mutex<Vec<String>>> = Arc::default();
        let (c2, l2, ctx2) = (cancel.clone(), lines.clone(), ctx.clone());
        let dest2 = dest.clone();
        let task = Task::spawn(ctx, move || {
            let a: Vec<&str> = args.iter().map(String::as_str).collect();
            let on_line = |l: Line| {
                let (Line::Stdout(s) | Line::Stderr(s)) = l;
                let mut v = l2.lock();
                // Progress lines ("Receiving objects:  42% ...") replace their predecessor.
                let key = |t: &str| t.split_once(':').map(|(k, _)| k.to_string());
                if let (Some(last), Some(k)) = (v.last(), key(&s))
                    && key(last).as_ref() == Some(&k)
                    && s.contains('%')
                {
                    v.pop();
                }
                v.push(s);
                if v.len() > 500 {
                    v.remove(0);
                }
                ctx2.request_repaint();
            };
            match git.run_streaming(&a, None, &c2, on_line) {
                Ok(o) => o.check().map(|_| ()).map_err(|e| format!("{e:#}"))?,
                Err(e) => return Err(format!("{e:#}")),
            }
            if !cone.is_empty() {
                l2.lock()
                    .push(format!("sparse-checkout set {}", cone.join(" ")));
                ctx2.request_repaint();
                let mut a = vec!["sparse-checkout", "set", "--"];
                a.extend(cone.iter().map(String::as_str));
                git.with_cwd(&dest2).run(&a).map_err(|e| {
                    format!("The clone finished, but setting the sparse directories failed: {e:#}")
                })?;
            }
            Ok(())
        });
        CloneJob {
            url: self.url.trim().to_string(),
            dest,
            created,
            cancel,
            lines,
            task,
            lore: None,
            error: None,
            finished: false,
        }
    }
}

impl AppDialog for CloneRepo {
    fn show(&mut self, ctx: &Context, shared: &mut Shared) -> bool {
        if self.lore.login(ctx) {
            return true;
        }
        let mut parent = self.parent.take().unwrap_or_else(|| default_parent(shared));
        let lore = gk_lore::is_lore_url(&self.url);
        let (out, ()) = modal(
            ctx,
            "clone",
            "Clone repository",
            600.0,
            "Clone",
            |ui, ctl| {
                egui::Grid::new("clone-grid")
                    .num_columns(2)
                    .spacing([12.0, 6.0])
                    .show(ui, |ui| {
                        ui.label("Source URL / path:");
                        let r = ui.add(
                            egui::TextEdit::singleline(&mut self.url)
                                .desired_width(420.0)
                                .hint_text(
                                    "https://github.com/user/repo.git or lore://host:port/name",
                                ),
                        );
                        ctl.focus(&r);
                        if r.changed() && !self.name_edited {
                            self.name = folder_from_url(&self.url);
                        }
                        ui.end_row();
                        ui.label("Parent folder:");
                        ui.vertical(|ui| {
                            ui.set_width(420.0);
                            folder_picker(ui, &mut parent, "Clone into folder");
                        });
                        ui.end_row();
                        ui.label("Folder name:");
                        if ui
                            .add(egui::TextEdit::singleline(&mut self.name).desired_width(420.0))
                            .changed()
                        {
                            self.name_edited = !self.name.is_empty();
                        }
                        ui.end_row();
                        ui.label("Branch:");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.branch)
                                .desired_width(200.0)
                                .hint_text("default"),
                        );
                        ui.end_row();
                        if lore {
                            ui.label("Commit as:");
                            ui.add(
                                egui::TextEdit::singleline(&mut self.identity)
                                    .desired_width(420.0)
                                    .hint_text("name <mail>, for a server without login"),
                            );
                            ui.end_row();
                        }
                    });
                if lore {
                    let tool = crate::lore::tool::installer();
                    let n = tool.installed();
                    if self.lore_found.is_none_or(|(seen, _)| seen != n) {
                        self.lore_found = Some((n, gk_lore::tool::find().is_some()));
                    }
                    if !self.lore_found.is_some_and(|f| f.1) {
                        warning(ui, gk_lore::tool::Missing.to_string());
                        tool.show(ui, shared.log);
                        ctl.invalid();
                    } else {
                        let source = (self.url.trim().to_string(), self.branch.trim().to_string());
                        self.lore.show(ui, ctl, source, parent.trim(), shared.log);
                    }
                } else {
                    egui::CollapsingHeader::new("Advanced options")
                        .default_open(self.shallow || self.partial || self.sparse)
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.checkbox(&mut self.shallow, "Shallow clone, depth");
                                ui.add_enabled(
                                    self.shallow,
                                    egui::DragValue::new(&mut self.depth).range(1..=100_000),
                                );
                            });
                            ui.checkbox(
                                &mut self.partial,
                                "Partial clone (download file contents on demand: --filter=blob:none)",
                            );
                            ui.checkbox(
                                &mut self.sparse,
                                "Sparse checkout (cone): check out only the top-level files and these folders",
                            );
                            if self.sparse {
                                ui.horizontal(|ui| {
                                    ui.add_space(22.0);
                                    ui.add(
                                        egui::TextEdit::singleline(&mut self.sparse_dirs)
                                            .desired_width(400.0)
                                            .hint_text("folders, e.g. src docs (optional)"),
                                    );
                                });
                            }
                            ui.checkbox(&mut self.submodules, "Recurse submodules");
                        });
                }
                let dest = Path::new(parent.trim()).join(self.name.trim());
                if self.url.trim().is_empty() || self.name.trim().is_empty() {
                    ctl.invalid();
                } else if lore && gk_lore::repo::url_name(&self.url).is_none() {
                    error(ui, "The URL needs a repository name: lore://host:port/name");
                    ctl.invalid();
                } else if let Err(e) = check_folder_name(self.name.trim()) {
                    error(ui, e);
                    ctl.invalid();
                } else if self.url.trim().starts_with('-') {
                    error(ui, "The URL cannot start with '-'.");
                    ctl.invalid();
                } else if !Path::new(parent.trim()).is_dir() {
                    error(ui, "The parent folder does not exist.");
                    ctl.invalid();
                } else if dest.exists() && !(dest.is_dir() && dir_is_empty(&dest)) {
                    error(
                        ui,
                        format!("{} already exists and is not empty.", dest.display()),
                    );
                    ctl.invalid();
                } else if let Some(e) = (self.sparse && !lore)
                    .then(|| parse_sparse_dirs(&self.sparse_dirs).err())
                    .flatten()
                {
                    error(ui, e);
                    ctl.invalid();
                } else {
                    hint(
                        ui,
                        format!(
                            "Clone into {} — runs in the background; the repository opens when done.",
                            dest.display()
                        ),
                    );
                }
            },
        );
        self.parent = Some(parent);
        match out {
            Outcome::None => true,
            Outcome::Cancel => false,
            Outcome::Ok => {
                let job = if lore {
                    self.start_lore(ctx, shared)
                } else {
                    self.start(ctx, shared)
                };
                shared.actions.push(Action::StartClone(Box::new(job)));
                false
            }
        }
    }
}

#[cfg(test)]
mod clone_tests {
    use super::*;

    #[test]
    fn sparse_dirs_are_validated() {
        assert_eq!(
            parse_sparse_dirs(" src\n docs/ src\\ui ").unwrap(),
            vec!["src", "docs", "src/ui"]
        );
        assert!(parse_sparse_dirs("").unwrap().is_empty());
        assert!(parse_sparse_dirs("-x").is_err());
        assert!(parse_sparse_dirs("a/../b").is_err());
        assert!(parse_sparse_dirs("*.rs").is_err());
    }
}

// ---------------------------------------------------------------- init

#[derive(Default)]
pub struct InitRepo {
    path: String,
    task: Option<Task<Result<PathBuf, String>>>,
    error: Option<String>,
}

impl AppDialog for InitRepo {
    fn show(&mut self, ctx: &Context, shared: &mut Shared) -> bool {
        if let Some(t) = &mut self.task {
            match t.take() {
                Some(Ok(p)) => {
                    shared.actions.push(Action::OpenRepo(p));
                    return false;
                }
                Some(Err(e)) => {
                    self.error = Some(e);
                    self.task = None;
                }
                None => {}
            }
        }
        let busy = self.task.is_some();
        let (out, ()) = modal(
            ctx,
            "init",
            "Create new repository",
            540.0,
            "Create",
            |ui, ctl| {
                ui.label("Folder (created if missing):");
                folder_picker(ui, &mut self.path, "Create repository in");
                let p = Path::new(self.path.trim());
                if self.path.trim().is_empty() {
                    ctl.invalid();
                } else if p.join(".lore").is_dir() && !p.join(".git").exists() {
                    warning(
                        ui,
                        "This folder already is a Lore working copy: a git repository will be \
                         created next to it.",
                    );
                } else if p.join(".git").exists() {
                    warning(
                        ui,
                        "This folder already is a git repository; it will just be opened.",
                    );
                } else if p.is_dir() && !dir_is_empty(p) {
                    hint(
                        ui,
                        "The folder is not empty: existing files stay untracked.",
                    );
                }
                if let Some(e) = &self.error {
                    error(ui, e.clone());
                }
                if busy {
                    ui.spinner();
                    ctl.invalid();
                }
            },
        );
        match out {
            Outcome::None => true,
            Outcome::Cancel => busy,
            Outcome::Ok => {
                let path = PathBuf::from(self.path.trim());
                if path.join(".git").exists() {
                    shared.actions.push(Action::OpenRepo(path));
                    return false;
                }
                let log = shared.log.clone();
                self.error = None;
                self.task = Some(Task::spawn(ctx, move || {
                    gk_core::init(&path, log)
                        .map(|_| path)
                        .map_err(|e| format!("{e:#}"))
                }));
                true
            }
        }
    }
}

// ---------------------------------------------------------------- bookmark

pub struct Bookmark {
    path: PathBuf,
    name: String,
    group: String,
    new_group: String,
}

impl Bookmark {
    pub fn new(path: PathBuf) -> Self {
        let name = crate::util::repo_name(&path);
        Self {
            path,
            name,
            group: String::new(),
            new_group: String::new(),
        }
    }
}

const NEW_GROUP: &str = "\u{1}new";

impl AppDialog for Bookmark {
    fn show(&mut self, ctx: &Context, shared: &mut Shared) -> bool {
        let exists = shared.settings.find_bookmark(&self.path).is_some();
        let groups = shared.settings.groups.clone();
        let (out, ()) = modal(ctx, "bookmark", "Add bookmark", 480.0, "Add", |ui, ctl| {
            hint(ui, self.path.display().to_string());
            egui::Grid::new("bookmark-grid")
                .num_columns(2)
                .spacing([12.0, 6.0])
                .show(ui, |ui| {
                    ui.label("Name:");
                    let r = ui.add(egui::TextEdit::singleline(&mut self.name).desired_width(300.0));
                    ctl.focus(&r);
                    ui.end_row();
                    ui.label("Group:");
                    let shown = match self.group.as_str() {
                        "" => "(none)",
                        NEW_GROUP => "New group…",
                        g => g,
                    };
                    egui::ComboBox::from_id_salt("bookmark-group")
                        .width(300.0)
                        .selected_text(shown)
                        .show_ui(ui, |ui| {
                            ui.selectable_value(&mut self.group, String::new(), "(none)");
                            for g in &groups {
                                ui.selectable_value(&mut self.group, g.clone(), g);
                            }
                            ui.selectable_value(
                                &mut self.group,
                                NEW_GROUP.to_string(),
                                "New group…",
                            );
                        });
                    ui.end_row();
                    if self.group == NEW_GROUP {
                        ui.label("New group:");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.new_group).desired_width(300.0),
                        );
                        ui.end_row();
                    }
                });
            if exists {
                error(ui, "This repository is already bookmarked.");
                ctl.invalid();
            }
            if self.group == NEW_GROUP && self.new_group.trim().is_empty() {
                ctl.invalid();
            }
        });
        finish(out, || {
            let group = match self.group.as_str() {
                "" => None,
                NEW_GROUP => Some(self.new_group.trim().to_string()),
                g => Some(g.to_string()),
            };
            shared
                .settings
                .add_bookmark(self.name.trim(), self.path.clone(), group);
        })
    }
}

// ---------------------------------------------------------------- about

#[derive(Default)]
pub struct About {
    git: Option<Task<String>>,
    git_text: String,
}

impl AppDialog for About {
    fn show(&mut self, ctx: &Context, shared: &mut Shared) -> bool {
        let log = shared.log.clone();
        let task = self.git.get_or_insert_with(|| {
            Task::spawn(ctx, move || {
                let git = gk_cli::Git::new(std::env::temp_dir(), log);
                let exe = git.exe().display().to_string();
                match git.version() {
                    Ok((a, b, c)) => {
                        let old = (a, b) < gk_cli::MIN_VERSION;
                        let note = if old {
                            format!(
                                "  (GitKwaken needs {}.{}+)",
                                gk_cli::MIN_VERSION.0,
                                gk_cli::MIN_VERSION.1
                            )
                        } else {
                            String::new()
                        };
                        format!("{a}.{b}.{c}{note}\n{exe}")
                    }
                    Err(e) => format!("not found: {e:#}\n{exe}"),
                }
            })
        });
        if let Some(t) = task.take() {
            self.git_text = t;
        }
        let (out, ()) = modal(ctx, "about", "About GitKwaken", 520.0, "OK", |ui, ctl| {
            ctl.show_ok = false;
            ctl.cancel_label = "Close";
            ui.label(
                RichText::new(format!("GitKwaken {}", env!("CARGO_PKG_VERSION")))
                    .strong()
                    .size(18.0),
            );
            ui.label("A fast git client.");
            ui.add_space(6.0);
            egui::Grid::new("about-grid")
                .num_columns(2)
                .spacing([12.0, 4.0])
                .show(ui, |ui| {
                    ui.label("Renderer:");
                    ui.add(egui::Label::new(gk_dx11::backend_info()).wrap());
                    ui.end_row();
                    ui.label("Git:");
                    if self.git_text.is_empty() {
                        ui.spinner();
                    } else {
                        ui.add(egui::Label::new(&self.git_text).wrap());
                    }
                    ui.end_row();
                    ui.label("Settings:");
                    ui.add(
                        egui::Label::new(gk_settings::Settings::path().display().to_string())
                            .wrap(),
                    );
                    ui.end_row();
                });
        });
        // About has no OK button: Enter closes too.
        out == Outcome::None && !ctx.input(|i| i.key_pressed(egui::Key::Enter))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folder_names() {
        assert!(check_folder_name("repo").is_ok());
        assert!(check_folder_name("my.repo").is_ok());
        for bad in [".", "..", "a/b", r"a\b", "../x"] {
            assert!(check_folder_name(bad).is_err(), "{bad}");
        }
    }
}
