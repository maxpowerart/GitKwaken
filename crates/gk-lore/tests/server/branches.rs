//! Comparing, protecting, archiving and resetting branches; dependencies
//! between files and copies made from them.

use super::*;
use gk_lore::dependencies::only_dependencies_staged;

fn text(l: &Lore, path: &str) -> String {
    std::fs::read_to_string(l.cwd().join(path)).unwrap()
}

fn paths(d: &[Dependency]) -> Vec<&str> {
    d.iter().map(|d| d.path.as_str()).collect()
}

fn all() -> Follow {
    Follow {
        recursive: true,
        ..Default::default()
    }
}

#[test]
fn comparing_and_archiving() {
    let Some(server) = Server::start() else {
        return;
    };
    let (alice, bob) = server.two_users();
    let c = CancelToken::new();
    let no = &mut |_: &Event| {};
    alice.create_branch("feature/one", &c, no).unwrap();
    write(&alice, "docs/guide.md", "one\nbranch\nthree\n");
    write(&alice, "new.txt", "new\n");
    std::fs::remove_file(alice.cwd().join("old name.txt")).unwrap();
    commit(
        &alice,
        &["docs/guide.md", "new.txt", "old name.txt"],
        "On the branch",
    );
    alice.push(&c, no).unwrap();
    alice.switch_branch("main", &c, no).unwrap();
    write(&alice, "docs/guide.md", "one\nmain\nthree\n");
    write(&alice, "main.txt", "m\n");
    commit(&alice, &["docs/guide.md", "main.txt"], "On main");
    alice.push(&c, no).unwrap();

    // Also for a branch that is only on the server.
    bob.sync(&c, no).unwrap();
    for l in [&alice, &bob] {
        let d = l.compare_branches("feature/one", "main").unwrap();
        let files: Vec<_> = d
            .files
            .iter()
            .map(|f| (&*f.path, f.action, f.merge))
            .collect();
        assert_eq!(
            files,
            [
                ("docs/guide.md", Action::Modify, MergeOutcome::Conflict),
                ("new.txt", Action::Add, MergeOutcome::Clean),
                ("old name.txt", Action::Delete, MergeOutcome::Clean),
            ],
            "nothing of main"
        );
        // The diffs say what the branch did, not what main did.
        let repo = LoreRepo::open(l.cwd()).unwrap();
        let s = LoreSession::open_with(repo, l.clone(), None, || {});
        let shown = |i: usize| {
            let t = d.diff_of(&d.files[i]);
            diff_text(&loaded("diff", || s.diff(&t, 0, PLAIN)))
        };
        assert!(shown(0).contains("-two\n+branch\n"), "{}", shown(0));
        assert!(shown(1).contains("+new\n"));
        assert!(shown(2).contains("-content\n"));
    }
    let back = alice.compare_branches("main", "feature/one").unwrap();
    assert_eq!((back.files.len(), back.conflicts()), (2, 1));

    // Archived: gone from both lists.
    let e = alice.archive_branch("main", &c, no).unwrap_err();
    assert!(e.to_string().contains("current branch"), "{e}");
    assert!(alice.archive_branch("feature/one", &c, no).unwrap());
    assert_eq!(alice.branches(false).unwrap().len(), 1);
    // The server may still answer from before when it was asked at the same
    // time, here by the sessions above.
    let end = Instant::now() + Duration::from_secs(20);
    while bob.branches(true).unwrap().len() > 1 {
        assert!(Instant::now() < end, "still on the server");
        std::thread::sleep(Duration::from_millis(200));
    }

    // One that was never pushed.
    alice.create_branch("mine", &c, no).unwrap();
    alice.switch_branch("main", &c, no).unwrap();
    assert!(!alice.archive_branch("mine", &c, no).unwrap());
    assert_eq!(alice.branches(false).unwrap().len(), 1);
}

#[test]
fn a_protected_branch_refuses_pushes() {
    let Some(server) = Server::start() else {
        return;
    };
    let (alice, bob) = server.two_users();
    let c = CancelToken::new();
    let no = &mut |_: &Event| {};
    let repo = LoreRepo::open(alice.cwd()).unwrap();
    let s = LoreSession::open_with(repo, alice.clone(), None, || {});
    wait(&s, "server", |s| s.remote.online().then_some(()));
    assert!(s.snapshot().remote.protected.is_empty());
    s.protect_branch("main".into(), true);
    wait(&s, "protection", |s| {
        s.remote.protected.contains("main").then_some(())
    });
    assert!(bob.is_protected("main").unwrap());

    write(&bob, "docs/guide.md", "bob\n");
    commit(&bob, &["docs/guide.md"], "Bob edits");
    let e = bob.push(&c, no).unwrap_err().to_string();
    assert!(e.starts_with("The branch is protected"), "{e}");
    assert!(bob.remote_status().unwrap().local_ahead, "nothing is lost");
    // The advice works: another branch takes the revision.
    bob.create_branch("bobs", &c, no).unwrap();
    bob.push(&c, no).unwrap();
    bob.protect_branch("bobs", true, &c, no).unwrap();
    alice.sync(&c, no).unwrap();
    let e = alice
        .archive_branch("bobs", &c, no)
        .unwrap_err()
        .to_string();
    assert!(e.contains("Unprotect it first"), "{e}");

    // Without a login on the server, everybody may.
    bob.protect_branch("main", false, &c, no).unwrap();
    s.protect_branch("bobs".into(), false);
    wait(&s, "no protection", |s| {
        s.remote.protected.is_empty().then_some(())
    });
    bob.switch_branch("main", &c, no).unwrap();
    bob.push(&c, no).unwrap();
}

/// On a server with a login: who made the repository, and who has the right.
#[test]
fn only_some_may_protect() {
    let issuer = issuer::Issuer::start(0, 0);
    for (user, rights, may) in [
        ("ann", "", true),
        ("bob", "", false),
        ("bob", "\"read\", \"write\", \"set-protected\"", true),
    ] {
        issuer.set_user("ann");
        let mut config = issuer.server_config();
        if !rights.is_empty() {
            let more = format!("implicit_actions = [{rights}]\n[server.auth.oidc]");
            config = config.replace("[server.auth.oidc]", &more);
        }
        let Some(server) = Server::start_with(&config) else {
            return;
        };
        let dir = server.path("ann");
        std::fs::create_dir_all(&dir).unwrap();
        let ann = server.client(&dir);
        let c = CancelToken::new();
        let no = &mut |_: &Event| {};
        login(&ann, &server.url());
        ann.run(&["repository", "create", &server.url()], &c, no)
            .unwrap();
        write(&ann, "a.txt", "a");
        commit(&ann, &["a.txt"], "First");
        ann.push(&c, no).unwrap();
        issuer.set_user(user);
        ann.run(&["auth", "clear"], &c, no).unwrap();
        let dir = server.path("second");
        let at = server.client(server.dir.path());
        login_as(&at, &server.url(), user);
        at.clone_repo(&server.url(), &dir, &CloneOptions::default(), &c, no)
            .unwrap();
        let ann = server.client(&dir);
        let r = ann.protect_branch("main", true, &c, no);
        assert_eq!(ann.is_protected("main").unwrap(), may);
        if may {
            r.unwrap();
            write(&ann, "a.txt", "b");
            commit(&ann, &["a.txt"], "Second");
            let e = ann.push(&c, no).unwrap_err().to_string();
            assert!(e.starts_with("The branch is protected"), "{e}");
            ann.protect_branch("main", false, &c, no).unwrap();
            ann.push(&c, no).unwrap();
        } else {
            let e = r.unwrap_err().to_string();
            assert!(e.contains("may not change the protection"), "{e}");
            assert!(e.contains("set-protected"), "{e}");
        }
    }
}

#[test]
fn moving_a_branch_back() {
    let Some(server) = Server::start() else {
        return;
    };
    let (alice, _) = server.two_users();
    let c = CancelToken::new();
    let no = &mut |_: &Event| {};
    for n in ["2", "3", "4"] {
        write(&alice, "n.txt", n);
        commit(&alice, &["n.txt"], n);
        if n == "2" {
            alice.push(&c, no).unwrap();
        }
    }
    let h = alice.history(None, false, 10).unwrap();
    let first = h[3].hash.clone();
    let l = alice.left_behind("main", &first).unwrap();
    let numbers: Vec<_> = l.revisions.iter().map(|r| r.number).collect();
    assert_eq!(numbers, [4, 3, 2]);
    assert_eq!(l.only_here(), Some(2), "one was pushed");
    let e = alice.left_behind("main", &"ab".repeat(32)).unwrap_err();
    assert!(e.to_string().contains("does not contain"), "{e}");

    // Changes are not overwritten, and staged ones stop it.
    write(&alice, "n.txt", "changed");
    let e = alice.reset_branch("main", &first, &c, no).unwrap_err();
    assert!(e.to_string().contains("Commit or discard"), "{e}");
    assert_eq!(text(&alice, "n.txt"), "changed");
    alice.stage(&list(&["n.txt"]), &c, no).unwrap();
    let e = alice.reset_branch("main", &first, &c, no).unwrap_err();
    assert!(e.to_string().contains("staged"), "{e}");
    alice.unstage(&list(&["n.txt"]), &c, no).unwrap();
    alice.discard(&list(&["n.txt"]), &c, no).unwrap();

    alice.reset_branch("main", &h[1].hash, &c, no).unwrap();
    assert_eq!(text(&alice, "n.txt"), "3");
    assert_eq!(alice.history(None, false, 10).unwrap().len(), 3);
    // The hash still leads back.
    alice.reset_branch("main", &h[0].hash, &c, no).unwrap();
    assert_eq!(text(&alice, "n.txt"), "4");
    // Another branch moves without the working copy.
    alice.create_branch("other", &c, no).unwrap();
    alice.reset_branch("main", &first, &c, no).unwrap();
    assert_eq!(text(&alice, "n.txt"), "4");
    let main = alice.history(Some("main"), false, 10).unwrap();
    assert_eq!(main.len(), 1);
    assert!(alice.status(true).unwrap().1.is_clean());
}

#[test]
fn dependencies_and_a_copy_made_from_them() {
    let Some(server) = Server::start() else {
        return;
    };
    let (alice, _) = server.two_users();
    let c = CancelToken::new();
    let no = &mut |_: &Event| {};
    let files = [
        "maps/town.map",
        "art/[1] wall {a}.mat",
        "art/deep/wall.png",
        "art/other.png",
        "src/a.c",
    ];
    for f in files {
        write(&alice, f, f);
    }
    commit(&alice, &files, "More");
    let (map, wall, png) = (files[0], files[1], files[2]);
    alice
        .add_dependencies(map, &list(&[wall]), &[], &c, no)
        .unwrap();
    alice
        .add_dependencies(wall, &list(&[png]), &list(&["art", "big"]), &c, no)
        .unwrap();
    let near = Follow::default();
    assert_eq!(
        paths(&alice.dependencies(map, false, &near).unwrap()),
        [wall]
    );
    let d = alice.dependencies(map, false, &all()).unwrap();
    assert_eq!(paths(&d), [wall, png]);
    assert_eq!((d[1].depth, &*d[1].tags), (1, &[][..]));
    let one = Follow { levels: 1, ..all() };
    assert_eq!(
        paths(&alice.dependencies(map, false, &one).unwrap()),
        [wall]
    );
    let d = alice.dependencies(png, true, &all()).unwrap();
    assert_eq!(paths(&d), [wall, map]);
    assert_eq!(d[0].tags, ["art", "big"]);
    let tagged = |t: &str| Follow {
        tags: list(&["none", t]),
        ..all()
    };
    let of = |f: &Follow| alice.dependencies(wall, false, f).unwrap().len();
    assert_eq!(
        (of(&tagged("art")), of(&tagged("x"))),
        (1, 0),
        "any of them"
    );
    let e = alice
        .add_dependencies(png, &list(&[map]), &[], &c, no)
        .unwrap_err();
    assert!(e.to_string().contains("invalid arguments"), "a circle: {e}");

    // Nothing but dependencies: no file is listed, and an ordinary commit
    // is refused.
    let (info, f) = alice.status(true).unwrap();
    assert!(f.is_clean() && only_dependencies_staged(&info, &f));
    assert!(alice.commit("Needs", &c, no).is_err());
    alice.commit_dependencies("Needs", &c, no).unwrap();
    let (info, f) = alice.status(true).unwrap();
    assert!(!only_dependencies_staged(&info, &f));
    alice.push(&c, no).unwrap();

    // Before there is a copy.
    let at = server.client(server.dir.path());
    let l = at.listing(&server.url(), None, &c).unwrap();
    let roots = list(&[map]);
    let k = l.lore().with_needed(&roots, &all()).unwrap();
    assert_eq!(k.files.len(), 3);
    let e = l.lore().with_needed(&list(&["no.txt"]), &all());
    assert!(e.unwrap_err().to_string().contains("no.txt"));
    let dest = server.path("part");
    let o = CloneOptions {
        view: k.view(),
        ..as_user("cleo@example.com")
    };
    at.clone_repo(&server.url(), &dest, &o, &c, no).unwrap();
    let cleo = server.client(&dest);
    let on_disk = |want: &[&str]| {
        for f in files.iter().chain(&["docs/guide.md", "old name.txt"]) {
            assert_eq!(dest.join(f).exists(), want.contains(f), "{f}");
        }
        assert!(cleo.status(true).unwrap().1.is_clean());
    };
    on_disk(&[map, wall, png]);
    assert_eq!(KeptFiles::of(&View::read(&dest)), Some(k));

    // What needs a file is known without having it.
    cleo.keep_files(&list(&[png]), &all(), &c, no).unwrap();
    on_disk(&[png]);
    assert_eq!(
        paths(&cleo.dependencies(png, true, &all()).unwrap()),
        [wall, map]
    );

    // New dependencies come with the sync that is part of it.
    assert!(alice.remove_dependency(wall, png, &c, no).unwrap());
    assert!(!alice.remove_dependency(wall, png, &c, no).unwrap());
    alice
        .add_dependencies(map, &list(&["src/a.c"]), &[], &c, no)
        .unwrap();
    // Staged files take them along.
    write(&alice, "docs/guide.md", "main\n");
    commit(&alice, &["docs/guide.md"], "Other needs");
    alice.push(&c, no).unwrap();
    cleo.keep_files(&roots, &all(), &c, no).unwrap();
    on_disk(&[map, wall, "src/a.c"]);

    // Lore does not see new files in such a copy; the UI warns of it.
    write(&cleo, "maps/fresh.map", "x");
    assert!(cleo.status(true).unwrap().1.is_clean());

    // A merge that touches folders which are not there loses nothing.
    cleo.create_branch("work", &c, no).unwrap();
    write(&cleo, map, "work");
    commit(&cleo, &[map], "Work");
    write(&alice, "docs/more.md", "more");
    write(&alice, map, "main");
    commit(&alice, &["docs/more.md", map], "Main");
    alice.push(&c, no).unwrap();
    cleo.switch_branch("main", &c, no).unwrap();
    cleo.sync(&c, no).unwrap();
    assert_eq!(cleo.merge_branch("work", "", &c, no).unwrap(), [map]);
    cleo.resolve(&roots, Side::Theirs, &c, no).unwrap();
    cleo.commit("Merge", &c, no).unwrap();
    cleo.push(&c, no).unwrap();
    alice.sync(&c, no).unwrap();
    assert_eq!(text(&alice, map), "work");
    for f in files.iter().chain(&["docs/guide.md", "docs/more.md"]) {
        assert!(alice.cwd().join(f).exists(), "{f} is lost");
    }
}
