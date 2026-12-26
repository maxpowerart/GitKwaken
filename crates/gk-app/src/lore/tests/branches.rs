//! Comparing branches, their dialogs, dependencies and copies with only some
//! files.

use super::*;
use crate::lore::branches::{Archive, Reset};
use crate::lore::compare::{self, Ask};
use crate::lore::keep::{KeepDialog, KeepPicker};
use gk_lore::{BranchDiff, BranchFile, Dependency, Follow, KeptFiles, LeftBehind, MergeOutcome};

fn diff() -> BranchDiff {
    let file = |path: &str, action, merge| BranchFile {
        path: path.into(),
        from: None,
        action,
        merge,
    };
    BranchDiff {
        source: "feature/trees".into(),
        revision: hash(77),
        target: "main".into(),
        target_revision: hash(30),
        base: Some(hash(20)),
        files: vec![
            file("maps/forest.map", Action::Modify, MergeOutcome::Conflict),
            file("maps/trees.txt", Action::Add, MergeOutcome::Clean),
        ],
    }
}

fn clean_snapshot() -> LoreSnapshot {
    LoreSnapshot {
        files: Arc::default(),
        ..sample_snapshot()
    }
}

#[test]
fn a_comparison_names_files_and_conflicts() {
    let mut ui = Ui::new("compare");
    let mut tab = sample_tab(&ui.root.clone());
    let snap = tab.session.snapshot();
    ui.exec(&mut tab, LoreCmd::Compare(None));
    has(&ui.frames(&mut tab), &["Choose two"]);
    ui.exec(&mut tab, LoreCmd::Compare(Some("feature/trees".into())));
    let key = compare::key(&snap, "feature/trees", "main");
    tab.compare.ask = Ask::known(key.clone(), Ok(diff()));
    let t = ui.frames(&mut tab);
    has(&t, &["Changes in", "feature/trees", "2 files changed."]);
    has(&t, &["1 would conflict", "maps/trees.txt"]);
    has(&t, &["main changed this file, too", "Merge into main…"]);
    tab.compare.ask = Ask::known(
        key.clone(),
        Ok(BranchDiff {
            files: Vec::new(),
            ..diff()
        }),
    );
    has(
        &ui.frames(&mut tab),
        &["main already has everything feature/trees changed"],
    );
    tab.compare.ask = Ask::known(key, Err("no such branch".into()));
    has(&ui.frames(&mut tab), &["Cannot compare", "no such branch"]);
}

#[test]
fn protected_branches_are_marked() {
    let mut ui = Ui::new("protected");
    let mut snap = sample_snapshot();
    Arc::make_mut(&mut snap.remote).protected = ["release".to_string()].into();
    let mut tab = tab_with(&ui.root.clone(), snap.clone());
    has(&ui.frames(&mut tab), &["protected"]);
    let labels: Vec<String> = tab
        .palette_entries(&snap)
        .into_iter()
        .map(|e| e.label)
        .collect();
    let on = |l: &str| labels.iter().any(|x| x == l);
    assert!(on("Protect main…") && on("Unprotect release…"));
    assert!(!on("Archive release…"), "protected");
    assert!(!on("Archive main…"), "the current one");
    assert!(on("Archive feature/trees…"));
    assert!(!on("Protect feature/trees…"), "not on the server");

    // Shared state: it asks, and says who may take it back.
    ui.exec(&mut tab, LoreCmd::Protect("main".into(), true));
    has(
        &ui.frames(&mut tab),
        &["refuses pushes", "the right set-protected"],
    );
    Arc::make_mut(&mut snap.remote).me = None;
    let mut tab = tab_with(&ui.root.clone(), snap);
    ui.exec(&mut tab, LoreCmd::Protect("release".into(), false));
    has(&ui.frames(&mut tab), &["This server has no login"]);
}

#[test]
fn archiving_names_what_is_not_merged() {
    let mut ui = Ui::new("archive");
    let mut tab = sample_tab(&ui.root.clone());
    let snap = tab.session.snapshot();
    let mut ask = |branch: &str, d: BranchDiff, own| {
        let mut a = Archive::new(branch.into());
        a.ask = Ask::known((), Ok((d, own)));
        tab.dialog = Some(LoreDialog::Archive(a));
        ui.frames(&mut tab)
    };
    let own = LeftBehind {
        revisions: snap.history[..2].to_vec(),
        on_server: None,
    };
    let t = ask("feature/trees", diff(), Some(own));
    has(
        &t,
        &["It is not on the server", "2 files changed in it are"],
    );
    has(&t, &["maps/trees.txt", "never pushed", "Change 29"]);
    has(&t, &[&hash(77), "cannot bring back"]);
    let none = BranchDiff {
        files: Vec::new(),
        ..diff()
    };
    let t = ask("release", none, None);
    has(&t, &["for everybody, on the server"]);
    has(&t, &["main has everything that was changed in it"]);
    assert!(!t.contains("never pushed"));
}

#[test]
fn a_reset_names_what_is_left_behind() {
    let mut ui = Ui::new("reset");
    let root = ui.root.clone();
    let snap = clean_snapshot();
    let mut tab = tab_with(&root, snap.clone());
    tab.history.selected = Some(hash(27));
    ui.exec(&mut tab, LoreCmd::Reset);
    let Some(LoreDialog::Reset(d)) = &mut tab.dialog else {
        panic!("no question");
    };
    assert_eq!((&*d.branch, d.target.number), ("main", 27));
    let known = |on_server| LeftBehind {
        revisions: snap.history[..3].to_vec(),
        on_server,
    };
    d.ask = Ask::known((), Ok(known(Some([hash(28)].into()))));
    let t = ui.frames(&mut tab);
    has(&t, &["Reset main to #27", "3 revisions left behind"]);
    has(&t, &["Change 30   ONLY HERE", "Change 28   on the server"]);
    has(&t, &["2 were never pushed", "create a branch first"]);
    let mut d = Reset::new("main".into(), snap.history[3].clone());
    d.ask = Ask::known((), Ok(known(None)));
    tab.dialog = Some(LoreDialog::Reset(d));
    has(&ui.frames(&mut tab), &["does not tell which"]);

    // Lore refuses with something staged; it is said before.
    let mut snap = snap;
    Arc::make_mut(&mut snap.info).staged = Some(hash(90));
    let mut tab = tab_with(&root, snap.clone());
    tab.dialog = Some(LoreDialog::Reset(Reset::new(
        "main".into(),
        snap.history[3].clone(),
    )));
    has(&ui.frames(&mut tab), &["Something is staged"]);

    // The server's copy of a branch cannot be reset.
    snap.history_query.remote = true;
    let mut tab = tab_with(&root, snap);
    tab.history.selected = Some(hash(27));
    ui.exec(&mut tab, LoreCmd::Reset);
    assert!(tab.dialog.is_none());
}

#[test]
fn dependencies_of_a_file() {
    let mut ui = Ui::new("dependencies");
    let mut snap = clean_snapshot();
    Arc::make_mut(&mut snap.info).staged = Some(hash(90));
    let mut tab = tab_with(&ui.root.clone(), snap.clone());
    // The commit box has nothing to commit, the view has.
    ui.exec(&mut tab, LoreCmd::View(LoreView::Dependencies));
    has(
        &ui.frames(&mut tab),
        &["Enter a file", "wait for a commit", "Commit dependencies"],
    );
    tab.dependencies.open("maps/town.map".into());
    let d = |path: &str, tags: &[&str], depth| Dependency {
        path: path.into(),
        tags: tags.iter().map(|t| t.to_string()).collect(),
        depth,
    };
    let both = (
        vec![d("art/wall.mat", &["art"], 0), d("art/wall.png", &[], 1)],
        Vec::new(),
    );
    tab.dependencies.ask = Ask::known(tab.dependencies.key(&snap), Ok(both));
    let t = ui.frames(&mut tab);
    has(&t, &["maps/town.map needs (2):", "art/wall.mat", "art"]);
    has(&t, &["indirect", "No file needs it.", "It also needs:"]);
    assert_eq!(t.matches("Remove").count(), 1, "only the direct one");
}

#[test]
fn keeping_only_some_files() {
    let mut ui = Ui::new("keep");
    let root = ui.root.clone();
    let k = KeptFiles {
        roots: vec!["maps/town.map".into()],
        follow: Follow {
            recursive: true,
            ..Default::default()
        },
        files: ["maps/town.map".into(), "art/wall.mat".into()].into(),
    };
    let mut ask = |snap: LoreSnapshot| {
        let mut tab = tab_with(&root, snap);
        let picker = KeepPicker::known(k.clone(), Default::default());
        tab.dialog = Some(LoreDialog::KeepFiles(KeepDialog { picker }));
        ui.frames(&mut tab)
    };
    let mut snap = clean_snapshot();
    let t = ask(snap.clone());
    has(&t, &["2 files on disk:", "art/wall.mat"]);
    has(&t, &["New files are not noticed"]);
    snap.files = Arc::new(Files {
        staged: Vec::new(),
        unstaged: vec![
            entry("maps/town.map", Action::Modify, false),
            entry("src/a.c", Action::Modify, false),
        ],
    });
    let t = ask(snap.clone());
    has(&t, &["would leave the disk", "src/a.c"]);
    has(&ask(sample_snapshot()), &["Something is staged"]);

    snap.view = Arc::new(k.view());
    assert_eq!(
        folders::describe(&snap.view),
        "Only these files and what they need are on disk:\n    maps/town.map"
    );
    let mut tab = tab_with(&root, snap);
    ui.exec(&mut tab, LoreCmd::KeepFiles);
    has(
        &ui.frames(&mut tab),
        &["maps/town.map", "Find what they need"],
    );
}
