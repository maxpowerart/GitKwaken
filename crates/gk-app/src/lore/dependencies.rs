//! What a file needs and what needs it. Lore keeps this with the files, but
//! shows changes of it nowhere: they are staged at once and wait for a commit.

use super::compare::{Ask, loading};
use super::keep::{KeepDialog, words};
use super::{LoreDialog, LoreTab};
use crate::app::Shared;
use crate::dialogs::common::warning;
use egui::{Id, RichText, Ui};
use gk_lore::dependencies::only_dependencies_staged;
use gk_lore::{Dependency, Follow, LoreSnapshot, Refresh};

/// The file, whether indirect ones are listed, and the state asked about.
pub type Key = (String, bool, Option<String>, Option<String>);
/// What the file needs, and what needs it.
pub type Both = (Vec<Dependency>, Vec<Dependency>);

#[derive(Default)]
pub struct DependenciesState {
    /// The file shown; the field may hold another one that is being typed.
    pub file: String,
    typed: String,
    pub indirect: bool,
    pub ask: Ask<Key, Both>,
    needs: String,
    tags: String,
    message: String,
}

impl DependenciesState {
    pub fn open(&mut self, path: String) {
        self.typed = path.clone();
        self.file = path;
    }

    pub fn key(&self, snap: &LoreSnapshot) -> Key {
        (
            self.file.clone(),
            self.indirect,
            snap.info.revision.clone(),
            snap.info.staged.clone(),
        )
    }
}

/// Only the repository changed: the old lists stay until the new ones are there.
fn same_file(a: &Key, b: &Key) -> bool {
    (&a.0, a.1) == (&b.0, b.1)
}

/// A path as Lore wants it: from the top of the repository, with slashes.
pub fn clean(path: &str) -> String {
    path.trim()
        .replace('\\', "/")
        .trim_start_matches("./")
        .trim_matches('/')
        .to_string()
}

/// A field for a file of the working copy; true when a file was chosen. It has an
/// id of its own: lists that change above must not take the focus from it.
fn file_field(ui: &mut Ui, id: Id, tab_root: &std::path::Path, v: &mut String, hint: &str) -> bool {
    let r = ui.add(
        egui::TextEdit::singleline(v)
            .id(id)
            .hint_text(hint)
            .desired_width(360.0),
    );
    let mut done = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
    if ui.button("Browse…").clicked()
        && let Some(p) = rfd::FileDialog::new().set_directory(tab_root).pick_file()
        && let Ok(p) = p.strip_prefix(tab_root)
    {
        *v = clean(&p.to_string_lossy());
        done = true;
    }
    done
}

enum Do {
    Open(String),
    /// The file, and what it no longer needs.
    Remove(String, String),
}

pub fn show(ui: &mut Ui, tab: &mut LoreTab, snap: &LoreSnapshot, shared: &mut Shared) {
    let p = shared.palette;
    let root = tab.root.clone();
    let path = tab.path.clone();
    let id = |field: &str| Id::new(("lore-dependencies", field, &path));
    let st = &mut tab.dependencies;
    let mut keep = false;
    ui.horizontal(|ui| {
        ui.set_min_height(super::compare::ROW);
        ui.label("File:");
        let done = file_field(ui, id("file"), &root, &mut st.typed, "path/of/a/file");
        if ui.button("Show").clicked() || done {
            let p = clean(&st.typed);
            st.open(p);
            st.ask.forget();
        }
        ui.checkbox(&mut st.indirect, "Indirect ones, too")
            .on_hover_text("Also what the needed files need, and so on");
        keep = ui
            .add_enabled(
                !st.file.is_empty(),
                egui::Button::new("Keep only this file and what it needs…"),
            )
            .on_hover_text("Removes everything else from the disk, not from the repository")
            .clicked();
    });
    if only_dependencies_staged(&snap.info, &snap.files) {
        waiting(ui, id("message"), st, &tab.session);
    }
    ui.separator();
    if keep {
        let d = KeepDialog::for_file(tab);
        tab.dialog = Some(LoreDialog::KeepFiles(d));
        return;
    }
    if st.file.is_empty() {
        ui.label(
            RichText::new(
                "Enter a file, or choose File dependencies… from the menu of one in File Status.",
            )
            .color(p.muted),
        );
        return;
    }
    let lore = tab.session.lore().clone();
    let key = st.key(snap);
    let (file, indirect) = (st.file.clone(), st.indirect);
    let answer = st.ask.get_keeping(ui.ctx(), key, same_file, move || {
        let f = Follow {
            recursive: indirect,
            ..Default::default()
        };
        Ok((
            lore.dependencies(&file, false, &f)?,
            lore.dependencies(&file, true, &f)?,
        ))
    });
    let mut act = None;
    match answer {
        None => loading(ui, "Reading the dependencies…"),
        Some(Err(e)) => {
            ui.colored_label(p.removed_fg, format!("Cannot read the dependencies: {e}"));
            return;
        }
        Some(Ok((needs, needed_by))) => {
            let half = ((ui.available_height() - 90.0) / 2.0).max(80.0);
            let file = &st.file;
            list(ui, "needs", file, needs, half, p.muted, |d| {
                (file.clone(), d.path.clone())
            })
            .into_iter()
            .chain(list(ui, "needed-by", file, needed_by, half, p.muted, |d| {
                (d.path.clone(), file.clone())
            }))
            .for_each(|a| act = Some(a));
        }
    }
    ui.separator();
    let mut add = false;
    ui.horizontal(|ui| {
        ui.set_min_height(super::compare::ROW);
        ui.label("It also needs:");
        add = file_field(
            ui,
            id("needs"),
            &root,
            &mut st.needs,
            "path/of/another/file",
        );
        ui.label("Tags:");
        ui.add(
            egui::TextEdit::singleline(&mut st.tags)
                .id(id("tags"))
                .hint_text("optional")
                .desired_width(120.0),
        );
        let can = !st.needs.trim().is_empty();
        let pressed = ui.add_enabled(can, egui::Button::new("Add")).clicked();
        add = pressed || (can && add);
    });
    if add {
        let (file, needs) = (st.file.clone(), clean(&st.needs));
        let tags = words(&st.tags);
        st.needs.clear();
        tab.session.run_op(
            format!("Add dependency of {file}"),
            Refresh::FILES,
            move |l, c, e| {
                l.add_dependencies(&file, std::slice::from_ref(&needs), &tags, c, e)
                    .map(|_| String::new())
            },
        );
    }
    match act {
        Some(Do::Open(p)) => st.open(p),
        Some(Do::Remove(file, needs)) => tab.session.run_op(
            format!("Remove dependency of {file}"),
            Refresh::FILES,
            move |l, c, e| {
                l.remove_dependency(&file, &needs, c, e)
                    .map(|_| String::new())
            },
        ),
        None => {}
    }
}

/// Changed dependencies without a staged file: the commit box cannot commit
/// them.
fn waiting(ui: &mut Ui, id: Id, st: &mut DependenciesState, s: &gk_lore::LoreSession) {
    ui.add_space(4.0);
    warning(
        ui,
        "Changed dependencies wait for a commit. The next commit of files takes them along, or:",
    );
    ui.horizontal(|ui| {
        ui.add(
            egui::TextEdit::singleline(&mut st.message)
                .id(id)
                .hint_text("Commit message")
                .desired_width(360.0),
        );
        let m = st.message.trim().to_string();
        if ui
            .add_enabled(!m.is_empty(), egui::Button::new("Commit dependencies"))
            .clicked()
        {
            st.message.clear();
            s.run_op("Commit dependencies", Refresh::ALL, move |l, c, e| {
                l.commit_dependencies(&m, c, e).map(|_| String::new())
            });
        }
    });
}

fn list(
    ui: &mut Ui,
    id: &str,
    file: &str,
    all: &[Dependency],
    height: f32,
    muted: egui::Color32,
    edge: impl Fn(&Dependency) -> (String, String),
) -> Option<Do> {
    let needs = id == "needs";
    ui.label(
        RichText::new(match (needs, all.is_empty()) {
            (true, false) => format!("{file} needs ({}):", all.len()),
            (true, true) => format!("{file} needs no other file."),
            (false, false) => format!("Needed by ({}):", all.len()),
            (false, true) => "No file needs it.".into(),
        })
        .strong(),
    );
    let mut act = None;
    let h = ui.spacing().interact_size.y;
    egui::ScrollArea::vertical()
        .id_salt(("lore-dependencies", id))
        .max_height(height)
        .auto_shrink([false, true])
        .show_rows(ui, h, all.len(), |ui, range| {
            for d in &all[range] {
                ui.horizontal(|ui| {
                    ui.set_height(h);
                    // Indirect ones belong to another file.
                    if d.depth == 0 {
                        if ui.small_button("Remove").clicked() {
                            let (a, b) = edge(d);
                            act = Some(Do::Remove(a, b));
                        }
                    } else {
                        ui.label(RichText::new("indirect").color(muted));
                    }
                    if ui
                        .link(&d.path)
                        .on_hover_text("Show its dependencies")
                        .clicked()
                    {
                        act = Some(Do::Open(d.path.clone()));
                    }
                    if !d.tags.is_empty() {
                        ui.label(RichText::new(d.tags.join(", ")).color(muted));
                    }
                });
            }
        });
    ui.add_space(6.0);
    act
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_cleaned() {
        assert_eq!(clean(" .\\maps\\town.map "), "maps/town.map");
        assert_eq!(clean("/a/b/"), "a/b");
        assert_eq!(clean("  "), "");
    }

    /// Other lines above the field while somebody types in it.
    #[test]
    fn a_reload_does_not_take_the_focus() {
        let ctx = egui::Context::default();
        let id = Id::new("field");
        let mut v = String::new();
        let mut frame = |lines: usize, events: Vec<egui::Event>| {
            let input = egui::RawInput {
                events,
                ..Default::default()
            };
            let _ = ctx.run_ui(input, |ui| {
                for _ in 0..lines {
                    ui.label("line");
                }
                ui.horizontal(|ui| file_field(ui, id, std::path::Path::new("."), &mut v, ""));
            });
        };
        frame(1, vec![]);
        ctx.memory_mut(|m| m.request_focus(id));
        frame(1, vec![egui::Event::Text("maps/".into())]);
        frame(3, vec![]);
        frame(3, vec![egui::Event::Text("town.map".into())]);
        assert_eq!(v, "maps/town.map");
    }

    #[test]
    fn the_old_list_stays_while_the_same_file_is_read_again() {
        let ctx = egui::Context::default();
        let key =
            |file: &str, staged: &str| -> Key { (file.into(), false, None, Some(staged.into())) };
        let mut ask = Ask::known(key("a", "1"), Ok(1));
        let slow = || {
            std::thread::sleep(std::time::Duration::from_millis(200));
            Ok(2)
        };
        let now = ask.get_keeping(&ctx, key("a", "2"), same_file, slow);
        assert!(matches!(now, Some(Ok(1))));
        assert!(
            ask.get_keeping(&ctx, key("b", "2"), same_file, slow)
                .is_none()
        );
    }
}
