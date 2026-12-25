//! End-to-end tests against a real Lore server on this machine.
//!
//! They need the `lore` and `loreserver` executables: run
//! `scripts/fetch-lore.sh` (into `target/lore-bin`) or set `GITKWAKEN_LORE`
//! and `GITKWAKEN_LORESERVER`. Without them the tests pass with a note, or
//! fail when `GITKWAKEN_REQUIRE_LORE` is set, as on CI.
//!
//! The server listens on 127.0.0.1 only; every file is in a temp folder.

mod issuer;

use gk_cli::{CancelToken, CommandLog};
use gk_core::Load;
use gk_lore::client::DiffOptions;
use gk_lore::model::RevisionFile;
use gk_lore::session::HistoryQuery;
use gk_lore::*;
use gk_status::Kind;
use std::io::Write as _;
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn binaries() -> Option<(PathBuf, PathBuf)> {
    let find = |var: &str, name: &str| {
        let p = std::env::var_os(var).map(PathBuf::from).unwrap_or_else(|| {
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../target/lore-bin")
                .join(format!("{name}{}", std::env::consts::EXE_SUFFIX))
        });
        p.canonicalize().ok()
    };
    let r = find("GITKWAKEN_LORE", "lore").zip(find("GITKWAKEN_LORESERVER", "loreserver"));
    if r.is_none() {
        assert!(
            std::env::var_os("GITKWAKEN_REQUIRE_LORE").is_none(),
            "GITKWAKEN_REQUIRE_LORE is set but lore / loreserver are missing"
        );
        // Not eprintln!: the test harness would hide it.
        let _ = writeln!(
            std::io::stderr(),
            "SKIPPED: lore and loreserver not found; run scripts/fetch-lore.sh first"
        );
    }
    r
}

struct Server {
    child: Child,
    port: u16,
    dir: tempfile::TempDir,
    lore: PathBuf,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A port free for both TCP and UDP.
fn free_port() -> u16 {
    for _ in 0..50 {
        let t = TcpListener::bind("127.0.0.1:0").unwrap();
        let p = t.local_addr().unwrap().port();
        if UdpSocket::bind(("127.0.0.1", p)).is_ok() {
            return p;
        }
    }
    panic!("no free port");
}

impl Server {
    fn start() -> Option<Server> {
        Self::start_with("")
    }

    fn start_with(config: &str) -> Option<Server> {
        let (lore, exe) = binaries()?;
        let dir = tempfile::tempdir().unwrap();
        let (port, http) = (free_port(), free_port());
        let store = dir
            .path()
            .join("store")
            .to_string_lossy()
            .replace('\\', "/");
        std::fs::create_dir_all(dir.path().join("config")).unwrap();
        std::fs::write(
            dir.path().join("config/local.toml"),
            format!(
                "[server.quic]\nhost = \"127.0.0.1\"\nport = {port}\n\
                 [server.quic_internal]\nhost = \"127.0.0.1\"\n\
                 [server.grpc]\nhost = \"127.0.0.1\"\nport = {port}\n\
                 [server.grpc_internal]\nhost = \"127.0.0.1\"\n\
                 [server.http]\nhost = \"127.0.0.1\"\nport = {http}\n\
                 [immutable_store.local]\npath = \"{store}\"\n\
                 [mutable_store.local]\npath = \"{store}\"\n{config}"
            ),
        )
        .unwrap();
        let log = std::fs::File::create(dir.path().join("server.log")).unwrap();
        let mut cmd = Command::new(exe);
        cmd.arg("--config")
            .arg(dir.path().join("config"))
            .current_dir(dir.path())
            .env_remove("LORE_ENV")
            .stdin(Stdio::null())
            .stdout(log.try_clone().unwrap())
            .stderr(log);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt as _;
            cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        let s = Server {
            child: cmd.spawn().unwrap(),
            port,
            dir,
            lore,
        };
        let end = Instant::now() + Duration::from_secs(60);
        while TcpStream::connect(("127.0.0.1", http)).is_err()
            || TcpStream::connect(("127.0.0.1", port)).is_err()
        {
            assert!(
                Instant::now() < end,
                "server did not start:\n{}",
                std::fs::read_to_string(s.dir.path().join("server.log")).unwrap_or_default()
            );
            std::thread::sleep(Duration::from_millis(100));
        }
        Some(s)
    }

    fn url(&self) -> String {
        format!("lore://127.0.0.1:{}/my-project", self.port)
    }

    /// A client whose global state stays in the test folder.
    fn client(&self, cwd: &Path) -> Lore {
        Lore::new(cwd, CommandLog::default())
            .with_exe(&self.lore)
            .env("LORE_GLOBAL_PATH", self.dir.path().join("global"))
            .env("LORE_AUTH_PATH", self.dir.path().join("auth"))
            .env("LORE_AUTH_STORE", "fallback")
            .env("LORE_USE_SERVICE", "0")
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    /// Creates the repository on the server with a first revision, and
    /// clones it for a second user.
    fn two_users(&self) -> (Lore, Lore) {
        let a = self.path("alice");
        std::fs::create_dir_all(a.join("docs")).unwrap();
        let alice = self.client(&a);
        let c = CancelToken::new();
        alice
            .run(
                &[
                    "--identity",
                    "alice@example.com",
                    "repository",
                    "create",
                    &self.url(),
                ],
                &c,
                &mut |_| {},
            )
            .unwrap();
        std::fs::write(a.join("docs/guide.md"), "one\ntwo\nthree\n").unwrap();
        std::fs::write(a.join("old name.txt"), "content\n").unwrap();
        commit(&alice, &["docs/guide.md", "old name.txt"], "First import");
        alice.push(&c, &mut |_| {}).unwrap();

        let b = self.path("bob");
        let mut progress = 0;
        self.client(self.dir.path())
            .clone_repo(
                &self.url(),
                &b,
                None,
                Some("bob@example.com"),
                &c,
                &mut |e| {
                    progress += e.is("repositoryCloneProgress") as u32;
                },
            )
            .unwrap();
        assert!(progress > 0);
        (alice, self.client(&b))
    }
}

fn list(p: &[&str]) -> Vec<String> {
    p.iter().map(|s| s.to_string()).collect()
}

fn commit(l: &Lore, paths: &[&str], message: &str) -> i64 {
    let c = CancelToken::new();
    l.stage(&list(paths), &c, &mut |_| {}).unwrap();
    l.commit(message, &c, &mut |_| {}).unwrap().unwrap()
}

fn kinds(v: &[FileEntry]) -> Vec<(String, Kind)> {
    v.iter().map(|f| (f.path.clone(), f.kind())).collect()
}

const PLAIN: DiffOptions = DiffOptions {
    context: 3,
    ignore_whitespace: false,
};

fn diff_text(d: &gk_diff::FileDiff) -> String {
    gk_diff::to_unified("f", "f", d)
}

#[test]
fn client_against_a_server() {
    let Some(server) = Server::start() else {
        return;
    };
    let (alice, bob) = server.two_users();
    let c = CancelToken::new();
    let no = &mut |_: &Event| {};
    assert_eq!(alice.version().unwrap().warning(), None);
    let repo = LoreRepo::open(bob.cwd()).unwrap();
    assert_eq!(repo.remote_url, format!("lore://127.0.0.1:{}", server.port));
    assert_eq!(repo.identity.as_deref(), Some("bob@example.com"));

    // Status, stage, unstage, discard.
    let w = |l: &Lore, p: &str, t: &str| std::fs::write(l.cwd().join(p), t).unwrap();
    w(&alice, "docs/guide.md", "one\n2\nthree\n");
    w(&alice, "-new ü.txt", "new\n");
    let (info, files) = alice.status(true).unwrap();
    assert_eq!((info.branch.as_str(), info.number), ("main", 1));
    assert_eq!(
        kinds(&files.unstaged),
        [
            ("-new ü.txt".to_string(), Kind::Untracked),
            ("docs/guide.md".to_string(), Kind::Modified)
        ]
    );
    let both = list(&["-new ü.txt", "docs/guide.md"]);
    alice.stage(&both, &c, no).unwrap();
    assert_eq!(alice.status(true).unwrap().1.staged.len(), 2);
    alice.unstage(&both, &c, no).unwrap();
    assert_eq!(alice.status(true).unwrap().1.unstaged.len(), 2);
    let d = alice.diff("docs/guide.md", None, PLAIN).unwrap();
    assert!(diff_text(&d).contains("-two\n+2\n"), "{}", diff_text(&d));
    let d = alice.diff("-new ü.txt", None, PLAIN).unwrap();
    assert_eq!((d.additions, d.deletions), (1, 0));
    alice.discard(&list(&["docs/guide.md"]), &c, no).unwrap();
    assert_eq!(
        std::fs::read_to_string(alice.cwd().join("docs/guide.md")).unwrap(),
        "one\ntwo\nthree\n"
    );

    // Ignored files are reported by lore, but are no changes.
    w(&alice, ".loreignore", "*.obj\n.loreignore\n");
    w(&alice, "main.obj", "ignored");
    assert_eq!(
        kinds(&alice.status(true).unwrap().1.unstaged),
        [("-new ü.txt".to_string(), Kind::Untracked)]
    );

    // Commit with a message that looks like an option, then push. The date of
    // an import from git is read back.
    alice.stage(&list(&["-new ü.txt"]), &c, no).unwrap();
    let meta = ["git-date", "2021-03-04T05:06:07+03:00"];
    alice
        .run(&["revision", "metadata", "set", meta[0], meta[1]], &c, no)
        .unwrap();
    let n = alice.commit("-m \"quoted\"\n\nbody ü", &c, no).unwrap();
    assert_eq!(n, Some(2));
    let h = alice.history(None, false, 10).unwrap();
    assert_eq!(h.iter().map(|r| r.number).collect::<Vec<_>>(), [2, 1]);
    assert_eq!(h[0].date_ms(), 1_614_823_567_000);
    assert_eq!(h[1].date_ms(), h[1].time_ms);
    assert_eq!(h[0].message, "-m \"quoted\"\n\nbody ü");
    assert_eq!(h[0].author, "alice@example.com");
    assert!(alice.remote_status().unwrap().local_ahead);
    alice.push(&c, no).unwrap();
    assert!(!alice.remote_status().unwrap().local_ahead);

    // The other side sees it, before and after its sync.
    assert!(bob.remote_status().unwrap().remote_ahead);
    assert_eq!(bob.history(None, false, 10).unwrap().len(), 1);
    assert_eq!(bob.history(Some("main"), true, 10).unwrap().len(), 2);
    assert!(!bob.sync(&c, no).unwrap());
    assert_eq!(bob.history(None, false, 10).unwrap(), h);
    let det = bob.revision_details(&h[0].hash).unwrap();
    assert_eq!(
        det.files,
        [RevisionFile {
            path: "-new ü.txt".into(),
            from: None,
            size: 4,
            action: Action::Add
        }]
    );
    assert_eq!(
        bob.file_at("docs/guide.md", &h[1].hash).unwrap(),
        b"one\ntwo\nthree\n"
    );

    // Diverge: the push is refused with advice, the sync leaves a conflict.
    w(&bob, "docs/guide.md", "one\nbob\nthree\n");
    commit(&bob, &["docs/guide.md"], "Bob edits");
    bob.push(&c, no).unwrap();
    w(&alice, "docs/guide.md", "one\nalice\nthree\n");
    commit(&alice, &["docs/guide.md"], "Alice edits");
    let e = alice.push(&c, no).unwrap_err();
    assert_eq!(e.downcast_ref::<LoreError>().unwrap().code, 41);
    assert!(e.to_string().contains("Sync first"), "{e}");
    assert!(alice.sync(&c, no).unwrap());
    let (info, files) = alice.status(true).unwrap();
    assert!(info.merging());
    assert_eq!(files.unresolved(), 1);
    let guide = list(&["docs/guide.md"]);
    alice.resolve(&guide, Side::Theirs, &c, no).unwrap();
    assert_eq!(alice.status(true).unwrap().1.unresolved(), 0);
    alice.commit("Merge", &c, no).unwrap();
    assert!(!alice.status(true).unwrap().0.merging());
    alice.push(&c, no).unwrap();
    assert!(alice.history(None, false, 1).unwrap()[0].is_merge());

    // Branches: create, commit, switch, merge.
    alice.create_branch("feature/one", &c, no).unwrap();
    w(&alice, "feature.txt", "f\n");
    commit(&alice, &["feature.txt"], "Feature");
    alice.push(&c, no).unwrap();
    let b = alice.branches(false).unwrap();
    assert!(b.iter().any(|b| b.name == "feature/one" && b.current));
    assert!(
        bob.branches(true)
            .unwrap()
            .iter()
            .any(|b| b.name == "feature/one")
    );
    alice.switch_branch("main", &c, no).unwrap();
    assert!(!alice.cwd().join("feature.txt").exists());
    assert!(
        alice
            .merge_branch("feature/one", "Merge feature", &c, no)
            .unwrap()
            .is_empty()
    );
    assert!(alice.cwd().join("feature.txt").exists());
    assert_eq!(
        alice.history(None, false, 1).unwrap()[0].message,
        "Merge feature"
    );

    // Merge with a conflict, then abort it.
    alice.create_branch("feature/two", &c, no).unwrap();
    w(&alice, "docs/guide.md", "one\nbranch\nthree\n");
    commit(&alice, &["docs/guide.md"], "On two");
    alice.switch_branch("main", &c, no).unwrap();
    w(&alice, "docs/guide.md", "one\nmain\nthree\n");
    commit(&alice, &["docs/guide.md"], "On main");
    assert_eq!(
        alice.merge_branch("feature/two", "", &c, no).unwrap(),
        ["docs/guide.md"]
    );
    alice.abort_merge(&c, no).unwrap();
    let (info, files) = alice.status(true).unwrap();
    assert!(!info.merging() && files.is_clean());

    // Locks are visible to the other user; nothing enforces them.
    alice
        .lock(&list(&["docs/guide.md", "feature.txt"]), &c, no)
        .unwrap();
    let l = bob.locks().unwrap();
    assert_eq!(
        l.iter().map(|l| l.path.as_str()).collect::<Vec<_>>(),
        ["docs/guide.md", "feature.txt"]
    );
    alice.unlock(&list(&["docs/guide.md"]), &c, no).unwrap();
    assert_eq!(bob.locks().unwrap().len(), 1);

    // Readable failures.
    let e = alice.login(None, &c, no).unwrap_err().to_string();
    assert!(e.contains("No authentication configured"), "{e}");
    let e = server
        .client(server.dir.path())
        .clone_repo(
            &format!("{}-missing", server.url()),
            &server.path("x"),
            None,
            None,
            &c,
            no,
        )
        .unwrap_err();
    assert!(e.to_string().starts_with("Not found"), "{e}");
    let e = alice.stage(&list(&["nope.txt"]), &c, no).unwrap_err();
    assert!(e.to_string().contains("nope.txt"), "{e}");
}

fn wait<T>(s: &LoreSession, what: &str, f: impl Fn(&LoreSnapshot) -> Option<T>) -> T {
    let end = Instant::now() + Duration::from_secs(60);
    loop {
        let snap = s.snapshot();
        if let Some(v) = f(&snap) {
            return v;
        }
        assert!(
            Instant::now() < end,
            "timeout: {what}; status error {:?}, remote error {:?}, messages {:?}",
            snap.status_error,
            snap.remote.error,
            snap.messages
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn loaded<T>(what: &str, f: impl Fn() -> Load<T>) -> std::sync::Arc<T> {
    let end = Instant::now() + Duration::from_secs(60);
    loop {
        match f() {
            Load::Ready(v) => return v,
            Load::Failed(e) => panic!("{what}: {e}"),
            Load::Loading => assert!(Instant::now() < end, "timeout: {what}"),
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn session_follows_the_working_copy() {
    let Some(mut server) = Server::start() else {
        return;
    };
    let (alice, bob) = server.two_users();
    let repo = LoreRepo::open(alice.cwd()).unwrap();
    let s = LoreSession::open_with(repo, alice.clone(), None, || {});
    wait(&s, "first load", |s| {
        (s.loaded && !s.scanning && !s.history_loading && s.remote.online()).then_some(())
    });
    let snap = s.snapshot();
    assert!(snap.files.is_clean());
    assert_eq!(snap.history.len(), 1);
    assert_eq!(snap.branches.len(), 1);
    assert_eq!(snap.ahead_behind(), Some((0, 0)));

    // A change outside the app shows up by itself.
    std::fs::write(alice.cwd().join("docs/guide.md"), "one\nX\nthree\n").unwrap();
    wait(&s, "watcher", |s| {
        (s.files.unstaged.len() == 1).then_some(())
    });
    let gen_ = s.snapshot().files_gen;
    let t = LoreTarget::Worktree {
        path: "docs/guide.md".into(),
    };
    let d = loaded("diff", || s.diff(&t, gen_, PLAIN));
    assert_eq!((d.additions, d.deletions), (1, 1));

    // Move a file, commit and push through the queue.
    std::fs::rename(
        alice.cwd().join("old name.txt"),
        alice.cwd().join("moved.txt"),
    )
    .unwrap();
    s.run_op("Commit", Refresh::ALL, |l, c, e| {
        l.run(&["stage", "move", "old name.txt", "moved.txt"], c, e)?;
        l.stage(&["docs/guide.md".into()], c, e)?;
        l.commit("Second", c, e)?;
        l.push(c, e)?;
        Ok("done".into())
    });
    wait(&s, "commit", |s| {
        (s.history.len() == 2 && s.files.is_clean() && s.op.is_none()).then_some(())
    });
    assert_eq!(s.snapshot().messages.last().unwrap().text, "done");

    // Revision details and the diff of a moved file and of the first revision.
    let hash = s.snapshot().history[0].hash.clone();
    let det = loaded("details", || s.revision_details(&hash));
    let moved = det.files.iter().find(|f| f.path == "moved.txt").unwrap();
    assert_eq!(
        (moved.kind(), moved.from.as_deref()),
        (Kind::Renamed, Some("old name.txt"))
    );
    let t = LoreTarget::revision(&det, moved);
    assert!(
        loaded("moved", || s.diff(&t, 0, PLAIN)).is_empty(),
        "same content"
    );
    let first = s.snapshot().history[1].hash.clone();
    let det = loaded("details", || s.revision_details(&first));
    let t = LoreTarget::revision(&det, &det.files[0]);
    assert_eq!(loaded("first", || s.diff(&t, 0, PLAIN)).additions, 3);

    // The other user pushes: seen after a check, and in the server's history.
    let c = CancelToken::new();
    bob.sync(&c, &mut |_| {}).unwrap();
    std::fs::write(bob.cwd().join("bob.txt"), "b\n").unwrap();
    commit(&bob, &["bob.txt"], "Bob");
    bob.push(&c, &mut |_| {}).unwrap();
    bob.lock(&["bob.txt".into()], &c, &mut |_| {}).unwrap();
    s.refresh(Refresh::REMOTE);
    wait(&s, "behind", |s| {
        (s.ahead_behind() == Some((0, 1))).then_some(())
    });
    wait(&s, "lock", |s| {
        s.remote.lock_of(&s.info.branch_id, "bob.txt").map(drop)
    });
    s.set_history(HistoryQuery {
        branch: Some("main".into()),
        remote: true,
        limit: 2,
    });
    wait(&s, "server history", |s| {
        (s.history.first().is_some_and(|r| r.number == 3) && s.history_more).then_some(())
    });

    // Failures become a message; the queue goes on.
    s.run_op("Stage", Refresh::FILES, |l, c, e| {
        l.stage(&["nope.txt".into()], c, e).map(|_| String::new())
    });
    let m = wait(&s, "message", |s| {
        s.messages
            .iter()
            .find(|m| m.text.starts_with("Stage failed"))
            .cloned()
    });
    assert!(m.text.contains("nope.txt"));

    // The server goes away: local work continues, the last answer stays.
    server.child.kill().unwrap();
    server.child.wait().unwrap();
    s.refresh(Refresh::REMOTE);
    wait(&s, "offline", |s| s.remote.error.clone());
    assert!(!s.snapshot().remote.online() && !s.snapshot().remote.locks.is_empty());
    assert!(alice.history(None, false, 5).unwrap().len() >= 2);
    alice.status(true).unwrap();
    let e = alice.sync(&c, &mut |_| {}).unwrap_err();
    assert!(e.to_string().contains("cannot be reached"), "{e}");
}

/// Logs in as the UI does; the test provider approves after two polls.
fn login(l: &Lore, url: &str) -> Vec<Event> {
    let mut seen = Vec::new();
    let who = l
        .login(Some(url), &CancelToken::new(), &mut |e| {
            seen.push(e.clone())
        })
        .unwrap();
    assert_eq!(who.as_deref(), Some("ann"));
    seen
}

#[test]
fn login_when_the_server_wants_one() {
    if binaries().is_none() {
        return;
    }
    let provider = issuer::Issuer::start(0, 2);
    let server = Server::start_with(&provider.server_config()).unwrap();
    let c = CancelToken::new();
    let no = &mut |_: &Event| {};
    let refused = |e: anyhow::Error| {
        let e = e.downcast::<LoreError>().unwrap();
        assert!(e.not_authenticated(), "{e}");
    };
    let dir = server.path("ann");
    std::fs::create_dir_all(&dir).unwrap();
    let ann = server.client(&dir);
    let url = server.url();
    refused(
        server
            .client(server.dir.path())
            .clone_repo(&url, &server.path("x"), None, None, &c, no)
            .unwrap_err(),
    );

    // The page and the code are told while lore waits.
    let ev = login(&ann, &url);
    let auth = ev.iter().find(|e| e.is("authUrl")).unwrap();
    assert_eq!(auth.str("url"), format!("{}/device", provider.url));
    assert_eq!(auth.str("userCode"), issuer::CODE);
    assert!(ev.iter().any(|e| e.is("authPending")));

    ann.run(&["repository", "create", &url], &c, no).unwrap();
    std::fs::write(dir.join("a.txt"), "1\n").unwrap();
    commit(&ann, &["a.txt"], "One");
    ann.push(&c, no).unwrap();
    ann.lock(&list(&["a.txt"]), &c, no).unwrap();
    std::fs::write(dir.join("a.txt"), "2\n").unwrap();
    commit(&ann, &["a.txt"], "Two");

    // The login is gone (expired, or removed): the session says so, and an
    // operation waits for the next one.
    ann.run(&["auth", "clear"], &c, no).unwrap();
    refused(ann.sync(&c, no).unwrap_err());
    let s = LoreSession::open_with(LoreRepo::open(&dir).unwrap(), ann.clone(), None, || {});
    wait(&s, "login needed", |s| {
        (s.loaded && s.remote.login_needed).then_some(())
    });
    let push = |s: &LoreSession| {
        s.run_op("Push", Refresh::ALL, |l, c, e| {
            l.push(c, e).map(|_| "pushed".into())
        });
        wait(s, "waits", |s| s.waits_for_login.clone())
    };
    assert_eq!(push(&s), "Push");
    assert!(s.snapshot().messages.is_empty() && s.snapshot().op.is_none());
    s.login_finished(false);
    let m = wait(&s, "given up", |s| s.messages.last().cloned());
    assert_eq!(m.text, "Push failed: not logged in to the Lore server");
    assert_eq!(s.snapshot().waits_for_login, None);

    push(&s);
    login(&server.client(server.dir.path()), &url);
    s.login_finished(true);
    wait(&s, "pushed", |s| {
        (s.messages.last()?.text == "pushed").then_some(())
    });
    wait(&s, "locks with owner", |s| {
        let l = s.remote.lock_of(&s.info.branch_id, "a.txt")?;
        (s.remote.is_mine(l) && s.remote.owner_name(l) == "ann").then_some(())
    });
    assert!(!s.snapshot().remote.login_needed);
    wait(&s, "author names", |s| {
        let author = &s.history.first()?.author;
        (author == "u-ann" && s.remote.names.get(author)? == "ann").then_some(())
    });
}

#[test]
fn a_login_can_be_cancelled() {
    if binaries().is_none() {
        return;
    }
    let provider = issuer::Issuer::start(0, u32::MAX);
    let server = Server::start_with(&provider.server_config()).unwrap();
    let c = CancelToken::new();
    let c2 = c.clone();
    let started = Instant::now();
    let r = server
        .client(server.dir.path())
        .login(Some(&server.url()), &c, &mut |e| {
            if e.is("authPending") {
                c2.cancel();
            }
        });
    assert!(r.is_err() && c.is_cancelled());
    assert!(started.elapsed() < Duration::from_secs(30));
}
