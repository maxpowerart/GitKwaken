//! Choosing which folders of a repository are on disk: a tree with check
//! boxes that reads each folder when it is opened.

use crate::dialogs::common::{Ctl, Outcome, Task, error, hint, modal, warning};
use egui::{Context, RichText, Ui};
use gk_cli::{CancelToken, CommandLog};
use gk_lore::client::Listing;
use gk_lore::event::size;
use gk_lore::{Folders, Lore, LoreSession, LoreSnapshot, Refresh, TreeNode, View};
use std::collections::{HashMap, HashSet};

type Read = Result<Vec<TreeNode>, String>;

enum Node {
    Loading(Task<Read>),
    Ready(Read),
}

/// Folders of a revision, as far as they were opened.
struct Tree {
    lore: Lore,
    /// Keeps the temporary listing the tree is read from.
    _listing: Option<Listing>,
    nodes: HashMap<String, Node>,
    open: HashSet<String>,
}

struct Row {
    path: String,
    depth: usize,
    size: Option<u64>,
    note: Option<String>,
}

impl Tree {
    fn new(lore: Lore, listing: Option<Listing>) -> Self {
        Self {
            lore,
            _listing: listing,
            nodes: HashMap::new(),
            open: HashSet::new(),
        }
    }

    fn load(&mut self, ctx: &Context, path: &str) {
        if !self.nodes.contains_key(path) {
            let (lore, p) = (self.lore.clone(), path.to_string());
            let task = Task::spawn(ctx, move || lore.folder(&p).map_err(|e| format!("{e:#}")));
            self.nodes.insert(path.to_string(), Node::Loading(task));
        }
    }

    fn poll(&mut self, ctx: &Context) {
        self.load(ctx, "");
        for n in self.nodes.values_mut() {
            if let Node::Loading(t) = n
                && let Some(r) = t.take()
            {
                *n = Node::Ready(r);
            }
        }
    }

    fn children(&self, path: &str) -> Option<&Read> {
        match self.nodes.get(path) {
            Some(Node::Ready(r)) => Some(r),
            _ => None,
        }
    }

    fn rows(&self, parent: &str, depth: usize, out: &mut Vec<Row>) {
        let note = |text: String| Row {
            path: String::new(),
            depth,
            size: None,
            note: Some(text),
        };
        match self.children(parent) {
            None => out.push(note("Loading…".into())),
            Some(Err(e)) => out.push(note(e.clone())),
            Some(Ok(all)) => {
                let before = out.len();
                for n in all.iter().filter(|n| n.dir) {
                    out.push(Row {
                        path: n.path.clone(),
                        depth,
                        size: Some(n.size),
                        note: None,
                    });
                    if self.open.contains(&n.path) {
                        self.rows(&n.path, depth + 1, out);
                    }
                }
                if out.len() == before {
                    out.push(note("(no folders in it)".into()));
                }
            }
        }
    }

    /// Bytes of what is chosen below `path`; false when folders with
    /// exceptions were not read yet.
    fn chosen(&self, path: &str, f: &Folders) -> (u64, bool) {
        let Some(Ok(all)) = self.children(path) else {
            return (0, false);
        };
        let mut sum = (0, true);
        for n in all {
            let part = if n.dir && f.mixed(&n.path) {
                self.chosen(&n.path, f)
            } else {
                // Files beside the top folders are always there.
                let on = f.has(&n.path) || !n.dir && path.is_empty();
                (if on { n.size } else { 0 }, true)
            };
            sum = (sum.0 + part.0, sum.1 && part.1);
        }
        sum
    }

    fn total(&self) -> Option<u64> {
        let all = self.children("")?.as_ref().ok()?;
        Some(all.iter().map(|n| n.size).sum())
    }
}

enum State {
    Listing(Task<Result<Listing, (bool, String)>>, CancelToken),
    Tree(Tree),
    /// Whether the server wants a login, and what it said.
    Failed(bool, String),
}

pub struct Picker {
    state: State,
    pub folders: Folders,
}

impl Drop for Picker {
    fn drop(&mut self) {
        if let State::Listing(_, c) = &self.state {
            c.cancel();
        }
    }
}

impl Picker {
    /// The folders of a working copy's revision.
    pub fn local(lore: Lore, folders: Folders) -> Self {
        Self {
            state: State::Tree(Tree::new(lore, None)),
            folders,
        }
    }

    /// The folders of a repository on a server.
    pub fn remote(ctx: &Context, url: &str, branch: &str, log: CommandLog) -> Self {
        let cancel = CancelToken::new();
        let (c, url, branch) = (cancel.clone(), url.to_string(), branch.to_string());
        let task = Task::spawn(ctx, move || {
            let branch = Some(branch.as_str()).filter(|b| !b.is_empty());
            Lore::new(std::env::temp_dir(), log)
                .listing(&url, branch, &c)
                .map_err(|e| {
                    let login = e
                        .downcast_ref::<gk_lore::LoreError>()
                        .is_some_and(gk_lore::LoreError::not_authenticated);
                    (login, format!("{e:#}"))
                })
        });
        Self {
            state: State::Listing(task, cancel),
            folders: Folders::default(),
        }
    }

    /// The list could not be read for want of a login.
    pub fn wants_login(&self) -> bool {
        matches!(self.state, State::Failed(true, _))
    }

    pub fn ready(&self) -> bool {
        matches!(&self.state, State::Tree(t) if matches!(t.children(""), Some(Ok(_))))
    }

    pub fn any(&self) -> bool {
        self.folders.chosen().next().is_some()
    }

    pub fn show(&mut self, ui: &mut Ui) {
        if let State::Listing(t, _) = &mut self.state
            && let Some(r) = t.take()
        {
            self.state = match r {
                Ok(l) => State::Tree(Tree::new(l.lore().clone(), Some(l))),
                Err((login, e)) => State::Failed(login, e),
            };
        }
        let tree = match &mut self.state {
            State::Listing(..) => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Reading the list of folders from the server…");
                });
                return;
            }
            State::Failed(_, e) => {
                error(ui, e.clone());
                return;
            }
            State::Tree(t) => t,
        };
        tree.poll(ui.ctx());
        let mut rows = Vec::new();
        tree.rows("", 0, &mut rows);
        let muted = ui.visuals().weak_text_color();
        let h = ui.spacing().interact_size.y;
        egui::Frame::group(ui.style())
            .inner_margin(egui::Margin::same(4))
            .show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .id_salt("lore-folders")
                    .max_height(260.0)
                    .auto_shrink([false, true])
                    .show_rows(ui, h, rows.len(), |ui, range| {
                        for r in &rows[range] {
                            row(ui, h, tree, &mut self.folders, r, muted);
                        }
                    });
            });
        if let Some(all) = tree.total() {
            let (n, exact) = tree.chosen("", &self.folders);
            let least = if exact { "" } else { "at least " };
            ui.label(format!("{least}{} of {}", size(n), size(all)));
        }
        hint(
            ui,
            "The files beside the top folders are always there. Sizes are of the files, a \
             download is usually smaller.",
        );
    }
}

fn row(ui: &mut Ui, h: f32, tree: &mut Tree, f: &mut Folders, r: &Row, muted: egui::Color32) {
    ui.horizontal(|ui| {
        ui.set_height(h);
        ui.add_space(18.0 * r.depth as f32);
        if let Some(n) = &r.note {
            ui.add_space(22.0);
            ui.label(RichText::new(n).color(muted));
            return;
        }
        let open = tree.open.contains(&r.path);
        let arrow = egui::Button::new(if open { "⏷" } else { "⏵" }).frame(false);
        if ui.add_sized([16.0, h], arrow).clicked() {
            if open {
                tree.open.remove(&r.path);
            } else {
                tree.open.insert(r.path.clone());
                tree.load(ui.ctx(), &r.path);
            }
        }
        let name = r.path.rsplit('/').next().unwrap_or(&r.path);
        let mixed = f.mixed(&r.path);
        let mut on = f.has(&r.path);
        let can = Folders::can_name(&r.path);
        let b = egui::Checkbox::new(&mut on, name).indeterminate(mixed);
        let c = ui
            .add_enabled(can, b)
            .on_disabled_hover_text("Its name would mean something else in Lore's rules");
        if c.changed() {
            // From "some of it" to all of it.
            f.set(&r.path, on || mixed);
        }
        if let Some(s) = r.size {
            ui.label(RichText::new(size(s)).color(muted));
        }
    });
}

#[derive(PartialEq, Clone, Copy)]
enum Choice {
    All,
    Folders,
    Rules,
}

/// Which folders a working copy has on disk.
pub struct FoldersDialog {
    choice: Choice,
    picker: Picker,
    /// Rules somebody wrote, which cannot be shown as folders.
    rules: Option<String>,
}

/// Changed files that would leave the disk; Lore refuses then.
fn in_the_way(snap: &LoreSnapshot, new: &View) -> Vec<String> {
    let View::Folders(f) = new else {
        return Vec::new();
    };
    snap.files
        .unstaged
        .iter()
        .filter(|e| match e.path.rsplit_once('/') {
            Some((dir, _)) => !f.has(dir),
            None => false,
        })
        .map(|e| e.path.clone())
        .collect()
}

impl FoldersDialog {
    pub fn new(s: &LoreSession, snap: &LoreSnapshot) -> Self {
        let (choice, folders, rules) = match &*snap.view {
            View::All => (Choice::All, Folders::default(), None),
            View::Folders(f) => (Choice::Folders, f.clone(), None),
            View::Rules(t) => (Choice::Rules, Folders::default(), Some(t.clone())),
        };
        Self {
            choice,
            picker: Picker::local(s.lore().clone(), folders),
            rules,
        }
    }

    fn view(&self) -> View {
        match self.choice {
            Choice::All => View::All,
            Choice::Folders => View::Folders(self.picker.folders.clone()),
            Choice::Rules => View::Rules(self.rules.clone().unwrap_or_default()),
        }
    }

    fn body(&mut self, ui: &mut Ui, ctl: &mut Ctl, snap: &LoreSnapshot) {
        ui.radio_value(&mut self.choice, Choice::All, "Everything");
        ui.radio_value(
            &mut self.choice,
            Choice::Folders,
            "Only these folders and what is in them",
        );
        if self.rules.is_some() {
            ui.radio_value(&mut self.choice, Choice::Rules, "The rules in .lore/view");
        }
        match self.choice {
            Choice::Folders => self.picker.show(ui),
            Choice::Rules => {
                if let Some(t) = &self.rules {
                    egui::ScrollArea::vertical()
                        .max_height(160.0)
                        .show(ui, |ui| ui.label(RichText::new(t).monospace()));
                    hint(ui, "Edited by hand, for example with lore sync --view.");
                }
            }
            Choice::All => {}
        }
        ui.add_space(4.0);
        let new = self.view();
        let both = snap.ahead_behind().is_some_and(|(a, b)| a > 0 && b > 0);
        let stuck = in_the_way(snap, &new);
        let why = if snap.info.merging() {
            "A merge is in progress: commit or abort it first."
        } else if !snap.files.staged.is_empty() {
            "Files are staged: commit or unstage them first."
        } else if both {
            "You and the server both have new revisions of this branch: sync first."
        } else if !stuck.is_empty() {
            "These changed files would leave the disk. Commit or discard them first:"
        } else {
            ""
        };
        if !why.is_empty() {
            warning(ui, why);
            super::dialogs::file_list(ui, stuck);
            ctl.invalid();
        } else if self.choice == Choice::Folders && !self.picker.any() {
            hint(ui, "Choose at least one folder.");
            ctl.invalid();
        } else if new == *snap.view {
            ctl.invalid();
        } else {
            ui.label(
                "Lore syncs the branch to its newest revision, downloads what is missing and \
                 removes unchanged files that are no longer chosen. They stay in the repository.",
            );
        }
    }

    pub fn show(&mut self, ctx: &Context, s: &LoreSession, snap: &LoreSnapshot) -> Outcome {
        let (out, ()) = modal(
            ctx,
            "lore-folders",
            "Folders on disk",
            520.0,
            "Apply",
            |ui, ctl| self.body(ui, ctl, snap),
        );
        if out == Outcome::Ok {
            let view = self.view();
            s.run_op("Change folders on disk", Refresh::ALL, move |l, c, e| {
                l.set_view(&view, c, e).map(|_| String::new())
            });
        }
        out
    }
}

/// What a partial copy has, for the status bar.
pub fn describe(v: &View) -> String {
    match v {
        View::All => String::new(),
        View::Rules(_) if let Some(k) = gk_lore::KeptFiles::of(v) => super::keep::describe(&k),
        View::Rules(_) => "Only the files chosen by the rules in .lore/view are on disk.".into(),
        View::Folders(f) => {
            let all: Vec<&str> = f.chosen().collect();
            let mut t = String::from("Only these folders are on disk:");
            for p in all.iter().take(12) {
                t += &format!("\n    {p}");
            }
            if all.len() > 12 {
                t += &format!("\n    and {} more", all.len() - 12);
            }
            t
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree() -> Tree {
        let n = |path: &str, dir, size| TreeNode {
            path: path.into(),
            dir,
            size,
        };
        let mut t = Tree::new(Lore::new(".", CommandLog::default()), None);
        let top = vec![
            n("art", true, 1000),
            n("src", true, 30),
            n("read.me", false, 5),
        ];
        let src = vec![
            n("src/core", true, 10),
            n("src/ui", true, 15),
            n("src/a.c", false, 5),
        ];
        t.nodes.insert(String::new(), Node::Ready(Ok(top)));
        t.nodes.insert("src".into(), Node::Ready(Ok(src)));
        t
    }

    #[test]
    fn sizes_of_a_choice() {
        let t = tree();
        assert_eq!(t.total(), Some(1035));
        assert_eq!(t.chosen("", &Folders::default()), (5, true), "top files");
        let mut f = Folders::of(&["src"]);
        assert_eq!(t.chosen("", &f), (35, true));
        f.set("src/ui", false);
        assert_eq!(t.chosen("", &f), (20, true));
        // An exception in a folder that was not opened.
        let mut f = Folders::of(&["art"]);
        f.set("art/raw", false);
        assert_eq!(t.chosen("", &f), (5, false));
    }

    #[test]
    fn rows_follow_the_open_folders() {
        let mut t = tree();
        let rows = |t: &Tree| {
            let mut v = Vec::new();
            t.rows("", 0, &mut v);
            v.iter()
                .map(|r| (r.depth, r.note.clone().unwrap_or(r.path.clone())))
                .collect::<Vec<_>>()
        };
        let own = |v: &[(usize, &str)]| -> Vec<(usize, String)> {
            v.iter().map(|(d, p)| (*d, p.to_string())).collect()
        };
        assert_eq!(rows(&t), own(&[(0, "art"), (0, "src")]));
        t.open.insert("src".into());
        t.open.insert("art".into());
        assert_eq!(
            rows(&t),
            own(&[
                (0, "art"),
                (1, "Loading…"),
                (0, "src"),
                (1, "src/core"),
                (1, "src/ui")
            ])
        );
    }
}
