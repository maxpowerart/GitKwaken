//! Work with single revisions: the history and the origin of the lines of a
//! file, the difference of two revisions, taking a change back or over,
//! restoring, rewording and the binary search for a change.
//!
//! What Lore 0.16.0 does without a question is checked here first:
//! - `revision amend` rewords whatever revision the working copy is on, also
//!   one that is on the server, and drops the newer ones from the branch;
//! - `revision revert` and `cherry-pick` on an older revision stage the
//!   change and only then fail to commit it;
//! - syncing to a revision made on another branch moves to that branch, and
//!   `restore` would then commit there;
//! - `restore` puts its revision on the server at once, and fails with
//!   "Branch behind latest revision" unless both sides are equal.

use crate::client::{Lore, LoreError, Side};
use crate::event::Event;
use crate::model::{Action, Branch, Files, Revision, RevisionDetails, RevisionFile, StatusInfo};
use anyhow::{Result, anyhow, ensure};
use gk_cli::CancelToken;
use std::path::{Path, PathBuf};

type OnEvent<'a> = &'a mut (dyn FnMut(&Event) + Send);

/// A revision that changed a file.
#[derive(Debug, Clone, PartialEq)]
pub struct FileRevision {
    pub revision: Revision,
    /// The file as this revision names it.
    pub file: RevisionFile,
}

impl FileRevision {
    /// `file history`: like `history`, with the file in each header.
    pub fn from_events(ev: &[Event]) -> Vec<FileRevision> {
        let files = ev
            .iter()
            .filter(|e| e.is("fileHistory"))
            .map(RevisionFile::from_event);
        Revision::from_events(ev)
            .into_iter()
            .zip(files)
            .map(|(revision, file)| FileRevision { revision, file })
            .collect()
    }

    /// The version of the file before this revision: revision and path.
    pub fn before(&self) -> Option<(&str, &str)> {
        if self.file.action == Action::Add {
            return None;
        }
        let path = self.file.from.as_ref().unwrap_or(&self.file.path);
        Some((self.revision.parents.first()?, path))
    }
}

/// Who a run of lines is from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Origin {
    Revision(String),
    /// Changed in the working copy.
    Uncommitted,
    /// Lore did not find out.
    Unknown,
}

/// Consecutive lines with one origin, counted from 1.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineRun {
    pub first: u32,
    pub last: u32,
    pub origin: Origin,
}

impl LineRun {
    /// `file audit`, in the order of the file.
    pub fn from_events(ev: &[Event]) -> Vec<LineRun> {
        let line = |e: &Event, k: &str| u32::try_from(e.int(k)).unwrap_or(0);
        let mut v: Vec<LineRun> = ev
            .iter()
            .filter(|e| e.is("fileAudit"))
            .map(|e| LineRun {
                first: line(e, "lineFirst"),
                last: line(e, "lineLast"),
                origin: match e.str("outcome") {
                    "attributed" => Origin::Revision(e.str("revision").into()),
                    "uncommitted" => Origin::Uncommitted,
                    _ => Origin::Unknown,
                },
            })
            .filter(|r| r.first > 0 && r.last >= r.first)
            .collect();
        v.sort_by_key(|r| r.first);
        v
    }
}

/// Files that differ between two revisions (`revision diff`). Lore does not
/// tell their sizes.
pub fn changed_files(ev: &[Event]) -> Vec<RevisionFile> {
    let mut v: Vec<RevisionFile> = ev
        .iter()
        .filter(|e| e.is("revisionDiffFile") && (e.flag("oldIsFile") || e.flag("newIsFile")))
        .map(RevisionFile::from_event)
        .collect();
    v.sort_by(|a, b| a.path.cmp(&b.path));
    v
}

/// Taking the change of a revision back, or over from another branch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Apply {
    Revert,
    CherryPick,
}

impl Apply {
    fn command(self) -> &'static str {
        match self {
            Apply::Revert => "revert",
            Apply::CherryPick => "cherry-pick",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Apply::Revert => "Revert",
            Apply::CherryPick => "Cherry-pick",
        }
    }
}

/// A revert or cherry-pick needs the user.
fn left_conflicts(ev: &[Event]) -> bool {
    ev.iter().any(|e| {
        matches!(
            e.tag.as_str(),
            "revertConflictFile" | "cherryPickConflictFile"
        ) || matches!(e.tag.as_str(), "revertStartEnd" | "cherryPickStartEnd")
            && e.flag("hasConflicts")
    })
}

/// The revision to try next, which the working copy now holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BisectStep {
    pub hash: String,
    pub number: i64,
    /// Nothing is left to try: this one brought the change.
    pub found: bool,
}

impl BisectStep {
    pub fn from_events(ev: &[Event]) -> Option<Self> {
        let b = ev.iter().rev().find(|e| e.is("revisionBisect"))?;
        let t = ev.iter().rev().find(|e| e.is("revisionSyncTarget"))?;
        Some(Self {
            hash: t.str("targetRevision").into(),
            number: b.int("targetRevisionNumber"),
            found: b.flag("done"),
        })
    }
}

/// Deleted files whose folder is gone as well. In copies cloned with
/// `--bare` or `--root-file` that is what was never on disk, and committing
/// after a merge, revert or cherry-pick can then delete those folders for
/// everybody.
pub fn in_missing_folders(root: &Path, files: &Files) -> Vec<String> {
    let mut known: Option<(PathBuf, bool)> = None;
    files
        .unstaged
        .iter()
        .chain(&files.staged)
        .filter(|f| f.action == Action::Delete)
        .filter(|f| {
            let path = root.join(&f.path);
            let folder = if f.dir {
                path
            } else {
                path.parent().unwrap_or(root).to_path_buf()
            };
            match &known {
                Some((k, gone)) if *k == folder => *gone,
                _ => {
                    let gone = !folder.is_dir();
                    known = Some((folder, gone));
                    gone
                }
            }
        })
        .map(|f| f.path.clone())
        .collect()
}

/// What to say when [`in_missing_folders`] finds something.
pub const MISSING_FOLDERS: &str = "Whole folders of this revision are missing on disk. In a copy \
     that lore cloned with --bare or --root-file, committing this could delete them for everybody. \
     Use a full clone, or one with chosen folders. If you deleted them yourself, commit that first.";

impl Lore {
    fn ask(&self, args: &[&str]) -> Result<Vec<Event>> {
        self.run(args, &CancelToken::new(), &mut |_| {})
    }

    /// About `limit` newest revisions that changed `path`, across moves; as
    /// seen from `revision`, or from the one the working copy is on.
    pub fn file_history(
        &self,
        path: &str,
        revision: Option<&str>,
        limit: usize,
        c: &CancelToken,
    ) -> Result<Vec<FileRevision>> {
        let n = limit.to_string();
        let mut args = vec!["file", "history"];
        if let Some(r) = revision {
            args.extend(["--revision", r]);
        }
        args.extend(["--", path, &n]);
        Ok(FileRevision::from_events(&self.run(
            &args,
            c,
            &mut |_| {},
        )?))
    }

    /// Where the lines of `path` are from: of the file on disk, or as it was
    /// in `revision`.
    pub fn line_origins(
        &self,
        path: &str,
        revision: Option<&str>,
        c: &CancelToken,
    ) -> Result<Vec<LineRun>> {
        let mut args = vec!["file", "audit", "--max-revisions", "0"];
        if let Some(r) = revision {
            args.extend(["--revision", r]);
        }
        args.extend(["--", path]);
        Ok(LineRun::from_events(&self.run(&args, c, &mut |_| {})?))
    }

    /// A revision without its files.
    pub fn revision(&self, hash: &str) -> Result<Revision> {
        RevisionDetails::from_events(&self.ask(&["revision", "info", hash])?)
            .map(|d| d.revision)
            .ok_or_else(|| anyhow!("lore does not know revision {hash}"))
    }

    /// What changed from revision `a` to revision `b`.
    pub fn compare(&self, a: &str, b: &str) -> Result<Vec<RevisionFile>> {
        let ev = self.ask(&["revision", "diff", "--target", b, "--", a])?;
        Ok(changed_files(&ev))
    }

    /// The state for an operation that adds to the branch or rewords it.
    fn on_newest(&self, scan: bool) -> Result<(StatusInfo, Files)> {
        let (info, files) = self.status(scan)?;
        ensure!(
            info.revision.is_some() && info.revision == info.local,
            "The working copy is not on the newest revision of {}. Go to the newest one first.",
            info.branch
        );
        ensure!(
            !info.merging() && !files.applying(),
            "Another merge, revert or cherry-pick is not finished. Commit or abort it first."
        );
        Ok((info, files))
    }

    fn nothing_staged(files: &Files) -> Result<()> {
        ensure!(
            files.staged.is_empty(),
            "Files are staged. Commit or unstage them first."
        );
        Ok(())
    }

    /// The state for an operation that commits what Lore puts together. The
    /// scan costs time, but missing folders must not be committed.
    fn ready_to_commit(&self) -> Result<StatusInfo> {
        let (info, files) = self.on_newest(true)?;
        Self::nothing_staged(&files)?;
        ensure!(
            in_missing_folders(self.cwd(), &files).is_empty(),
            MISSING_FOLDERS
        );
        Ok(info)
    }

    fn server_status(&self, why: &str) -> Result<StatusInfo> {
        let s = self.remote_status()?;
        ensure!(
            s.remote_available && s.remote_authorized,
            "The Lore server does not answer. {why}"
        );
        Ok(s)
    }

    /// Takes the change of `revision` back or over, and commits it when
    /// nothing conflicts. Returns whether conflicts are left to resolve.
    pub fn apply(
        &self,
        what: Apply,
        revision: &str,
        message: &str,
        c: &CancelToken,
        e: OnEvent<'_>,
    ) -> Result<bool> {
        self.ready_to_commit()?;
        // Without a message Lore commits an empty one.
        let m = format!("--message={message}");
        let ev = self.run(&["revision", what.command(), &m, "--", revision], c, e)?;
        Ok(left_conflicts(&ev))
    }

    /// Runs a command of the merge, revert or cherry-pick in progress. The
    /// status does not tell which one it is, and Lore refuses the wrong one
    /// without changing anything.
    fn in_progress(
        &self,
        f: &mut dyn FnMut(&[&'static str]) -> Result<Vec<Event>>,
    ) -> Result<Vec<Event>> {
        let kinds: [[&'static str; 2]; 3] = [
            ["branch", "merge"],
            ["revision", Apply::Revert.command()],
            ["revision", Apply::CherryPick.command()],
        ];
        let mut last = None;
        for k in kinds {
            match f(&k) {
                Err(e)
                    if e.downcast_ref::<LoreError>()
                        .is_some_and(|e| e.message.contains("Invalid merge type")) =>
                {
                    last = Some(e);
                }
                r => return r,
            }
        }
        Err(last.expect("every kind was refused"))
    }

    pub fn resolve(
        &self,
        paths: &[String],
        side: Side,
        c: &CancelToken,
        e: OnEvent<'_>,
    ) -> Result<()> {
        let how: &[&str] = match side {
            Side::Mine => &["resolve", "mine"],
            Side::Theirs => &["resolve", "theirs"],
            Side::AsIs => &["resolve"],
        };
        self.in_progress(&mut |k| self.run_on(&[k, how].concat(), paths, c, e))
            .map(drop)
    }

    /// Goes back to the state before the merge, revert or cherry-pick.
    pub fn abort_merge(&self, c: &CancelToken, e: OnEvent<'_>) -> Result<()> {
        self.in_progress(&mut |k| self.run(&[k, &["abort"]].concat(), c, e))
            .map(drop)
    }

    /// Puts the working copy on `revision`, which stays on its branch.
    /// Returns the id of the branch it is on now.
    fn go_to(&self, revision: &str, c: &CancelToken, e: OnEvent<'_>) -> Result<String> {
        self.run(&["revision", "sync", "--", revision], c, e)?;
        Ok(self.status(false)?.0.branch_id)
    }

    /// Puts the working copy on the newest local revision of `branch`,
    /// `hash`. With only the hash Lore would choose the branch the revision
    /// was made on.
    pub fn go_to_newest(
        &self,
        branch: &str,
        hash: &str,
        c: &CancelToken,
        e: OnEvent<'_>,
    ) -> Result<()> {
        self.go_to(&format!("{branch}@{hash}"), c, e)?;
        let info = self.status(false)?.0;
        ensure!(
            info.branch == branch && info.revision.as_deref() == Some(hash),
            "Lore went to {} #{} instead of the newest revision of {branch}. \
             Switch to {branch} in the sidebar.",
            info.branch,
            info.number
        );
        Ok(())
    }

    /// Commits the content of the older `revision` as the newest one, here and
    /// on the server. The revisions in between stay in the history.
    pub fn restore(
        &self,
        revision: &str,
        message: &str,
        c: &CancelToken,
        e: OnEvent<'_>,
    ) -> Result<()> {
        let info = self.ready_to_commit()?;
        let head = info.revision.clone().unwrap_or_default();
        ensure!(head != revision, "This is the newest revision already.");
        let server = self.server_status("Lore restores a revision there as well.")?;
        ensure!(
            server.remote.as_deref() == Some(&head),
            "Lore restores a revision here and on the server at once, so {} must be the \
             same on both sides. Sync and push first.",
            info.branch
        );
        // Lore restores the revision the working copy is on.
        let r = self.go_to(revision, c, e).and_then(|branch| {
            ensure!(
                branch == info.branch_id,
                "This revision was made on another branch. Lore can restore only \
                 revisions made on {}.",
                info.branch
            );
            self.run(&["revision", "restore", "--", message], c, e)
        });
        let Err(err) = r else { return Ok(()) };
        // Not cancelled together with the rest.
        if self.status(false)?.0.revision.as_deref() != Some(&head)
            && let Err(back) = self.go_to_newest(&info.branch, &head, &CancelToken::new(), e)
        {
            return Err(err.context(format!(
                "restoring failed, and so did going back to #{}: {back:#}",
                info.number
            )));
        }
        Err(err)
    }

    /// Changes the message of the newest revision, which must not be on the
    /// server: the reworded one is another revision.
    pub fn amend(&self, message: &str, c: &CancelToken, e: OnEvent<'_>) -> Result<()> {
        let (info, _) = self.on_newest(false)?;
        let head = info.revision.clone().unwrap_or_default();
        let server = self.server_status("Only it can tell whether this revision is pushed.")?;
        let pushed = server.remote_branch_exists && !server.local_ahead
            || self.revision(&head)?.branch_id != info.branch_id
            || self.ends_a_server_branch(&head)?;
        ensure!(!pushed, "This revision is on the server already.");
        self.run(&["revision", "amend", "--", message], c, e)
            .map(drop)
    }

    /// Whether a branch on the server ends at `revision`. The server may
    /// answer with a list from before the last push (see
    /// [`crate::client::LIST_SHARED`]), so the branches that end there in this
    /// copy, which is where a push would have come from, are asked for one by
    /// one.
    fn ends_a_server_branch(&self, revision: &str) -> Result<bool> {
        let ends = |b: &Branch| b.latest.as_deref() == Some(revision);
        if self.branches(true)?.iter().any(ends) {
            return Ok(true);
        }
        for b in self.branches(false)?.iter().filter(|b| ends(b)) {
            if self.server_latest(&b.name)?.as_deref() == Some(revision) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Goes to the revision in the middle between `good`, which does not have
    /// a change, and `bad`, which has it.
    pub fn bisect(
        &self,
        good: &str,
        bad: &str,
        c: &CancelToken,
        e: OnEvent<'_>,
    ) -> Result<BisectStep> {
        Self::nothing_staged(&self.status(false)?.1)?;
        let ev = self.run(&["revision", "bisect", "--start", good, "--end", bad], c, e)?;
        BisectStep::from_events(&ev)
            .ok_or_else(|| anyhow!("lore did not tell which revision to try"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::parse_events;
    use crate::model::FileEntry;

    fn load(name: &str) -> Vec<Event> {
        let p = Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("tests/fixtures/{name}.jsonl"));
        parse_events(&std::fs::read_to_string(p).unwrap())
    }

    #[test]
    fn file_history_follows_a_move() {
        let v = FileRevision::from_events(&load("file-history"));
        let brief: Vec<_> = v
            .iter()
            .map(|r| (r.revision.number, r.file.path.as_str(), r.file.action))
            .collect();
        assert_eq!(
            brief,
            [
                (4, "new.txt", Action::Modify),
                (3, "new.txt", Action::Move),
                (1, "old.txt", Action::Add)
            ]
        );
        assert_eq!(v[0].revision.message, "Four\n\nbody");
        assert_eq!(v[0].revision.author, "Ann <ann@example.com>");
        let parent = |i: usize| v[i].revision.parents[0].as_str();
        assert_eq!(v[0].before(), Some((parent(0), "new.txt")));
        assert_eq!(v[1].before(), Some((parent(1), "old.txt")));
        assert_eq!(v[2].before(), None);
        assert!(FileRevision::from_events(&load("history-empty")).is_empty());
    }

    #[test]
    fn line_origins() {
        let v = LineRun::from_events(&load("file-audit"));
        let lines: Vec<_> = v.iter().map(|r| (r.first, r.last)).collect();
        assert_eq!(lines, [(1, 1), (2, 2), (3, 4), (5, 5), (6, 6)]);
        assert_eq!(v[0].origin, v[2].origin);
        assert!(matches!(&v[1].origin, Origin::Revision(h) if h.len() == 64));
        assert_eq!(v[4].origin, Origin::Uncommitted);
        let v = LineRun::from_events(&load("file-audit-limited"));
        assert_eq!(v[0].origin, Origin::Unknown);
    }

    #[test]
    fn two_revisions() {
        let v = changed_files(&load("revision-diff"));
        assert_eq!(v.len(), 2);
        assert_eq!(
            (v[0].path.as_str(), v[0].action),
            ("d/f.txt", Action::Modify)
        );
        assert_eq!(
            (v[1].action, v[1].from.as_deref()),
            (Action::Move, Some("old.txt"))
        );
    }

    #[test]
    fn conflicts_of_a_revert_or_cherry_pick() {
        assert!(left_conflicts(&load("revert-conflict")));
        assert!(!left_conflicts(&load("revert")));
        assert!(left_conflicts(&load("cherry-pick-conflict")));
        assert!(!left_conflicts(&load("cherry-pick")));
        let ev = load("status-revert");
        let (info, files) = (
            StatusInfo::from_events(&ev).unwrap(),
            Files::from_events(&ev),
        );
        assert!(!info.merging(), "Lore tells it only by the files");
        assert!(files.applying());
        assert_eq!(files.unresolved(), 1);
    }

    #[test]
    fn bisect_steps() {
        let s = BisectStep::from_events(&load("bisect")).unwrap();
        assert_eq!((s.number, s.found, s.hash.len()), (3, false, 64));
        let s = BisectStep::from_events(&load("bisect-done")).unwrap();
        assert_eq!((s.number, s.found), (4, true));
        assert_eq!(BisectStep::from_events(&load("revert")), None);
    }

    #[test]
    fn missing_folders() {
        let root = std::env::temp_dir().join(format!("gk-lore-missing-{}", std::process::id()));
        std::fs::create_dir_all(root.join("here")).unwrap();
        let gone = |p: &str, action| FileEntry {
            path: p.into(),
            from: None,
            size: 0,
            action,
            dir: false,
            staged: false,
            unresolved: false,
            merged: false,
        };
        let files = Files {
            staged: Vec::new(),
            unstaged: vec![
                gone("away/a", Action::Delete),
                gone("away/b", Action::Delete),
                gone("here/c", Action::Delete),
                gone("here/d", Action::Modify),
                gone("top", Action::Delete),
            ],
        };
        let v = in_missing_folders(&root, &files);
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(v, ["away/a", "away/b"]);
    }
}
