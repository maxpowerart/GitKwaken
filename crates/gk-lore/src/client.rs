//! Runs the `lore` executable.

use crate::event::{self, Event, code};
use crate::model::{
    Branch, Files, Lock, Revision, RevisionDetails, StatusInfo, conflicts, has_conflicts, patch_of,
    user_names,
};
use crate::tool;
use anyhow::{Context as _, Result, anyhow};
use gk_cli::{CancelToken, CommandLog, Line, run_command_streaming};
use gk_diff::FileDiff;
use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Instant;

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
        let hint = match code {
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

/// Handle to the lore executable, bound to one folder. Clone freely.
#[derive(Clone)]
pub struct Lore {
    /// `None`: whatever [`tool::find`] finds when a command starts, so a
    /// lore that was just installed is used at once.
    exe: Option<PathBuf>,
    cwd: PathBuf,
    log: CommandLog,
    env: Vec<(OsString, OsString)>,
}

type OnEvent<'a> = &'a mut (dyn FnMut(&Event) + Send);

impl Lore {
    pub fn new(cwd: impl Into<PathBuf>, log: CommandLog) -> Self {
        Self {
            exe: None,
            cwd: cwd.into(),
            log,
            env: Vec::new(),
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
        all.extend_from_slice(args);
        let mut cmd = self.command()?;
        cmd.args(&all);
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

    /// Runs a read that nobody follows or cancels.
    fn read(&self, args: &[&str]) -> Result<Vec<Event>> {
        self.run(args, &CancelToken::new(), &mut |_| {})
    }

    /// Runs `args` on `paths` (relative to the root) through a targets file,
    /// so their number does not matter.
    fn run_on(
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

    pub fn branches(&self, remote: bool) -> Result<Vec<Branch>> {
        let args: &[&str] = if remote {
            &["branch", "list", "--remote"]
        } else {
            &["branch", "list"]
        };
        Ok(Branch::from_events(&self.read(args)?))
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
        let ev = self.run(&["sync"], c, e)?;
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

    pub fn resolve(
        &self,
        paths: &[String],
        side: Side,
        c: &CancelToken,
        e: OnEvent<'_>,
    ) -> Result<()> {
        let args: &[&str] = match side {
            Side::Mine => &["branch", "merge", "resolve", "mine"],
            Side::Theirs => &["branch", "merge", "resolve", "theirs"],
            Side::AsIs => &["branch", "merge", "resolve"],
        };
        self.run_on(args, paths, c, e).map(drop)
    }

    pub fn abort_merge(&self, c: &CancelToken, e: OnEvent<'_>) -> Result<()> {
        self.run(&["branch", "merge", "abort"], c, e).map(drop)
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
        branch: Option<&str>,
        identity: Option<&str>,
        c: &CancelToken,
        e: OnEvent<'_>,
    ) -> Result<()> {
        let dest = dest.to_string_lossy();
        let mut args = vec!["clone"];
        if let Some(b) = branch {
            args.extend(["--branch", b]);
        }
        if let Some(i) = identity {
            args.extend(["--identity", i]);
        }
        args.extend(["--", url.trim(), &dest]);
        self.run(&args, c, e).map(drop)
    }
}

/// Splits paths so that each command line stays well below the 32 000
/// characters Windows allows.
fn arg_chunks(paths: &[String]) -> Vec<&[String]> {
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

/// A file name in the temp folder, removed when dropped.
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
        let _ = std::fs::remove_file(&self.0);
    }
}

struct Targets;

impl Targets {
    /// One absolute path per line: relative ones would be resolved from the
    /// folder of the targets file.
    fn write(root: &Path, paths: &[String]) -> Result<TempPath> {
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
