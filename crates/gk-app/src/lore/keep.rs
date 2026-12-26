//! A copy with only some files and what they need.

use super::LoreTab;
use super::compare::{Ask, loading};
use super::dependencies::clean;
use super::dialogs::file_list;
use super::plural;
use crate::dialogs::common::{Ctl, Outcome, error, hint, modal, warning};
use egui::{Context, Ui};
use gk_cli::{CancelToken, CommandLog};
use gk_lore::client::Listing;
use gk_lore::{Follow, KeptFiles, Lore, LoreSession, LoreSnapshot, Refresh, View};
use parking_lot::Mutex;
use std::sync::Arc;

/// "art, big" as a list.
pub fn words(s: &str) -> Vec<String> {
    s.split([',', ' '])
        .filter(|t| !t.is_empty())
        .map(Into::into)
        .collect()
}

/// The question: which files, and how far to follow what they need.
#[derive(Clone, PartialEq, Eq)]
struct Form {
    roots: String,
    recursive: bool,
    levels: u32,
    tags: String,
}

impl Default for Form {
    fn default() -> Self {
        Self {
            roots: String::new(),
            recursive: true,
            levels: 0,
            tags: String::new(),
        }
    }
}

impl Form {
    fn of(k: &KeptFiles) -> Self {
        Self {
            roots: k.roots.join("\n"),
            recursive: k.follow.recursive,
            levels: k.follow.levels,
            tags: k.follow.tags.join(", "),
        }
    }

    fn roots(&self) -> Vec<String> {
        let mut v: Vec<String> = Vec::new();
        for l in self.roots.lines().map(clean) {
            if !l.is_empty() && !v.contains(&l) {
                v.push(l);
            }
        }
        v
    }

    fn follow(&self) -> Follow {
        Follow {
            recursive: self.recursive,
            levels: if self.recursive { self.levels } else { 0 },
            tags: words(&self.tags),
        }
    }

    fn show(&mut self, ui: &mut Ui, ctl: &mut Ctl) {
        ui.label("Files, one per line, from the top of the repository:");
        let r = ui.add(
            egui::TextEdit::multiline(&mut self.roots)
                .desired_rows(3)
                .desired_width(f32::INFINITY)
                .hint_text("maps/town.map"),
        );
        ctl.multiline(&r);
        ui.horizontal(|ui| {
            ui.set_min_height(super::compare::ROW);
            ui.checkbox(&mut self.recursive, "Also what the needed files need");
            ui.add_enabled_ui(self.recursive, |ui| {
                ui.label("levels:");
                ui.add(
                    egui::DragValue::new(&mut self.levels)
                        .range(0..=1000)
                        .custom_formatter(|n, _| {
                            if n == 0.0 {
                                "all".into()
                            } else {
                                format!("{n}")
                            }
                        }),
                );
            });
            ui.label("Only tags:");
            ui.add(
                egui::TextEdit::singleline(&mut self.tags)
                    .hint_text("any")
                    .desired_width(110.0),
            );
        });
    }
}

/// The list of files of a repository that is not cloned, once it was fetched.
type Fetched = Arc<Mutex<Option<((String, String), Listing)>>>;

/// The form and the files it leads to.
#[derive(Default)]
pub struct KeepPicker {
    form: Form,
    asked: Option<((String, String), Form)>,
    ask: Ask<((String, String), Form), KeptFiles>,
    fetched: Fetched,
    wants_login: Arc<Mutex<bool>>,
    cancel: StopOnDrop,
}

/// Nobody waits for the list any more when the dialog is gone.
struct StopOnDrop(CancelToken);

impl Default for StopOnDrop {
    fn default() -> Self {
        Self(CancelToken::new())
    }
}

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

impl KeepPicker {
    /// The list could not be fetched for want of a login. The next
    /// [`Self::show`] tries again.
    pub fn take_wants_login(&mut self) -> bool {
        let w = std::mem::take(&mut *self.wants_login.lock());
        if w {
            self.ask.forget();
        }
        w
    }

    /// The files to have, when they are known for what the form says now.
    fn answer(&mut self, ctx: &Context, lore: &Lore, remote: bool) {
        let Some((s, f)) = self.asked.clone() else {
            return;
        };
        let cancel = self.cancel.0.clone();
        let (lore, fetched, login) = (lore.clone(), self.fetched.clone(), self.wants_login.clone());
        self.ask.get(ctx, (s.clone(), f.clone()), move || {
            let find = |l: &Lore| l.with_needed(&f.roots(), &f.follow());
            if !remote {
                return find(&lore);
            }
            let mut have = fetched.lock();
            if have.as_ref().is_none_or(|(of, _)| *of != s) {
                let branch = Some(s.1.as_str()).filter(|b| !b.is_empty());
                let l = lore.listing(&s.0, branch, &cancel).inspect_err(|e| {
                    *login.lock() = e
                        .downcast_ref::<gk_lore::LoreError>()
                        .is_some_and(gk_lore::LoreError::not_authenticated);
                })?;
                *have = Some((s, l));
            }
            match &*have {
                Some((_, l)) => find(l.lore()),
                None => anyhow::bail!("the list of files is missing"),
            }
        });
    }

    /// Shows form and result; returns the files once they are known.
    pub fn show(
        &mut self,
        ui: &mut Ui,
        ctl: &mut Ctl,
        source: &(String, String),
        lore: &Lore,
        remote: bool,
    ) -> Option<KeptFiles> {
        self.form.show(ui, ctl);
        let now = (source.clone(), self.form.clone());
        let can = !self.form.roots().is_empty() && (!remote || !source.0.is_empty());
        let current = self.asked.as_ref() == Some(&now);
        if ui
            .add_enabled(can && !current, egui::Button::new("Find what they need"))
            .clicked()
        {
            self.asked = Some(now);
        }
        self.answer(ui.ctx(), lore, remote);
        let current = self
            .asked
            .as_ref()
            .is_some_and(|(s, f)| s == source && *f == self.form);
        if !current {
            return None;
        }
        match self.ask.last() {
            None => {
                loading(
                    ui,
                    if remote {
                        "Reading the list of files from the server…"
                    } else {
                        "Reading the dependencies…"
                    },
                );
                None
            }
            Some(Err(e)) => {
                error(ui, e.clone());
                None
            }
            Some(Ok(k)) => {
                let n = k.files.len();
                ui.label(format!("{n} file{} on disk:", plural(n)));
                file_list(ui, k.files.iter().cloned());
                Some(k.clone())
            }
        }
    }

    #[cfg(test)]
    pub fn known(k: KeptFiles, source: (String, String)) -> Self {
        let form = Form::of(&k);
        let key = (source, form.clone());
        Self {
            form,
            asked: Some(key.clone()),
            ask: Ask::known(key, Ok(k)),
            ..Default::default()
        }
    }
}

/// Lore treats a new file like any other that was not chosen.
pub fn note(ui: &mut Ui) {
    warning(
        ui,
        "New files are not noticed in such a copy: Lore leaves out everything that was not \
         chosen. To add files, bring back everything or whole folders with Folders on disk.",
    );
}

pub struct KeepDialog {
    pub picker: KeepPicker,
}

/// Changed files that would leave the disk; Lore refuses then.
fn in_the_way(snap: &LoreSnapshot, k: &KeptFiles) -> Vec<String> {
    snap.files
        .unstaged
        .iter()
        .filter(|f| !k.files.contains(&f.path))
        .map(|f| f.path.clone())
        .collect()
}

impl KeepDialog {
    /// Starts with the choice this copy was made with.
    pub fn new(snap: &LoreSnapshot) -> Self {
        let form = KeptFiles::of(&snap.view)
            .map(|k| Form::of(&k))
            .unwrap_or_default();
        Self {
            picker: KeepPicker {
                form,
                ..Default::default()
            },
        }
    }

    /// For the file shown in the dependencies.
    pub fn for_file(tab: &LoreTab) -> Self {
        Self {
            picker: KeepPicker {
                form: Form {
                    roots: tab.dependencies.file.clone(),
                    ..Default::default()
                },
                ..Default::default()
            },
        }
    }

    fn body(
        &mut self,
        ui: &mut Ui,
        ctl: &mut Ctl,
        s: &LoreSession,
        snap: &LoreSnapshot,
    ) -> Option<KeptFiles> {
        ctl.enter_ok = false;
        ui.label(
            "Leaves only these files and what they need on disk. The rest stays in the \
             repository.",
        );
        let k = self
            .picker
            .show(ui, ctl, &Default::default(), s.lore(), false);
        let Some(k) = k else {
            ctl.invalid();
            return None;
        };
        let stuck = in_the_way(snap, &k);
        let both = snap.ahead_behind().is_some_and(|(a, b)| a > 0 && b > 0);
        let why = if snap.info.merging() {
            "A merge is in progress: commit or abort it first."
        } else if snap.info.staged.is_some() || !snap.files.staged.is_empty() {
            "Something is staged, files or changed dependencies: commit or unstage it first."
        } else if both {
            "You and the server both have new revisions of this branch: sync first."
        } else if !stuck.is_empty() {
            "These changed files would leave the disk. Commit or discard them first:"
        } else {
            ""
        };
        if !why.is_empty() {
            warning(ui, why);
            file_list(ui, stuck);
            ctl.invalid();
            return None;
        }
        note(ui);
        hint(
            ui,
            "Lore syncs the branch to its newest revision, downloads what is missing and removes \
             unchanged files that are not in the list. When dependencies change later, apply \
             this again.",
        );
        Some(k)
    }

    pub fn show(&mut self, ctx: &Context, s: &LoreSession, snap: &LoreSnapshot) -> Outcome {
        let (out, k) = modal(
            ctx,
            "lore-keep-files",
            "Keep only some files",
            560.0,
            "Apply",
            |ui, ctl| self.body(ui, ctl, s, snap),
        );
        if out == Outcome::Ok
            && let Some(k) = k
        {
            s.run_op("Change files on disk", Refresh::ALL, move |l, c, e| {
                l.keep_files(&k.roots, &k.follow, c, e)
                    .map(|_| String::new())
            });
        }
        out
    }
}

/// In the clone dialog: "Only some files and what they need".
#[derive(Default)]
pub struct KeepClone {
    pub on: bool,
    pub picker: KeepPicker,
    view: Option<View>,
}

impl KeepClone {
    pub fn view(&self) -> Option<View> {
        self.view.clone().filter(|_| self.on)
    }

    pub fn show(
        &mut self,
        ui: &mut Ui,
        ctl: &mut Ctl,
        source: &(String, String),
        log: &CommandLog,
    ) {
        ui.checkbox(&mut self.on, "Only some files and what they need")
            .on_hover_text(
                "What a file needs is noted in the repository, see File dependencies there.",
            );
        self.view = None;
        if self.on {
            let lore = Lore::new(std::env::temp_dir(), log.clone());
            let k = self.picker.show(ui, ctl, source, &lore, true);
            match k {
                Some(k) => {
                    note(ui);
                    self.view = Some(k.view());
                }
                None => ctl.invalid(),
            }
        }
    }
}

/// For the status bar.
pub fn describe(k: &KeptFiles) -> String {
    let mut t = String::from("Only these files and what they need are on disk:");
    for r in k.roots.iter().take(12) {
        t += &format!("\n    {r}");
    }
    if k.roots.len() > 12 {
        t += &format!("\n    and {} more", k.roots.len() - 12);
    }
    t
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_form_reads_files_and_tags() {
        let mut f = Form {
            roots: " maps\\town.map \n\n/a.txt\nmaps/town.map".into(),
            levels: 2,
            tags: "art, big".into(),
            ..Default::default()
        };
        assert_eq!(f.roots(), ["maps/town.map", "a.txt"]);
        assert_eq!(f.follow().levels, 2);
        assert_eq!(f.follow().tags, ["art", "big"]);
        f.recursive = false;
        assert_eq!(f.follow().levels, 0);
        let k = KeptFiles {
            roots: f.roots(),
            follow: f.follow(),
            files: Default::default(),
        };
        assert_eq!(Form::of(&k).follow(), k.follow);
    }
}
