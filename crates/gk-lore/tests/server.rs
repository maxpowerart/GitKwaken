//! End-to-end tests against a real Lore server on this machine.
//!
//! They need the `lore` and `loreserver` executables: run
//! `scripts/fetch-lore.sh` (into `target/lore-bin`) or set `GITKWAKEN_LORE`
//! and `GITKWAKEN_LORESERVER`. Without them the tests pass with a note, or
//! fail when `GITKWAKEN_REQUIRE_LORE` is set, as on CI.
//!
//! The server listens on 127.0.0.1 only; every file is in a temp folder.

#[path = "server/branches.rs"]
mod branches;
mod issuer;
mod revisions;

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
    child: Option<Child>,
    port: u16,
    http: u16,
    dir: tempfile::TempDir,
    lore: PathBuf,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop();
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
        let (lore, _) = binaries()?;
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
        let mut s = Server {
            child: None,
            port,
            http,
            dir,
            lore,
        };
        s.run();
        Some(s)
    }

    /// Starts the process, on the ports and data it had before.
    fn run(&mut self) {
        let dir = self.dir.path();
        let log = std::fs::File::create(dir.join("server.log")).unwrap();
        let mut cmd = Command::new(binaries().unwrap().1);
        cmd.arg("--config")
            .arg(dir.join("config"))
            .current_dir(dir)
            .env_remove("LORE_ENV")
            .stdin(Stdio::null())
            .stdout(log.try_clone().unwrap())
            .stderr(log);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt as _;
            cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        self.child = Some(cmd.spawn().unwrap());
        let end = Instant::now() + Duration::from_secs(60);
        while TcpStream::connect(("127.0.0.1", self.http)).is_err()
            || TcpStream::connect(("127.0.0.1", self.port)).is_err()
        {
            assert!(
                Instant::now() < end,
                "server did not start:\n{}",
                std::fs::read_to_string(dir.join("server.log")).unwrap_or_default()
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn stop(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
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
            .clone_repo(&self.url(), &b, &as_user("bob@example.com"), &c, &mut |e| {
                progress += e.is("repositoryCloneProgress") as u32;
            })
            .unwrap();
        assert!(progress > 0);
        (alice, self.client(&b))
    }
}

fn as_user(identity: &str) -> CloneOptions {
    CloneOptions {
        identity: Some(identity.into()),
        ..Default::default()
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

fn kinds(v: &[gk_lore::FileEntry]) -> Vec<(String, Kind)> {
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
            &CloneOptions::default(),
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
            "timeout: {what}; live {}, asking the server {}, status error {:?}, remote error {:?}, \
             messages {:?}",
            snap.live,
            snap.remote_loading,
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
    server.stop();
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
    login_as(l, url, "ann")
}

/// The same, for the user the provider was told to log in.
fn login_as(l: &Lore, url: &str, name: &str) -> Vec<Event> {
    let mut seen = Vec::new();
    let who = l
        .login(Some(url), &CancelToken::new(), &mut |e| {
            seen.push(e.clone())
        })
        .unwrap();
    assert_eq!(who.as_deref(), Some(name));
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
            .clone_repo(&url, &server.path("x"), &CloneOptions::default(), &c, no)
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

fn write(l: &Lore, path: &str, text: &str) {
    let p = path
        .split('/')
        .fold(l.cwd().to_path_buf(), |p, c| p.join(c));
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, text).unwrap();
}

/// New folders without files to commit are no changes, but a deleted folder
/// is, and one that was staged on purpose.
#[test]
fn new_empty_folders() {
    let Some(server) = Server::start() else {
        return;
    };
    let (alice, bob) = server.two_users();
    let c = CancelToken::new();
    let no = &mut |_: &Event| {};
    let changes = |l: &Lore| {
        let f = l.status(true).unwrap().1;
        let paths = |v: &[gk_lore::FileEntry]| v.iter().map(|f| f.path.clone()).collect::<Vec<_>>();
        (paths(&f.staged), paths(&f.unstaged))
    };
    write(&alice, ".loreignore", "*.obj\n.loreignore\n");
    write(&alice, "build/x/a.obj", "ignored");
    std::fs::create_dir_all(alice.cwd().join("empty/inner")).unwrap();
    assert_eq!(changes(&alice), (vec![], vec![]));

    // Nothing to commit, and nothing in the way of other operations.
    assert!(alice.commit("Nothing", &c, no).is_err());
    alice.create_branch("side", &c, no).unwrap();
    alice.switch_branch("main", &c, no).unwrap();
    alice.sync(&c, no).unwrap();
    assert!(alice.cwd().join("empty/inner").is_dir());

    // A file in such a folder counts, and takes only its own folders along.
    write(&alice, "empty/new.txt", "new");
    assert_eq!(changes(&alice), (vec![], list(&["empty/new.txt"])));
    commit(&alice, &["empty/new.txt"], "New file");
    assert_eq!(changes(&alice), (vec![], vec![]));
    alice.push(&c, no).unwrap();
    bob.sync(&c, no).unwrap();
    assert!(bob.cwd().join("empty/new.txt").is_file());
    assert!(!bob.cwd().join("empty/inner").exists() && !bob.cwd().join("build").exists());

    // Staged on purpose, with another tool: shown, and can be unstaged.
    alice.stage(&list(&["empty/inner"]), &c, no).unwrap();
    assert_eq!(changes(&alice).0, ["empty/inner"]);
    alice.unstage(&list(&["empty/inner"]), &c, no).unwrap();
    assert_eq!(changes(&alice), (vec![], vec![]));

    // Without the last file of a folder, the folder itself is still tracked.
    std::fs::remove_dir_all(bob.cwd().join("empty")).unwrap();
    assert_eq!(changes(&bob), (vec![], list(&["empty/new.txt"])));
}

fn names(v: &[TreeNode]) -> Vec<&str> {
    v.iter().map(|n| n.path.as_str()).collect()
}

/// A copy with some folders only: what is not on disk is never reported as
/// deleted, and never leaves the repository.
#[test]
fn part_of_a_repository() {
    let Some(server) = Server::start() else {
        return;
    };
    let (alice, _) = server.two_users();
    let c = CancelToken::new();
    let no = &mut |_: &Event| {};
    for f in [
        "art/big.bin",
        "docs/internal/plan.md",
        "src/core/a.c",
        "src/b.c",
        "top.txt",
    ] {
        write(&alice, f, f);
    }
    commit(
        &alice,
        &["art", "docs/internal/plan.md", "src", "top.txt"],
        "More folders",
    );
    alice.push(&c, no).unwrap();

    // Choosing before anything is cloned.
    let at = server.client(server.dir.path());
    let listing = at.listing(&server.url(), None, &c).unwrap();
    let top = listing.lore().folder("").unwrap();
    assert_eq!(
        names(&top),
        ["art", "docs", "src", "old name.txt", "top.txt"]
    );
    assert!(top[0].dir && !top[4].dir);
    assert_eq!(top[2].size, 19, "of all files below");
    assert_eq!(
        names(&listing.lore().folder("src").unwrap()),
        ["src/core", "src/b.c"]
    );
    let temp = listing.lore().cwd().to_path_buf();
    drop(listing);
    assert!(!temp.exists());

    let view = |p: &[&str]| View::Folders(Folders::of(p));
    let dest = server.path("part");
    let o = CloneOptions {
        view: view(&["src", "docs"]),
        ..as_user("cleo@example.com")
    };
    at.clone_repo(&server.url(), &dest, &o, &c, no).unwrap();
    let cleo = server.client(&dest);
    let has = |p: &str| dest.join(p).exists();
    assert!(has("src/core/a.c") && has("top.txt") && !has("art"));
    assert_eq!(View::read(&dest), o.view);
    assert!(cleo.status(true).unwrap().1.is_clean());

    // Another choice, keeping an exception.
    let mut f = Folders::of(&["art", "docs"]);
    f.set("docs/internal", false);
    let v = View::Folders(f);
    cleo.set_view(&v, &c, no).unwrap();
    assert!(has("art/big.bin") && has("docs/guide.md") && !has("docs/internal") && !has("src"));
    assert_eq!(View::read(&dest), v);
    assert!(cleo.status(true).unwrap().1.is_clean());

    // The whole folder is deleted: its files are, the hidden one is not.
    std::fs::remove_dir_all(dest.join("docs")).unwrap();
    let (_, files) = cleo.status(true).unwrap();
    assert_eq!(
        kinds(&files.unstaged),
        [("docs/guide.md".to_string(), Kind::Deleted)]
    );
    commit(&cleo, &["docs/guide.md"], "No guide");
    cleo.push(&c, no).unwrap();
    alice.sync(&c, no).unwrap();
    assert!(!alice.cwd().join("docs/guide.md").exists());
    assert!(alice.cwd().join("docs/internal/plan.md").exists());
    assert!(alice.cwd().join("src/core/a.c").exists());

    // Lore keeps changed files, and says so.
    write(&cleo, "art/big.bin", "changed");
    let e = cleo.set_view(&view(&["src"]), &c, no).unwrap_err();
    assert!(e.to_string().contains("Local modifications"), "{e}");
    assert!(has("art/big.bin"));
    cleo.discard(&list(&["art/big.bin"]), &c, no).unwrap();
    cleo.set_view(&View::All, &c, no).unwrap();
    assert!(has("art/big.bin") && has("src/b.c") && has("docs/internal/plan.md"));
    assert_eq!(View::read(&dest), View::All);
}

/// Workspaces over a shared store. The volume of the test folder usually
/// cannot share blocks: then only a copy is possible.
#[test]
fn workspaces() {
    let Some(server) = Server::start() else {
        return;
    };
    let (alice, _) = server.two_users();
    let c = CancelToken::new();
    let no = &mut |_: &Event| {};
    let e = alice.plan_instance(&server.path("x")).unwrap_err();
    assert!(e.to_string().contains("shared store"), "{e}");

    let one = server.path("one");
    let o = CloneOptions {
        shared_store: true,
        ..as_user("cleo@example.com")
    };
    server
        .client(server.dir.path())
        .clone_repo(&server.url(), &one, &o, &c, no)
        .unwrap();
    let cleo = server.client(&one);
    let repo = LoreRepo::open(&one).unwrap();
    assert_eq!(repo.store, Store::Shared(None));
    let store = cleo.default_store(&repo.remote_url).unwrap();
    assert!(store.starts_with(server.path("global")), "{store:?}");
    assert!(store.is_dir());

    write(&cleo, "docs/guide.md", "changed\n");
    let two = server.path("two");
    let plan = cleo.plan_instance(&two).unwrap();
    assert!(!two.exists(), "a plan changes nothing");
    // Lore tells sizes only for a copy that writes every file.
    if plan.shares {
        assert_eq!((plan.size, plan.reason.as_str()), (0, ""));
        assert!(!plan.filesystem.is_empty());
    } else {
        assert!(plan.size > 0 && plan.files > 2 && plan.available > plan.size);
    }
    if let Some(shares) = gk_lore::volume::shares_blocks(&two) {
        assert_eq!(plan.shares, shares);
    }
    if !plan.shares {
        assert!(!plan.reason.is_empty());
        let e = cleo.new_instance(&two, false, &c, no).unwrap_err();
        assert!(e.to_string().contains("sharing data blocks"), "{e}");
        assert!(!two.exists());
    }
    cleo.new_instance(&two, !plan.shares, &c, no).unwrap();
    let text = std::fs::read_to_string(two.join("docs/guide.md")).unwrap();
    assert_eq!(text, "changed\n", "changes come along");

    let paths = |l: &Lore| -> Vec<(PathBuf, bool)> {
        let mut v: Vec<_> = l
            .instances()
            .unwrap()
            .into_iter()
            .map(|i| (i.path, i.stale))
            .collect();
        v.sort();
        v
    };
    let same = |p: &Path| p.to_string_lossy().replace('\\', "/");
    let all = cleo.instances().unwrap();
    assert!(
        all.iter()
            .all(|i| i.branch == "main" && i.revision.is_some())
    );
    assert_eq!(all.len(), 2);

    let three = server.path("three");
    cleo.move_instance(&two, &three).unwrap();
    assert!(three.is_dir() && !two.exists());
    assert!(
        paths(&cleo)
            .iter()
            .any(|(p, _)| same(p).ends_with("/three"))
    );
    cleo.delete_instance(&three).unwrap();
    assert!(!three.exists());
    assert_eq!(paths(&cleo).len(), 1);

    // A folder deleted by hand stays in the list until it is cleaned up.
    cleo.new_instance(&two, true, &c, no).unwrap();
    std::fs::remove_dir_all(&two).unwrap();
    assert_eq!(paths(&cleo).iter().filter(|p| p.1).count(), 1);
    assert_eq!(cleo.prune_instances(true).unwrap().len(), 1);
    assert_eq!(paths(&cleo).len(), 2, "a preview changes nothing");
    cleo.prune_instances(false).unwrap();
    assert_eq!(paths(&cleo).len(), 1);

    cleo.verify(&c, no).unwrap();
    cleo.collect_garbage(&c, no).unwrap();
}

/// Pushes and locks of others show up without asking, also after the server
/// was away.
#[test]
fn news_from_the_server() {
    let Some(mut server) = Server::start() else {
        return;
    };
    let (alice, bob) = server.two_users();
    let c = CancelToken::new();
    let no = &mut |_: &Event| {};
    let repo = LoreRepo::open(alice.cwd()).unwrap();
    let s = LoreSession::open_with(repo, alice.clone(), None, || {});
    s.set_live(true);
    wait(&s, "listening", |s| s.live.then_some(()));

    write(&bob, "docs/guide.md", "bob\n");
    commit(&bob, &["docs/guide.md"], "Bob's guide");
    bob.push(&c, no).unwrap();
    wait(&s, "push", |s| {
        (s.ahead_behind() == Some((0, 1))).then_some(())
    });
    // Listed as not here yet, until a sync brings it in.
    wait(&s, "incoming", |s| {
        let new: Vec<_> = s.incoming.iter().map(|r| r.summary()).collect();
        (new == ["Bob's guide"] && s.history.len() == 1).then_some(())
    });
    s.run_op("Sync", Refresh::ALL, |l, c, e| {
        l.sync(c, e).map(|_| String::new())
    });
    wait(&s, "synced", |s| {
        (s.incoming.is_empty() && s.history.len() == 2).then_some(())
    });
    bob.lock(&list(&["old name.txt"]), &c, no).unwrap();
    wait(&s, "lock", |s| (s.remote.locks.len() == 1).then_some(()));
    bob.unlock(&list(&["old name.txt"]), &c, no).unwrap();
    wait(&s, "unlock", |s| s.remote.locks.is_empty().then_some(()));
    // Announced while the server still answers with an older list.
    for n in ["one", "two"] {
        bob.create_branch(n, &c, no).unwrap();
        bob.branches(true).unwrap();
        bob.push(&c, no).unwrap();
        wait(&s, "a new branch", |s| {
            s.remote.branches.iter().any(|b| b.name == n).then_some(())
        });
    }
    bob.switch_branch("main", &c, no).unwrap();

    s.set_live(false);
    wait(&s, "switched off", |s| (!s.live).then_some(()));
    s.set_live(true);
    wait(&s, "switched on", |s| s.live.then_some(()));

    // Also in the middle of a request: Lore would wait minutes for its answer.
    for ms in [0, 150, 400] {
        s.refresh(Refresh::REMOTE);
        std::thread::sleep(Duration::from_millis(ms));
        server.stop();
        wait(&s, "connection lost", |s| {
            (!s.live && !s.remote.online()).then_some(())
        });
        server.run();
        wait(&s, "connected again", |s| s.live.then_some(()));
    }
    bob.lock(&list(&["docs/guide.md"]), &c, no).unwrap();
    wait(&s, "lock after that", |s| {
        s.remote
            .locks
            .iter()
            .any(|l| l.path == "docs/guide.md")
            .then_some(())
    });

    // Closing the tab ends the listener.
    let root = alice.cwd().to_path_buf();
    drop(s);
    assert!(gk_lore::client::wait_idle(&root, Duration::from_secs(20)));
}

/// Lore works with the real path of a folder that is opened through a link.
#[test]
fn a_working_copy_behind_a_link() {
    let Some(server) = Server::start() else {
        return;
    };
    let (alice, _) = server.two_users();
    let link = server.path("link");
    #[cfg(unix)]
    std::os::unix::fs::symlink(alice.cwd(), &link).unwrap();
    // A junction: symbolic links need more rights on Windows.
    #[cfg(windows)]
    {
        let s = Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .args([&link, alice.cwd()])
            .stdout(Stdio::null())
            .status()
            .unwrap();
        assert!(s.success());
    }
    let l = server.client(&link);
    let c = CancelToken::new();
    let no = &mut |_: &Event| {};
    let session = LoreSession::open_with(LoreRepo::open(&link).unwrap(), l.clone(), None, || {});
    wait(&session, "clean", |s| {
        (s.loaded && s.files.is_clean()).then_some(())
    });
    write(&l, "docs/guide.md", "linked\n");
    write(&l, "new.txt", "new\n");
    wait(&session, "changes seen", |s| {
        (s.files.unstaged.len() == 2).then_some(())
    });
    let paths = list(&["docs/guide.md", "new.txt"]);
    l.stage(&paths, &c, no).unwrap();
    assert_eq!(l.status(true).unwrap().1.staged.len(), 2);
    l.unstage(&paths, &c, no).unwrap();
    assert_eq!(l.status(true).unwrap().1.staged.len(), 0);
    commit(&l, &["new.txt"], "Through the link");
    l.discard(&list(&["docs/guide.md"]), &c, no).unwrap();
    assert!(l.status(true).unwrap().1.is_clean());
    l.push(&c, no).unwrap();
    l.lock(&paths, &c, no).unwrap();
    assert_eq!(l.locks().unwrap().len(), 2);
    l.unlock(&paths, &c, no).unwrap();
    assert_eq!(l.locks().unwrap().len(), 0);
    let d = l.diff("new.txt", None, PLAIN);
    assert!(d.is_ok(), "{d:?}");
}

#[test]
fn files_that_cannot_be_merged() {
    let Some(server) = Server::start() else {
        return;
    };
    let (alice, bob) = server.two_users();
    let c = CancelToken::new();
    let no = &mut |_: &Event| {};
    alice
        .run(
            &["repository", "metadata", "set", "unmergeable", ".map,.bin"],
            &c,
            no,
        )
        .unwrap();
    write(&bob, "town.map", "x");
    commit(&bob, &["town.map"], "Town");
    let paths = list(&["town.map", "docs/guide.md"]);
    let of = |offline: bool| {
        let mut v: Vec<String> = bob
            .unmergeable(&paths, offline)
            .unwrap()
            .into_iter()
            .filter(|(_, r)| r.unmergeable)
            .map(|(p, _)| p)
            .collect();
        v.sort();
        v
    };
    assert_eq!(of(false), ["town.map"], "by the list of extensions");
    let by = |p: &str| bob.unmergeable(&paths, false).unwrap()[p].by;
    assert_eq!(by("town.map"), DecidedBy::List);
    assert_eq!(by("docs/guide.md"), DecidedBy::Nothing);
    // A decision of its own, against the list and back to it.
    let guide = list(&["docs/guide.md"]);
    bob.set_unmergeable(&guide, Some(true), &c, no).unwrap();
    assert_eq!(of(false), ["docs/guide.md", "town.map"]);
    let staged = bob.status(true).unwrap().1.staged;
    assert_eq!(
        kinds(&staged),
        [("docs/guide.md".to_string(), Kind::Modified)]
    );
    bob.set_unmergeable(&list(&["town.map"]), Some(false), &c, no)
        .unwrap();
    assert_eq!(of(true), ["docs/guide.md"]);
    assert_eq!(by("town.map"), DecidedBy::File);
    bob.set_unmergeable(&paths, None, &c, no).unwrap();
    assert_eq!(of(false), ["town.map"]);

    let repo = LoreRepo::open(bob.cwd()).unwrap();
    let s = LoreSession::open_with(repo, bob.clone(), None, || {});
    write(&bob, "town.map", "y");
    let snap = wait(&s, "changes", |s| {
        (s.remote.online() && s.files.len() == 2).then(|| s.clone())
    });
    let marked = |snap: &LoreSnapshot| {
        let rules = loaded("unmergeable", || s.unmergeable(snap));
        let mut v: Vec<String> = rules
            .iter()
            .filter(|(_, r)| r.unmergeable)
            .map(|(p, _)| p.clone())
            .collect();
        v.sort();
        v
    };
    assert_eq!(marked(&snap), ["town.map"]);

    // Another decision for a file that is staged already is seen, and files
    // Lore has no rule for (deleted, or new and not staged) hide no others.
    let expect = |what: &str, files: usize, paths: &[&str]| {
        wait(&s, what, |snap| {
            (snap.files.len() == files && marked(snap) == paths).then_some(())
        });
    };
    let decide = |d: Option<bool>| {
        let paths = list(&["docs/guide.md"]);
        s.run_op("Decide", Refresh::FILES, move |l, c, e| {
            l.set_unmergeable(&paths, d, c, e).map(|_| String::new())
        });
    };
    decide(Some(true));
    expect("decided", 2, &["docs/guide.md", "town.map"]);
    decide(Some(false));
    expect("decided again", 2, &["town.map"]);
    write(&bob, "forest.map", "new");
    std::fs::remove_file(bob.cwd().join("old name.txt")).unwrap();
    expect("deleted and new", 4, &["town.map"]);
    s.run_op("Stage", Refresh::FILES, |l, c, e| {
        let paths = list(&["forest.map", "old name.txt"]);
        l.stage(&paths, c, e).map(|_| String::new())
    });
    expect("staged", 4, &["forest.map", "town.map"]);
}

/// On a server with login a lock has an owner, who shows up at once, and
/// nobody else gets it.
#[test]
fn a_lock_of_somebody_else() {
    if binaries().is_none() {
        return;
    }
    let provider = issuer::Issuer::start(0, 0);
    let server = Server::start_with(&provider.server_config()).unwrap();
    let c = CancelToken::new();
    let no = &mut |_: &Event| {};
    let url = server.url();
    let user = |name: &str| {
        let dir = server.path(name);
        std::fs::create_dir_all(&dir).unwrap();
        let l = server
            .client(&dir)
            .env("LORE_AUTH_PATH", server.path(&format!("auth-{name}")));
        provider.set_user(name);
        l.login(Some(&url), &c, &mut |_| {}).unwrap();
        l
    };
    let ann = user("ann");
    ann.run(&["repository", "create", &url], &c, no).unwrap();
    write(&ann, "town.map", "1");
    commit(&ann, &["town.map"], "Town");
    ann.push(&c, no).unwrap();
    let bob = user("bob");
    bob.clone_repo(&url, bob.cwd(), &CloneOptions::default(), &c, no)
        .unwrap();

    let s = LoreSession::open_with(LoreRepo::open(ann.cwd()).unwrap(), ann.clone(), None, || {});
    s.set_live(true);
    wait(&s, "listening", |s| s.live.then_some(()));
    let town = list(&["town.map"]);
    bob.lock(&town, &c, no).unwrap();
    let r = wait(&s, "bob's lock", |s| {
        s.remote
            .lock_of(&s.info.branch_id, "town.map")
            .map(|_| s.remote.clone())
    });
    assert!(!r.is_mine(&r.locks[0]));
    assert_eq!(r.locks[0].owner.as_deref(), Some("u-bob"));

    let e = ann.lock(&town, &c, no).unwrap_err();
    assert!(e.to_string().contains("already locked"), "{e}");
    assert_eq!(ann.locks().unwrap()[0].owner.as_deref(), Some("u-bob"));
}

/// A listener renews a login that runs out meanwhile. Lore looks for that
/// once a minute; a listener that ends just then loses the login, so
/// GitKwaken's end half a minute off (`LISTEN_TIME`).
#[test]
#[ignore = "takes a minute and a half; run it for a new version of Lore"]
fn a_listener_keeps_the_login() {
    if binaries().is_none() {
        return;
    }
    let provider = issuer::Issuer::start(0, 0);
    provider.short_lived(40);
    let server = Server::start_with(&provider.server_config()).unwrap();
    let c = CancelToken::new();
    let no = &mut |_: &Event| {};
    let dir = server.path("ann");
    std::fs::create_dir_all(&dir).unwrap();
    let ann = server.client(&dir);
    login(&ann, &server.url());
    ann.run(&["repository", "create", &server.url()], &c, no)
        .unwrap();
    ann.listen(Duration::from_secs(90), &c, &mut |_| {})
        .unwrap();
    let renewed = || provider.refreshed.load(std::sync::atomic::Ordering::SeqCst);
    assert_eq!(renewed(), 1);
    assert!(!ann.remote_status().unwrap().remote_unauthenticated);
}
