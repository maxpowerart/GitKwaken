//! Against output recorded from lore 0.16.0 (`tests/fixtures`).

use super::*;
use crate::event::parse_events;

fn load(name: &str) -> Vec<Event> {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(format!("tests/fixtures/{name}.jsonl"));
    parse_events(&std::fs::read_to_string(p).unwrap())
}

fn brief(v: &[FileEntry]) -> Vec<(&str, Kind)> {
    v.iter().map(|f| (f.path.as_str(), f.kind())).collect()
}

#[test]
fn every_recorded_line_is_an_event() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let mut n = 0;
    for f in std::fs::read_dir(dir).unwrap() {
        let text = std::fs::read_to_string(f.unwrap().path()).unwrap();
        let ev = parse_events(&text);
        assert_eq!(ev.len(), text.lines().count());
        assert!(ev.last().unwrap().is("complete"));
        n += 1;
    }
    assert!(n > 25, "{n} fixtures");
}

#[test]
fn empty_repository() {
    let ev = load("status-empty");
    let s = StatusInfo::from_events(&ev).unwrap();
    assert_eq!((s.branch.as_str(), s.number), ("main", 0));
    assert!(s.revision.is_none() && s.staged.is_none() && !s.merging());
    assert!(!s.working_revision_orphaned());
    assert!(Files::from_events(&ev).is_clean());
    assert!(Revision::from_events(&load("history-empty")).is_empty());
}

#[test]
fn untracked_files_hide_their_folders() {
    let f = Files::from_events(&load("status-untracked"));
    assert_eq!(
        brief(&f.unstaged),
        [
            ("assets/hero.bin", Kind::Untracked),
            ("docs/guide.md", Kind::Untracked),
            ("docs/old.txt", Kind::Untracked),
            ("gone.txt", Kind::Untracked),
            ("src/main.rs", Kind::Untracked),
        ]
    );
    assert!(f.staged.is_empty());
    assert_eq!(f.len(), 5);
}

#[test]
fn mixed_changes() {
    for name in ["status-mixed", "status-offline"] {
        let ev = load(name);
        let f = Files::from_events(&ev);
        assert_eq!(
            brief(&f.staged),
            [
                ("docs/renamed.txt", Kind::Renamed),
                ("src/main.rs", Kind::Modified)
            ]
        );
        assert_eq!(f.staged[0].from.as_deref(), Some("docs/old.txt"));
        assert_eq!(
            brief(&f.unstaged),
            [
                ("assets/hero.bin", Kind::Modified),
                ("docs/guide.md", Kind::Modified),
                ("gone.txt", Kind::Deleted),
                ("new dir/file ü.txt", Kind::Untracked),
            ]
        );
        assert_eq!(f.unstaged[1].size, 16);
        let s = StatusInfo::from_events(&ev).unwrap();
        assert_eq!(s.number, 1);
        assert!(s.staged.is_some() && !s.merging());
        assert_eq!(s.remote_available, name == "status-mixed");
    }
}

#[test]
fn diverged_and_conflicted() {
    let s = StatusInfo::from_events(&load("status-diverged")).unwrap();
    assert!(s.local_ahead && s.remote_ahead && s.remote_available);
    assert_eq!((s.local_number, s.remote_number), (3, 3));

    let ev = load("sync-conflict");
    assert_eq!(conflicts(&ev), ["docs/guide.md"]);
    assert!(has_conflicts(&ev));
    assert!(!has_conflicts(&load("merge-commit")));

    let ev = load("status-conflict");
    assert!(StatusInfo::from_events(&ev).unwrap().merging());
    let f = Files::from_events(&ev);
    assert_eq!(f.unresolved(), 1);
    assert_eq!(
        brief(&f.unstaged),
        [("docs/guide.md", Kind::Conflict(Conflict::BothModified))]
    );
    // Lore keeps the merged revision after the merge is committed.
    let s = StatusInfo::from_events(&load("status-clean")).unwrap();
    assert!(!s.merging());
}

#[test]
fn server_down() {
    let s = StatusInfo::from_events(&load("status-server-down")).unwrap();
    assert!(!s.remote_available && s.remote.is_none());
    assert_eq!(s.number, 4);
}

#[test]
fn orphaned_working_revision() {
    let mut s = StatusInfo {
        revision: Some("b".into()),
        number: 5,
        local: Some("b".into()),
        local_number: 5,
        ..Default::default()
    };
    assert!(!s.working_revision_orphaned());
    s.local = Some("a".into());
    s.local_number = 4;
    assert!(s.working_revision_orphaned());
    // Merely behind the branch.
    s.local_number = 9;
    assert!(!s.working_revision_orphaned());
}

#[test]
fn history_with_numbers() {
    let h = Revision::from_events(&load("history"));
    let brief: Vec<_> = h.iter().map(|r| (r.number, r.summary())).collect();
    assert_eq!(
        brief,
        [
            (4, "Merge remote changes"),
            (3, "Bob edits"),
            (2, "Second"),
            (1, "First import"),
        ]
    );
    assert!(h[0].is_merge() && !h[1].is_merge());
    assert!(h[3].parents.is_empty());
    assert_eq!(h[3].message, "First import\n\nWith a body line.");
    assert_eq!(h[3].author, "alice@example.com");
    assert!(h[0].time_ms > h[3].time_ms && h[3].time_ms > 1_700_000_000_000);
    assert_eq!(h[0].branch_id.len(), 32);
    // A sync merges the local revisions into the server's: those come first.
    assert_eq!(h[0].parents[0], h[1].hash);
    assert_ne!(h[0].parents[1], h[1].hash);
}

#[test]
fn revision_details() {
    let d = RevisionDetails::from_events(&load("revision-info")).unwrap();
    assert_eq!((d.revision.number, d.revision.summary()), (2, "Second"));
    let files: Vec<_> = d
        .files
        .iter()
        .map(|f| (f.path.as_str(), f.kind()))
        .collect();
    assert_eq!(
        files,
        [
            ("assets/hero.bin", Kind::Modified),
            ("docs/guide.md", Kind::Modified),
            ("docs/renamed.txt", Kind::Renamed),
            ("gone.txt", Kind::Deleted),
            ("new dir/file ü.txt", Kind::Added),
            ("src/main.rs", Kind::Modified),
        ]
    );
    assert_eq!(d.files[2].from.as_deref(), Some("docs/old.txt"));
}

#[test]
fn branches() {
    let b = Branch::from_events(&load("branch-list"));
    let brief: Vec<_> = b.iter().map(|b| (b.name.as_str(), b.current)).collect();
    assert_eq!(brief, [("feature/one", true), ("main", false)]);
    assert_eq!(b[1].creator, "alice@example.com");
    let r = Branch::from_events(&load("branch-list-remote"));
    assert!(r.iter().any(|b| b.name == "main"));
}

#[test]
fn locks() {
    let l = Lock::from_events(&load("lock-query"));
    assert_eq!(l.len(), 2);
    assert_eq!(l[0].path, "assets/hero.bin");
    assert_eq!(l[0].owner, None, "a server without login names no owner");
    assert!(l[0].locked_ms > 0);
    // The shape with an owner, from lore's schema (needs a server with login).
    let ev = parse_events(
        r#"{"tagName":"lockFileQuery","data":{"branch":"b","path":"art","owner":"u-1","lockedAt":5}}
{"tagName":"authUserInfo","data":{"id":"u-1","name":"Alice"}}"#,
    );
    let l = Lock::from_events(&ev);
    assert_eq!(l[0].owner.as_deref(), Some("u-1"));
    assert_eq!(user_names(&ev)["u-1"], "Alice");
    assert!(l[0].covers("art") && l[0].covers("art/a.png") && !l[0].covers("artwork"));
}

#[test]
fn diffs() {
    let d = |name: &str, path: &str| {
        crate::patch::parse(patch_of(&load(name), path).unwrap(), 3).unwrap()
    };
    let t = d("diff-text", "docs/guide.md");
    assert_eq!((t.additions, t.deletions), (2, 1));
    assert!(t.lines.last().unwrap().new_no_eol);
    let n = d("diff-added", "new dir/file ü.txt");
    assert_eq!((n.additions, n.lines[0].new_no), (1, 1));
    // Lore prints small binary files as text.
    assert!(d("diff-binary", "assets/hero.bin").binary);
    assert_eq!(patch_of(&load("status-clean"), "x"), None);
}

#[test]
fn newer_output_is_tolerated() {
    let ev = parse_events(
        r#"{"tagName":"brandNew","data":[1,2]}
{"tagName":"repositoryStatusRevision","data":{"branchName":"main","revision":17,"extra":{}}}
{"tagName":"repositoryStatusFile","data":{"path":"a","action":"transmute","flagStaged":1}}
{"tagName":"repositoryStatusFile","data":{"size":1}}"#,
    );
    assert_eq!(StatusInfo::from_events(&ev).unwrap().branch, "main");
    let f = Files::from_events(&ev);
    assert_eq!(brief(&f.staged), [("a", Kind::Modified)]);
    assert!(f.unstaged.is_empty());
    assert!(StatusInfo::from_events(&[]).is_none());
}

#[test]
fn ignored_paths_are_not_changes() {
    let ev = load("status-ignored");
    assert_eq!(ev.iter().filter(|e| e.is("filterExclude")).count(), 3);
    let f = Files::from_events(&ev);
    assert_eq!(brief(&f.unstaged), [("new.txt", Kind::Untracked)]);
    assert!(f.staged.is_empty());
}

#[test]
fn skip_new_empty_trees_but_keep_files_and_tracked_folder_changes() {
    let ev = parse_events(
        r#"{"tagName":"repositoryStatusFile","data":{"path":"Public","type":"directory","action":"add"}}
{"tagName":"repositoryStatusFile","data":{"path":"Public/sub","type":"directory","action":"add"}}
{"tagName":"repositoryStatusFile","data":{"path":"Classes","type":"directory","action":"add"}}
{"tagName":"repositoryStatusFile","data":{"path":"Classes/empty.h","type":"file","action":"add","size":0}}
{"tagName":"repositoryStatusFile","data":{"path":"old","type":"directory","action":"delete"}}
{"tagName":"repositoryStatusFile","data":{"path":"explicit","type":"directory","action":"add","flagStaged":true}}
{"tagName":"repositoryStatusFile","data":{"path":"conflict","type":"directory","action":"add","flagConflictUnresolved":true}}
{"tagName":"repositoryStatusFile","data":{"path":"merged","type":"directory","action":"add","flagMerged":true}}"#,
    );
    let f = Files::from_events(&ev);
    assert_eq!(brief(&f.staged), [("explicit", Kind::Added)]);
    assert_eq!(
        brief(&f.unstaged),
        [
            ("Classes/empty.h", Kind::Untracked),
            ("conflict", Kind::Conflict(Conflict::BothModified)),
            ("merged", Kind::Untracked),
            ("old", Kind::Deleted),
        ]
    );
}

#[test]
fn imported_history_keeps_the_dates_of_git() {
    let h = Revision::from_events(&load("history-imported"));
    assert_eq!(h.len(), 2);
    assert_eq!(h[0].git, None);
    assert_eq!(h[0].date_ms(), h[0].time_ms);
    let g = h[1].git.as_ref().unwrap();
    assert_eq!(g.commit, "0123456789abcdef0123456789abcdef01234567");
    assert_eq!(g.author, "Carol <carol@example.com>");
    assert_eq!(h[1].date_ms(), 1_614_823_567_000);
    assert!(h[1].time_ms > h[1].date_ms());
    assert_eq!(h[1].author, "alice@example.com");
    let d = RevisionDetails::from_events(&load("revision-info-imported")).unwrap();
    assert_eq!(d.revision.git, h[1].git);
    assert_eq!(d.files.len(), 4);
}

#[test]
fn git_dates_in_every_format() {
    let ms = |v: serde_json::Value| git_date_ms(&serde_json::json!({ "data": v }));
    for v in [
        "2021-03-04T05:06:07+03:00",
        "2021-03-04T02:06:07Z",
        "2021-03-04 05:06:07 +0300",
        "Thu, 4 Mar 2021 05:06:07 +0300",
        "Thu Mar 4 05:06:07 2021 +0300",
        "1614823567 +0300",
        "1614823567",
    ] {
        assert_eq!(ms(v.into()), Some(1_614_823_567_000), "{v}");
    }
    assert_eq!(ms(1_614_823_567.into()), Some(1_614_823_567_000));
    assert_eq!(ms(1_614_823_567_000_i64.into()), Some(1_614_823_567_000));
    for v in ["", "yesterday"] {
        assert_eq!(ms(v.into()), None, "the time of Lore is shown");
    }
}

#[test]
fn a_missing_login_is_recognized() {
    let ev = load("status-not-authenticated");
    let s = StatusInfo::from_events(&ev).unwrap();
    assert!(s.remote_unauthenticated && !s.remote_available);
    // `lore sync` reports success without it.
    let ev = load("sync-not-authenticated");
    let t = ev.iter().find(|e| e.is("revisionSyncTarget")).unwrap();
    assert!(t.flag("remoteUnauthenticated"));
    assert_eq!(ev.last().unwrap().int("status"), 0);
    let ev = load("login");
    let texts = progress(&ev);
    assert_eq!(texts.len(), 1);
    assert!(
        texts[0].ends_with("/device with code WDJB-MJHT"),
        "{texts:?}"
    );
    assert!(ev.iter().any(|e| e.is("authUserInfo")));
}

/// The lines the status bar shows for events that come every half second.
fn progress(events: &[Event]) -> Vec<String> {
    let mut p = crate::event::Progress::default();
    let start = std::time::Instant::now();
    let step = std::time::Duration::from_millis(500);
    (0..)
        .zip(events)
        .filter_map(|(i, e)| p.text(e, start + step * i))
        .collect()
}

/// Lore starts to write files while it still counts them (it counts at most
/// 150,000 files ahead), so the first totals of a large clone are too small.
#[test]
fn a_growing_total_of_a_clone_is_not_shown() {
    let ev = load("clone-large");
    let counts: Vec<&serde_json::Value> = ev
        .iter()
        .filter(|e| e.is("repositoryCloneProgress"))
        .map(|e| &e.data["count"])
        .collect();
    let early = counts.iter().rfind(|c| c["discoveryComplete"] == false);
    let early = early.unwrap()["fileCount"].as_i64().unwrap();
    assert!(early > 0 && early < 182_400, "recorded while counting");

    let lines: Vec<String> = progress(&ev)
        .into_iter()
        .filter(|l| l.starts_with("Cloned"))
        .collect();
    let (counting, known): (Vec<_>, Vec<_>) = lines.iter().partition(|l| l.contains("so far"));
    assert!(counting.len() > 5 && known.len() > 5, "{lines:#?}");
    for l in &counting {
        assert!(!l.contains(" of ") && !l.contains("left"), "{l}");
    }
    for l in &known {
        assert!(l.contains(" of 182400 files, "), "{l}");
        assert!(l.contains(" of 138.8 MiB"), "{l}");
    }
    assert!(counting.last().unwrap().contains("/s"), "{counting:?}");
    assert!(known[0].ends_with(" left"), "{}", known[0]);
}
