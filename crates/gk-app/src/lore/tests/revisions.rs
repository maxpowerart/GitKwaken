//! Pages of files and what is done with a revision of the history.

use super::*;

/// The color a text is painted in.
fn color_of(s: &egui::Shape, text: &str) -> Option<egui::Color32> {
    match s {
        egui::Shape::Text(t) if t.galley.text() == text => {
            Some(t.galley.job.sections[0].format.color)
        }
        egui::Shape::Vec(v) => v.iter().find_map(|s| color_of(s, text)),
        _ => None,
    }
}

#[test]
fn revisions_only_on_the_server_are_faded() {
    let mut ui = Ui::new("incoming");
    let mut snap = sample_snapshot();
    let theirs = |n: i64| Revision {
        hash: hash(n + 100),
        number: n,
        message: format!("Theirs {n}"),
        ..Default::default()
    };
    // Both sides have a #30.
    snap.incoming = Arc::new(vec![theirs(31), theirs(30)]);
    let mut tab = tab_with(&ui.root.clone(), snap.clone());
    tab.view = LoreView::History;
    let t = ui.frames(&mut tab);
    let at = |s: &str| t.find(s).unwrap_or_else(|| panic!("{s} in:\n{t}"));
    assert!(at("Theirs 31") < at("Theirs 30") && at("Theirs 30") < at("Change 30"));
    assert_eq!(tab.history.selected, Some(hash(30)), "the newest one here");

    let mut colors = Vec::new();
    ui.with(|ctx, shared| {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1400.0, 900.0),
            )),
            ..Default::default()
        };
        let o = ctx.run_ui(input, |ui| tab.show(ui, shared));
        colors = ["Theirs 31", "Change 28"]
            .map(|t| o.shapes.iter().find_map(|s| color_of(&s.shape, t)).unwrap())
            .to_vec();
    });
    let light = |c: egui::Color32| c.r() as u32 + c.g() as u32 + c.b() as u32;
    assert!(light(colors[0]) < light(colors[1]), "{colors:?} on dark");

    // It can be looked at, but the branch cannot be reset to it.
    tab.history.selected = Some(hash(131));
    history::ask_reset(&mut tab, &snap);
    assert!(tab.dialog.is_none());
}
use crate::lore::pages::{self, FileAct, Page};
use crate::lore::revision_ops::{self, Act, BisectAct, Ops, RevisionDialog};
use gk_lore::{Apply, BisectStep, FileRevision};

/// The entries of the menu of revision `n`; those that are off with a "-".
fn menu(ui: &mut Ui, ops: &Ops, snap: &LoreSnapshot, n: i64) -> Vec<String> {
    let r = snap.history.iter().find(|r| r.number == n).unwrap().clone();
    let mut out = Vec::new();
    ui.with(|ctx, _| {
        ctx.enable_accesskit();
        let o = ctx.run_ui(Default::default(), |ui| {
            revision_ops::menu(ui, ops, snap, &r);
        });
        let nodes = o.platform_output.accesskit_update.unwrap().nodes;
        for (_, n) in nodes {
            if let Some(l) = n
                .label()
                .filter(|_| n.role() == egui::accesskit::Role::Button)
            {
                out.push(format!("{}{l}", if n.is_disabled() { "-" } else { "" }));
            }
        }
    });
    out
}

fn on(menu: &[String], label: &str) -> bool {
    let off = format!("-{label}");
    assert!(
        menu.iter().any(|l| l == label || *l == off),
        "{label} in {menu:?}"
    );
    menu.iter().any(|l| l == label)
}

fn clean() -> LoreSnapshot {
    let mut snap = sample_snapshot();
    snap.files = Arc::default();
    snap
}

/// Runs a menu entry for revision `n`.
fn act(ui: &mut Ui, tab: &mut LoreTab, n: i64, a: Act) {
    let snap = tab.session.snapshot();
    tab.history.selected = Some(hash(n));
    ui.with(|ctx, _| revision_ops::run(ctx, tab, &snap, a));
}

#[test]
fn a_revision_offers_what_can_be_done_with_it() {
    let mut ui = Ui::new("rev-menu");
    let ops = Ops::default();
    let snap = sample_snapshot();
    // The newest one, not pushed.
    let m = menu(&mut ui, &ops, &snap, 30);
    assert!(on(&m, "Change the message…") && on(&m, "Revert…"));
    assert!(!on(&m, "Restore this revision…") && !on(&m, "Bisect from here…"));
    assert!(!on(&m, "Cherry-pick…"), "it is here already");
    let m = menu(&mut ui, &ops, &snap, 20);
    assert!(!on(&m, "Change the message…"), "only the newest");
    assert!(on(&m, "Restore this revision…") && on(&m, "Bisect from here…"));
    assert!(on(&m, "Compare with #30 (the working copy's)"));

    // Pushed, or nobody knows.
    for (what, pushed) in [("pushed", true), ("offline", false)] {
        let mut s = snap.clone();
        let mut r = (*s.remote).clone();
        let st = r.status.as_mut().unwrap();
        if pushed {
            (st.remote, st.local_ahead) = (Some(hash(30)), false);
        } else {
            st.remote_available = false;
        }
        s.remote = Arc::new(r);
        let m = menu(&mut ui, &ops, &s, 30);
        assert!(!on(&m, "Change the message…"), "{what}");
    }

    // The history of another branch.
    let mut s = snap.clone();
    s.history_query.branch = Some("feature/trees".into());
    let m = menu(&mut ui, &ops, &s, 20);
    assert!(on(&m, "Cherry-pick…"));
    assert!(!on(&m, "Revert…") && !on(&m, "Restore this revision…"));
}

#[test]
fn a_revert_says_what_it_does_and_what_stops_it() {
    let mut ui = Ui::new("rev-revert");
    let root = ui.root.clone();
    let mut tab = tab_with(&root, clean());
    act(&mut ui, &mut tab, 30, Act::Apply(Apply::Revert));
    let t = ui.frames(&mut tab);
    has(&t, &["Change 30", "Revert \"Change 30\"", "back on main"]);
    assert!(!t.contains("Files are staged"));

    let mut tab = tab_with(&root, sample_snapshot());
    act(&mut ui, &mut tab, 30, Act::Apply(Apply::Revert));
    has(&ui.frames(&mut tab), &["Files are staged"]);

    // Lore would leave out what is not on disk here without a word.
    let mut snap = clean();
    snap.view = Arc::new(gk_lore::View::Folders(gk_lore::Folders::of(&["src"])));
    let mut tab = tab_with(&root, snap);
    act(&mut ui, &mut tab, 30, Act::Apply(Apply::Revert));
    let t = ui.frames(&mut tab);
    has(&t, &["only a part of the repository", "Left out:"]);
    has(&t, &["maps/forest.map"]);
}

#[test]
fn a_restore_tells_that_it_pushes() {
    let mut ui = Ui::new("rev-restore");
    let mut tab = tab_with(&ui.root.clone(), clean());
    act(&mut ui, &mut tab, 20, Act::Restore);
    let t = ui.frames(&mut tab);
    has(&t, &["Restore and push", "on the server at once"]);
    has(&t, &["is not the same here and on the server"]);
    has(&t, &["Restore revision #20: Change 20"]);
}

#[test]
fn a_message_can_change_until_it_is_pushed() {
    let mut ui = Ui::new("rev-amend");
    let mut tab = tab_with(&ui.root.clone(), clean());
    act(&mut ui, &mut tab, 30, Act::Amend);
    assert!(matches!(
        &tab.dialog,
        Some(LoreDialog::Revision(RevisionDialog::Amend { message, .. }))
            if message.starts_with("Change 30")
    ));
    let t = ui.frames(&mut tab);
    has(&t, &["Only the message changes"]);
    assert!(!t.contains("on the server already"));
}

#[test]
fn a_stopped_revert_is_finished_or_aborted() {
    let mut snap = clean();
    let mut f = entry("maps/town.map", Action::Modify, false);
    (f.merged, f.unresolved) = (true, true);
    snap.files = Arc::new(Files {
        staged: Vec::new(),
        unstaged: vec![f],
    });
    let mut ui = Ui::new("rev-stopped");
    let mut tab = tab_with(&ui.root.clone(), snap);
    tab.ops = Ops::sample_started(Apply::Revert, "Revert \"Change 30\"");
    tab.view = LoreView::FileStatus;
    let t = ui.frames(&mut tab);
    has(&t, &["1 file has conflicts", "Abort revert…"]);
    has(&t, &["Revert \"Change 30\""]);
    ui.exec(&mut tab, LoreCmd::AbortMerge);
    has(&ui.frames(&mut tab), &["maps/town.map"]);
}

#[test]
fn a_bisect_goes_on_in_its_banner() {
    let mut ui = Ui::new("rev-bisect");
    let mut snap = clean();
    let mut info = (*snap.info).clone();
    (info.revision, info.number) = (Some(hash(20)), 20);
    snap.info = Arc::new(info);
    let mut tab = tab_with(&ui.root.clone(), snap.clone());
    let has_banner = |ui: &mut Ui, tab: &mut LoreTab, step: BisectStep| {
        let find = |n| snap.history.iter().find(|r| r.number == n).unwrap();
        tab.ops = Ops::sample_bisect(find(10), find(30), step);
        ui.frames(tab)
    };
    let step = |n, found| BisectStep {
        hash: hash(n),
        number: n,
        found,
    };
    let t = has_banner(&mut ui, &mut tab, step(20, false));
    has(&t, &["test #20 \"Change 20\"", "Good", "Bad", "End bisect"]);
    let t = has_banner(&mut ui, &mut tab, step(15, false));
    has(&t, &["not on #15", "End bisect"]);
    assert!(!t.contains("Good\n"), "{t}");
    let t = has_banner(&mut ui, &mut tab, step(20, true));
    has(&t, &["#20 \"Change 20\" brought", "Show in History"]);
    revision_ops::bisect_step(&mut tab, BisectAct::Show);
    assert_eq!(tab.history.selected, Some(hash(20)));

    // The session of these tests runs nothing: the step fails, and the
    // search stays where it was.
    has_banner(&mut ui, &mut tab, step(20, false));
    revision_ops::bisect_step(&mut tab, BisectAct::Good);
    has(&ui.frames(&mut tab), &["between #10 (good) and #30 (bad)"]);
}

#[test]
fn pages_open_over_the_view_and_go_back() {
    let mut ui = Ui::new("rev-pages");
    let mut tab = tab_with(&ui.root.clone(), clean());
    let snap = tab.session.snapshot();
    let file = |action, from: Option<&str>| RevisionFile {
        path: "src/new.txt".into(),
        from: from.map(Into::into),
        size: 10,
        action,
    };
    let rows = vec![
        FileRevision {
            revision: snap.history[2].clone(),
            file: file(Action::Move, Some("src/old.txt")),
        },
        FileRevision {
            revision: snap.history[5].clone(),
            file: file(Action::Add, None),
        },
    ];
    tab.pages
        .push(Page::sample_file(&ui.ctx, &tab.session, rows));
    let t = ui.frames(&mut tab);
    has(&t, &["File history", "src/new.txt", "Back"]);
    has(&t, &["#28", "(was src/old.txt)", "#25", "(added)", "Bob"]);

    let two = (snap.history[9].clone(), snap.history[0].clone());
    let page = Page::sample_compare(&ui.ctx, &tab.session, two, vec![file(Action::Modify, None)]);
    tab.pages.push(page);
    let t = ui.frames(&mut tab);
    has(&t, &["#21 Change 21  →  #30 Change 30", "Swap"]);
    has(&t, &["1 file changed"]);

    let ctx = ui.ctx.clone();
    let gone = file(Action::Delete, None);
    let before = Some(hash(29));
    let act = FileAct::History;
    pages::open(
        &ctx,
        &mut tab,
        &snap,
        &gone,
        before.as_ref(),
        &hash(30),
        act,
    );
    assert_eq!(tab.pages.len(), 3);
    ui.frames(&mut tab);

    pages::jump(&mut tab, &snap, hash(99));
    assert_eq!(tab.pages.len(), 3, "not in the list: nothing closes");
    pages::jump(&mut tab, &snap, hash(12));
    assert!(tab.pages.is_empty());
    assert_eq!(tab.history.selected, Some(hash(12)));
    // The list glides there.
    for _ in 0..20 {
        ui.frames(&mut tab);
    }
    has(&ui.frames(&mut tab), &["Change 12"]);
}

#[test]
fn two_revisions_are_chosen_one_after_the_other() {
    let mut ui = Ui::new("rev-mark");
    let mut tab = tab_with(&ui.root.clone(), clean());
    act(&mut ui, &mut tab, 25, Act::Mark);
    assert_eq!(tab.ops.marked().unwrap().number, 25);
    let snap = tab.session.snapshot();
    let m = menu(&mut ui, &tab.ops, &snap, 12);
    assert!(on(&m, "Compare with #25 (selected)"));
}
