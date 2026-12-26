//! Work with single revisions against the real server.

use super::*;
use gk_lore::revisions::in_missing_folders;

const FILE: &str = "docs/guide.md";

fn put(l: &Lore, path: &str, text: &str, message: &str) -> String {
    write(l, path, text);
    commit(l, &[path], message);
    head(l)
}

fn head(l: &Lore) -> String {
    l.history(None, false, 1).unwrap()[0].hash.clone()
}

fn read(l: &Lore, path: &str) -> String {
    std::fs::read_to_string(l.cwd().join(path)).unwrap()
}

fn messages(l: &Lore) -> Vec<String> {
    let h = l.history(None, false, 20).unwrap();
    h.into_iter().map(|r| r.message).collect()
}

/// Neither changes nor anything waiting for a commit.
fn is_clean(l: &Lore) -> bool {
    let (info, files) = l.status(true).unwrap();
    !info.merging() && files.is_clean()
}

#[test]
fn file_history_lines_and_two_revisions() {
    let Some(server) = Server::start() else {
        return;
    };
    let (alice, _) = server.two_users();
    let c = CancelToken::new();
    let no = &mut |_: &Event| {};
    let first = head(&alice);
    let second = put(&alice, FILE, "one\n2\nthree\n", "Second");
    std::fs::rename(alice.cwd().join(FILE), alice.cwd().join("-g ü.md")).unwrap();
    alice
        .run(&["stage", "move", "--", FILE, "-g ü.md"], &c, no)
        .unwrap();
    alice.commit("Move", &c, no).unwrap();
    let third = head(&alice);

    let h = alice.file_history("-g ü.md", None, 50, &c).unwrap();
    let brief: Vec<_> = h
        .iter()
        .map(|r| (r.revision.message.as_str(), r.file.path.as_str()))
        .collect();
    assert_eq!(
        brief,
        [
            ("Move", "-g ü.md"),
            ("Second", FILE),
            ("First import", FILE)
        ]
    );
    assert_eq!(h[0].before(), Some((second.as_str(), FILE)));
    let old = alice.file_history(FILE, Some(&second), 50, &c).unwrap();
    assert_eq!(old.len(), 2, "a path of the past");
    assert!(alice.file_history("nope", None, 50, &c).is_err());

    write(&alice, "-g ü.md", "one\n2\nthree\nnew\n");
    let lines = |rev: Option<&str>, path: &str| alice.line_origins(path, rev, &c).unwrap();
    let from = |h: &String| Origin::Revision(h.clone());
    let v = lines(None, "-g ü.md");
    let origins: Vec<_> = v
        .iter()
        .map(|r| (r.first, r.last, r.origin.clone()))
        .collect();
    assert_eq!(
        origins,
        [
            (1, 1, from(&first)),
            (2, 2, from(&second)),
            (3, 3, from(&first)),
            (4, 4, Origin::Uncommitted)
        ]
    );
    let v = lines(Some(&first), FILE);
    assert_eq!((v.len(), v[0].last), (1, 3));
    assert_eq!(alice.revision(&second).unwrap().message, "Second");

    let v = alice.compare(&first, &third).unwrap();
    assert_eq!(v.len(), 1);
    assert_eq!(
        (v[0].action, v[0].from.as_deref()),
        (Action::Move, Some(FILE))
    );
    let v = alice.compare(&second, &first).unwrap();
    assert_eq!((v[0].path.as_str(), v[0].action), (FILE, Action::Modify));
}

#[test]
fn revert_and_cherry_pick() {
    let Some(server) = Server::start() else {
        return;
    };
    let (alice, _) = server.two_users();
    let c = CancelToken::new();
    let no = &mut |_: &Event| {};
    let two = put(&alice, FILE, "one\n2\nthree\n", "Two");

    // Without a conflict it is committed at once; other changes stay.
    write(&alice, "old name.txt", "mine\n");
    assert!(
        !alice
            .apply(Apply::Revert, &two, "-Undo two", &c, no)
            .unwrap()
    );
    assert_eq!(read(&alice, FILE), "one\ntwo\nthree\n");
    assert_eq!(messages(&alice)[0], "-Undo two");
    assert_eq!(read(&alice, "old name.txt"), "mine\n");

    // A change in the same file is not overwritten.
    write(&alice, FILE, "one\ntwo\nthree\nmine\n");
    let e = alice.apply(Apply::Revert, &two, "x", &c, no).unwrap_err();
    assert!(e.to_string().contains("Local modifications"), "{e}");
    assert!(read(&alice, FILE).ends_with("mine\n"));
    let both = list(&[FILE, "old name.txt"]);
    alice.stage(&both, &c, no).unwrap();
    let e = alice.apply(Apply::Revert, &two, "x", &c, no).unwrap_err();
    assert!(e.to_string().contains("staged"), "{e}");
    alice.unstage(&both, &c, no).unwrap();
    alice.discard(&both, &c, no).unwrap();

    // A conflict: every way to resolve it, and abort.
    let base = put(&alice, FILE, "one\nA\nthree\n", "A");
    put(&alice, FILE, "one\nB\nthree\n", "B");
    let start = |what, rev: &str| {
        assert!(alice.apply(what, rev, "m", &c, &mut |_| {}).unwrap());
        let (info, files) = alice.status(true).unwrap();
        assert!(!info.merging() && files.applying());
        assert_eq!(files.unresolved(), 1);
    };
    let guide = list(&[FILE]);
    start(Apply::Revert, &base);
    let e = alice.apply(Apply::Revert, &two, "x", &c, no).unwrap_err();
    assert!(e.to_string().contains("not finished"), "{e}");
    assert!(alice.amend("x", &c, no).is_err());
    alice.abort_merge(&c, no).unwrap();
    assert!(is_clean(&alice));
    assert_eq!(read(&alice, FILE), "one\nB\nthree\n");
    start(Apply::Revert, &base);
    alice.resolve(&guide, Side::Theirs, &c, no).unwrap();
    assert_eq!(alice.status(true).unwrap().1.unresolved(), 0);
    assert!(alice.status(true).unwrap().1.applying());
    alice.commit("Reverted A", &c, no).unwrap();
    assert!(is_clean(&alice));
    assert_eq!(read(&alice, FILE), "one\ntwo\nthree\n");

    // From another branch.
    alice.create_branch("side", &c, no).unwrap();
    let clash = put(&alice, FILE, "one\nside\nthree\n", "Clash");
    let extra = put(&alice, "extra.txt", "x\n", "Extra");
    alice.switch_branch("main", &c, no).unwrap();
    put(&alice, FILE, "one\nmain\nthree\n", "Main");
    assert!(
        !alice
            .apply(Apply::CherryPick, &extra, "Extra", &c, no)
            .unwrap()
    );
    assert_eq!(read(&alice, "extra.txt"), "x\n");
    start(Apply::CherryPick, &clash);
    alice.abort_merge(&c, no).unwrap();
    assert!(is_clean(&alice));
    start(Apply::CherryPick, &clash);
    alice.resolve(&guide, Side::Mine, &c, no).unwrap();
    alice.commit("Mine", &c, no).unwrap();
    assert_eq!(read(&alice, FILE), "one\nmain\nthree\n");
    start(Apply::CherryPick, &clash);
    write(&alice, FILE, "one\nmixed\nthree\n");
    alice.resolve(&guide, Side::AsIs, &c, no).unwrap();
    alice.commit("Mixed", &c, no).unwrap();
    assert!(is_clean(&alice));
    assert_eq!(read(&alice, FILE), "one\nmixed\nthree\n");
}

#[test]
fn restore_amend_and_bisect() {
    let Some(server) = Server::start() else {
        return;
    };
    let (alice, bob) = server.two_users();
    let c = CancelToken::new();
    let no = &mut |_: &Event| {};
    let first = head(&alice);
    let e = alice.amend("x", &c, no).unwrap_err();
    assert!(e.to_string().contains("on the server already"), "{e}");

    put(&alice, FILE, "2\n", "Two");
    let two = head(&alice);
    write(&alice, "old name.txt", "staged\n");
    alice.stage(&list(&["old name.txt"]), &c, no).unwrap();
    alice.amend("-Two, reworded\n\nbody", &c, no).unwrap();
    assert_eq!(messages(&alice), ["-Two, reworded\n\nbody", "First import"]);
    assert_ne!(head(&alice), two);
    assert_eq!(alice.status(true).unwrap().1.staged.len(), 1);
    alice.unstage(&list(&["old name.txt"]), &c, no).unwrap();
    alice.discard(&list(&["old name.txt"]), &c, no).unwrap();
    // A new branch on the server that ends at it.
    alice.create_branch("copy", &c, no).unwrap();
    assert!(alice.amend("x", &c, no).is_err(), "made on main");
    // The server answers for a second with what it listed here.
    assert_eq!(alice.branches(true).unwrap().len(), 1);
    alice.push(&c, no).unwrap();
    alice.switch_branch("main", &c, no).unwrap();
    assert!(alice.amend("x", &c, no).is_err(), "pushed with a branch");

    let hashes: Vec<String> = (3..=8)
        .map(|n| put(&alice, FILE, &format!("{n}\n"), &format!("Change {n}")))
        .collect();
    let newest = hashes[5].clone();

    // The change came with 5.
    let mut range = (first.clone(), newest.clone());
    let mut tries = 0;
    let found = loop {
        let s = alice.bisect(&range.0, &range.1, &c, no).unwrap();
        if s.found {
            break s;
        }
        tries += 1;
        let n: i64 = read(&alice, FILE).trim().parse().unwrap();
        assert_eq!(n, s.number);
        if n >= 5 {
            range.1 = s.hash;
        } else {
            range.0 = s.hash;
        }
    };
    assert_eq!((found.number, &found.hash), (5, &hashes[2]));
    assert!(tries <= 3, "{tries}");

    // Nothing that would cut off or miss the newer revisions.
    let info = alice.status(false).unwrap().0;
    assert_ne!(info.revision, info.local);
    for r in [
        alice.amend("x", &c, no),
        alice.restore(&first, "x", &c, no),
        alice.apply(Apply::Revert, &first, "x", &c, no).map(drop),
    ] {
        let e = r.unwrap_err().to_string();
        assert!(e.contains("not on the newest revision"), "{e}");
    }
    assert!(is_clean(&alice));
    alice.go_to_newest("main", &newest, &c, no).unwrap();
    assert_eq!(read(&alice, FILE), "8\n");
    assert_eq!(messages(&alice).len(), 8);

    // It goes to the server at once, so both sides must be equal.
    let e = alice.restore(&hashes[0], "x", &c, no).unwrap_err();
    assert!(e.to_string().contains("push first"), "{e}");
    alice.push(&c, no).unwrap();
    alice.restore(&hashes[0], "-Back to 3", &c, no).unwrap();
    assert_eq!(
        alice.remote_status().unwrap().remote,
        Some(head(&alice)),
        "Lore pushes it"
    );
    assert_eq!(read(&alice, FILE), "3\n");
    assert_eq!(messages(&alice)[..2], ["-Back to 3", "Change 8"]);
    assert!(is_clean(&alice));

    // On a branch, a revision made on main: Lore would commit to main.
    let main = head(&alice);
    alice.create_branch("other", &c, no).unwrap();
    let mine = put(&alice, FILE, "other\n", "Other");
    alice.push(&c, no).unwrap();
    let e = alice.restore(&hashes[1], "x", &c, no).unwrap_err();
    assert!(e.to_string().contains("another branch"), "{e}");
    let info = alice.status(false).unwrap().0;
    assert_eq!((info.branch.as_str(), info.revision), ("other", Some(mine)));
    alice.switch_branch("main", &c, no).unwrap();
    assert_eq!(head(&alice), main);

    // The server went on: refused, and back where it was.
    bob.sync(&c, no).unwrap();
    put(&bob, "bob.txt", "b\n", "Bob");
    bob.push(&c, no).unwrap();
    assert!(alice.remote_status().unwrap().remote_ahead);
    let e = alice.restore(&hashes[1], "x", &c, no).unwrap_err();
    assert!(e.to_string().contains("Sync and push first"), "{e}");
    assert_eq!(head(&alice), main);
    assert_eq!(read(&alice, FILE), "3\n");
}

#[test]
fn copies_without_some_folders_are_recognized() {
    let Some(server) = Server::start() else {
        return;
    };
    let (alice, _) = server.two_users();
    let c = CancelToken::new();
    let no = &mut |_: &Event| {};
    let missing = |l: &Lore| in_missing_folders(l.cwd(), &l.status(true).unwrap().1);
    std::fs::remove_file(alice.cwd().join("old name.txt")).unwrap();
    assert!(missing(&alice).is_empty(), "an ordinary deletion");
    for how in [&["--bare"][..], &["--root-file", "old name.txt"]] {
        let to = server.path(how[0]);
        let dest = to.to_string_lossy();
        let url = server.url();
        let args = [&["clone"], how, &["--", &url, &dest]].concat();
        server.client(server.dir.path()).run(&args, &c, no).unwrap();
        let copy = server.client(&to);
        // Lore can look at the files of a new bare clone only with the server.
        copy.run(&["status", "--scan"], &c, no).unwrap();
        assert_eq!(missing(&copy), [FILE], "{how:?}");
        let rev = head(&copy);
        let e = copy.apply(Apply::Revert, &rev, "x", &c, no).unwrap_err();
        assert!(e.to_string().contains("folders"), "{e}");
        assert_eq!(head(&copy), rev);
    }
}
