//! Files that cannot be merged: the badge, the menu, and the warning about
//! their locks. Of two versions of such a file one is lost, so who changes it
//! should hold its lock. Lore's locks only inform; nothing here enforces them,
//! and none is taken without a click.

use super::{LoreTab, what};
use crate::app::Shared;
use crate::icons::{self, Colors, Icon};
use crate::views::file_status::list::{Ev, LockMark};
use egui::{Color32, Painter, Rect, RichText, Stroke, Ui};
use gk_core::Load;
use gk_lore::{Action, DecidedBy, LoreSession, LoreSnapshot, MergeRule, MergeRules, Refresh};
use std::collections::HashSet;
use std::sync::Arc;

/// What the rules depend on: files, staged revision, server.
type Key = (u64, Option<String>, bool);

/// The rules of the changed files, and what follows from them.
#[derive(Default)]
pub struct Rules {
    pub map: Arc<MergeRules>,
    /// State `map` belongs to; `None` while it still loads.
    key: Option<Key>,
    /// Snapshot `found` was made from.
    generation: Option<u64>,
    found: Found,
    /// Files the user does not want to lock now.
    declined: HashSet<String>,
}

/// Changed files that cannot be merged.
#[derive(Debug, Default, PartialEq)]
struct Found {
    /// With the name of another user who holds the lock.
    theirs: Vec<(String, String)>,
    /// Locked by nobody.
    free: Vec<String>,
}

impl Found {
    fn of(snap: &LoreSnapshot, rules: &MergeRules) -> Self {
        let mut out = Self::default();
        if !rules.values().any(|r| r.unmergeable) {
            return out;
        }
        let r = &snap.remote;
        for f in snap.files.staged.iter().chain(&snap.files.unstaged) {
            if !rules.get(&f.path).is_some_and(|r| r.unmergeable) {
                continue;
            }
            match r.lock_of(&snap.info.branch_id, &f.path) {
                // Without a login on the server nobody can say whose it is.
                Some(l) if l.owner.is_some() && !r.is_mine(l) => out
                    .theirs
                    .push((f.path.clone(), r.owner_name(l).to_string())),
                Some(_) => {}
                // A new file is nobody else's, and what a merge brought in is
                // not the user's work.
                None if r.online() && f.action != Action::Add && !f.merged => {
                    out.free.push(f.path.clone())
                }
                None => {}
            }
        }
        out
    }
}

impl Rules {
    /// Keeps the last rules until new ones are there, so nothing flickers.
    pub fn sync(&mut self, session: &LoreSession, snap: &LoreSnapshot) {
        let key = (
            snap.files_gen,
            snap.info.staged.clone(),
            snap.remote.online(),
        );
        if self.key.as_ref() != Some(&key) {
            match session.unmergeable(snap) {
                Load::Loading => {}
                Load::Ready(m) => {
                    self.map = m;
                    self.key = Some(key);
                    self.generation = None;
                }
                // Asked again when something changes.
                Load::Failed(_) => self.key = Some(key),
            }
        }
        if self.generation != Some(snap.generation) {
            self.generation = Some(snap.generation);
            self.found = Found::of(snap, &self.map);
            self.found.free.retain(|p| !self.declined.contains(p));
        }
    }

    /// Adds to `files` with their lock owners which ones cannot be merged.
    pub fn tell(&self, files: Vec<(String, String)>) -> Vec<(String, String)> {
        let never = |p: &String| self.map.get(p).is_some_and(|r| r.unmergeable);
        files
            .into_iter()
            .map(|(p, o)| {
                let o = if never(&p) {
                    format!("{o}, cannot be merged")
                } else {
                    o
                };
                (p, o)
            })
            .collect()
    }

    fn decline(&mut self) {
        self.declined.extend(self.found.free.drain(..));
    }
}

/// Whether a file can be merged, and what decided it.
fn note(r: &MergeRule) -> &'static str {
    match (r.unmergeable, r.by) {
        (true, DecidedBy::File) => "Cannot be merged: decided for this file",
        (true, _) => "Cannot be merged: its extension is on the repository's list",
        (false, DecidedBy::File) => "Can be merged: decided for this file",
        (false, _) => "Can be merged: neither the file nor the repository's list forbids it",
    }
}

/// Tooltip lines of a file in the lists.
pub fn hover(lock: Option<&LockMark>, rule: Option<&MergeRule>) -> Option<String> {
    let rule = rule.filter(|r| r.unmergeable);
    let mut lines = Vec::new();
    lines.extend(lock.map(|l| l.text.as_str()));
    lines.extend(rule.map(note));
    (!lines.is_empty()).then(|| lines.join("\n"))
}

/// The merge icon, crossed out.
pub fn badge(p: &Painter, rect: Rect, color: Color32) {
    icons::paint(p, Icon::Merge, rect, Colors::mono(color));
    let width = (rect.width() / 10.0).max(1.25);
    p.line_segment(
        [rect.left_top(), rect.right_bottom()],
        Stroke::new(width, color),
    );
}

/// The part of the file menu that decides whether `targets` can be merged.
pub fn menu(ui: &mut Ui, rules: &MergeRules, targets: &[String], conflicts: bool) -> Option<Ev> {
    let known: Vec<(&String, &MergeRule)> = targets
        .iter()
        .filter_map(|t| Some((t, rules.get(t)?)))
        .collect();
    let mut out = None;
    ui.add_enabled_ui(!known.is_empty() && !conflicts, |ui| {
        ui.menu_button("Merging", |ui| out = choices(ui, &known))
            .response
            .on_disabled_hover_text(if conflicts {
                "Resolve the conflicts first"
            } else {
                "Lore decides this for files it tracks: stage a new file first"
            });
    });
    out
}

fn choices(ui: &mut Ui, known: &[(&String, &MergeRule)]) -> Option<Ev> {
    let first = note(known.first()?.1);
    let same = known.iter().all(|(_, r)| note(r) == first);
    ui.label(
        RichText::new(if same {
            first
        } else {
            "Different for these files"
        })
        .weak(),
    );
    let mut out = None;
    let mut item = |label: &str, decision: Option<bool>| {
        // Files that have this decision already are left alone.
        let paths: Vec<String> = known
            .iter()
            .filter(|(_, r)| {
                let own = (r.by == DecidedBy::File).then_some(r.unmergeable);
                own != decision
            })
            .map(|(p, _)| p.to_string())
            .collect();
        if ui
            .add_enabled(!paths.is_empty(), egui::Button::new(label))
            .on_hover_text(
                "Stages the file with the changes it has; the decision counts for everybody \
                 once it is committed and pushed.",
            )
            .clicked()
        {
            out = Some(Ev::Unmergeable(paths, decision));
        }
    };
    item("Never merge", Some(true));
    item("Allow merging", Some(false));
    item("Go by the repository's list", None);
    out
}

pub fn decide(s: &LoreSession, paths: Vec<String>, decision: Option<bool>) {
    let label = match decision {
        Some(true) => "Never merge",
        Some(false) => "Allow merging of",
        None => "Use the repository's list for",
    };
    let label = format!("{label} {}", what(&paths));
    s.run_op(label, Refresh::FILES, move |l, c, e| {
        l.set_unmergeable(&paths, decision, c, e)
            .map(|_| String::new())
    });
}

/// "Ann" / "Ann and others".
fn owners(files: &[(String, String)]) -> String {
    let Some((_, first)) = files.first() else {
        return String::new();
    };
    if files.iter().all(|(_, o)| o == first) {
        first.clone()
    } else {
        format!("{first} and others")
    }
}

/// Above the commit box: changed files that cannot be merged and are locked
/// by others, and an offer to lock those nobody has locked.
pub fn strip(ui: &mut Ui, tab: &mut LoreTab, snap: &LoreSnapshot, shared: &Shared) {
    let p = shared.palette;
    let key = tab.path.clone();
    let row = |ui: &mut Ui,
               id: &str,
               color: Color32,
               text: String,
               files: String,
               buttons: &mut dyn FnMut(&mut Ui)| {
        egui::Panel::bottom(egui::Id::new(("lore-unmergeable", id, &key)))
            .frame(
                egui::Frame::new()
                    .fill(color.gamma_multiply(0.18))
                    .inner_margin(egui::Margin::symmetric(8, 4)),
            )
            .show(ui, |ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    buttons(ui);
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        icons::show(ui, Icon::Lock, 1.0, Colors::mono(color));
                        ui.add(egui::Label::new(text).truncate())
                            .on_hover_text(files);
                    });
                });
            });
    };
    let list = |v: &mut dyn Iterator<Item = String>| {
        let mut lines: Vec<String> = v.take(31).collect();
        if lines.len() > 30 {
            lines[30] = "…".into();
        }
        lines.join("\n")
    };
    let rules = &mut tab.files.rules;

    let free = &rules.found.free;
    if !free.is_empty() {
        let text = match free.as_slice() {
            [one] => format!("{one} cannot be merged, and nobody has locked it."),
            v => format!(
                "{} changed files cannot be merged, and nobody has locked them.",
                v.len()
            ),
        };
        let files = list(&mut free.iter().cloned());
        let (mut lock, mut decline) = (false, false);
        row(ui, "free", p.muted, text, files, &mut |ui| {
            decline = ui.button("Not now").clicked();
            lock = ui
                .button(if free.len() == 1 {
                    "Lock it"
                } else {
                    "Lock them"
                })
                .on_hover_text(
                    "Tells the others that you are working on it. Lore does not stop them.",
                )
                .clicked();
        });
        if lock {
            super::dialogs::lock(&tab.session, free.clone());
        } else if decline {
            rules.decline();
        }
    }

    let theirs = &rules.found.theirs;
    if !theirs.is_empty() {
        let who = owners(theirs);
        let mut text = match theirs.as_slice() {
            [(one, _)] => format!("{one} cannot be merged, and {who} has locked it."),
            v => format!(
                "{} changed files cannot be merged and are locked by {who}.",
                v.len()
            ),
        };
        text += " A lock only informs: talk to them before you commit.";
        if !snap.remote.online() {
            text += " (as last seen)";
        }
        let files = list(&mut theirs.iter().map(|(f, o)| format!("{f}   {o}")));
        row(ui, "theirs", p.conflict, text, files, &mut |_| {});
    }
}

#[cfg(test)]
mod tests {
    use super::super::LoreView;
    use super::super::dialogs::LoreDialog;
    use super::super::tests::{Ui, has, sample_snapshot, tab_ruled};
    use super::*;

    const LIST: MergeRule = MergeRule {
        unmergeable: true,
        by: DecidedBy::List,
    };
    const FREE: MergeRule = MergeRule {
        unmergeable: false,
        by: DecidedBy::Nothing,
    };

    fn rules(v: &[(&str, MergeRule)]) -> MergeRules {
        v.iter().map(|(p, r)| (p.to_string(), *r)).collect()
    }

    /// In the sample Bob has locked forest.map, the user town.map, somebody
    /// unknown src/gone.txt; src/new.txt is new.
    #[test]
    fn who_holds_the_locks() {
        let mut snap = sample_snapshot();
        let r = rules(&[
            ("maps/forest.map", LIST),
            ("maps/town.map", LIST),
            ("src/gone.txt", LIST),
            ("src/new.txt", LIST),
        ]);
        let bob = vec![("maps/forest.map".to_string(), "Bob".to_string())];
        let found = Found::of(&snap, &r);
        assert_eq!((&found.theirs, found.free.len()), (&bob, 0));

        // Nobody holds anything: only the user's edits are offered.
        Arc::make_mut(&mut snap.remote).locks.clear();
        let free = |s: &LoreSnapshot| Found::of(s, &r).free;
        assert_eq!(
            free(&snap),
            ["maps/town.map", "maps/forest.map", "src/gone.txt"]
        );
        assert!(Found::of(&snap, &rules(&[("maps/town.map", FREE)])) == Found::default());
        Arc::make_mut(&mut snap.files).staged[0].merged = true;
        assert_eq!(free(&snap), ["maps/forest.map", "src/gone.txt"]);
        // The server does not answer: who knows.
        Arc::make_mut(&mut snap.remote).error = Some("down".into());
        assert!(free(&snap).is_empty());
    }

    #[test]
    fn the_strip_warns_and_offers() {
        let mut ui = Ui::new("unmergeable");
        let root = ui.root.clone();
        let both = rules(&[("maps/forest.map", LIST), ("maps/town.map", LIST)]);
        let mut snap = sample_snapshot();
        let mut tab = tab_ruled(&root, snap.clone(), "", both.clone());
        tab.view = LoreView::FileStatus;
        let t = ui.frames(&mut tab);
        has(&t, &["maps/forest.map cannot be merged, and Bob has"]);
        assert!(!t.contains("Lock it"), "locked by the user or by Bob");

        Arc::make_mut(&mut snap.remote).locks.clear();
        let mut tab = tab_ruled(&root, snap.clone(), "", both);
        tab.view = LoreView::FileStatus;
        let t = ui.frames(&mut tab);
        has(&t, &["2 changed files cannot be merged, and nobody"]);
        has(&t, &["Lock them", "Not now"]);
        assert!(!t.contains("Bob has"));
        assert!(tab.session.snapshot().op.is_none(), "only on a click");
        tab.files.rules.decline();
        assert!(!ui.frames(&mut tab).contains("Lock them"));

        // Mergeable files need no lock.
        let mut tab = tab_ruled(&root, snap, "", rules(&[("maps/town.map", FREE)]));
        tab.view = LoreView::FileStatus;
        assert!(!ui.frames(&mut tab).contains("cannot be merged"));
    }

    #[test]
    fn the_commit_question_names_them() {
        let r = Rules {
            map: Arc::new(rules(&[("a.map", LIST), ("b.txt", FREE)])),
            ..Default::default()
        };
        let bobs = |p: &str| (p.to_string(), "Bob".to_string());
        let told = r.tell(vec![bobs("a.map"), bobs("b.txt")]);
        let mut ui = Ui::new("unmergeable-commit");
        let root = ui.root.clone();
        let mut tab = tab_ruled(&root, sample_snapshot(), "", MergeRules::new());
        tab.dialog = Some(LoreDialog::CommitLocked(told));
        let t = ui.frames(&mut tab);
        has(&t, &["a.map   Bob, cannot be merged", "b.txt   Bob"]);
        assert!(!t.contains("b.txt   Bob,"));
    }

    #[test]
    fn notes_say_what_decided() {
        let own = |unmergeable| MergeRule {
            unmergeable,
            by: DecidedBy::File,
        };
        assert!(note(&own(true)).ends_with("decided for this file"));
        assert!(note(&own(false)).starts_with("Can be merged: decided"));
        assert!(note(&LIST).contains("repository's list"));
        assert_eq!(hover(None, Some(&FREE)), None, "nothing special");
        let lock = LockMark {
            mine: false,
            text: "Locked by Bob".into(),
        };
        let t = hover(Some(&lock), Some(&LIST)).unwrap();
        assert!(t.starts_with("Locked by Bob\nCannot be merged"), "{t}");
        assert_eq!(
            owners(&[("a".into(), "Bob".into()), ("b".into(), "Cleo".into())]),
            "Bob and others"
        );
    }
}
