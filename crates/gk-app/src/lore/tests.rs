//! Headless frames of a Lore tab over a made-up working copy.

#[path = "tests/branches.rs"]
mod branches;

use super::*;
use crate::theme::Palette;
use gk_lore::{
    Action, Branch, FileEntry, Files, Lock, RemoteInfo, Revision, RevisionDetails, RevisionFile,
    StatusInfo,
};
use std::sync::Arc;

mod revisions;

fn hash(n: i64) -> String {
    format!("{n:02x}").repeat(32)
}

fn entry(path: &str, action: Action, staged: bool) -> FileEntry {
    FileEntry {
        path: path.into(),
        from: None,
        size: 10,
        action,
        dir: false,
        staged,
        unresolved: false,
        merged: false,
    }
}

fn branch(name: &str) -> Branch {
    Branch {
        id: format!("id-{name}"),
        name: name.into(),
        ..Default::default()
    }
}

/// A snapshot with something in every list: changes of all kinds, locks of
/// the user, of somebody else and of nobody known, branches here and on the
/// server, both sides with new revisions.
pub fn sample_snapshot() -> LoreSnapshot {
    let history: Vec<Revision> = (1..=30)
        .rev()
        .map(|n| Revision {
            hash: hash(n),
            number: n,
            parents: (n > 1).then(|| hash(n - 1)).into_iter().collect(),
            branch_id: "id-main".into(),
            message: format!("Change {n}\n\nWhy it was made."),
            author: if n % 2 == 0 { "u-ann" } else { "u-bob" }.into(),
            time_ms: 1_700_000_000_000 + n * 86_400_000,
            git: (n == 30).then(|| gk_lore::GitOrigin {
                commit: hash(n)[..40].into(),
                author: "Cleo".into(),
                time_ms: Some(1_600_000_000_000),
            }),
        })
        .collect();
    let info = StatusInfo {
        branch: "main".into(),
        branch_id: "id-main".into(),
        revision: Some(hash(30)),
        number: 30,
        local: Some(hash(30)),
        local_number: 30,
        ..Default::default()
    };
    let lock = |path: &str, owner: Option<&str>| Lock {
        path: path.into(),
        branch_id: "id-main".into(),
        owner: owner.map(Into::into),
        locked_ms: 1_700_000_000_000,
    };
    LoreSnapshot {
        files: Arc::new(Files {
            staged: vec![
                entry("maps/town.map", Action::Modify, true),
                entry("src/new.txt", Action::Add, true),
            ],
            unstaged: vec![
                entry("maps/forest.map", Action::Modify, false),
                entry("src/gone.txt", Action::Delete, false),
                entry("src/untracked.txt", Action::Add, false),
            ],
        }),
        files_gen: 1,
        loaded: true,
        branches: Arc::new(vec![branch("main"), branch("feature/trees")]),
        history: Arc::new(history),
        history_more: true,
        remote: Arc::new(RemoteInfo {
            status: Some(StatusInfo {
                remote: Some(hash(28)),
                remote_number: 28,
                local_ahead: true,
                remote_available: true,
                remote_authorized: true,
                remote_branch_exists: true,
                ..info.clone()
            }),
            branches: vec![branch("main"), branch("release")],
            locks: vec![
                lock("maps/forest.map", Some("u-bob")),
                lock("maps/town.map", Some("u-ann")),
                lock("src/gone.txt", None),
            ],
            me: Some("u-ann".into()),
            names: [("u-ann", "Ann"), ("u-bob", "Bob")]
                .map(|(a, b)| (a.to_string(), b.to_string()))
                .into(),
            ..Default::default()
        }),
        info: Arc::new(info),
        version: Some("0.16.0".into()),
        ..Default::default()
    }
}

fn tab_with(root: &Path, snap: LoreSnapshot) -> LoreTab {
    tab_on(root, snap, "")
}

/// With more configuration of the working copy.
fn tab_on(root: &Path, snap: LoreSnapshot, more: &str) -> LoreTab {
    tab_ruled(root, snap, more, Default::default())
}

/// With files that cannot be merged.
pub(super) fn tab_ruled(
    root: &Path,
    snap: LoreSnapshot,
    more: &str,
    rules: gk_lore::MergeRules,
) -> LoreTab {
    std::fs::create_dir_all(root.join(".lore")).unwrap();
    std::fs::write(
        root.join(".lore/config.toml"),
        format!("remote_url = \"lore://127.0.0.1:1\"\n{more}"),
    )
    .unwrap();
    let file = |path: &str, action| RevisionFile {
        path: path.into(),
        from: None,
        size: 10,
        action,
    };
    let details = RevisionDetails {
        revision: snap.history[0].clone(),
        files: vec![
            file("maps/forest.map", Action::Modify),
            file("src/new.txt", Action::Add),
            file("src/old.txt", Action::Delete),
        ],
    };
    let repo = LoreRepo::open(root).unwrap();
    LoreTab::with_session(LoreSession::fixed(repo, snap, details, rules))
}

pub fn sample_tab(root: &Path) -> LoreTab {
    tab_with(root, sample_snapshot())
}

pub(super) struct Ui {
    ctx: egui::Context,
    settings: gk_settings::Settings,
    pub(super) root: PathBuf,
}

impl Drop for Ui {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn texts(s: &egui::Shape, out: &mut Vec<String>) {
    match s {
        egui::Shape::Text(t) => out.push(t.galley.text().to_string()),
        egui::Shape::Vec(v) => v.iter().for_each(|s| texts(s, out)),
        _ => {}
    }
}

impl Ui {
    pub(super) fn new(name: &str) -> Self {
        Self {
            ctx: egui::Context::default(),
            settings: Default::default(),
            root: std::env::temp_dir().join(format!("gk-lore-ui-{name}-{}", std::process::id())),
        }
    }

    fn with<R>(&mut self, f: impl FnOnce(&egui::Context, &mut Shared) -> R) -> R {
        let log = gk_cli::CommandLog::default();
        let mut shared = Shared {
            settings: &mut self.settings,
            palette: Palette::dark(),
            log: &log,
            actions: &mut Vec::new(),
            show_log: &mut false,
        };
        f(&self.ctx, &mut shared)
    }

    /// Everything painted in the last of a few frames, one text per line.
    pub(super) fn frames(&mut self, tab: &mut LoreTab) -> String {
        self.painted(&mut |ui, shared| tab.show(ui, shared))
    }

    /// The same for a dialog of the application.
    fn dialog(&mut self, d: &mut dyn crate::dialogs::AppDialog) -> String {
        self.painted(&mut |ui, shared| {
            assert!(d.show(ui.ctx(), shared), "closed");
        })
    }

    fn painted(&mut self, show: &mut dyn FnMut(&mut egui::Ui, &mut Shared)) -> String {
        let mut out = Vec::new();
        for _ in 0..3 {
            out.clear();
            self.with(|ctx, shared| {
                let input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1400.0, 900.0),
                    )),
                    ..Default::default()
                };
                let o = ctx.run_ui(input, |ui| show(ui, shared));
                o.shapes.iter().for_each(|s| texts(&s.shape, &mut out));
            });
        }
        out.join("\n")
    }

    fn exec(&mut self, tab: &mut LoreTab, c: LoreCmd) {
        self.with(|ctx, shared| tab.exec(ctx, c, shared));
    }
}

pub(super) fn has(text: &str, parts: &[&str]) {
    for p in parts {
        assert!(text.contains(p), "missing {p:?} in:\n{text}");
    }
}

#[test]
fn every_view_shows_its_data() {
    let mut ui = Ui::new("views");
    let mut tab = sample_tab(&ui.root.clone());

    tab.view = LoreView::FileStatus;
    let t = ui.frames(&mut tab);
    has(&t, &["town.map", "forest.map", "untracked.txt"]);
    has(&t, &["Staged files (2)", "Unstaged files (3)"]);
    has(&t, &["#30", "↑ 2  ↓ 0   server #28", "Lore 0.16.0"]);
    has(
        &t,
        &["WORKSPACE", "feature/trees", "ON THE SERVER", "release"],
    );

    tab.view = LoreView::History;
    let t = ui.frames(&mut tab);
    has(&t, &["#30", "#29", "Change 29", "server", "Load more"]);
    has(&t, &["Why it was made.", "3 files changed", "src/old.txt"]);
    assert!(t.contains("Bob") && !t.contains("u-bob"), "names, not ids");

    tab.view = LoreView::Locks;
    let t = ui.frames(&mut tab);
    has(&t, &["maps/forest.map", "Bob", "You", "unknown user"]);
    has(&t, &["Lore does not enforce it"]);
}

#[test]
fn a_merge_shows_its_conflicts_and_blocks_the_rest() {
    let mut snap = sample_snapshot();
    let mut info = (*snap.info).clone();
    (info.staged, info.merged) = (Some(hash(90)), Some(hash(91)));
    snap.info = Arc::new(info);
    let mut files = (*snap.files).clone();
    files.unstaged[0].unresolved = true;
    snap.files = Arc::new(files);
    let mut ui = Ui::new("merge");
    let mut tab = tab_with(&ui.root.clone(), snap.clone());
    tab.view = LoreView::FileStatus;
    let t = ui.frames(&mut tab);
    has(&t, &["1 file has conflicts", "Abort merge…", "Merging"]);
    has(&t, &["Merge into main"]);
    let menu = tab.repository_menu(&snap);
    let on = |l: &str| menu.iter().flatten().any(|e| e.label == l && e.enabled);
    assert!(on("Abort merge…"));
    assert!(!on("Sync") && !on("Push") && !on("Merge…") && !on("New branch…"));
}

#[test]
fn server_trouble_is_told() {
    let mut snap = sample_snapshot();
    snap.remote = Arc::new(RemoteInfo {
        error: Some("Not logged in to the Lore server".into()),
        login_needed: true,
        ..(*snap.remote).clone()
    });
    snap.version_warning = Some("Lore 0.99 is newer than tested".into());
    let mut ui = Ui::new("login");
    let mut tab = tab_with(&ui.root.clone(), snap);
    let t = ui.frames(&mut tab);
    has(&t, &["wants you to log in", "Log in…", "not logged in"]);
    has(&t, &["Lore 0.99 is newer than tested"]);
}

#[test]
fn a_failed_first_status_is_shown_instead_of_empty_lists() {
    let mut ui = Ui::new("failed");
    let mut snap = sample_snapshot();
    snap.loaded = false;
    snap.status_error = Some("The lore command line tool was not found.".into());
    let mut tab = tab_with(&ui.root.clone(), snap);
    let t = ui.frames(&mut tab);
    has(
        &t,
        &["The lore command line tool was not found.", "Try again"],
    );
}

#[test]
fn without_a_lore_program_a_download_is_offered() {
    let mut ui = Ui::new("missing");
    let mut snap = sample_snapshot();
    snap.loaded = false;
    snap.tool_missing = true;
    snap.status_error = Some(gk_lore::tool::Missing.to_string());
    let mut tab = tab_with(&ui.root.clone(), snap);
    let t = ui.frames(&mut tab);
    has(&t, &["was not found", "Settings › General", "Try again"]);
    if gk_lore::tool::archive().is_some() {
        gk_lore::tool::set_places(gk_lore::tool::Places {
            settings: None,
            tools: Some(ui.root.join("tools")),
        });
        has(
            &ui.frames(&mut tab),
            &["Download Lore 0.16.0 (", "GitKwaken's own folder"],
        );
    }

    // Another version from PATH works with a note, or can be replaced.
    let mut snap = sample_snapshot();
    snap.version_warning = Some("lore 0.99 is installed".into());
    snap.tool_source = Some(gk_lore::tool::Source::System);
    let mut tab = tab_with(&ui.root.clone(), snap.clone());
    has(&ui.frames(&mut tab), &["Use Lore 0.16.0…"]);
    tab.dialog = Some(LoreDialog::Tool);
    has(&ui.frames(&mut tab), &["Lore program"]);
    snap.tool_source = Some(gk_lore::tool::Source::Settings);
    let mut tab = tab_with(&ui.root.clone(), snap);
    assert!(
        !ui.frames(&mut tab).contains("Use Lore"),
        "the user's choice"
    );
}

#[test]
fn the_login_dialog_shows_the_recorded_code() {
    let file = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../gk-lore/tests/fixtures/login.jsonl"
    );
    let events = gk_lore::event::parse_events(&std::fs::read_to_string(file).unwrap());
    let mut ui = Ui::new("login-dialog");
    let mut tab = sample_tab(&ui.root.clone());
    tab.dialog = Some(LoreDialog::Login(signin::SignIn::fixed(&events, None)));
    let t = ui.frames(&mut tab);
    has(
        &t,
        &["Push continues after you log in", "WDJB-MJHT", "/device"],
    );
    has(
        &t,
        &["Open in browser", "Copy code", "Waiting for you", "Cancel"],
    );
    assert!(!t.contains("Try again"));

    let error = Some("Login session expired");
    tab.dialog = Some(LoreDialog::Login(signin::SignIn::fixed(&[], error)));
    let t = ui.frames(&mut tab);
    has(&t, &["Login session expired", "Try again"]);
}

#[test]
fn risky_commands_ask_first() {
    let mut ui = Ui::new("ask");
    let root = ui.root.clone();
    let mut tab = sample_tab(&root);

    ui.exec(&mut tab, LoreCmd::DiscardAll);
    match &tab.dialog {
        // The untracked file would be deleted for good: only on request.
        Some(LoreDialog::Discard { tracked, untracked }) => {
            assert_eq!(tracked, &["maps/forest.map", "src/gone.txt"]);
            assert!(untracked.is_empty());
        }
        _ => panic!("no discard dialog"),
    }
    has(&ui.frames(&mut tab), &["This cannot be undone."]);

    tab.dialog = None;
    ui.exec(&mut tab, LoreCmd::Merge(Some("release".into())));
    has(&ui.frames(&mut tab), &["You have uncommitted changes"]);

    tab.dialog = None;
    ui.exec(&mut tab, LoreCmd::Sync);
    assert!(tab.dialog.is_none(), "an ordinary sync just runs");

    let snap = tab.session.snapshot();
    dialogs::ask_unlock(&mut tab, &snap, vec!["maps/town.map".into()]);
    assert!(tab.dialog.is_none(), "own lock");
    dialogs::ask_unlock(&mut tab, &snap, vec!["maps/forest.map".into()]);
    has(
        &ui.frames(&mut tab),
        &["may belong to somebody else", "Bob"],
    );

    // The branch moved away under a revision that was never pushed.
    let mut snap = sample_snapshot();
    let mut info = (*snap.info).clone();
    (info.local, info.local_number) = (Some(hash(28)), 28);
    snap.info = Arc::new(info);
    let mut tab = tab_with(&root, snap);
    ui.exec(&mut tab, LoreCmd::Sync);
    assert!(matches!(tab.dialog, Some(LoreDialog::SyncOrphaned)));
    has(&ui.frames(&mut tab), &["Sync anyway", "create a branch"]);
}

#[test]
fn only_what_lore_can_do_is_offered() {
    let ui = Ui::new("offer");
    let tab = sample_tab(&ui.root.clone());
    let snap = tab.session.snapshot();
    let mut labels: Vec<String> = tab
        .palette_entries(&snap)
        .into_iter()
        .chain(tab.repository_menu(&snap).into_iter().flatten())
        .chain(tab.actions_menu(&snap).into_iter().flatten())
        .map(|e| e.label)
        .collect();
    labels.sort();
    for word in [
        "stash",
        "rebase",
        "tag…",
        "lfs",
        "submodule",
        "worktree",
        "cherry",
        "git",
    ] {
        let l = labels.iter().find(|l| l.to_lowercase().contains(word));
        assert_eq!(l, None, "{word} is not for Lore");
    }
    for label in [
        "Sync",
        "Push",
        "Switch to release",
        "Merge release into main…",
        "Bisect…",
    ] {
        assert!(labels.iter().any(|l| l == label), "{label} in {labels:?}");
    }
    assert!(
        !labels.iter().any(|l| l == "Switch to main"),
        "already there"
    );
}

#[test]
fn a_folder_that_is_also_git_opens_by_its_lore_folder() {
    let ui = Ui::new("both");
    let plain = ui.root.join("plain");
    let both = ui.root.join("both");
    std::fs::create_dir_all(both.join(".git")).unwrap();
    std::fs::create_dir_all(&plain).unwrap();
    assert_eq!(LoreTab::path_of(&plain), plain);
    let path = LoreTab::path_of(&both);
    assert_eq!(path, both.join(".lore"));
    assert_eq!(crate::util::repo_name(&path), "both (Lore)");
    let tab = sample_tab(&both);
    assert_eq!((tab.root, tab.path), (both.clone(), path.clone()));
    assert_eq!(gk_lore::wants_lore(&path), Some(both.clone()));
    assert_eq!(gk_lore::wants_lore(&both), None, "git, as before");
}

#[test]
fn a_partial_copy_says_so_and_stays_safe() {
    let mut ui = Ui::new("partial");
    let root = ui.root.clone();
    let mut snap = sample_snapshot();
    snap.view = Arc::new(gk_lore::View::Folders(gk_lore::Folders::of(&["maps"])));
    let mut tab = tab_with(&root, snap.clone());
    has(&ui.frames(&mut tab), &["Partial copy"]);
    let t = folders::describe(&snap.view);
    assert_eq!(t, "Only these folders are on disk:\n    maps");

    // Lore refuses while something is staged, and the dialog says it before.
    ui.exec(&mut tab, LoreCmd::Folders);
    let t = ui.frames(&mut tab);
    has(&t, &["Folders on disk", "Only these folders", "Everything"]);
    has(&t, &["Files are staged"]);
    assert!(!t.contains("The rules in"));

    // A changed file outside the new choice.
    let mut files = (*snap.files).clone();
    files.staged.clear();
    files.unstaged.retain(|f| f.path == "src/gone.txt");
    snap.files = Arc::new(files);
    let mut tab = tab_with(&root, snap.clone());
    ui.exec(&mut tab, LoreCmd::Folders);
    has(
        &ui.frames(&mut tab),
        &["would leave the disk", "src/gone.txt"],
    );

    // Lore would take a deleted folder as "with everything in it".
    let mut gone = entry("maps", Action::Delete, false);
    gone.dir = true;
    let mut files = (*snap.files).clone();
    files.unstaged = vec![gone];
    snap.files = Arc::new(files);
    let mut tab = tab_with(&root, snap.clone());
    ui.exec(&mut tab, LoreCmd::StageAll);
    has(&ui.frames(&mut tab), &["maps not staged"]);
    snap.view = Arc::default();
    let mut tab = tab_with(&root, snap);
    ui.exec(&mut tab, LoreCmd::StageAll);
    let t = ui.frames(&mut tab);
    assert!(!t.contains("not staged") && !t.contains("Partial copy"));
}

#[test]
fn staging_many_deletions_asks() {
    let mut ui = Ui::new("deletions");
    let root = ui.root.clone();
    let mut snap = sample_snapshot();
    let files = |n: usize| {
        Arc::new(Files {
            staged: Vec::new(),
            unstaged: (0..n)
                .map(|i| entry(&format!("src/{i:03}.txt"), Action::Delete, false))
                .collect(),
        })
    };
    snap.files = files(49);
    let mut tab = tab_with(&root, snap.clone());
    ui.exec(&mut tab, LoreCmd::StageAll);
    assert!(tab.dialog.is_none());
    snap.files = files(50);
    let mut tab = tab_with(&root, snap);
    ui.exec(&mut tab, LoreCmd::StageAll);
    has(
        &ui.frames(&mut tab),
        &["50 files are missing", "deleted for everybody"],
    );
}

#[test]
fn workspaces_need_a_shared_store() {
    let mut ui = Ui::new("workspaces");
    let root = ui.root.join("own");
    let offered = |tab: &LoreTab| {
        let snap = tab.session.snapshot();
        let menu = tab.repository_menu(&snap);
        let e = menu
            .iter()
            .flatten()
            .find(|e| e.cmd == LoreCmd::NewWorkspace);
        e.unwrap().enabled
    };
    let mut tab = sample_tab(&root);
    assert!(!offered(&tab));
    ui.exec(&mut tab, LoreCmd::Workspaces);
    let t = ui.frames(&mut tab);
    has(&t, &["its own .lore folder", "need a shared store"]);
    assert!(!t.contains("New workspace…"));

    let root = ui.root.join("shared");
    let store = "[shared_store_to_use]\nuse_shared_store = true\n";
    let mut tab = tab_on(&root, sample_snapshot(), store);
    assert!(offered(&tab));
    let plan = gk_lore::CopyPlan {
        shares: true,
        filesystem: "ReFS".into(),
        size: 3 << 30,
        files: 74_576,
        available: 10 << 30,
        reason: String::new(),
    };
    let mut show = |plan| {
        let d = workspaces::planned(&root, plan);
        tab.dialog = Some(LoreDialog::NewWorkspace(d));
        ui.frames(&mut tab)
    };
    let t = show(Ok(plan.clone()));
    has(&t, &["shared-2", "on ReFS", "it takes seconds"]);
    assert!(!t.contains("full copy"));
    let copies = gk_lore::CopyPlan {
        shares: false,
        filesystem: "NTFS".into(),
        reason: "NTFS cannot clone blocks.".into(),
        ..plan
    };
    let t = show(Ok(copies.clone()));
    has(
        &t,
        &["Files cannot be shared here: NTFS cannot clone blocks."],
    );
    has(&t, &["Make a full copy: 74576 files, 3.0 GiB", "10.0 GiB"]);
    let t = show(Ok(gk_lore::CopyPlan {
        available: 1 << 30,
        ..copies
    }));
    has(&t, &["not enough free space"]);
    has(&show(Err("no such volume".into())), &["no such volume"]);
}

#[test]
fn deleting_a_workspace_names_what_is_lost() {
    let mut ui = Ui::new("delete-workspace");
    let root = ui.root.join("town");
    let mut ask = |changes: &[&str], unpushed| {
        let mut d = workspaces::delete_question(&root, changes, unpushed);
        std::thread::sleep(Duration::from_millis(100));
        ui.dialog(&mut d)
    };
    let t = ask(&["maps/town.map"], Some(2));
    has(&t, &["town", "1 uncommitted file would be lost"]);
    has(
        &t,
        &["maps/town.map", "2 revisions are", "cannot be undone"],
    );
    let t = ask(&[], Some(0));
    has(&t, &["no uncommitted changes", "all on the server"]);
    has(&ask(&[], None), &["The server does not answer"]);
}
