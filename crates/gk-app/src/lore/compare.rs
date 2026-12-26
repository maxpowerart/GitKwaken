//! What one branch changed and another one does not have, file by file.

use super::{LoreCmd, LoreTab, plural};
use crate::app::Shared;
use crate::dialogs::common::{Task, warning};
use crate::views::diff::DiffView;
use crate::views::history::{in_rect, split, table};
use egui::{Context, Id, Rect, RichText, Ui, pos2};
use gk_core::content::DiffTarget;
use gk_lore::client::DiffOptions;
use gk_lore::{BranchDiff, LoreSnapshot, MergeOutcome};
use gk_status::{Conflict, Kind};

/// The answer to the last question, asked in the background.
pub struct Ask<K, T> {
    key: Option<K>,
    task: Option<Task<Result<T, String>>>,
    answer: Option<Result<T, String>>,
}

impl<K, T> Default for Ask<K, T> {
    fn default() -> Self {
        Self {
            key: None,
            task: None,
            answer: None,
        }
    }
}

impl<K: PartialEq, T: Send + 'static> Ask<K, T> {
    /// `None` while the answer for `key` is not there yet.
    pub fn get(
        &mut self,
        ctx: &Context,
        key: K,
        f: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
    ) -> Option<&Result<T, String>> {
        self.get_keeping(ctx, key, |_, _| false, f)
    }

    /// Like [`Self::get`], but the old answer stays until the new one is
    /// there when `same` says that both keys ask for the same thing.
    pub fn get_keeping(
        &mut self,
        ctx: &Context,
        key: K,
        same: impl FnOnce(&K, &K) -> bool,
        f: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
    ) -> Option<&Result<T, String>> {
        if self.key.as_ref() != Some(&key) {
            if !self.key.as_ref().is_some_and(|k| same(k, &key)) {
                self.answer = None;
            }
            self.key = Some(key);
            self.task = Some(Task::spawn(ctx, move || f().map_err(|e| format!("{e:#}"))));
        }
        if let Some(r) = self.task.as_mut().and_then(Task::take) {
            self.answer = Some(r);
            self.task = None;
        }
        self.answer.as_ref()
    }

    /// The answer to the last question, as far as [`Self::get`] saw it.
    pub fn last(&self) -> Option<&Result<T, String>> {
        self.answer.as_ref()
    }

    /// Asks again at the next [`Self::get`].
    pub fn forget(&mut self) {
        *self = Self::default();
    }

    #[cfg(test)]
    pub fn known(key: K, answer: Result<T, String>) -> Self {
        Self {
            key: Some(key),
            task: None,
            answer: Some(answer),
        }
    }
}

pub fn loading(ui: &mut Ui, text: &str) {
    ui.horizontal(|ui| {
        ui.spinner();
        ui.label(RichText::new(text).weak());
    });
}

/// Two branches and where they are: a push or commit asks again.
pub type Key = (String, String, Vec<Option<String>>);

#[derive(Default)]
pub struct CompareState {
    pub source: Option<String>,
    pub target: Option<String>,
    pub ask: Ask<Key, BranchDiff>,
    file: Option<String>,
    diff: DiffView,
}

pub fn key(snap: &LoreSnapshot, source: &str, target: &str) -> Key {
    let ends = snap
        .branches
        .iter()
        .chain(&snap.remote.branches)
        .filter(|b| b.name == source || b.name == target)
        .map(|b| b.latest.clone())
        .collect();
    (source.into(), target.into(), ends)
}

/// High enough for a button: every item of a line is then centred alike.
pub const ROW: f32 = 26.0;

pub fn show(ui: &mut Ui, tab: &mut LoreTab, snap: &LoreSnapshot, shared: &mut Shared) {
    let p = shared.palette;
    let names: Vec<String> = super::sidebar::all_branches(snap)
        .into_iter()
        .map(|b| b.name)
        .collect();
    let st = &mut tab.compare;
    for side in [&mut st.source, &mut st.target] {
        // Archived meanwhile.
        if side.as_ref().is_some_and(|s| !names.contains(s)) {
            *side = None;
        }
    }
    if st.target.is_none() && st.source.as_ref() != Some(&snap.info.branch) {
        st.target = Some(snap.info.branch.clone());
    }
    let mut again = false;
    ui.horizontal(|ui| {
        ui.set_min_height(ROW);
        let pick = |ui: &mut Ui, id: &str, v: &mut Option<String>| {
            egui::ComboBox::from_id_salt((id, &tab.path))
                .width(200.0)
                .selected_text(v.as_deref().unwrap_or("Choose a branch"))
                .show_ui(ui, |ui| {
                    for n in &names {
                        ui.selectable_value(v, Some(n.clone()), n);
                    }
                });
        };
        ui.label("Changes in");
        pick(ui, "lore-compare-source", &mut st.source);
        ui.label("that are not in");
        pick(ui, "lore-compare-target", &mut st.target);
        if ui
            .button("Swap")
            .on_hover_text("Compare the other way round")
            .clicked()
        {
            std::mem::swap(&mut st.source, &mut st.target);
        }
        again = ui.button("Refresh").clicked();
    });
    ui.add_space(4.0);
    if again {
        st.ask.forget();
    }
    let muted = |ui: &mut Ui, t: &str| {
        ui.label(RichText::new(t).color(p.muted));
    };
    let (Some(source), Some(target)) = (st.source.clone(), st.target.clone()) else {
        muted(ui, "Choose two branches to compare.");
        return;
    };
    if source == target {
        muted(ui, "Choose two different branches.");
        return;
    }
    let lore = tab.session.lore().clone();
    let (s, t) = (source.clone(), target.clone());
    let answer = st.ask.get(ui.ctx(), key(snap, &source, &target), move || {
        lore.compare_branches(&s, &t)
    });
    let d = match answer {
        None => return loading(ui, "Comparing…"),
        Some(Err(e)) => {
            ui.colored_label(p.removed_fg, format!("Cannot compare the branches: {e}"));
            return;
        }
        Some(Ok(d)) => d,
    };
    if d.files.is_empty() {
        muted(
            ui,
            &format!("{target} already has everything {source} changed."),
        );
        return;
    }
    let mut merge = false;
    ui.horizontal(|ui| {
        ui.set_min_height(ROW);
        let n = d.files.len();
        ui.label(format!("{n} file{} changed.", plural(n)));
        match d.conflicts() {
            0 => {
                ui.label("A merge has no conflicts.");
            }
            n => warning(ui, format!("{n} would conflict in a merge.")),
        }
        if target == snap.info.branch {
            merge = ui
                .add_enabled(
                    !snap.info.merging(),
                    egui::Button::new(format!("Merge into {target}…")),
                )
                .clicked();
        }
    });
    let i = st
        .file
        .as_ref()
        .and_then(|f| d.files.iter().position(|x| &x.path == f))
        .unwrap_or(0);
    let id = Id::new(("lore-compare-split", &tab.path));
    let share = &mut tab.state.layout.detail_split;
    let (left, right) = split(ui, id, share, false, 140.0);
    let picked = in_rect(ui, left, "lore-compare-files", |ui| files(ui, d, i, shared));
    in_rect(ui, right, "lore-compare-diff", |ui| {
        let f = &d.files[i];
        match f.merge {
            MergeOutcome::Conflict => warning(
                ui,
                format!("{target} changed this file, too: a merge will ask what to take."),
            ),
            MergeOutcome::Automatic => muted(
                ui,
                &format!("{target} changed other places of this file: a merge joins both."),
            ),
            MergeOutcome::Clean => {}
        }
        let what = d.diff_of(f);
        let session = &tab.session;
        st.diff.show_loaded(
            ui,
            &DiffTarget::Blobs {
                path: f.path.clone(),
                old: d.base.as_deref().and_then(super::history::id_of),
                new: super::history::id_of(&d.revision),
            },
            0,
            |ignore_whitespace, context| {
                let o = DiffOptions {
                    context,
                    ignore_whitespace,
                };
                session.diff(&what, 0, o)
            },
            shared,
        );
    });
    if picked.is_some() {
        st.file = picked;
    }
    if merge {
        tab.exec(&ui.ctx().clone(), LoreCmd::Merge(Some(source)), shared);
    }
}

/// The files with their kind; returns the one that was picked.
fn files(ui: &mut Ui, d: &BranchDiff, current: usize, shared: &Shared) -> Option<String> {
    let p = shared.palette;
    let id = ui.id().with("list");
    let n = d.files.len();
    let mut scroll = None;
    let mut select = None;
    if ui.memory(|m| m.has_focus(id)) {
        for (key, _) in table::nav_keys(ui) {
            if let Some(t) = crate::views::history::selection::nav_target(key, Some(current), n, 10)
            {
                select = Some(t);
                scroll = Some(table::ScrollTo::Reveal(t));
            }
        }
    }
    let focused = ui.memory(|m| m.has_focus(id));
    let k = crate::theme::text_scale(ui.style());
    let font = egui::TextStyle::Body.resolve(ui.style());
    let row_h = (ui.ctx().fonts_mut(|f| f.row_height(&font))
        + crate::theme::Density::of(shared.settings.compact).file_row_pad())
    .round();
    let visuals = ui.visuals().clone();
    let out = table::virtual_list(ui, id, n, row_h, scroll, |f, range| {
        for row in range {
            let file = &d.files[row];
            let rect = f.row_rect(row);
            let bg = table::paint_row_bg(f, row, rect, row == current, focused, &p, &visuals);
            let kind = match file.merge {
                MergeOutcome::Conflict => Kind::Conflict(Conflict::BothModified),
                _ => file.action.kind(),
            };
            crate::views::file_status::badge::paint(
                f.painter,
                pos2(rect.left() + 4.0, rect.center().y),
                kind,
                crate::util::status_color(&p, kind),
                bg,
                p.dark,
                k,
            );
            let text = match &file.from {
                Some(o) => format!("{}  ← {o}", file.path),
                None => file.path.clone(),
            };
            let cell = Rect::from_min_max(pos2(rect.left() + 18.0 * k, rect.top()), rect.max);
            let color = crate::contrast::text_on(visuals.text_color(), bg);
            table::cell_text(f.painter, cell, text, &font, color);
        }
    });
    if let Some((row, _)) = out.clicked {
        select = Some(row);
    }
    if out.secondary.is_some() {
        select = out.secondary;
    }
    let picked = select.map(|r| d.files[r].path.clone());
    let path = d.files[current].path.clone();
    out.response.context_menu(|ui| {
        if ui.button("Copy path").clicked() {
            ui.ctx().copy_text(path);
            ui.close();
        }
    });
    picked
}
