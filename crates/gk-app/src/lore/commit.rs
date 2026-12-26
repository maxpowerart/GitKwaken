//! Commit box of a Lore tab.

use super::LoreTab;
use super::dialogs::LoreDialog;
use crate::app::Shared;
use egui::{RichText, Ui};
use gk_lore::{LoreSession, LoreSnapshot, Refresh};
use parking_lot::Mutex;
use std::sync::Arc;

#[derive(Default)]
pub struct CommitBox {
    pub message: String,
    push: Option<bool>,
    focus: bool,
    /// Result of the running commit; `Some(true)` clears the message.
    running: Option<(Arc<Mutex<Option<bool>>>, String)>,
    /// A message was offered for the merge in progress.
    merge_offered: bool,
}

impl CommitBox {
    pub fn request_focus(&mut self) {
        self.focus = true;
    }
}

/// Staged files somebody else has locked, with the owner's name.
fn locked_by_others(snap: &LoreSnapshot) -> Vec<(String, String)> {
    let r = &snap.remote;
    snap.files
        .staged
        .iter()
        .filter_map(|f| {
            let l = r.lock_of(&snap.info.branch_id, &f.path)?;
            // Without a login on the server nobody can say whose it is.
            (l.owner.is_some() && !r.is_mine(l))
                .then(|| (f.path.clone(), r.owner_name(l).to_string()))
        })
        .collect()
}

pub fn commit(session: &LoreSession, cb: &mut CommitBox) {
    let done = Arc::new(Mutex::new(None));
    cb.running = Some((done.clone(), cb.message.clone()));
    let message = cb.message.trim().to_string();
    let push = cb.push == Some(true);
    let mut committed = false;
    session.run_op("Commit", Refresh::ALL, move |l, c, e| {
        // Called again after a login, when only the push is left.
        if !committed {
            let r = l.commit(&message, c, e);
            *done.lock() = Some(r.is_ok());
            r?;
            committed = true;
        }
        if push {
            l.push(c, e)
                .map_err(|e| e.context("the commit was created, but pushing it failed"))?;
        }
        // The status bar and the history show the new revision.
        Ok(String::new())
    });
}

pub fn show(ui: &mut Ui, tab: &mut LoreTab, snap: &LoreSnapshot, shared: &mut Shared) {
    let p = shared.palette;
    let LoreTab {
        files,
        state,
        session,
        dialog,
        ops,
        ..
    } = tab;
    let cb = &mut files.commit;
    let finished = cb
        .running
        .as_ref()
        .and_then(|(d, m)| Some((d.lock().take()?, m.clone())));
    if let Some((ok, message)) = finished {
        cb.running = None;
        if ok {
            state.push_recent_message(&message);
            if cb.message == message {
                cb.message.clear();
            }
        }
    }
    let merging = snap.info.merging();
    let applied = ops.message(snap);
    if !merging && applied.is_none() {
        cb.merge_offered = false;
    } else if !std::mem::replace(&mut cb.merge_offered, true) && cb.message.trim().is_empty() {
        cb.message = applied.unwrap_or_else(|| format!("Merge into {}", snap.info.branch));
    }
    let push = cb
        .push
        .get_or_insert(shared.settings.commit.push_after_commit);

    let id = ui.make_persistent_id("gk-lore-commit-message");
    if std::mem::take(&mut cb.focus) {
        ui.memory_mut(|m| m.request_focus(id));
    }
    let mut want = ui.memory(|m| m.has_focus(id))
        && ui.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::Enter));
    ui.horizontal(|ui| {
        ui.label(RichText::new("Commit message").strong());
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let recent = &state.recent_messages;
            ui.add_enabled_ui(!recent.is_empty(), |ui| {
                ui.menu_button("Recent ▾", |ui| {
                    for m in recent {
                        let short: String =
                            m.lines().next().unwrap_or("").chars().take(80).collect();
                        if ui.button(short).on_hover_text(m.as_str()).clicked() {
                            cb.message = m.clone();
                            ui.close();
                        }
                    }
                });
            });
        });
    });
    let edit_h = (ui.available_height() - 30.0).max(48.0);
    egui::ScrollArea::vertical()
        .id_salt("gk-lore-commit-scroll")
        .max_height(edit_h)
        .show(ui, |ui| {
            ui.add(
                egui::TextEdit::multiline(&mut cb.message)
                    .id(id)
                    .desired_width(f32::INFINITY)
                    .min_size(egui::vec2(0.0, edit_h - 4.0))
                    .hint_text("Commit message (Ctrl+Enter to commit)"),
            );
        });
    let staged = snap.files.staged.len();
    let unresolved = snap.files.unresolved();
    ui.horizontal(|ui| {
        ui.checkbox(push, "Push after commit")
            .on_hover_text("Push to the server right after committing");
        let who = session.repo().identity.as_deref();
        ui.label(
            RichText::new(match (who, &snap.remote.me) {
                (Some(i), _) => format!("as {i}"),
                (None, Some(me)) => {
                    format!("as {}", snap.remote.names.get(me).unwrap_or(me))
                }
                (None, None) => String::new(),
            })
            .color(p.muted),
        );
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let why = if cb.running.is_some() {
                "Committing"
            } else if unresolved > 0 {
                "Resolve the conflicts first"
            } else if gk_lore::dependencies::only_dependencies_staged(&snap.info, &snap.files) {
                "Only changed dependencies are staged: commit them in File dependencies"
            } else if staged == 0 && !merging {
                "Nothing staged"
            } else if cb.message.trim().is_empty() {
                "Enter a commit message"
            } else {
                ""
            };
            let r = ui
                .add_enabled(
                    why.is_empty(),
                    egui::Button::new(RichText::new("Commit").strong())
                        .min_size(egui::vec2(80.0, 0.0)),
                )
                .on_disabled_hover_text(why);
            if cb.running.is_some() {
                ui.spinner();
            }
            want = (want || r.clicked()) && why.is_empty();
        });
    });
    if want
        && snap.unfinished()
        && !gk_lore::revisions::in_missing_folders(&session.repo().root, &snap.files).is_empty()
    {
        let text = gk_lore::revisions::MISSING_FOLDERS;
        session.push_message(gk_core::MessageKind::Error, text);
    } else if want {
        match locked_by_others(snap) {
            v if v.is_empty() => commit(session, cb),
            v => {
                let v = files.rules.tell(v);
                *dialog = Some(LoreDialog::CommitLocked(v));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gk_lore::*;

    #[test]
    fn only_locks_of_known_other_users_ask() {
        let file = |p: &str| FileEntry {
            path: p.into(),
            from: None,
            size: 1,
            action: gk_lore::Action::Modify,
            dir: false,
            staged: true,
            unresolved: false,
            merged: false,
        };
        let lock = |p: &str, o: Option<&str>| Lock {
            path: p.into(),
            branch_id: "main".into(),
            owner: o.map(Into::into),
            locked_ms: 0,
        };
        let snap = LoreSnapshot {
            info: Arc::new(StatusInfo {
                branch_id: "main".into(),
                ..Default::default()
            }),
            files: Arc::new(Files {
                staged: vec![file("free"), file("mine"), file("bobs"), file("nobodys")],
                unstaged: vec![file("unstaged-bobs")],
            }),
            remote: Arc::new(RemoteInfo {
                me: Some("a".into()),
                names: [("b".to_string(), "Bob".to_string())].into(),
                locks: vec![
                    lock("mine", Some("a")),
                    lock("bobs", Some("b")),
                    lock("nobodys", None),
                    lock("unstaged-bobs", Some("b")),
                ],
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(
            locked_by_others(&snap),
            [("bobs".to_string(), "Bob".to_string())]
        );
    }
}
