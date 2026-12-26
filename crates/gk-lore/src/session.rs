//! An opened Lore working copy: background refresh, one queue of write
//! operations and lazily loaded diffs. The UI only reads snapshots.
//!
//! Threads per session:
//! - `gk-lore-local`: status, local branches and history; never needs the
//!   server;
//! - `gk-lore-remote`: comparison with the server, its branches and the
//!   locks, on open, after operations, on request and every few minutes. Kept
//!   apart because a server that is down costs seconds per command;
//! - `gk-lore-ops`: the write operations, one after another;
//! - `gk-lore-live`: listens to the server's notices about pushes and locks
//!   and then asks the server again, instead of asking every few minutes;
//! - `gk-lore-events`: file watcher events.
//!
//! Lazy loads (diffs, revision details) run on short-lived threads, at most
//! [`MAX_LOADS`] at once; one the user has already clicked away from is
//! skipped.

use crate::branches::Protection;
use crate::client::{DiffOptions, LIST_SHARED, Lore, LoreError};
use crate::event::{self, Event};
use crate::model::{Action, Branch, Files, Lock, Notice, Revision, RevisionDetails, StatusInfo};
use crate::repo::LoreRepo;
use crate::tool;
use crate::unmergeable::{self, MergeRules};
use crate::view::View;
use anyhow::Result;
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, unbounded};
use gk_cli::{CancelToken, CommandLog};
use gk_core::session::OpProgress;
use gk_core::{Load, Message, MessageKind};
use gk_diff::FileDiff;
use gk_status::watch;
use parking_lot::{Condvar, Mutex, RwLock};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const MAX_LOADS: usize = 3;

/// Revisions loaded at first; "load more" goes on from there.
pub const HISTORY_STEP: usize = 200;

/// Shortest pause between two scans caused by file changes; on a large
/// working copy it grows with the time a scan takes.
const MIN_SCAN_PAUSE: Duration = Duration::from_millis(300);

/// Late watcher events of an own operation are dropped this long.
const OP_GRACE: Duration = Duration::from_millis(40);

/// How long one listener runs. A lost connection is not always noticed, so
/// it is made anew from time to time.
///
/// While it listens, lore looks every minute whether the login has to be
/// renewed. It takes the refresh token, which works once, out of its store
/// for that, so a listener that ends at that moment loses the login. Hence
/// the odd half minute: it must not end when lore looks.
const LISTEN_TIME: Duration = Duration::from_secs(1830);
const _: () = assert!(LISTEN_TIME.as_secs() % 60 == 30);

/// First and longest pause before listening again after a failure.
const LISTEN_AGAIN: (Duration, Duration) = (Duration::from_secs(2), Duration::from_secs(60));

/// Which history the list shows.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HistoryQuery {
    /// `None` = the current branch.
    pub branch: Option<String>,
    /// The server's copy of the branch, which may have newer revisions.
    pub remote: bool,
    pub limit: usize,
}

/// What the server says.
#[derive(Debug, Clone, Default)]
pub struct RemoteInfo {
    /// `None` until the first answer.
    pub status: Option<StatusInfo>,
    pub branches: Vec<Branch>,
    /// Locks of all branches.
    pub locks: Vec<Lock>,
    /// Id of the logged-in user, on servers with login.
    pub me: Option<String>,
    /// Names of the branches the server refuses pushes to.
    pub protected: HashSet<String>,
    /// Display names of lock owners by id.
    pub names: HashMap<String, String>,
    /// Why there is no (current) answer.
    pub error: Option<String>,
    /// The server refuses until the user logs in.
    pub login_needed: bool,
}

impl RemoteInfo {
    pub fn online(&self) -> bool {
        self.error.is_none() && self.status.as_ref().is_some_and(|s| s.remote_available)
    }

    /// The lock on `path` in `branch`, if any.
    pub fn lock_of(&self, branch_id: &str, path: &str) -> Option<&Lock> {
        self.locks
            .iter()
            .find(|l| l.branch_id == branch_id && l.covers(path))
    }

    pub fn is_mine(&self, l: &Lock) -> bool {
        l.owner.is_some() && l.owner == self.me
    }

    /// Who holds a lock, for display.
    pub fn owner_name<'a>(&'a self, l: &'a Lock) -> &'a str {
        match &l.owner {
            Some(o) => self.names.get(o).unwrap_or(o),
            None => "unknown user",
        }
    }
}

/// Everything the UI renders, cheap to clone.
#[derive(Clone, Default)]
pub struct LoreSnapshot {
    /// Local state (its remote fields are unset; see `remote`).
    pub info: Arc<StatusInfo>,
    pub files: Arc<Files>,
    /// Bumps when files or the working revision change; part of diff keys.
    pub files_gen: u64,
    /// The first status has arrived.
    pub loaded: bool,
    /// `files` lists only what lore knew before; the scan still runs.
    pub scanning: bool,
    pub status_error: Option<String>,
    pub branches: Arc<Vec<Branch>>,
    pub history: Arc<Vec<Revision>>,
    pub history_query: HistoryQuery,
    pub history_loading: bool,
    /// Older revisions exist.
    pub history_more: bool,
    pub history_error: Option<String>,
    /// Revisions of the shown branch that only the server has, newest first:
    /// a sync brings them in.
    pub incoming: Arc<Vec<Revision>>,
    pub remote: Arc<RemoteInfo>,
    pub remote_loading: bool,
    /// The server reports pushes and locks as they happen.
    pub live: bool,
    /// Which files are on disk.
    pub view: Arc<View>,
    pub op: Option<OpProgress>,
    pub messages: Vec<Message>,
    pub version: Option<String>,
    pub version_warning: Option<String>,
    /// There is no lore program.
    pub tool_missing: bool,
    /// Where the running lore was found.
    pub tool_source: Option<tool::Source>,
    /// An operation the server refused before a login; it waits for
    /// [`LoreSession::login_finished`].
    pub waits_for_login: Option<String>,
    /// Bumps on every change.
    pub generation: u64,
}

impl LoreSnapshot {
    /// A revert or cherry-pick waits for its commit.
    pub fn applying(&self) -> bool {
        !self.info.merging() && self.files.applying()
    }

    /// A merge, revert or cherry-pick waits for its commit.
    pub fn unfinished(&self) -> bool {
        self.info.merging() || self.files.applying()
    }

    /// A revision of the list, here or only on the server.
    pub fn revision(&self, hash: &str) -> Option<&Revision> {
        self.history
            .iter()
            .chain(self.incoming.iter())
            .find(|r| r.hash == hash)
    }

    pub fn is_incoming(&self, hash: &str) -> bool {
        self.incoming.iter().any(|r| r.hash == hash)
    }

    /// The branch has newer local revisions than the working copy: the
    /// newest one's hash and number.
    pub fn newer_here(&self) -> Option<(&str, i64)> {
        let i = &self.info;
        let newer = i.revision.is_some() && i.revision != i.local && i.number < i.local_number;
        newer.then_some((i.local.as_deref()?, i.local_number))
    }

    /// Revisions to push and to bring in, by number. Only known when the
    /// server answered; numbers differ after a merge, so this is a hint.
    pub fn ahead_behind(&self) -> Option<(i64, i64)> {
        let r = self
            .remote
            .status
            .as_ref()
            .filter(|_| self.remote.online())?;
        if !r.remote_branch_exists || r.remote.is_none() {
            return Some((self.info.local_number.max(self.info.number), 0));
        }
        let diff = self.info.number.max(self.info.local_number) - r.remote_number;
        let ahead = if r.local_ahead { diff.max(1) } else { 0 };
        let behind = if r.remote_ahead { (-diff).max(1) } else { 0 };
        Some((ahead, behind))
    }
}

/// A file whose diff is shown.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum LoreTarget {
    /// Working copy against its revision.
    Worktree { path: String },
    /// What a revision did to a file.
    Revision {
        path: String,
        /// Old path of a moved file.
        from: Option<String>,
        /// First parent; `None` for the first revision.
        old: Option<String>,
        new: String,
        deleted: bool,
    },
}

impl LoreTarget {
    pub fn revision(d: &RevisionDetails, f: &crate::model::RevisionFile) -> Self {
        LoreTarget::Revision {
            path: f.path.clone(),
            from: f.from.clone(),
            old: d.revision.parents.first().cloned(),
            new: d.revision.hash.clone(),
            deleted: f.action == Action::Delete,
        }
    }

    pub fn path(&self) -> &str {
        match self {
            LoreTarget::Worktree { path } | LoreTarget::Revision { path, .. } => path,
        }
    }
}

/// What to read again.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Refresh {
    pub files: bool,
    pub history: bool,
    pub remote: bool,
}

impl Refresh {
    pub const FILES: Self = Self {
        files: true,
        history: false,
        remote: false,
    };
    pub const LOCAL: Self = Self {
        files: true,
        history: true,
        remote: false,
    };
    pub const REMOTE: Self = Self {
        files: false,
        history: false,
        remote: true,
    };
    pub const ALL: Self = Self {
        files: true,
        history: true,
        remote: true,
    };

    fn merge(&mut self, o: Self) {
        self.files |= o.files;
        self.history |= o.history;
        self.remote |= o.remote;
    }
}

type OpFn =
    Box<dyn FnMut(&Lore, &CancelToken, &mut (dyn FnMut(&Event) + Send)) -> Result<String> + Send>;

struct OpJob {
    label: String,
    /// `None` stops the thread.
    run: Option<OpFn>,
    refresh: Refresh,
    /// Runs again after a login.
    again: bool,
}

/// The files asked about, the staged revision (a new decision makes another
/// one), the revision, and whether the server could be asked.
type MergeKey = (Vec<String>, Option<String>, Option<String>, bool);

fn merge_key(snap: &LoreSnapshot) -> MergeKey {
    let files = &snap.files;
    let paths = files
        .staged
        .iter()
        .chain(&files.unstaged)
        .filter(|f| unmergeable::has_rule(f))
        .map(|f| f.path.clone())
        .collect();
    let i = &snap.info;
    (
        paths,
        i.staged.clone(),
        i.revision.clone(),
        snap.remote.online(),
    )
}

/// The server's revisions to look for: of which branch, its newest one there,
/// the newest one here, and how many.
#[derive(Clone, PartialEq)]
struct IncomingKey {
    branch: String,
    server: String,
    here: Option<String>,
    limit: usize,
}

/// What `snap` lacks, if anything.
fn incoming_key(s: &LoreSnapshot) -> Option<IncomingKey> {
    let q = &s.history_query;
    if q.remote {
        return None;
    }
    let branch = q.branch.as_ref().unwrap_or(&s.info.branch);
    let server = s
        .remote
        .branches
        .iter()
        .find(|b| b.name == *branch)?
        .latest
        .clone()?;
    // Lore compares the current branch itself.
    let behind = *branch != s.info.branch
        || s.remote
            .status
            .as_ref()
            .is_none_or(|r| r.remote_ahead || r.branch != *branch);
    (behind && !is_here(&s.history, &server)).then(|| IncomingKey {
        branch: branch.clone(),
        server,
        here: s.history.first().map(|r| r.hash.clone()),
        limit: q.limit,
    })
}

/// In the list, or merged into a revision of it.
fn is_here(history: &[Revision], hash: &str) -> bool {
    history
        .iter()
        .any(|r| r.hash == hash || r.parents.iter().any(|p| p == hash))
}

/// The part of the server's history that is not here.
fn only_there(server: Vec<Revision>, here: &[Revision], more_here: bool) -> Vec<Revision> {
    // Older than the loaded part: may well be here.
    let oldest = here.last().filter(|_| more_here).map_or(0, |r| r.number);
    server
        .into_iter()
        .take_while(|r| !is_here(here, &r.hash) && r.number >= oldest)
        .collect()
}

struct Slot<K, V> {
    key: Option<K>,
    value: Option<Load<V>>,
    ticket: u64,
}

impl<K, V> Default for Slot<K, V> {
    fn default() -> Self {
        Self {
            key: None,
            value: None,
            ticket: 0,
        }
    }
}

fn forget_failed<K, V>(slot: &Mutex<Slot<K, V>>) {
    let mut s = slot.lock();
    if matches!(s.value, Some(Load::Failed(_))) {
        s.key = None;
        s.value = None;
    }
}

struct Shared {
    repo: LoreRepo,
    lore: Lore,
    snap: RwLock<LoreSnapshot>,
    repaint: Box<dyn Fn() + Send + Sync>,
    local_tx: Sender<Refresh>,
    remote_tx: Sender<()>,
    op_tx: Sender<OpJob>,
    /// The operation behind [`LoreSnapshot::waits_for_login`].
    parked: Mutex<Option<OpJob>>,
    query: Mutex<HistoryQuery>,
    /// What [`LoreSnapshot::incoming`] was read for.
    incoming: Mutex<Option<IncomingKey>>,
    /// Pause between automatic server checks; `None` = only on request.
    remote_every: Mutex<Option<Duration>>,
    diff: Mutex<Slot<(LoreTarget, u64, DiffOptions), FileDiff>>,
    details: Mutex<Slot<String, RevisionDetails>>,
    unmergeable: Mutex<Slot<MergeKey, MergeRules>>,
    /// A branch was protected or unprotected here.
    protection_changed: Arc<AtomicBool>,
    /// Whether to listen to the server; wakes the thread on a change.
    live_on: AtomicBool,
    live_tx: Sender<()>,
    /// Ends the running listener.
    live_stop: Mutex<CancelToken>,
    /// Ends the running round of questions to the server.
    remote_stop: Mutex<CancelToken>,
    loads: Mutex<usize>,
    load_done: Condvar,
    watcher: Mutex<Option<watch::Watcher>>,
    closed: AtomicBool,
}

impl Shared {
    fn update(&self, f: impl FnOnce(&mut LoreSnapshot)) {
        {
            let mut s = self.snap.write();
            f(&mut s);
            s.generation += 1;
        }
        (self.repaint)();
    }

    fn closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    fn push_message(&self, kind: MessageKind, text: String) {
        self.update(|s| {
            s.messages.push(Message {
                kind,
                text,
                at: Instant::now(),
            })
        });
    }
}

/// Handle to an open Lore working copy; clone freely.
#[derive(Clone)]
pub struct LoreSession {
    inner: Arc<Shared>,
    _close: Arc<CloseGuard>,
}

/// Stops the threads when the last handle is dropped.
struct CloseGuard(Arc<Shared>);

impl Drop for CloseGuard {
    fn drop(&mut self) {
        let i = &self.0;
        i.closed.store(true, Ordering::SeqCst);
        i.watcher.lock().take();
        let _ = i.local_tx.send(Refresh::default());
        let _ = i.remote_tx.send(());
        let _ = i.live_tx.send(());
        i.live_stop.lock().cancel();
        i.remote_stop.lock().cancel();
        let _ = i.op_tx.send(OpJob {
            label: String::new(),
            run: None,
            refresh: Refresh::default(),
            again: false,
        });
    }
}

fn spawn(name: &str, f: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new()
        .name(name.into())
        .stack_size(1 << 20)
        .spawn(f)
        .expect("spawn thread");
}

impl LoreSession {
    pub fn open(
        repo: LoreRepo,
        log: CommandLog,
        remote_every: Option<Duration>,
        repaint: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        let lore = Lore::new(&repo.root, log);
        Self::open_with(repo, lore, remote_every, repaint)
    }

    /// With a prepared client (tests set their own store folders).
    pub fn open_with(
        repo: LoreRepo,
        lore: Lore,
        remote_every: Option<Duration>,
        repaint: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        let (s, rx) = Self::build(repo, lore, remote_every, repaint);
        let Queues {
            local: local_rx,
            remote: remote_rx,
            ops: op_rx,
            live: live_rx,
        } = rx;
        let i = s.inner.clone();
        spawn("gk-lore-local", move || local_loop(&i, &local_rx));
        let i = s.inner.clone();
        spawn("gk-lore-live", move || live_loop(&i, &live_rx));
        let i = s.inner.clone();
        spawn("gk-lore-remote", move || remote_loop(&i, &remote_rx));
        let i = s.inner.clone();
        spawn("gk-lore-ops", move || op_loop(&i, &op_rx));

        let (ev_tx, ev_rx) = unbounded();
        let root = &s.inner.repo.root;
        match watch::watch(root, &root.join(".lore"), ev_tx) {
            Ok(w) => {
                *s.inner.watcher.lock() = Some(w);
                let i = s.inner.clone();
                spawn("gk-lore-events", move || {
                    while let Ok(ev) = ev_rx.recv() {
                        // Lore's own files say nothing about the user's.
                        if !matches!(ev, watch::Event::GitDir(_)) {
                            let _ = i.local_tx.send(Refresh::FILES);
                        }
                    }
                });
            }
            Err(e) => s
                .inner
                .push_message(MessageKind::Error, format!("file watcher unavailable: {e}")),
        }
        s.refresh(Refresh::ALL);
        s
    }

    /// A session without threads that shows `snap` and knows the details of
    /// one revision and which files can be merged, for UI tests.
    pub fn fixed(
        repo: LoreRepo,
        snap: LoreSnapshot,
        details: RevisionDetails,
        rules: MergeRules,
    ) -> Self {
        let lore = Lore::new(&repo.root, CommandLog::default());
        let (s, _) = Self::build(repo, lore, None, || {});
        *s.inner.unmergeable.lock() = Slot {
            key: Some(merge_key(&snap)),
            value: Some(Load::Ready(Arc::new(rules))),
            ticket: 0,
        };
        *s.inner.snap.write() = snap;
        *s.inner.details.lock() = Slot {
            key: Some(details.revision.hash.clone()),
            value: Some(Load::Ready(Arc::new(details))),
            ticket: 0,
        };
        s
    }

    fn build(
        repo: LoreRepo,
        lore: Lore,
        remote_every: Option<Duration>,
        repaint: impl Fn() + Send + Sync + 'static,
    ) -> (Self, Queues) {
        let (local_tx, local_rx) = unbounded();
        let (remote_tx, remote_rx) = unbounded();
        let (op_tx, op_rx) = unbounded();
        let (live_tx, live_rx) = unbounded();
        let view = Arc::new(View::read(&repo.root));
        let query = HistoryQuery {
            limit: HISTORY_STEP,
            ..Default::default()
        };
        let inner = Arc::new(Shared {
            repo,
            lore,
            snap: RwLock::new(LoreSnapshot {
                scanning: true,
                history_loading: true,
                remote_loading: true,
                history_query: query.clone(),
                view,
                ..Default::default()
            }),
            repaint: Box::new(repaint),
            local_tx,
            remote_tx,
            op_tx,
            parked: Mutex::new(None),
            query: Mutex::new(query),
            incoming: Mutex::default(),
            remote_every: Mutex::new(remote_every),
            diff: Mutex::default(),
            details: Mutex::default(),
            unmergeable: Mutex::default(),
            protection_changed: Arc::default(),
            live_on: AtomicBool::new(false),
            live_tx,
            live_stop: Mutex::new(CancelToken::new()),
            remote_stop: Mutex::new(CancelToken::new()),
            loads: Mutex::new(0),
            load_done: Condvar::new(),
            watcher: Mutex::new(None),
            closed: AtomicBool::new(false),
        });
        let s = Self {
            _close: Arc::new(CloseGuard(inner.clone())),
            inner,
        };
        let queues = Queues {
            local: local_rx,
            remote: remote_rx,
            ops: op_rx,
            live: live_rx,
        };
        (s, queues)
    }

    /// Whether to be told by the server what happens there.
    pub fn set_live(&self, on: bool) {
        if self.inner.live_on.swap(on, Ordering::SeqCst) != on {
            if !on {
                self.inner.live_stop.lock().cancel();
            }
            let _ = self.inner.live_tx.send(());
        }
    }

    pub fn repo(&self) -> &LoreRepo {
        &self.inner.repo
    }

    pub fn lore(&self) -> &Lore {
        &self.inner.lore
    }

    pub fn snapshot(&self) -> LoreSnapshot {
        self.inner.snap.read().clone()
    }

    pub fn set_remote_interval(&self, every: Option<Duration>) {
        let changed = std::mem::replace(&mut *self.inner.remote_every.lock(), every) != every;
        if changed {
            // Wake the thread, which waits with the old pause.
            let _ = self.inner.remote_tx.send(());
        }
    }

    pub fn refresh(&self, r: Refresh) {
        if r.files || r.history {
            let _ = self.inner.local_tx.send(r);
        }
        if r.remote {
            let _ = self.inner.remote_tx.send(());
        }
    }

    /// Shows another branch's history, or more of it.
    pub fn set_history(&self, q: HistoryQuery) {
        {
            let mut cur = self.inner.query.lock();
            if *cur == q {
                return;
            }
            *cur = q.clone();
        }
        self.inner.update(|s| {
            // Other revisions: don't show the old ones under the new name.
            if s.history_query.branch != q.branch || s.history_query.remote != q.remote {
                s.history = Arc::default();
                s.incoming = Arc::default();
                s.history_more = false;
            }
            s.history_query = q;
            s.history_loading = true;
        });
        let _ = self.inner.local_tx.send(Refresh {
            history: true,
            ..Default::default()
        });
    }

    pub fn dismiss_messages(&self) {
        self.inner.update(|s| s.messages.clear());
    }

    pub fn push_message(&self, kind: MessageKind, text: impl Into<String>) {
        self.inner.push_message(kind, text.into());
    }

    /// Queues a write operation; `refresh` follows it. The returned text is
    /// shown to the user when it is not empty.
    ///
    /// When the server wants a login first, `f` is called again after it, so
    /// it must not repeat what it has already done.
    pub fn run_op(
        &self,
        label: impl Into<String>,
        refresh: Refresh,
        f: impl FnMut(&Lore, &CancelToken, &mut (dyn FnMut(&Event) + Send)) -> Result<String>
        + Send
        + 'static,
    ) {
        let _ = self.inner.op_tx.send(OpJob {
            label: label.into(),
            run: Some(Box::new(f)),
            refresh,
            again: false,
        });
    }

    /// Makes the server refuse pushes to a branch, or accept them again.
    pub fn protect_branch(&self, name: String, on: bool) {
        let changed = self.inner.protection_changed.clone();
        let label = if on { "Protect" } else { "Unprotect" };
        self.run_op(
            format!("{label} {name}"),
            Refresh::REMOTE,
            move |l, c, e| {
                l.protect_branch(&name, on, c, e)?;
                changed.store(true, Ordering::SeqCst);
                Ok(String::new())
            },
        );
    }

    /// Ends the wait of an operation for a login: runs it again, or gives up.
    pub fn login_finished(&self, logged_in: bool) {
        let job = self.inner.parked.lock().take();
        self.inner.update(|s| s.waits_for_login = None);
        match job {
            Some(job) if logged_in => {
                let _ = self.inner.op_tx.send(OpJob { again: true, ..job });
            }
            Some(job) => self.push_message(
                MessageKind::Error,
                format!("{} failed: not logged in to the Lore server", job.label),
            ),
            None => {}
        }
        if logged_in {
            // What could not be read without the login is read again.
            forget_failed(&self.inner.diff);
            forget_failed(&self.inner.details);
            forget_failed(&self.inner.unmergeable);
            self.refresh(Refresh {
                files: false,
                history: true,
                remote: true,
            });
        }
    }

    /// Another lore program is to be used: start over with it.
    pub fn tool_changed(&self) {
        self.inner.update(|s| {
            s.version = None;
            s.version_warning = None;
            s.tool_missing = false;
            s.tool_source = None;
            s.status_error = None;
        });
        self.refresh(Refresh::ALL);
    }

    pub fn cancel_op(&self) {
        if let Some(op) = &self.inner.snap.read().op {
            op.cancel.cancel();
        }
    }

    /// Diff of a file. `files_gen` makes working copy diffs load again when
    /// files changed.
    pub fn diff(&self, target: &LoreTarget, files_gen: u64, o: DiffOptions) -> Load<FileDiff> {
        let generation = match target {
            LoreTarget::Worktree { .. } => files_gen,
            LoreTarget::Revision { .. } => 0,
        };
        let t = target.clone();
        load(
            &self.inner,
            |s| &s.diff,
            (target.clone(), generation, o),
            move |lore| load_diff(lore, &t, o),
        )
    }

    /// Which changed files can be merged. Lore knows no rule of deleted files
    /// and of new ones that are not staged: those are missing.
    pub fn unmergeable(&self, snap: &LoreSnapshot) -> Load<MergeRules> {
        let key = merge_key(snap);
        if key.0.is_empty() {
            return Load::Ready(Arc::default());
        }
        let (paths, online) = (key.0.clone(), key.3);
        load(
            &self.inner,
            |s| &s.unmergeable,
            key,
            move |lore| lore.unmergeable(&paths, !online),
        )
    }

    pub fn revision_details(&self, hash: &str) -> Load<RevisionDetails> {
        let h = hash.to_string();
        load(
            &self.inner,
            |s| &s.details,
            hash.to_string(),
            move |lore| lore.revision_details(&h),
        )
    }
}

/// What the threads of a session wait for.
struct Queues {
    local: Receiver<Refresh>,
    remote: Receiver<()>,
    ops: Receiver<OpJob>,
    live: Receiver<()>,
}

/// Keeps a listener running while the server answers and it is wanted.
fn live_loop(i: &Shared, rx: &Receiver<()>) {
    let mut pause = LISTEN_AGAIN.0;
    let mut heard_before = false;
    loop {
        // Woken by the first answer of the server, by the setting and by the
        // end of the session.
        loop {
            let on = i.live_on.load(Ordering::SeqCst);
            let (online, login) = {
                let r = &i.snap.read().remote;
                (r.online(), r.login_needed)
            };
            if i.closed() || on && online {
                break;
            }
            // Once connected, look now and then whether the server is back.
            if on && heard_before && !login {
                if rx.recv_timeout(pause) == Err(RecvTimeoutError::Timeout) {
                    pause = (pause * 2).min(LISTEN_AGAIN.1);
                    ask_again(i);
                }
            } else if rx.recv().is_err() {
                return;
            }
        }
        if i.closed() {
            return;
        }
        let stop = CancelToken::ending_with_app();
        *i.live_stop.lock() = stop.clone();
        // Cancelled between the check above and here.
        if i.closed() || !i.live_on.load(Ordering::SeqCst) {
            continue;
        }
        let started = Instant::now();
        let r = i.lore.listen(LISTEN_TIME, &stop, &mut |n| {
            match n {
                Notice::Listening => {
                    pause = LISTEN_AGAIN.0;
                    i.update(|s| s.live = true);
                    // Whatever happened in between was not reported.
                    if !std::mem::replace(&mut heard_before, true) {
                        return;
                    }
                }
                // Shown from the server: its newest revisions are wanted.
                Notice::Branches if i.query.lock().remote => {
                    let _ = i.local_tx.send(Refresh {
                        history: true,
                        ..Default::default()
                    });
                }
                Notice::Branches | Notice::Locks => {}
            }
            let _ = i.remote_tx.send(());
        });
        i.update(|s| s.live = false);
        if i.closed() {
            return;
        }
        if started.elapsed() >= LISTEN_AGAIN.1 {
            pause = LISTEN_AGAIN.0;
        }
        if started.elapsed() >= LISTEN_TIME {
            continue;
        }
        // Lost or refused. The state of the server is news, too; lore may also
        // report a loss as a failure. A server that never took a listener is
        // left to the interval.
        if (r.is_ok() || heard_before) && i.live_on.load(Ordering::SeqCst) {
            ask_again(i);
        }
        let ended = Instant::now();
        let least = ended + LISTEN_AGAIN.0;
        let most = ended + pause;
        pause = (pause * 2).min(LISTEN_AGAIN.1);
        loop {
            let now = Instant::now();
            // An answer of the server ends the longer pauses.
            let end = if now < least { least } else { most };
            if now >= most || now >= least && i.snap.read().remote.online() {
                break;
            }
            let _ = rx.recv_timeout(end - now);
            if i.closed() {
                return;
            }
        }
    }
}

/// Asks the server now. A round of questions that still runs may wait for
/// answers on a lost connection: Lore gives up on those after minutes only.
fn ask_again(i: &Shared) {
    i.remote_stop.lock().cancel();
    let _ = i.remote_tx.send(());
}

fn load_diff(lore: &Lore, t: &LoreTarget, o: DiffOptions) -> Result<FileDiff> {
    match t {
        LoreTarget::Worktree { path } => lore.diff(path, None, o),
        LoreTarget::Revision {
            path,
            from: None,
            old: Some(old),
            new,
            ..
        } => lore.diff(path, Some((old, new)), o),
        // The first revision has nothing lore could compare with, and a
        // moved file is a new one to `lore diff`: compare the contents here.
        LoreTarget::Revision {
            path,
            from,
            old,
            new,
            deleted,
        } => {
            let before = match (from, old) {
                (Some(f), Some(old)) => lore.file_at(f, old)?,
                _ => Vec::new(),
            };
            let after = if *deleted {
                Vec::new()
            } else {
                lore.file_at(path, new)?
            };
            Ok(gk_diff::diff(
                &before,
                &after,
                gk_diff::Options {
                    context: o.context,
                    ignore_whitespace: o.ignore_whitespace,
                },
            ))
        }
    }
}

/// The value for `key`, started in the background when the slot holds
/// another one. A worktree diff that is only outdated stays visible until
/// the new one is there: the caller keeps the last `Ready` it got.
fn load<K, V>(
    inner: &Arc<Shared>,
    slot: fn(&Shared) -> &Mutex<Slot<K, V>>,
    key: K,
    f: impl FnOnce(&Lore) -> Result<V> + Send + 'static,
) -> Load<V>
where
    K: PartialEq + Send + 'static,
    V: Send + Sync + 'static,
{
    let ticket = {
        let mut s = slot(inner).lock();
        if s.key.as_ref() == Some(&key)
            && let Some(v) = &s.value
        {
            return v.clone();
        }
        s.key = Some(key);
        s.value = Some(Load::Loading);
        s.ticket += 1;
        s.ticket
    };
    let i = inner.clone();
    spawn("gk-lore-load", move || {
        {
            let mut n = i.loads.lock();
            while *n >= MAX_LOADS {
                i.load_done.wait(&mut n);
            }
            *n += 1;
        }
        let current = |i: &Shared| !i.closed() && slot(i).lock().ticket == ticket;
        if current(&i) {
            let v = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(&i.lore))) {
                Ok(Ok(v)) => Load::Ready(Arc::new(v)),
                Ok(Err(e)) => Load::Failed(format!("{e:#}")),
                Err(_) => Load::Failed("internal error while loading".into()),
            };
            let mut s = slot(&i).lock();
            if s.ticket == ticket {
                s.value = Some(v);
                drop(s);
                (i.repaint)();
            }
        }
        *i.loads.lock() -= 1;
        i.load_done.notify_one();
    });
    Load::Loading
}

/// Finds out which lore runs. Nothing works without one.
fn read_version(i: &Shared) -> bool {
    match i.lore.version() {
        Ok(v) => {
            i.update(|s| {
                s.version_warning = v.warning();
                s.version = Some(v.text);
                s.tool_missing = false;
                s.tool_source = tool::find().map(|t| t.1);
            });
            true
        }
        Err(e) => {
            let text = format!("{e:#}");
            i.update(|s| {
                s.tool_missing = e.is::<tool::Missing>();
                s.status_error = Some(text);
                s.scanning = false;
                s.history_loading = false;
                s.remote_loading = false;
            });
            false
        }
    }
}

fn local_loop(i: &Arc<Shared>, rx: &Receiver<Refresh>) {
    // What lore already knows appears at once; the scan of a large working
    // copy follows.
    if read_version(i)
        && !i.closed()
        && let Ok((info, files)) = i.lore.status(false)
    {
        publish_status(i, info, files, true);
    }
    let mut next_scan = Instant::now();
    let mut shown: Option<(HistoryQuery, Option<String>)> = None;
    while let Ok(mut r) = rx.recv() {
        // Coalesce, and give a large working copy a rest between scans.
        loop {
            let left = next_scan.saturating_duration_since(Instant::now());
            let wait = if r.files && !r.history {
                left
            } else {
                Duration::ZERO
            };
            match rx.recv_timeout(wait) {
                Ok(more) => r.merge(more),
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => return,
            }
            if i.closed() {
                return;
            }
        }
        if i.closed() {
            return;
        }
        if i.snap.read().version.is_none() && !read_version(i) {
            continue;
        }
        if r.files {
            i.update(|s| s.scanning = true);
            let started = Instant::now();
            match i.lore.status(true) {
                Ok((info, files)) => publish_status(i, info, files, false),
                Err(e) => i.update(|s| {
                    s.status_error = Some(format!("{e:#}"));
                    s.scanning = false;
                }),
            }
            next_scan = Instant::now() + MIN_SCAN_PAUSE.max(started.elapsed() * 4);
        }
        // A file change moves no branch; an operation outside may have.
        let q = i.query.lock().clone();
        let head = i.snap.read().info.revision.clone();
        let moved = shown.as_ref().is_some_and(|(_, h)| *h != head);
        if (r.history || moved) && i.snap.read().loaded {
            // Best effort: the list stays as it is when this fails.
            if let Ok(b) = i.lore.branches(false) {
                i.update(|s| s.branches = Arc::new(b));
            }
        }
        if r.history || moved || shown.as_ref().is_some_and(|(s, _)| *s != q) {
            load_history(i, &q);
            load_incoming(i);
            shown = Some((q, head));
        }
    }
}

fn publish_status(i: &Shared, info: StatusInfo, files: Files, scanning: bool) {
    let view = View::read(&i.repo.root);
    i.update(|s| {
        // The scan also runs when a file's time changed; keep the
        // generation (and with it the open diff) when nothing else did.
        // Contents may differ with equal sizes, so changed files count.
        if !s.loaded || *s.files != files || !files.is_clean() || s.info.revision != info.revision {
            s.files_gen += 1;
        }
        s.files = Arc::new(files);
        s.info = Arc::new(info);
        if *s.view != view {
            s.view = Arc::new(view);
        }
        s.loaded = true;
        s.scanning = scanning;
        s.status_error = None;
    });
}

fn load_history(i: &Shared, q: &HistoryQuery) {
    i.update(|s| s.history_loading = true);
    let r = i.lore.history(q.branch.as_deref(), q.remote, q.limit);
    // The user picked another branch meanwhile; its request is queued.
    if *i.query.lock() != *q {
        return;
    }
    i.update(|s| {
        s.history_loading = false;
        match r {
            Ok(h) => {
                if s.incoming.iter().any(|r| is_here(&h, &r.hash)) {
                    let left = only_there(s.incoming.to_vec(), &h, false);
                    s.incoming = Arc::new(left);
                }
                s.history_more = h.len().max(s.incoming.len()) >= q.limit;
                s.history = Arc::new(h);
                s.history_error = None;
            }
            Err(e) => s.history_error = Some(format!("{e:#}")),
        }
    });
    name_authors(i);
}

/// Finds the revisions of the shown branch that only the server has. In a
/// thread of its own: the server may take its time.
fn load_incoming(i: &Arc<Shared>) {
    let (key, online) = {
        let s = i.snap.read();
        // Asked again when the history is there.
        if s.history_loading {
            return;
        }
        (incoming_key(&s), s.remote.online())
    };
    let clear = {
        let mut cur = i.incoming.lock();
        // Without the server, what it said last stays.
        if *cur == key || key.is_some() && !online {
            return;
        }
        let branch = |k: &Option<IncomingKey>| k.as_ref().map(|k| k.branch.clone());
        let clear = branch(&cur) != branch(&key);
        *cur = key.clone();
        clear
    };
    if clear && !i.snap.read().incoming.is_empty() {
        i.update(|s| s.incoming = Arc::default());
    }
    let Some(key) = key else { return };
    let i = i.clone();
    spawn("gk-lore-incoming", move || {
        let r = i.lore.history(Some(&key.branch), true, key.limit);
        let mut cur = i.incoming.lock();
        if i.closed() || cur.as_ref() != Some(&key) {
            return;
        }
        match r {
            Ok(h) => i.update(|s| {
                let all = h.len();
                let new = only_there(h, &s.history, s.history_more);
                // Even more of them: "load more" gets those, too.
                s.history_more |= new.len() == all && all >= key.limit;
                s.incoming = Arc::new(new);
            }),
            // The next answer of the server tries again.
            Err(_) => *cur = None,
        }
        drop(cur);
        name_authors(&i);
    });
}

/// Servers with login record user ids: finds out the names behind them.
fn name_authors(i: &Shared) {
    let ids = {
        let s = i.snap.read();
        if s.remote.me.is_none() {
            return;
        }
        let known = &s.remote.names;
        let mut ids: Vec<String> = s
            .history
            .iter()
            .chain(s.incoming.iter())
            .map(|r| r.author.clone())
            .filter(|a| !a.is_empty() && !known.contains_key(a))
            .collect();
        ids.sort();
        ids.dedup();
        ids
    };
    let names = i.lore.names(&ids);
    if !names.is_empty() {
        i.update(|s| Arc::make_mut(&mut s.remote).names.extend(names));
    }
}

fn remote_loop(i: &Arc<Shared>, rx: &Receiver<()>) {
    let mut protection = Protection::default();
    // When to look at the branches once more.
    let mut again: Option<Instant> = None;
    loop {
        if let Some(t) = again.take() {
            match rx.recv_timeout(t.saturating_duration_since(Instant::now())) {
                Err(RecvTimeoutError::Disconnected) => return,
                Err(RecvTimeoutError::Timeout) => {
                    list_again(i);
                    load_incoming(i);
                    continue;
                }
                // Asked for everything meanwhile: do that right away.
                Ok(()) => {
                    let _ = i.remote_tx.send(());
                }
            }
        }
        let every = *i.remote_every.lock();
        let mut asked = true;
        let _ = match every {
            Some(d) => match rx.recv_timeout(d) {
                Err(RecvTimeoutError::Disconnected) => return,
                // The server says when there is something new.
                Err(RecvTimeoutError::Timeout) if i.snap.read().live => continue,
                r => {
                    asked = r.is_ok();
                    Ok(())
                }
            },
            None => rx.recv(),
        };
        while rx.try_recv().is_ok() {}
        if i.closed() {
            return;
        }
        let stop = CancelToken::new();
        *i.remote_stop.lock() = stop.clone();
        i.update(|s| s.remote_loading = true);
        let old = i.snap.read().remote.clone();
        let mut info = load_remote(&i.lore.stopped_by(&stop), &old);
        // Whoever cancels a round asks for another one.
        if stop.is_cancelled() {
            continue;
        }
        i.update(|s| {
            // Names may have been added meanwhile.
            info.names
                .extend(s.remote.names.iter().map(|(k, v)| (k.clone(), v.clone())));
            s.remote = Arc::new(info);
            s.remote_loading = false;
        });
        let _ = i.live_tx.send(());
        name_authors(i);
        load_incoming(i);
        let (remote, current) = {
            let s = i.snap.read();
            (s.remote.clone(), s.info.branch.clone())
        };
        // Something may have changed on the server just now, which its list of
        // branches does not have to show yet, and nothing would tell later.
        if remote.online() && asked {
            again = Some(Instant::now() + LIST_SHARED);
        }
        if remote.online() && !i.closed() {
            let changed = i.protection_changed.swap(false, Ordering::SeqCst);
            let lore = i.lore.stopped_by(&stop);
            let p = protection.read(&lore, &remote.branches, &current, changed);
            if stop.is_cancelled() {
                // The next round asks about all of them again.
                i.protection_changed.store(true, Ordering::SeqCst);
                continue;
            }
            if p != remote.protected {
                i.update(|s| Arc::make_mut(&mut s.remote).protected = p);
            }
        }
    }
}

/// Reads the server's branches only, and shows them when they are others.
fn list_again(i: &Shared) {
    if i.closed() {
        return;
    }
    let stop = CancelToken::new();
    *i.remote_stop.lock() = stop.clone();
    if let Ok(b) = i.lore.stopped_by(&stop).branches(true)
        && !stop.is_cancelled()
        && i.snap.read().remote.branches != b
    {
        i.update(|s| Arc::make_mut(&mut s.remote).branches = b);
    }
}

/// Asks the server. Whatever cannot be read now keeps its last value, so a
/// short outage does not empty the lists; `error` tells they are old.
fn load_remote(lore: &Lore, old: &RemoteInfo) -> RemoteInfo {
    let mut new = RemoteInfo {
        error: None,
        login_needed: false,
        ..old.clone()
    };
    match lore.remote_status() {
        Ok(s) => {
            if s.remote_unauthenticated || (s.remote_available && !s.remote_authorized) {
                new.login_needed = true;
                new.error = Some("Not logged in to the Lore server".into());
            } else if !s.remote_available {
                new.error = Some("The Lore server cannot be reached".into());
            }
            new.status = Some(s);
        }
        Err(e) => {
            new.login_needed = e
                .downcast_ref::<LoreError>()
                .is_some_and(LoreError::needs_login);
            new.error = Some(format!("{e:#}"));
        }
    }
    if new.error.is_some() {
        return new;
    }
    if let Ok(b) = lore.branches(true) {
        new.branches = b;
    }
    match lore.locks() {
        Ok(l) => {
            let mut ids: Vec<String> = l.iter().filter_map(|l| l.owner.clone()).collect();
            ids.sort();
            ids.dedup();
            // Without a login on the server there is nobody to ask about.
            new.me = lore.whoami().or(new.me);
            if !ids.is_empty() {
                ids.retain(|i| !new.names.contains_key(i));
                new.names.extend(lore.names(&ids));
            }
            new.locks = l;
        }
        Err(e) => new.error = Some(format!("Cannot read locks: {e:#}")),
    }
    new
}

fn op_loop(i: &Shared, rx: &Receiver<OpJob>) {
    while let Ok(job) = rx.recv() {
        let OpJob {
            label,
            run,
            refresh,
            again,
        } = job;
        let Some(mut run) = run else { return };
        if i.closed() {
            return;
        }
        let cancel = CancelToken::new();
        i.update(|s| {
            s.op = Some(OpProgress {
                label: label.clone(),
                last_line: String::new(),
                started: Instant::now(),
                cancel: cancel.clone(),
            })
        });
        if let Some(w) = &*i.watcher.lock() {
            w.pause();
        }
        let mut progress = event::Progress::default();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run(&i.lore, &cancel, &mut |e: &Event| {
                if let Some(t) = progress.text(e, Instant::now()) {
                    i.update(|s| {
                        if let Some(op) = &mut s.op {
                            op.last_line = t;
                        }
                    });
                }
            })
        }))
        .unwrap_or_else(|_| Err(anyhow::anyhow!("internal error")));
        if let Some(w) = &*i.watcher.lock() {
            w.resume_discarding(OP_GRACE);
        }
        // Once: a server that refuses a fresh login too gets reported.
        let wants_login = |e: &anyhow::Error| {
            e.downcast_ref::<LoreError>()
                .is_some_and(LoreError::not_authenticated)
        };
        if !again && !cancel.is_cancelled() && result.as_ref().is_err_and(wants_login) {
            let waiting = label.clone();
            *i.parked.lock() = Some(OpJob {
                label,
                run: Some(run),
                refresh,
                again,
            });
            i.update(|s| {
                s.op = None;
                s.waits_for_login = Some(waiting);
            });
            if refresh.files || refresh.history {
                let _ = i.local_tx.send(refresh);
            }
            continue;
        }
        let message = match result {
            Ok(t) if t.is_empty() => None,
            Ok(t) => Some((MessageKind::Info, t)),
            Err(_) if cancel.is_cancelled() => {
                Some((MessageKind::Info, format!("{label} was cancelled")))
            }
            Err(e) => Some((MessageKind::Error, format!("{label} failed: {e:#}"))),
        };
        i.update(|s| {
            s.op = None;
            if let Some((kind, text)) = message {
                s.messages.push(Message {
                    kind,
                    text,
                    at: Instant::now(),
                });
            }
        });
        std::thread::sleep(OP_GRACE);
        let r = refresh;
        if r.files || r.history {
            let _ = i.local_tx.send(r);
        }
        if r.remote {
            let _ = i.remote_tx.send(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ahead_and_behind() {
        let snap = |number, remote_number, la, ra, exists| LoreSnapshot {
            info: Arc::new(StatusInfo {
                number,
                local_number: number,
                ..Default::default()
            }),
            remote: Arc::new(RemoteInfo {
                status: Some(StatusInfo {
                    remote: Some("r".into()),
                    remote_number,
                    local_ahead: la,
                    remote_ahead: ra,
                    remote_available: true,
                    remote_branch_exists: exists,
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(snap(5, 5, false, false, true).ahead_behind(), Some((0, 0)));
        assert_eq!(snap(7, 5, true, false, true).ahead_behind(), Some((2, 0)));
        assert_eq!(snap(5, 8, false, true, true).ahead_behind(), Some((0, 3)));
        assert_eq!(snap(3, 3, true, true, true).ahead_behind(), Some((1, 1)));
        assert_eq!(snap(3, 0, false, false, false).ahead_behind(), Some((3, 0)));
        assert_eq!(LoreSnapshot::default().ahead_behind(), None);
    }

    #[test]
    fn revisions_only_the_server_has() {
        let rev = |hash: &str, number, parents: &[&str]| Revision {
            hash: hash.into(),
            number,
            parents: parents.iter().map(|p| p.to_string()).collect(),
            ..Default::default()
        };
        let there = || {
            vec![
                rev("s4", 4, &["s3"]),
                rev("s3", 3, &["b"]),
                rev("b", 2, &["a"]),
                rev("a", 1, &[]),
            ]
        };
        let names = |v: Vec<Revision>| v.into_iter().map(|r| r.hash).collect::<Vec<_>>();
        let base = [rev("b", 2, &["a"]), rev("a", 1, &[])];
        assert_eq!(names(only_there(there(), &base, false)), ["s4", "s3"]);
        // Both sides went on.
        let mut here = vec![rev("m3", 3, &["b"])];
        here.extend(base.clone());
        assert_eq!(names(only_there(there(), &here, false)), ["s4", "s3"]);
        // Merged here, not pushed: the list follows the own side.
        here.insert(0, rev("m4", 5, &["m3", "s4"]));
        assert!(only_there(there(), &here, false).is_empty());
        // The server is behind the loaded part.
        let new = [rev("n9", 9, &["n8"]), rev("n8", 8, &["n7"])];
        assert!(only_there(there(), &new, true).is_empty());
    }

    #[test]
    fn lock_owners() {
        let lock = |path: &str, owner: Option<&str>, branch: &str| Lock {
            path: path.into(),
            owner: owner.map(Into::into),
            branch_id: branch.into(),
            locked_ms: 1,
        };
        let r = RemoteInfo {
            locks: vec![
                lock("art", Some("u1"), "main"),
                lock("b.txt", Some("u2"), "main"),
                lock("c.txt", None, "main"),
                lock("d.txt", Some("u2"), "other"),
            ],
            me: Some("u1".into()),
            names: [("u2".to_string(), "Bob".to_string())].into(),
            ..Default::default()
        };
        let of = |p: &str| r.lock_of("main", p);
        assert!(r.is_mine(of("art/x.png").unwrap()));
        assert_eq!(r.owner_name(of("b.txt").unwrap()), "Bob");
        assert!(!r.is_mine(of("c.txt").unwrap()));
        assert_eq!(r.owner_name(of("c.txt").unwrap()), "unknown user");
        assert!(of("d.txt").is_none());
    }
}
