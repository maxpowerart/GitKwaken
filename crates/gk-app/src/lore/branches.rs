//! Dialogs for a branch: archive it, protect it, move it back.

use super::compare::{Ask, loading};
use super::dialogs::file_list;
use super::plural;
use crate::dialogs::common::{Ctl, Outcome, error, hint, modal, warning};
use egui::{Context, RichText, Ui};
use gk_lore::{BranchDiff, LeftBehind, LoreSession, LoreSnapshot, Refresh, Revision};

fn line(r: &Revision) -> String {
    let short = crate::util::short_id(&r.hash);
    format!("#{}  {short}  {}", r.number, r.summary())
}

/// The branch exists on the server.
fn on_server(snap: &LoreSnapshot, branch: &str) -> bool {
    snap.remote.branches.iter().any(|b| b.name == branch)
}

/// What the current branch would not have when `branch` is gone.
#[derive(Default)]
pub struct Archive {
    pub branch: String,
    pub ask: Ask<(), (BranchDiff, Option<LeftBehind>)>,
}

impl Archive {
    pub fn new(branch: String) -> Self {
        Self {
            branch,
            ..Default::default()
        }
    }

    fn body(&mut self, ui: &mut Ui, ctl: &mut Ctl, s: &LoreSession, snap: &LoreSnapshot) {
        ctl.danger = true;
        ctl.enter_ok = false;
        let (b, current) = (self.branch.clone(), snap.info.branch.clone());
        let server = on_server(snap, &b);
        ui.label(if server {
            format!(
                "{b} disappears from the lists of branches here and, for everybody, on the server."
            )
        } else {
            format!("{b} disappears from the list of branches. It is not on the server.")
        });
        if server && !snap.remote.online() {
            error(ui, "The server does not answer. Try again when it does.");
            ctl.invalid();
            return;
        }
        let (lore, of, to) = (s.lore().clone(), b.clone(), current.clone());
        let answer = self.ask.get(ui.ctx(), (), move || {
            let d = lore.compare_branches(&of, &to)?;
            // Only for a branch that is here.
            let own = d.base.as_ref().and_then(|x| lore.left_behind(&of, x).ok());
            Ok((d, own))
        });
        match answer {
            None => {
                loading(ui, "Looking for changes that are only in this branch…");
                ctl.invalid();
                return;
            }
            Some(Err(e)) => warning(
                ui,
                format!("It is not known whether {current} has all of its changes: {e}"),
            ),
            Some(Ok((d, _))) if d.files.is_empty() => {
                ui.label(format!("{current} has everything that was changed in it."));
            }
            Some(Ok((d, own))) => {
                let n = d.files.len();
                warning(
                    ui,
                    format!(
                        "{n} file{} changed in it are not merged into {current}:",
                        plural(n)
                    ),
                );
                file_list(ui, d.files.iter().map(|f| f.path.clone()));
                let only: Vec<&Revision> = own
                    .iter()
                    .flat_map(|l| {
                        let has = |r: &&Revision| {
                            server && l.on_server.as_ref().is_some_and(|s| s.contains(&r.hash))
                        };
                        l.revisions.iter().filter(move |r| !has(r))
                    })
                    .collect();
                if !only.is_empty() {
                    warning(
                        ui,
                        "These revisions were never pushed, nobody else has them:",
                    );
                    file_list(ui, only.iter().map(|r| line(r)));
                }
                ui.label("The hash of its newest revision leads back to them:");
                ui.horizontal(|ui| {
                    ui.add(egui::Label::new(RichText::new(&d.revision).monospace()).truncate());
                });
                if ui.button("Copy the hash").clicked() {
                    ui.ctx().copy_text(d.revision.clone());
                }
            }
        }
        hint(
            ui,
            "Lore 0.16 cannot bring back an archived branch. Somebody who still has the branch \
             can, by pushing it.",
        );
    }

    pub fn show(&mut self, ctx: &Context, s: &LoreSession, snap: &LoreSnapshot) -> Outcome {
        let title = format!("Archive {}", self.branch);
        let (out, ()) = modal(ctx, "lore-archive", &title, 520.0, "Archive", |ui, ctl| {
            self.body(ui, ctl, s, snap)
        });
        if out == Outcome::Ok {
            let b = std::mem::take(&mut self.branch);
            s.run_op(format!("Archive {b}"), Refresh::ALL, move |l, c, e| {
                l.archive_branch(&b, c, e).map(|_| String::new())
            });
        }
        out
    }
}

pub fn protect(
    ctx: &Context,
    s: &LoreSession,
    snap: &LoreSnapshot,
    branch: &str,
    on: bool,
) -> Outcome {
    let verb = if on { "Protect" } else { "Unprotect" };
    let (out, ()) = modal(
        ctx,
        "lore-protect",
        &format!("{verb} {branch}"),
        460.0,
        verb,
        |ui, ctl| {
            ctl.enter_ok = false;
            ui.label(if on {
                "The server then refuses pushes to this branch from everybody without a special \
                 right, you included, and it cannot be archived."
            } else {
                "Everybody who may push to the repository can then push to this branch and \
                 archive it."
            });
            hint(
                ui,
                if snap.remote.me.is_some() {
                    "The server lets whoever made the repository, administrators and users with \
                     the right set-protected change this."
                } else {
                    "This server has no login: everybody can protect and unprotect branches, so \
                     it only prevents accidents."
                },
            );
            if !snap.remote.online() {
                error(ui, "The server does not answer.");
                ctl.invalid();
            }
        },
    );
    if out == Outcome::Ok {
        s.protect_branch(branch.to_string(), on);
    }
    out
}

/// Moves the end of a local branch to an older revision.
pub struct Reset {
    pub branch: String,
    pub target: Revision,
    pub ask: Ask<(), LeftBehind>,
}

impl Reset {
    pub fn new(branch: String, target: Revision) -> Self {
        Self {
            branch,
            target,
            ask: Ask::default(),
        }
    }

    fn body(&mut self, ui: &mut Ui, ctl: &mut Ctl, s: &LoreSession, snap: &LoreSnapshot) {
        ctl.danger = true;
        ctl.enter_ok = false;
        let current = self.branch == snap.info.branch;
        ui.label(format!(
            "Here, {} then ends at this revision{}. The server is not changed.",
            self.branch,
            if current {
                ", and the files on disk go back to it"
            } else {
                ""
            }
        ));
        ui.label(RichText::new(line(&self.target)).monospace());
        ui.add_space(4.0);
        if current && snap.info.merging() {
            error(ui, "A merge is in progress: commit or abort it first.");
            ctl.invalid();
            return;
        }
        if current && snap.info.staged.is_some() {
            error(
                ui,
                "Something is staged, files or changed dependencies: commit or unstage it first.",
            );
            ctl.invalid();
            return;
        }
        let (lore, b, t) = (
            s.lore().clone(),
            self.branch.clone(),
            self.target.hash.clone(),
        );
        let l = match self.ask.get(ui.ctx(), (), move || lore.left_behind(&b, &t)) {
            None => {
                loading(ui, "Looking for the revisions after it…");
                ctl.invalid();
                return;
            }
            Some(Err(e)) => {
                error(ui, e.clone());
                ctl.invalid();
                return;
            }
            Some(Ok(l)) => l,
        };
        let n = l.revisions.len();
        if n == 0 {
            ui.label("The branch already ends there.");
            ctl.invalid();
            return;
        }
        ui.label(format!("{n} revision{} left behind:", plural(n)));
        let known = l.on_server.as_ref();
        file_list(
            ui,
            l.revisions.iter().map(|r| {
                let place = match known {
                    Some(s) if s.contains(&r.hash) => "on the server",
                    Some(_) => "ONLY HERE",
                    None => "",
                };
                format!("{}   {place}", line(r))
            }),
        );
        match l.only_here() {
            None => warning(
                ui,
                "The server does not tell which of them it has. Those that were never pushed are \
                 on no branch afterwards.",
            ),
            Some(0) => {
                ui.label("All of them are on the server and come back with the next sync.");
            }
            Some(k) => warning(
                ui,
                format!(
                    "{k} {} never pushed. No branch will have {} any more, and Lore may delete \
                     the data later.",
                    if k == 1 { "was" } else { "were" },
                    if k == 1 { "it" } else { "them" }
                ),
            ),
        }
        if l.only_here() != Some(0) {
            hint(
                ui,
                "To keep them, create a branch first. With the hash of the newest one, \
                 'lore branch reset' leads back for a while.",
            );
        }
        if ui.button("Copy the hash of the newest one").clicked() {
            ui.ctx().copy_text(l.revisions[0].hash.clone());
        }
    }

    pub fn show(&mut self, ctx: &Context, s: &LoreSession, snap: &LoreSnapshot) -> Outcome {
        let title = format!("Reset {} to #{}", self.branch, self.target.number);
        let (out, ()) = modal(ctx, "lore-reset", &title, 560.0, "Reset", |ui, ctl| {
            self.body(ui, ctl, s, snap)
        });
        if out == Outcome::Ok {
            let (b, t) = (self.branch.clone(), self.target.hash.clone());
            s.run_op(format!("Reset {b}"), Refresh::ALL, move |l, c, e| {
                l.reset_branch(&b, &t, c, e).map(|_| String::new())
            });
        }
        out
    }
}
