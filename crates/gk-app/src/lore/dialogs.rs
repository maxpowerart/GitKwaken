//! Dialogs of a Lore tab, and the operations they start.

use super::LoreTab;
use super::branches::{self, Archive, Reset};
use super::folders::FoldersDialog;
use super::keep::KeepDialog;
use super::signin::{SignIn, Step};
use super::workspaces::{self, NewWorkspace, Workspaces};
use crate::dialogs::common::{Outcome, check_branch_name, error, hint, modal, warning};
use egui::{Context, RichText, Ui};
use gk_core::MessageKind;
use gk_lore::{LoreSession, LoreSnapshot, Refresh};

pub enum LoreDialog {
    Discard {
        tracked: Vec<String>,
        untracked: Vec<String>,
    },
    NewBranch {
        name: String,
    },
    Merge {
        from: Option<String>,
        message: String,
    },
    AbortMerge,
    /// Syncing would drop the working revision from the branch.
    SyncOrphaned,
    /// Staged files with the lock of another user.
    CommitLocked(Vec<(String, String)>),
    /// Unlocking files that may belong to somebody else.
    Unlock(Vec<(String, String)>),
    Login(SignIn),
    Folders(FoldersDialog),
    /// Only some files and what they need.
    KeepFiles(KeepDialog),
    Archive(Archive),
    Reset(Reset),
    Protect {
        branch: String,
        on: bool,
    },
    Workspaces(Workspaces),
    NewWorkspace(NewWorkspace),
    /// Workspaces whose folders are gone.
    Forget(Vec<std::path::PathBuf>),
    /// Staging everything would delete many files.
    StageDeletions(Vec<String>),
    Revision(super::revision_ops::RevisionDialog),
    /// Downloading the lore version GitKwaken was tested with.
    Tool,
}

pub fn sync(s: &LoreSession) {
    s.run_op("Sync", Refresh::ALL, |l, c, e| {
        // Conflicts are told by the banner of the merge in progress.
        l.sync(c, e).map(|_| String::new())
    });
}

pub fn push(s: &LoreSession) {
    s.run_op("Push", Refresh::ALL, |l, c, e| {
        l.push(c, e).map(|_| String::new())
    });
}

pub fn switch(s: &LoreSession, branch: String) {
    s.run_op(
        format!("Switch to {branch}"),
        Refresh::ALL,
        move |l, c, e| l.switch_branch(&branch, c, e).map(|_| String::new()),
    );
}

pub fn verify(s: &LoreSession) {
    s.run_op("Verify repository", Refresh::default(), |l, c, e| {
        l.verify(c, e)
            .map(|_| "Verified: the data of this revision is complete.".to_string())
    });
}

pub fn free_space(s: &LoreSession) {
    s.run_op("Free up space", Refresh::default(), |l, c, e| {
        l.collect_garbage(c, e)
            .map(|_| "Removed data that is no longer needed from the local store.".to_string())
    });
}

pub fn lock(s: &LoreSession, paths: Vec<String>) {
    let label = format!("Lock {}", super::what(&paths));
    s.run_op(label, Refresh::REMOTE, move |l, c, e| {
        let mut taken = 0;
        l.lock(&paths, c, &mut |ev| {
            // Lore reports success for files that are locked already.
            if ev.is("lockFileAcquireBegin") {
                taken += ev.int("ignored");
            }
            e(ev);
        })?;
        Ok(match taken {
            0 => String::new(),
            _ => {
                "Some files were locked already, maybe by somebody else: see the Locks view.".into()
            }
        })
    });
}

pub fn unlock(s: &LoreSession, paths: Vec<String>) {
    let label = format!("Unlock {}", super::what(&paths));
    s.run_op(label, Refresh::REMOTE, move |l, c, e| {
        l.unlock(&paths, c, e).map(|_| String::new())
    });
}

/// Unlocks at once what is the user's own, asks about the rest.
pub fn ask_unlock(tab: &mut LoreTab, snap: &LoreSnapshot, paths: Vec<String>) {
    let r = &snap.remote;
    let foreign: Vec<(String, String)> = paths
        .iter()
        .filter_map(|p| {
            let l = r.lock_of(&snap.info.branch_id, p)?;
            (!r.is_mine(l)).then(|| (l.path.clone(), r.owner_name(l).to_string()))
        })
        .collect();
    if foreign.is_empty() {
        unlock(&tab.session, paths);
    } else {
        let mut all: Vec<(String, String)> = paths
            .iter()
            .filter_map(|p| {
                let l = r.lock_of(&snap.info.branch_id, p)?;
                // A file below a locked folder: the folder is what is locked.
                Some((l.path.clone(), r.owner_name(l).to_string()))
            })
            .collect();
        all.dedup();
        tab.dialog = Some(LoreDialog::Unlock(all));
    }
}

pub fn file_list(ui: &mut Ui, files: impl IntoIterator<Item = String>) {
    egui::ScrollArea::vertical()
        .max_height(160.0)
        .show(ui, |ui| {
            let mut left = 0;
            for (i, f) in files.into_iter().enumerate() {
                if i < 200 {
                    ui.label(RichText::new(f).monospace());
                } else {
                    left += 1;
                }
            }
            if left > 0 {
                ui.label(format!("and {left} more"));
            }
        });
}

impl LoreDialog {
    pub fn discard(tracked: Vec<String>, untracked: Vec<String>) -> Self {
        Self::Discard { tracked, untracked }
    }

    pub fn new_branch() -> Self {
        Self::NewBranch {
            name: String::new(),
        }
    }

    pub fn merge(from: Option<String>) -> Self {
        Self::Merge {
            from,
            message: String::new(),
        }
    }

    /// Returns false when it should close.
    pub fn show(&mut self, ctx: &Context, tab: &mut LoreTab, snap: &LoreSnapshot) -> bool {
        let s = &tab.session;
        let out = match self {
            LoreDialog::Discard { tracked, untracked } => {
                let (out, ()) = modal(
                    ctx,
                    "lore-discard",
                    "Discard changes",
                    480.0,
                    "Discard",
                    |ui, ctl| {
                        ctl.danger = true;
                        if !tracked.is_empty() {
                            ui.label("These files go back to the revision you are on:");
                            file_list(ui, tracked.iter().cloned());
                        }
                        if !untracked.is_empty() {
                            ui.label("These new files are deleted:");
                            file_list(ui, untracked.iter().cloned());
                        }
                        warning(ui, "This cannot be undone.");
                    },
                );
                if out == Outcome::Ok {
                    let (t, u) = (std::mem::take(tracked), std::mem::take(untracked));
                    let repo = s.repo().clone();
                    s.run_op("Discard", Refresh::FILES, move |l, c, e| {
                        l.discard(&t, c, e)?;
                        for f in &u {
                            std::fs::remove_file(repo.abs(f))
                                .map_err(|e| anyhow::anyhow!("cannot delete {f}: {e}"))?;
                        }
                        Ok(String::new())
                    });
                }
                out
            }
            LoreDialog::NewBranch { name } => {
                let (out, ()) = modal(
                    ctx,
                    "lore-new-branch",
                    "New branch",
                    420.0,
                    "Create",
                    |ui, ctl| {
                        ui.horizontal(|ui| {
                            ui.label("Name:");
                            let r = ui
                                .add(egui::TextEdit::singleline(name).desired_width(f32::INFINITY));
                            ctl.focus(&r);
                        });
                        let n = name.trim();
                        if n.is_empty() {
                            ctl.invalid();
                        } else if let Err(e) = check_branch_name(n) {
                            error(ui, e);
                            ctl.invalid();
                        } else if super::sidebar::all_branches(snap)
                            .iter()
                            .any(|b| b.name == n)
                        {
                            error(ui, format!("A branch named '{n}' already exists"));
                            ctl.invalid();
                        }
                        hint(
                            ui,
                            format!(
                                "Starts at {} #{}. Lore switches to a new branch at once; \
                                 your changes come along.",
                                snap.info.branch, snap.info.number
                            ),
                        );
                    },
                );
                if out == Outcome::Ok {
                    let n = name.trim().to_string();
                    s.run_op(
                        format!("Create branch {n}"),
                        Refresh::ALL,
                        move |l, c, e| l.create_branch(&n, c, e).map(|_| String::new()),
                    );
                }
                out
            }
            LoreDialog::Merge { from, message } => {
                let branches = super::sidebar::all_branches(snap);
                let current = &snap.info.branch;
                let (out, ()) = modal(ctx, "lore-merge", "Merge", 460.0, "Merge", |ui, ctl| {
                    egui::Grid::new("lore-merge-grid")
                        .num_columns(2)
                        .spacing([12.0, 6.0])
                        .show(ui, |ui| {
                            ui.label("Merge branch:");
                            egui::ComboBox::from_id_salt("lore-merge-from")
                                .width(300.0)
                                .selected_text(from.as_deref().unwrap_or("Choose a branch"))
                                .show_ui(ui, |ui| {
                                    for b in branches.iter().filter(|b| !b.current) {
                                        ui.selectable_value(from, Some(b.name.clone()), &b.name);
                                    }
                                });
                            ui.end_row();
                            ui.label("into:");
                            ui.label(RichText::new(current).strong());
                            ui.end_row();
                            ui.label("Message:");
                            let auto = from
                                .as_ref()
                                .map(|f| format!("Merge {f} into {current}"))
                                .unwrap_or_default();
                            ui.add(
                                egui::TextEdit::singleline(message)
                                    .hint_text(auto)
                                    .desired_width(300.0),
                            );
                            ui.end_row();
                        });
                    if from.is_none() {
                        ctl.invalid();
                    }
                    if !snap.files.is_clean() {
                        warning(ui, "You have uncommitted changes. Commit them first.");
                        ctl.invalid();
                    }
                    hint(
                        ui,
                        "Without conflicts Lore commits the merge at once. With conflicts \
                             the files wait for you in File Status.",
                    );
                });
                if out == Outcome::Ok
                    && let Some(f) = from.take()
                {
                    let m = match message.trim() {
                        "" => format!("Merge {f} into {current}"),
                        m => m.to_string(),
                    };
                    s.run_op(format!("Merge {f}"), Refresh::ALL, move |l, c, e| {
                        l.merge_branch(&f, &m, c, e).map(|_| String::new())
                    });
                }
                out
            }
            LoreDialog::AbortMerge => {
                let what = tab.ops.unfinished(snap);
                let title = format!("Abort {what}");
                let (out, ()) = modal(ctx, "lore-abort", &title, 420.0, &title, |ui, ctl| {
                    ctl.danger = true;
                    if !snap.info.merging() {
                        ctl.enter_ok = false;
                    }
                    ui.label(format!("Goes back to the state before the {what}."));
                    if !snap.info.merging() {
                        ui.label("What it changed in these files goes away:");
                        let f = &snap.files;
                        let part = f.staged.iter().chain(&f.unstaged).filter(|f| f.merged);
                        file_list(ui, part.map(|f| f.path.clone()));
                    }
                    warning(ui, "Conflicts you have resolved so far are lost.");
                });
                if out == Outcome::Ok {
                    s.run_op(title, Refresh::ALL, |l, c, e| {
                        l.abort_merge(c, e).map(|_| String::new())
                    });
                }
                out
            }
            LoreDialog::SyncOrphaned => {
                let (out, ()) = modal(
                    ctx,
                    "lore-sync-orphaned",
                    "Sync",
                    500.0,
                    "Sync anyway",
                    |ui, ctl| {
                        ctl.danger = true;
                        ctl.enter_ok = false;
                        ui.label(format!(
                            "The working copy is on revision #{}, but branch {} no longer leads \
                             to it. This happens when another clone that shares the same local \
                             store was made before you pushed.",
                            snap.info.number, snap.info.branch
                        ));
                        warning(
                            ui,
                            "Syncing moves you back to the branch, and revisions you have not \
                             pushed are no longer on any branch.",
                        );
                        ui.label(
                            "To keep them, create a branch here first (Branch), then push it.",
                        );
                        if let Some(h) = &snap.info.revision
                            && ui.button("Copy the revision's hash").clicked()
                        {
                            ui.ctx().copy_text(h.clone());
                        }
                    },
                );
                if out == Outcome::Ok {
                    sync(s);
                }
                out
            }
            LoreDialog::CommitLocked(files) => {
                let (out, ()) = modal(
                    ctx,
                    "lore-commit-locked",
                    "Files locked by others",
                    480.0,
                    "Commit anyway",
                    |ui, ctl| {
                        ctl.enter_ok = false;
                        ui.label("You are about to commit files that somebody else has locked:");
                        file_list(ui, files.iter().map(|(f, o)| format!("{f}   {o}")));
                        warning(
                            ui,
                            "Locks only inform: Lore accepts the commit, and the owner may lose \
                             work that cannot be merged. Talk to them first.",
                        );
                    },
                );
                if out == Outcome::Ok {
                    super::commit::commit(&tab.session, &mut tab.files.commit);
                }
                out
            }
            LoreDialog::Revision(d) => return d.show(ctx, tab, snap),
            LoreDialog::Folders(d) => d.show(ctx, s, snap),
            LoreDialog::KeepFiles(d) => d.show(ctx, s, snap),
            LoreDialog::Archive(d) => d.show(ctx, s, snap),
            LoreDialog::Reset(d) => d.show(ctx, s, snap),
            LoreDialog::Protect { branch, on } => branches::protect(ctx, s, snap, branch, *on),
            LoreDialog::NewWorkspace(d) => d.show(ctx, tab, snap),
            LoreDialog::Workspaces(d) => return d.show(ctx, tab),
            LoreDialog::Forget(gone) => workspaces::forget(ctx, s, gone),
            LoreDialog::StageDeletions(files) => {
                let (out, ()) = modal(
                    ctx,
                    "lore-stage-deletions",
                    "Stage all",
                    520.0,
                    "Stage all",
                    |ui, ctl| {
                        ctl.enter_ok = false;
                        ui.label(format!(
                            "{} files are missing on disk and would be staged as deleted:",
                            files.len()
                        ));
                        file_list(ui, files.iter().cloned());
                        warning(
                            ui,
                            "Committed and pushed, they are deleted for everybody. If you never \
                             had them here, for example because lore cloned only some files with \
                             --root-file, do not stage them.",
                        );
                    },
                );
                if out == Outcome::Ok {
                    super::files::stage_everything(tab, snap);
                }
                out
            }
            LoreDialog::Login(d) => {
                match d.show(ctx) {
                    Step::Open => return true,
                    Step::Cancelled => s.login_finished(false),
                    Step::Done(user) => {
                        let who = user.map(|u| format!(" as {u}")).unwrap_or_default();
                        s.push_message(MessageKind::Info, format!("Logged in{who}"));
                        s.login_finished(true);
                    }
                }
                return false;
            }
            LoreDialog::Tool => {
                let (out, ()) = modal(ctx, "lore-tool", "Lore program", 480.0, "OK", |ui, ctl| {
                    ctl.show_ok = false;
                    ctl.cancel_label = "Close";
                    if let Some(w) = &snap.version_warning {
                        ui.label(w);
                        ui.add_space(6.0);
                        super::tool::installer().show(ui, tab.session.lore().log());
                    } else {
                        // Installed, and in use already.
                        ctl.close = true;
                    }
                });
                out
            }
            LoreDialog::Unlock(files) => {
                let (out, ()) = modal(
                    ctx,
                    "lore-unlock",
                    "Unlock files",
                    480.0,
                    "Unlock",
                    |ui, ctl| {
                        ctl.enter_ok = false;
                        ui.label("These locks may belong to somebody else:");
                        file_list(ui, files.iter().map(|(f, o)| format!("{f}   {o}")));
                        hint(ui, "The server decides whether you may remove them.");
                    },
                );
                if out == Outcome::Ok {
                    let paths = files.drain(..).map(|f| f.0).collect();
                    unlock(s, paths);
                }
                out
            }
        };
        out == Outcome::None
    }
}
