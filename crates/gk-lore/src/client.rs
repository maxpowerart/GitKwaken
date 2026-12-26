//! Runs the `lore` executable.

use crate::event::{self, Event, code};
use crate::model::{
    Branch, CopyPlan, Files, Instance, Lock, Notice, Revision, RevisionDetails, StatusInfo,
    TreeNode, conflicts, has_conflicts, hash_or_none, patch_of, user_names,
};
use crate::tool;
use crate::unmergeable::{self, MergeRules};
use crate::view::View;
use anyhow::{Context as _, Result, anyhow};
use gk_cli::{CancelToken, CommandLog, Line, run_command_streaming};
use gk_diff::FileDiff;
use parking_lot::{Condvar, Mutex};
use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

/// The release line this client was written and tested against.
pub const TESTED: (u32, u32) = (0, 16);

/// Which side of a conflict to take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Mine,
    Theirs,
    /// Keep the file as it is on disk.
    AsIs,
}

/// A command lore reported as failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoreError {
    pub code: i64,
    pub message: String,
}

impl LoreError {
    /// The server wants a login.
    pub fn needs_login(&self) -> bool {
        matches!(
            self.code,
            code::NOT_AUTHENTICATED | code::NOT_AUTHORIZED | code::TOKEN_NOT_FOUND
        )
    }

    /// Logging in is all that is missing (unlike a refused permission).
    pub fn not_authenticated(&self) -> bool {
        matches!(self.code, code::NOT_AUTHENTICATED | code::TOKEN_NOT_FOUND)
    }

    /// An error lore did not report itself.
    fn told(code: i64, message: &str) -> Self {
        let mut e = Self::new(code, &[], message, "");
        e.code = code;
        e
    }

    pub fn offline(&self) -> bool {
        matches!(self.code, code::DISCONNECTED | code::NOT_CONNECTED)
    }

    /// From the output of a failed command: lore's own message, the most
    /// specific context it names, and a hint for the known cases.
    fn new(exit: i64, ev: &[Event], stderr: &str, stdout: &str) -> Self {
        let failed = ev
            .iter()
            .rev()
            .filter(|e| e.is("complete"))
            .filter_map(|e| e.data.get("error"))
            .find(|e| event::int_of(e, "errorCode") != 0);
        let mut code = exit;
        let mut message = String::new();
        if let Some(e) = failed {
            code = event::int_of(e, "errorCode");
            message = first_line(event::str_of(e, "message"));
            let detail = e
                .get("traceLocations")
                .and_then(|t| t.as_array())
                .and_then(|t| {
                    t.iter()
                        .map(|l| event::str_of(l, "context"))
                        .rfind(|c| !c.is_empty())
                })
                .map(first_line);
            if let Some(d) = detail.filter(|d| !message.contains(d.as_str())) {
                message = if message.is_empty() {
                    d
                } else {
                    format!("{message} ({d})")
                };
            }
        }
        // Errors logged on the way often name the file.
        for e in ev
            .iter()
            .filter(|e| e.is("log") && e.str("level") == "error")
        {
            let line = first_line(e.str("message"));
            if !line.is_empty() && !message.contains(&line) {
                if !message.is_empty() {
                    message.push('\n');
                }
                message.push_str(&line);
            }
        }
        if message.is_empty() {
            // Usage errors are plain text.
            message = [stderr, stdout]
                .iter()
                .flat_map(|t| t.lines())
                .map(str::trim)
                .find(|l| !l.is_empty() && !l.starts_with('{'))
                .map(str::to_string)
                .unwrap_or_else(|| format!("lore failed with exit code {exit}"));
        }
        // The place of the error tells more than its message.
        let at = |what: &str| {
            failed
                .and_then(|e| e.get("traceLocations")?.as_array())
                .is_some_and(|t| t.iter().any(|l| event::str_of(l, "context") == what))
        };
        if code == code::NOT_AUTHORIZED && at("protected") {
            message = "The branch is protected: the server refuses pushes to it.".into();
        } else if code == code::NOT_AUTHORIZED && at("Not permitted to change branch protection") {
            message = "You may not change the protection of branches.".into();
        }
        let hint = match code {
            code::NOT_AUTHORIZED if at("protected") => {
                "Your revisions are kept here. Create a branch from them and push that one, or \
                 ask somebody who may unprotect the branch."
            }
            code::NOT_AUTHORIZED if at("Not permitted to change branch protection") => {
                "The server allows it to whoever made the repository, to administrators and to \
                 users with the right set-protected."
            }
            code::DELETE_PROTECTED => "Unprotect it first.",
            code::BRANCH_ADVANCED => "Sync first, then push again.",
            code::NOT_AUTHENTICATED | code::TOKEN_NOT_FOUND => {
                "The Lore server wants you to log in."
            }
            code::LOCAL_MODIFICATIONS => "Commit or discard your changes first.",
            _ => "",
        };
        if !hint.is_empty() {
            message.push('\n');
            message.push_str(hint);
        }
        Self { code, message }
    }
}

fn first_line(s: &str) -> String {
    s.lines().next().unwrap_or("").trim().to_string()
}

impl std::fmt::Display for LoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for LoreError {}

/// `lore 0.16.0+3224`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Version {
    pub text: String,
    pub number: Option<(u32, u32, u32)>,
}

impl Version {
    pub fn parse(out: &str) -> Self {
        let text = first_line(out)
            .trim_start_matches("lore")
            .trim()
            .to_string();
        Self {
            number: gk_cli::parse_version(&format!("git version {text}")),
            text,
        }
    }

    /// Shown when the installed lore is not the tested release line.
    pub fn warning(&self) -> Option<String> {
        let (a, b) = TESTED;
        match self.number {
            Some((x, y, _)) if (x, y) == TESTED => None,
            _ => Some(format!(
                "lore {} is installed; GitKwaken was tested with lore {a}.{b}. \
                 Lore still changes its output between versions, so some things may not work.",
                if self.text.is_empty() {
                    "of an unknown version"
                } else {
                    &self.text
                }
            )),
        }
    }
}

/// Whitespace and context of a diff.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DiffOptions {
    /// `u32::MAX` shows the whole file.
    pub context: u32,
    pub ignore_whitespace: bool,
}

/// Parallel connections of every command to the server's storage; Lore's own
/// default is 1, and it takes up to [`MAX_CONNECTIONS`].
static CONNECTIONS: AtomicU32 = AtomicU32::new(1);

pub const MAX_CONNECTIONS: u32 = 10;

pub fn set_connections(n: u32) {
    CONNECTIONS.store(n.clamp(1, MAX_CONNECTIONS), Ordering::Relaxed);
}

/// Folders commands run in now.
static RUNNING: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
static RUN_ENDED: Condvar = Condvar::new();

struct Running(PathBuf);

impl Running {
    fn new(cwd: &Path) -> Self {
        let p = one_name(cwd);
        RUNNING.lock().push(p.clone());
        Self(p)
    }
}

/// The same for every way to write a folder.
fn one_name(p: &Path) -> PathBuf {
    let p = p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    if cfg!(windows) {
        p.to_string_lossy().to_lowercase().into()
    } else {
        p
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let mut r = RUNNING.lock();
        if let Some(i) = r.iter().position(|p| *p == self.0) {
            r.swap_remove(i);
        }
        RUN_ENDED.notify_all();
    }
}

/// Waits until no command runs in `root`, which then can be moved or deleted.
/// Returns whether that happened in time.
pub fn wait_idle(root: &Path, time: Duration) -> bool {
    let root = one_name(root);
    idle(time, |p| *p == root)
}

fn idle(time: Duration, whose: impl Fn(&PathBuf) -> bool) -> bool {
    let end = Instant::now() + time;
    let mut r = RUNNING.lock();
    while r.iter().any(&whose) {
        if RUN_ENDED.wait_until(&mut r, end).timed_out() {
            return false;
        }
    }
    true
}

static LISTENERS: Mutex<Vec<CancelToken>> = Mutex::new(Vec::new());

/// Ends every [`Lore::listen`]; for the end of the application.
pub fn stop_listening() {
    let all = std::mem::take(&mut *LISTENERS.lock());
    if !all.is_empty() {
        all.iter().for_each(CancelToken::cancel);
        idle(Duration::from_secs(1), |_| true);
    }
}

/// What to clone, and how.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CloneOptions {
    pub branch: Option<String>,
    pub identity: Option<String>,
    pub view: View,
    /// Keep the data where other clones from the server can use it.
    pub shared_store: bool,
}

/// Handle to the lore executable, bound to one folder. Clone freely.
#[derive(Clone)]
pub struct Lore {
    /// `None`: whatever [`tool::find`] finds when a command starts, so a
    /// lore that was just installed is used at once.
    exe: Option<PathBuf>,
    cwd: PathBuf,
    log: CommandLog,
    env: Vec<(OsString, OsString)>,
    /// Ends reads, which have no cancel of their own.
    stop: CancelToken,
}

/// A Lore server answers `branch list` for everybody from one read of its
/// store for this long (`branch_list_share_window_millis`, one second unless
/// configured), so a list can miss what was pushed just before.
pub const LIST_SHARED: Duration = Duration::from_secs(1);

pub type OnEvent<'a> = &'a mut (dyn FnMut(&Event) + Send);

impl Lore {
    pub fn new(cwd: impl Into<PathBuf>, log: CommandLog) -> Self {
        Self {
            exe: None,
            cwd: cwd.into(),
            log,
            env: Vec::new(),
            stop: CancelToken::new(),
        }
    }

    pub fn with_exe(mut self, exe: impl Into<PathBuf>) -> Self {
        self.exe = Some(exe.into());
        self
    }

    /// Adds an environment variable to every command of this handle.
    pub fn env(mut self, k: impl Into<OsString>, v: impl Into<OsString>) -> Self {
        self.env.push((k.into(), v.into()));
        self
    }

    /// The same program and settings for another folder.
    pub fn at(&self, cwd: impl Into<PathBuf>) -> Self {
        Self {
            cwd: cwd.into(),
            ..self.clone()
        }
    }

    pub fn log(&self) -> &CommandLog {
        &self.log
    }

    pub fn cwd(&self) -> &Path {
        &self.cwd
    }

    fn command(&self) -> Result<Command> {
        let exe = match &self.exe {
            Some(e) => e.clone(),
            None => {
                let (exe, source) = tool::find().ok_or(tool::Missing)?;
                if source == tool::Source::Settings && !exe.is_file() {
                    return Err(anyhow!(
                        "The lore program named in Settings does not exist: {}",
                        exe.display()
                    ));
                }
                exe
            }
        };
        let mut c = Command::new(exe);
        c.current_dir(&self.cwd);
        for (k, v) in &self.env {
            c.env(k, v);
        }
        Ok(c)
    }

    pub fn version(&self) -> Result<Version> {
        let mut c = self.command()?;
        c.arg("--version");
        let out = run_command_streaming(&mut c, "lore", None, &CancelToken::new(), &mut |_| {})?
            .finish()?
            .check()?;
        Ok(Version::parse(&out.stdout_str()))
    }

    /// Runs one command and returns its events. The exit code decides about
    /// success: lookups made on the way may report failures of their own.
    pub fn run(
        &self,
        args: &[&str],
        cancel: &CancelToken,
        on_event: OnEvent<'_>,
    ) -> Result<Vec<Event>> {
        let mut all = vec!["--json", "--no-pager", "--non-interactive"];
        let connections = CONNECTIONS.load(Ordering::Relaxed).to_string();
        if connections != "1" {
            all.extend(["--max-connections", &connections]);
        }
        all.extend_from_slice(args);
        let mut cmd = self.command()?;
        cmd.args(&all);
        let _running = Running::new(&self.cwd);
        let started = Instant::now();
        let mut events = Vec::new();
        let streamed = run_command_streaming(&mut cmd, "lore", None, cancel, &mut |l| {
            if let Line::Stdout(l) = l
                && let Some(e) = Event::parse(&l)
                // One per ignored path, by the thousand.
                && !e.is("filterExclude")
            {
                on_event(&e);
                events.push(e);
            }
        })?;
        self.log
            .push_program("lore", &self.cwd, args, started.elapsed(), &streamed.output);
        let out = streamed.finish()?;
        if out.success() {
            return Ok(events);
        }
        let exit = out.code.unwrap_or(-1) as i64;
        Err(LoreError::new(exit, &events, &out.stderr_str(), &out.stdout_str()).into())
    }

    /// This client with reads that end when `c` is cancelled.
    pub(crate) fn stopped_by(&self, c: &CancelToken) -> Self {
        Self {
            stop: c.clone(),
            ..self.clone()
        }
    }

    /// Runs a read that nobody follows.
    pub(crate) fn read(&self, args: &[&str]) -> Result<Vec<Event>> {
        self.run(args, &self.stop, &mut |_| {})
    }

    /// Runs `args` on `paths` (relative to the root) through a targets file,
    /// so their number does not matter.
    pub(crate) fn run_on(
        &self,
        args: &[&str],
        paths: &[String],
        cancel: &CancelToken,
        on_event: OnEvent<'_>,
    ) -> Result<Vec<Event>> {
        if paths.is_empty() {
            return Ok(Vec::new());
        }
        let file = Targets::write(&self.cwd, paths)?;
        let name = file.0.to_string_lossy().into_owned();
        let mut all = args.to_vec();
        all.extend(["--targets", &name]);
        self.run(&all, cancel, on_event)
    }

    // ----- reading -----

    /// State of the working copy, without the server. `scan` looks at the
    /// files; without it only changes lore already knows about are listed.
    pub fn status(&self, scan: bool) -> Result<(StatusInfo, Files)> {
        let mut args = vec!["--offline", "status"];
        if scan {
            args.push("--scan");
        }
        let ev = self.read(&args)?;
        let info = StatusInfo::from_events(&ev).ok_or_else(|| self.unreadable("status"))?;
        Ok((info, Files::from_events(&ev)))
    }

    /// Compares the branch with the server.
    pub fn remote_status(&self) -> Result<StatusInfo> {
        let ev = self.read(&["status"])?;
        StatusInfo::from_events(&ev).ok_or_else(|| self.unreadable("status"))
    }

    fn unreadable(&self, what: &str) -> anyhow::Error {
        let v = self
            .version()
            .map(|v| v.warning().unwrap_or_default())
            .unwrap_or_default();
        anyhow!("lore {what} returned nothing GitKwaken understands. {v}")
    }

    /// Newest `limit` revisions of `branch` (`None` = the current one); of
    /// the server's copy of the branch with `remote`.
    pub fn history(
        &self,
        branch: Option<&str>,
        remote: bool,
        limit: usize,
    ) -> Result<Vec<Revision>> {
        let n = limit.to_string();
        let mut args = Vec::new();
        if remote {
            args.push("--remote");
        }
        args.extend(["history", &n]);
        let b = branch.map(|b| format!("--branch={b}"));
        if let Some(b) = &b {
            args.push(b);
        }
        Ok(Revision::from_events(&self.read(&args)?))
    }

    pub fn revision_details(&self, hash: &str) -> Result<RevisionDetails> {
        let ev = self.read(&["revision", "info", "--delta", hash])?;
        RevisionDetails::from_events(&ev).ok_or_else(|| self.unreadable("revision info"))
    }

    /// With `remote` those of the server, as of up to [`LIST_SHARED`] ago.
    pub fn branches(&self, remote: bool) -> Result<Vec<Branch>> {
        let args: &[&str] = if remote {
            &["branch", "list", "--remote"]
        } else {
            &["branch", "list"]
        };
        Ok(Branch::from_events(&self.read(args)?))
    }

    /// The newest revision of a branch on the server, as of now; `None` when
    /// it has no such branch.
    pub fn server_latest(&self, branch: &str) -> Result<Option<String>> {
        let ev = self.read(&["--remote", "branch", "info", "--", branch])?;
        Ok(ev
            .iter()
            .find(|e| e.is("branchInfo"))
            .and_then(|e| hash_or_none(e.str("latestRemote"))))
    }

    /// The working copy's `path` against its revision, or two revisions.
    pub fn diff(
        &self,
        path: &str,
        revisions: Option<(&str, &str)>,
        o: DiffOptions,
    ) -> Result<FileDiff> {
        let u = o.context.to_string();
        let mut args = vec!["diff", "-U", &u];
        if o.ignore_whitespace {
            args.push("--ignore-space-change");
        }
        if let Some((a, b)) = revisions {
            args.extend(["--source", a, "--target", b]);
        }
        args.extend(["--", path]);
        let ev = self.read(&args)?;
        crate::patch::parse(patch_of(&ev, path).unwrap_or(""), o.context)
    }

    /// Content of a file in a revision.
    pub fn file_at(&self, path: &str, revision: &str) -> Result<Vec<u8>> {
        let tmp = TempPath::new("blob");
        let out = tmp.0.to_string_lossy().into_owned();
        self.read(&[
            "file",
            "write",
            "--path",
            path,
            "--revision",
            revision,
            "--output",
            &out,
        ])?;
        std::fs::read(&tmp.0).with_context(|| format!("lore did not write {path}"))
    }

    /// What is directly in a folder of the working copy's revision ("" = the
    /// top), folders first, whether it is on disk or not.
    pub fn folder(&self, path: &str) -> Result<Vec<TreeNode>> {
        let mut args = vec!["repository", "dump", "--max-depth"];
        if path.is_empty() {
            args.push("1");
        } else {
            args.extend(["2", "--path", path]);
        }
        Ok(TreeNode::from_events(&self.read(&args)?, path))
    }

    /// Whether `paths` can be merged, by their own setting or the
    /// repository's list of extensions. Fails when one of them is not in the
    /// staged revision, see [`unmergeable::has_rule`].
    pub fn unmergeable(&self, paths: &[String], offline: bool) -> Result<MergeRules> {
        let mut args = vec!["file", "unmergeable", "show"];
        if offline {
            args.insert(0, "--offline");
        }
        let ev = self.run_on(&args, paths, &CancelToken::new(), &mut |_| {})?;
        Ok(unmergeable::from_events(&ev))
    }

    /// Reports what happens on the server, until `c` is cancelled, `time` is
    /// over or the connection is lost: Lore does not restore it.
    pub fn listen(
        &self,
        time: Duration,
        c: &CancelToken,
        on_notice: &mut (dyn FnMut(Notice) + Send),
    ) -> Result<()> {
        let seconds = time.as_secs().to_string();
        let mut lost = false;
        {
            let mut l = LISTENERS.lock();
            l.retain(|c| !c.is_cancelled());
            l.push(c.clone());
        }
        let r = self.run(&["notification", "subscribe", &seconds], c, &mut |e| {
            if let Some(n) = Notice::from_event(e) {
                on_notice(n);
            }
            // The process stays when the server goes away.
            if e.is("notificationUnsubscribed") {
                lost = true;
                c.cancel();
            }
        });
        if lost { Ok(()) } else { r.map(drop) }
    }

    // ----- writing -----

    pub fn stage(&self, paths: &[String], c: &CancelToken, e: OnEvent<'_>) -> Result<()> {
        self.run_on(&["stage"], paths, c, e).map(drop)
    }

    pub fn unstage(&self, paths: &[String], c: &CancelToken, e: OnEvent<'_>) -> Result<()> {
        self.run_on(&["unstage"], paths, c, e).map(drop)
    }

    /// Puts files back to the revision the working copy is on. Untracked
    /// files are left alone by lore.
    pub fn discard(&self, paths: &[String], c: &CancelToken, e: OnEvent<'_>) -> Result<()> {
        self.run_on(&["reset"], paths, c, e).map(drop)
    }

    pub fn commit(&self, message: &str, c: &CancelToken, e: OnEvent<'_>) -> Result<Option<i64>> {
        let ev = self.run(&["commit", "--", message], c, e)?;
        Ok(ev
            .iter()
            .find(|e| e.is("revisionCommitRevision"))
            .map(|e| e.int("revisionNumber")))
    }

    pub fn push(&self, c: &CancelToken, e: OnEvent<'_>) -> Result<()> {
        self.run(&["push"], c, e).map(drop)
    }

    /// Brings in the server's revisions, merging when both sides have new
    /// ones. Returns whether conflicts are left to resolve.
    pub fn sync(&self, c: &CancelToken, e: OnEvent<'_>) -> Result<bool> {
        self.sync_with(&["sync"], c, e)
    }

    /// Syncs, and changes which files are on disk. Lore refuses while
    /// something is staged, and when a file that would go has changes.
    pub fn set_view(&self, view: &View, c: &CancelToken, e: OnEvent<'_>) -> Result<bool> {
        let file = view_file(view)?;
        self.sync_with(&["sync", "--view", &file.0.to_string_lossy()], c, e)
    }

    fn sync_with(&self, args: &[&str], c: &CancelToken, e: OnEvent<'_>) -> Result<bool> {
        let ev = self.run(args, c, e)?;
        // Without the server lore syncs to what it has and reports success.
        if let Some(t) = ev.iter().find(|e| e.is("revisionSyncTarget")) {
            if t.flag("remoteUnauthenticated") {
                return Err(LoreError::told(code::NOT_AUTHENTICATED, "Not authenticated").into());
            }
            // A server that is down counts as available, but not as authorized.
            if t.data.get("remoteAuthorized").is_some() && !t.flag("remoteAuthorized") {
                let m = "The Lore server cannot be reached";
                return Err(LoreError::told(code::NOT_CONNECTED, m).into());
            }
        }
        Ok(has_conflicts(&ev))
    }

    /// Creates a branch at the current revision and switches to it.
    pub fn create_branch(&self, name: &str, c: &CancelToken, e: OnEvent<'_>) -> Result<()> {
        self.run(&["branch", "create", "--", name], c, e).map(drop)
    }

    pub fn switch_branch(&self, name: &str, c: &CancelToken, e: OnEvent<'_>) -> Result<()> {
        self.run(&["branch", "switch", "--", name], c, e).map(drop)
    }

    /// Merges `name` into the current branch and commits when nothing
    /// conflicts. Returns the conflicted files.
    pub fn merge_branch(
        &self,
        name: &str,
        message: &str,
        c: &CancelToken,
        e: OnEvent<'_>,
    ) -> Result<Vec<String>> {
        let m = format!("--message={message}");
        let mut args = vec!["branch", "merge"];
        if !message.is_empty() {
            args.push(&m);
        }
        args.extend(["--", name]);
        Ok(conflicts(&self.run(&args, c, e)?))
    }

    // ----- locks -----

    /// Every lock of the repository, on all branches.
    pub fn locks(&self) -> Result<Vec<Lock>> {
        Ok(Lock::from_events(&self.read(&["lock", "query"])?))
    }

    pub fn lock(&self, paths: &[String], c: &CancelToken, e: OnEvent<'_>) -> Result<()> {
        self.on_paths(&["lock", "acquire"], paths, c, e)
    }

    pub fn unlock(&self, paths: &[String], c: &CancelToken, e: OnEvent<'_>) -> Result<()> {
        self.on_paths(&["lock", "release"], paths, c, e)
    }

    /// The lock commands take no targets file: split long lists.
    fn on_paths(
        &self,
        args: &[&str],
        paths: &[String],
        c: &CancelToken,
        e: OnEvent<'_>,
    ) -> Result<()> {
        for chunk in arg_chunks(paths) {
            let mut all = args.to_vec();
            all.push("--");
            all.extend(chunk.iter().map(String::as_str));
            self.run(&all, c, e)?;
        }
        Ok(())
    }

    /// Decides whether files can be merged, or leaves it to the repository's
    /// list of extensions. Stages the files, with the changes they have.
    pub fn set_unmergeable(
        &self,
        paths: &[String],
        decision: Option<bool>,
        c: &CancelToken,
        e: OnEvent<'_>,
    ) -> Result<()> {
        let what = match decision {
            Some(true) => "set",
            Some(false) => "clear",
            None => "auto",
        };
        self.run_on(&["file", "unmergeable", what], paths, c, e)
            .map(drop)
    }

    // ----- identity -----

    /// Logs in through the browser. The caller opens it: the address and the
    /// code to compare are in the `authUrl` event. Waits until the user has
    /// approved, `c` is cancelled or the time for it is over.
    pub fn login(
        &self,
        url: Option<&str>,
        c: &CancelToken,
        e: OnEvent<'_>,
    ) -> Result<Option<String>> {
        let mut args = vec!["login", "--no-browser"];
        args.extend(url);
        let ev = self.run(&args, c, e)?;
        Ok(ev.iter().rev().find(|e| e.is("authUserInfo")).map(|e| {
            e.str(if e.str("name").is_empty() {
                "id"
            } else {
                "name"
            })
            .to_string()
        }))
    }

    /// Id of the logged-in user; `None` when the server has no login.
    pub fn whoami(&self) -> Option<String> {
        let ev = self.read(&["auth", "info"]).ok()?;
        ev.iter()
            .find(|e| e.is("authUserInfo"))
            .map(|e| e.str("id").to_string())
            .filter(|i| !i.is_empty())
    }

    /// Display names of user ids; ids the server does not know are missing.
    pub fn names(&self, ids: &[String]) -> HashMap<String, String> {
        if ids.is_empty() {
            return HashMap::new();
        }
        let mut args = vec!["auth", "info", "--"];
        args.extend(ids.iter().map(String::as_str));
        self.read(&args)
            .map(|ev| user_names(&ev))
            .unwrap_or_default()
    }

    /// Clones `url` into `dest`, which must not exist or be empty.
    pub fn clone_repo(
        &self,
        url: &str,
        dest: &Path,
        o: &CloneOptions,
        c: &CancelToken,
        e: OnEvent<'_>,
    ) -> Result<()> {
        let dest = dest.to_string_lossy();
        let mut args = vec!["clone"];
        if let Some(b) = &o.branch {
            args.extend(["--branch", b]);
        }
        if let Some(i) = &o.identity {
            args.extend(["--identity", i]);
        }
        if o.shared_store {
            args.push("--use-shared-store");
        }
        let view = o
            .view
            .is_partial()
            .then(|| view_file(&o.view))
            .transpose()?;
        let view = view.as_ref().map(|f| f.0.to_string_lossy());
        if let Some(v) = &view {
            args.extend(["--view", v]);
        }
        args.extend(["--", url.trim(), &dest]);
        self.run(&args, c, e).map(drop)
    }

    /// Fetches only the list of folders and files of `url`, to look at it
    /// before cloning. It is deleted when the result is dropped.
    pub fn listing(&self, url: &str, branch: Option<&str>, c: &CancelToken) -> Result<Listing> {
        let dir = TempPath::new("listing");
        std::fs::create_dir_all(&dir.0)?;
        let at = dir.0.join("tree");
        let mut args = vec!["clone", "--bare"];
        if let Some(b) = branch {
            args.extend(["--branch", b]);
        }
        let dest = at.to_string_lossy();
        args.extend(["--", url.trim(), &dest]);
        self.at(&dir.0).run(&args, c, &mut |_| {})?;
        let lore = self.at(at);
        Ok(Listing { lore, _dir: dir })
    }

    // ----- upkeep -----

    /// Checks the revision's data for damage.
    pub fn verify(&self, c: &CancelToken, e: OnEvent<'_>) -> Result<()> {
        self.run(&["repository", "verify"], c, e).map(drop)
    }

    /// Removes data from the store that Lore can fetch again.
    pub fn collect_garbage(&self, c: &CancelToken, e: OnEvent<'_>) -> Result<()> {
        self.run(&["repository", "gc"], c, e).map(drop)
    }

    // ----- workspaces -----

    /// The working copies over the store of this one, itself included.
    pub fn instances(&self) -> Result<Vec<Instance>> {
        let ev = self.read(&["repository", "instance", "list"])?;
        Ok(Instance::from_events(&ev))
    }

    /// What making a workspace at `target` would do; fails with the reason
    /// when it is impossible. Changes nothing.
    pub fn plan_instance(&self, target: &Path) -> Result<CopyPlan> {
        let target = target.to_string_lossy();
        let ev = self.read(&[
            "repository",
            "instance",
            "clone",
            "--dry-run",
            "--allow-copy",
            "--",
            &target,
        ])?;
        CopyPlan::from_events(&ev).ok_or_else(|| self.unreadable("repository instance clone"))
    }

    /// Makes another workspace with this one's branch, revision and changes.
    /// It shares the files' data blocks, or fails unless `copy` allows to
    /// write every file.
    pub fn new_instance(
        &self,
        target: &Path,
        copy: bool,
        c: &CancelToken,
        e: OnEvent<'_>,
    ) -> Result<()> {
        let target = target.to_string_lossy();
        let mut args = vec!["repository", "instance", "clone"];
        if copy {
            args.push("--allow-copy");
        }
        args.extend(["--", &target]);
        self.run(&args, c, e).map(drop)
    }

    /// Forgets workspaces whose folders are gone; with `dry` only lists them.
    pub fn prune_instances(&self, dry: bool) -> Result<Vec<Instance>> {
        let mut args = vec!["repository", "instance", "prune"];
        if dry {
            args.push("--dry-run");
        }
        Ok(Instance::from_events(&self.read(&args)?))
    }

    /// Runs `args` on the workspace in `root` from its parent folder: Lore
    /// cannot move or delete the folder it runs in.
    fn outside(&self, root: &Path, args: &[&str]) -> Result<()> {
        let parent = root.parent().context("this folder has no parent folder")?;
        let root = root.to_string_lossy();
        let mut all = vec!["--repository", &*root];
        all.extend(args);
        self.at(parent).read(&all).map(drop)
    }

    pub fn move_instance(&self, root: &Path, to: &Path) -> Result<()> {
        let to = to.to_string_lossy();
        self.outside(root, &["repository", "instance", "move", "--", &to])
    }

    /// Deletes the workspace in `root` with all its files. Lore does not look
    /// for changes that get lost.
    pub fn delete_instance(&self, root: &Path) -> Result<()> {
        self.outside(root, &["repository", "instance", "delete"])
    }

    /// Where Lore keeps the shared store of `server` by default.
    pub fn default_store(&self, server: &str) -> Option<PathBuf> {
        let ev = self.read(&["shared-store", "info"]).ok()?;
        crate::model::shared_store(&ev, server)
    }
}

/// The folders and files of a repository that is not cloned.
pub struct Listing {
    lore: Lore,
    _dir: TempPath,
}

impl Listing {
    pub fn lore(&self) -> &Lore {
        &self.lore
    }
}

fn view_file(v: &View) -> Result<TempPath> {
    let t = TempPath::new("view");
    std::fs::write(&t.0, v.text()).with_context(|| format!("cannot write {}", t.0.display()))?;
    Ok(t)
}

/// Splits paths so that each command line stays well below the 32 000
/// characters Windows allows.
pub(crate) fn arg_chunks(paths: &[String]) -> Vec<&[String]> {
    let mut out = Vec::new();
    let (mut start, mut len) = (0, 0);
    for (i, p) in paths.iter().enumerate() {
        if i > start && len + p.len() > 16_000 {
            out.push(&paths[start..i]);
            (start, len) = (i, 0);
        }
        len += p.len() + 3;
    }
    if start < paths.len() {
        out.push(&paths[start..]);
    }
    out
}

/// A name in the temp folder for a file or folder, removed when dropped.
struct TempPath(PathBuf);

impl TempPath {
    fn new(kind: &str) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        Self(std::env::temp_dir().join(format!(
            "gitkwaken-lore-{}-{n}-{kind}.tmp",
            std::process::id()
        )))
    }
}

impl Drop for TempPath {
    fn drop(&mut self) {
        if self.0.is_dir() {
            let _ = std::fs::remove_dir_all(&self.0);
        } else {
            let _ = std::fs::remove_file(&self.0);
        }
    }
}

struct Targets;

impl Targets {
    /// One absolute path per line: relative ones would be resolved from the
    /// folder of the targets file. Lore silently skips paths that do not
    /// start like its current folder, and outside Windows the system tells it
    /// that folder with every symbolic link resolved.
    fn write(root: &Path, paths: &[String]) -> Result<TempPath> {
        let real = if cfg!(unix) {
            root.canonicalize().ok()
        } else {
            None
        };
        let root = real.as_deref().unwrap_or(root);
        let root = root.to_string_lossy().replace('\\', "/");
        let root = root.trim_end_matches('/');
        let mut text = String::new();
        for p in paths {
            anyhow::ensure!(
                !p.contains(['\n', '\r']),
                "lore cannot take a file name with a line break: {p:?}"
            );
            text.push_str(root);
            text.push('/');
            text.push_str(p);
            text.push('\n');
        }
        let t = TempPath::new("targets");
        std::fs::write(&t.0, text).with_context(|| format!("cannot write {}", t.0.display()))?;
        Ok(t)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        let v = Version::parse("lore 0.16.0+3224\n");
        assert_eq!(v.number, Some((0, 16, 0)));
        assert_eq!(v.text, "0.16.0+3224");
        assert_eq!(v.warning(), None);
        assert!(
            Version::parse("lore 0.17.1")
                .warning()
                .unwrap()
                .contains("0.17.1")
        );
        assert!(Version::parse("").warning().unwrap().contains("unknown"));
    }

    #[test]
    fn chunks_keep_every_path() {
        let p: Vec<String> = (0..2000).map(|i| format!("{i:040}")).collect();
        let c = arg_chunks(&p);
        assert!(c.len() > 1);
        assert!(
            c.iter()
                .all(|c| c.iter().map(|p| p.len() + 3).sum::<usize>() < 17_000)
        );
        assert_eq!(c.concat(), p);
        assert!(arg_chunks(&[]).is_empty());
    }

    #[test]
    fn targets_file() {
        let t = Targets::write(
            Path::new("C:\\work\\my-project\\"),
            &["a b.txt".into(), "d/ü".into()],
        )
        .unwrap();
        let path = t.0.clone();
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text, "C:/work/my-project/a b.txt\nC:/work/my-project/d/ü\n");
        drop(t);
        assert!(!path.exists());
        assert!(Targets::write(Path::new("/w"), &["a\nb".into()]).is_err());
    }

    fn failure(name: &str, exit: i64) -> LoreError {
        let p = Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("tests/fixtures/{name}.jsonl"));
        let ev = event::parse_events(&std::fs::read_to_string(p).unwrap());
        LoreError::new(exit, &ev, "", "")
    }

    #[test]
    fn a_push_refused_by_protection() {
        let e = failure("error-push-protected", 17);
        assert_eq!(e.code, code::NOT_AUTHORIZED);
        assert!(!e.not_authenticated(), "a login would not help");
        assert!(
            e.message.starts_with("The branch is protected"),
            "{}",
            e.message
        );
        assert!(e.message.contains("push that one"), "{}", e.message);
    }

    #[test]
    fn error_messages() {
        let e = failure("error-push-diverged", 41);
        assert_eq!(e.code, code::BRANCH_ADVANCED);
        assert_eq!(
            e.message,
            "The branch's latest revision has moved on; sync to bring in its new revisions \
             (Branch has diverged, sync to merge remote changes)\nSync first, then push again."
        );
        let e = failure("error-nothing-found", 255);
        assert_eq!(e.message, "Invalid path nope.txt");
        let e = failure("error-login", 9);
        assert_eq!(e.code, code::NOT_SUPPORTED);
        assert!(
            e.message
                .starts_with("Operation not supported: No authentication")
        );
        assert_eq!(
            failure("error-no-repository", 79).message,
            "Not found (Failed to resolve repository)"
        );
        let e = LoreError::new(
            2,
            &[],
            "error: unexpected argument '--x' found\n\nUsage: lore",
            "",
        );
        assert_eq!(e.message, "error: unexpected argument '--x' found");
        assert_eq!(
            LoreError::new(3, &[], "", "").message,
            "lore failed with exit code 3"
        );
        assert!(LoreError::new(16, &[], "", "").needs_login());
        let e = failure("error-not-authenticated", 16);
        assert!(e.not_authenticated() && e.needs_login());
        assert!(e.message.starts_with("Not authenticated"), "{}", e.message);
        let e = LoreError::new(17, &[], "", "");
        assert!(e.needs_login() && !e.not_authenticated());
    }
}
