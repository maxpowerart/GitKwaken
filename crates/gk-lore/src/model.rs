//! What the UI shows of a Lore repository, built from [`Event`]s.

use crate::event::{Event, flag_of, int_of, str_of};
use gk_status::{Conflict, Kind};
use std::collections::HashMap;
use std::path::PathBuf;

/// A missing revision is written as 64 zeros.
pub fn hash_or_none(h: &str) -> Option<String> {
    (!h.is_empty() && h.bytes().any(|b| b != b'0')).then(|| h.to_string())
}

/// `lore status`: where the working copy is.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StatusInfo {
    pub repository: String,
    pub branch_id: String,
    pub branch: String,
    /// Revision the working copy holds (`None` in a new repository).
    pub revision: Option<String>,
    pub number: i64,
    pub staged: Option<String>,
    pub merged: Option<String>,
    /// Latest local revision of the branch.
    pub local: Option<String>,
    pub local_number: i64,
    pub remote: Option<String>,
    pub remote_number: i64,
    pub local_ahead: bool,
    pub remote_ahead: bool,
    pub remote_available: bool,
    pub remote_authorized: bool,
    pub remote_unauthenticated: bool,
    pub remote_branch_exists: bool,
}

impl StatusInfo {
    pub fn from_events(ev: &[Event]) -> Option<Self> {
        let e = ev.iter().find(|e| e.is("repositoryStatusRevision"))?;
        Some(Self {
            repository: e.str("repository").into(),
            branch_id: e.str("branch").into(),
            branch: e.str("branchName").into(),
            revision: hash_or_none(e.str("revision")),
            number: e.int("revisionNumber"),
            staged: hash_or_none(e.str("revisionStaged")),
            merged: hash_or_none(e.str("revisionMerged")),
            local: hash_or_none(e.str("revisionLocal")),
            local_number: e.int("revisionLocalNumber"),
            remote: hash_or_none(e.str("revisionRemote")),
            remote_number: e.int("revisionRemoteNumber"),
            local_ahead: e.flag("isLocalAhead"),
            remote_ahead: e.flag("isRemoteAhead"),
            remote_available: e.flag("remoteAvailable"),
            remote_authorized: e.flag("remoteAuthorized"),
            remote_unauthenticated: e.flag("remoteUnauthenticated"),
            remote_branch_exists: e.flag("remoteBranchExist"),
        })
    }

    /// A merge waits for its commit. Lore keeps `revisionMerged` after the
    /// merge is committed; only together with a staged state is it pending.
    pub fn merging(&self) -> bool {
        self.merged.is_some() && self.staged.is_some()
    }

    /// The working copy holds a revision the branch does not lead to: it was
    /// committed here, then the branch pointer moved (seen when another
    /// instance over the same shared store was cloned before the push).
    /// Syncing would leave that revision without a branch.
    pub fn working_revision_orphaned(&self) -> bool {
        self.revision.is_some() && self.revision != self.local && self.number >= self.local_number
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Lore's "keep": the file stays, its content changed.
    Modify,
    Add,
    Delete,
    Move,
    Copy,
}

impl Action {
    /// Unknown actions count as a modification.
    pub fn parse(s: &str) -> Self {
        match s {
            "add" => Action::Add,
            "delete" => Action::Delete,
            "move" => Action::Move,
            "copy" => Action::Copy,
            _ => Action::Modify,
        }
    }

    pub fn kind(self) -> Kind {
        match self {
            Action::Modify => Kind::Modified,
            Action::Add => Kind::Added,
            Action::Delete => Kind::Deleted,
            Action::Move => Kind::Renamed,
            Action::Copy => Kind::Copied,
        }
    }
}

/// A changed file in the working copy.
#[derive(Debug, Clone, PartialEq)]
pub struct FileEntry {
    pub path: String,
    /// Old path of a move or copy.
    pub from: Option<String>,
    pub size: u64,
    pub action: Action,
    /// Only for folders without changed files in them (e.g. a deleted empty one).
    pub dir: bool,
    pub staged: bool,
    /// Conflicted by a merge and not resolved yet.
    pub unresolved: bool,
    /// Brought in by the merge in progress.
    pub merged: bool,
}

impl FileEntry {
    pub fn kind(&self) -> Kind {
        if self.unresolved {
            Kind::Conflict(Conflict::BothModified)
        } else if self.action == Action::Add && !self.staged {
            Kind::Untracked
        } else {
            self.action.kind()
        }
    }
}

/// Changed files, each list sorted by path. A file is in exactly one list:
/// Lore stages a path, not its content, so what is committed is the file as
/// it is on disk at commit time.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Files {
    pub staged: Vec<FileEntry>,
    pub unstaged: Vec<FileEntry>,
}

impl Files {
    pub fn from_events(ev: &[Event]) -> Self {
        let mut all: Vec<FileEntry> = ev
            .iter()
            .filter(|e| e.is("repositoryStatusFile") && !e.str("path").is_empty())
            .map(|e| FileEntry {
                path: e.str("path").replace('\\', "/"),
                from: Some(e.str("fromPath"))
                    .filter(|f| !f.is_empty())
                    .map(str::to_string),
                size: e.int("size").max(0) as u64,
                action: Action::parse(e.str("action")),
                dir: e.str("type") == "directory",
                staged: e.flag("flagStaged"),
                unresolved: e.flag("flagConflictUnresolved"),
                merged: e.flag("flagMerged"),
            })
            .collect();
        all.sort_by(|a, b| a.path.cmp(&b.path));
        all.dedup_by(|a, b| a.path == b.path);
        // Every folder on the way to a changed file is reported too.
        let parents: std::collections::HashSet<String> = all
            .iter()
            .filter(|f| !f.dir)
            .flat_map(|f| {
                f.path
                    .match_indices('/')
                    .map(|(i, _)| f.path[..i].to_string())
            })
            .collect();
        // Staging files creates their parents in Lore. Don't offer new empty
        // trees (including folders containing only ignored files) to Stage all.
        // Keep explicit staging, merge work and deletions of tracked folders.
        all.retain(|f| {
            !f.dir
                || (!parents.contains(&f.path)
                    && (f.action != Action::Add || f.staged || f.unresolved || f.merged))
        });
        let (staged, unstaged) = all.into_iter().partition(|f| f.staged && !f.unresolved);
        Self { staged, unstaged }
    }

    pub fn is_clean(&self) -> bool {
        self.staged.is_empty() && self.unstaged.is_empty()
    }

    pub fn len(&self) -> usize {
        self.staged.len() + self.unstaged.len()
    }

    pub fn is_empty(&self) -> bool {
        self.is_clean()
    }

    /// A revert or cherry-pick waits for its commit (or a merge, which
    /// [`StatusInfo::merging`] tells). Lore marks only the files.
    pub fn applying(&self) -> bool {
        self.staged.iter().chain(&self.unstaged).any(|f| f.merged)
    }

    pub fn unresolved(&self) -> usize {
        self.unstaged.iter().filter(|f| f.unresolved).count()
    }
}

/// One revision of a branch's history.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Revision {
    pub hash: String,
    /// Sequential number of the revision on its branch.
    pub number: i64,
    pub parents: Vec<String>,
    pub branch_id: String,
    pub message: String,
    /// Empty when the revision records none (no login and no identity).
    pub author: String,
    /// When Lore recorded it, in milliseconds since the epoch.
    pub time_ms: i64,
    /// What an import from git noted down (custom metadata `git-*`).
    pub git: Option<GitOrigin>,
}

/// The git commit a revision was imported from. Lore cannot set the time of
/// a revision, so imports keep the original facts in its metadata.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct GitOrigin {
    pub commit: String,
    pub author: String,
    pub time_ms: Option<i64>,
}

/// Reads a `git-date`: the importer chooses the format, so this takes seconds
/// or milliseconds since the epoch and everything git itself writes.
fn git_date_ms(v: &serde_json::Value) -> Option<i64> {
    // Seconds stay below this until the year 5138.
    let epoch = |n: i64| {
        if n.abs() < 100_000_000_000 {
            n * 1000
        } else {
            n
        }
    };
    let data = v.get("data")?;
    if let Some(n) = data.as_i64() {
        return Some(epoch(n));
    }
    let s = data.as_str()?.trim();
    // "1614823567" and git's raw "1614823567 +0300".
    if let Some(n) = s.split(' ').next().and_then(|n| n.parse().ok()) {
        return Some(epoch(n));
    }
    let t = s
        .parse::<jiff::Timestamp>()
        .ok()
        .or_else(|| Some(jiff::fmt::rfc2822::parse(s).ok()?.timestamp()))
        .or_else(|| {
            ["%Y-%m-%d %H:%M:%S %z", "%a %b %d %H:%M:%S %Y %z"]
                .iter()
                .find_map(|f| jiff::Timestamp::strptime(f, s).ok())
        })?;
    Some(t.as_millisecond())
}

impl Revision {
    /// The date to show: of the original commit for imported history.
    pub fn date_ms(&self) -> i64 {
        self.git
            .as_ref()
            .and_then(|g| g.time_ms)
            .unwrap_or(self.time_ms)
    }

    pub fn is_merge(&self) -> bool {
        self.parents.len() > 1
    }

    pub fn summary(&self) -> &str {
        self.message
            .trim_start()
            .lines()
            .next()
            .unwrap_or("")
            .trim()
    }

    /// Reads the revisions of `history` and `revision info`: a header event
    /// followed by the revision's `metadata` events.
    pub fn from_events(ev: &[Event]) -> Vec<Revision> {
        let mut out: Vec<Revision> = Vec::new();
        for e in ev {
            match e.tag.as_str() {
                "revisionHistoryEntry" | "revisionInfo" | "fileHistory" => out.push(Revision {
                    hash: e.str("revision").into(),
                    number: e.int("revisionNumber"),
                    parents: e
                        .data
                        .get("parent")
                        .and_then(|p| p.as_array())
                        .map(|a| a.iter().filter_map(|p| hash_or_none(p.as_str()?)).collect())
                        .unwrap_or_default(),
                    ..Default::default()
                }),
                "metadata" => {
                    let (Some(r), Some(v)) = (out.last_mut(), e.data.get("value")) else {
                        continue;
                    };
                    match e.str("key") {
                        "message" => r.message = str_of(v, "data").into(),
                        "branch" => r.branch_id = str_of(v, "data").into(),
                        "timestamp" => r.time_ms = int_of(v, "data"),
                        "created-by" => r.author = str_of(v, "data").into(),
                        "committed-by" if r.author.is_empty() => {
                            r.author = str_of(v, "data").into()
                        }
                        "git-commit" => {
                            r.git.get_or_insert_default().commit = str_of(v, "data").into()
                        }
                        "git-author" => {
                            r.git.get_or_insert_default().author = str_of(v, "data").into()
                        }
                        "git-date" => r.git.get_or_insert_default().time_ms = git_date_ms(v),
                        _ => {}
                    }
                }
                _ => {}
            }
        }
        out
    }
}

/// A file changed by a revision, relative to its first parent.
#[derive(Debug, Clone, PartialEq)]
pub struct RevisionFile {
    pub path: String,
    pub from: Option<String>,
    pub size: u64,
    pub action: Action,
}

impl RevisionFile {
    pub(crate) fn from_event(e: &Event) -> Self {
        Self {
            path: e.str("path").replace('\\', "/"),
            from: Some(e.str("fromPath"))
                .filter(|f| !f.is_empty())
                .map(|f| f.replace('\\', "/")),
            size: e.int("size").max(0) as u64,
            action: Action::parse(e.str("action")),
        }
    }

    pub fn kind(&self) -> Kind {
        self.action.kind()
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct RevisionDetails {
    pub revision: Revision,
    pub files: Vec<RevisionFile>,
}

impl RevisionDetails {
    pub fn from_events(ev: &[Event]) -> Option<Self> {
        let revision = Revision::from_events(ev).into_iter().next()?;
        let mut files: Vec<RevisionFile> = ev
            .iter()
            .filter(|e| e.is("revisionInfoDelta") && e.flag("flagFile"))
            .map(RevisionFile::from_event)
            .collect();
        files.sort_by(|a, b| a.path.cmp(&b.path));
        Some(Self { revision, files })
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Branch {
    pub id: String,
    pub name: String,
    pub latest: Option<String>,
    pub creator: String,
    pub current: bool,
}

impl Branch {
    /// `branch list [--remote]`, sorted by name.
    pub fn from_events(ev: &[Event]) -> Vec<Branch> {
        let mut v: Vec<Branch> = ev
            .iter()
            .filter(|e| e.is("branchListEntry") && !e.flag("archived"))
            .map(|e| Branch {
                id: e.str("id").into(),
                name: e.str("name").into(),
                latest: hash_or_none(e.str("latest")),
                creator: e.str("creator").into(),
                current: e.flag("isCurrent"),
            })
            .collect();
        v.sort_by_cached_key(|b| b.name.to_lowercase());
        v
    }
}

/// A file lock. Advisory: Lore does not stop anybody else from committing
/// and pushing the file.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Lock {
    pub path: String,
    pub branch_id: String,
    /// User id; `None` when the server cannot tell (it runs without login).
    pub owner: Option<String>,
    pub locked_ms: i64,
}

impl Lock {
    pub fn from_events(ev: &[Event]) -> Vec<Lock> {
        let mut v: Vec<Lock> = ev
            .iter()
            .filter(|e| e.is("lockFileQuery"))
            .map(|e| Lock {
                path: e.str("path").replace('\\', "/"),
                branch_id: e.str("branch").into(),
                owner: Some(e.str("owner"))
                    .filter(|o| !o.is_empty() && *o != "<unknown>")
                    .map(str::to_string),
                locked_ms: e.int("lockedAt"),
            })
            .collect();
        v.sort_by(|a, b| a.path.cmp(&b.path));
        v
    }

    /// The lock covers `path`: the file itself or a folder above it.
    pub fn covers(&self, path: &str) -> bool {
        path.strip_prefix(self.path.as_str())
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    }
}

/// An entry of a folder in a revision.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TreeNode {
    /// From the top of the repository.
    pub path: String,
    pub dir: bool,
    /// Of a folder: of everything in it.
    pub size: u64,
}

impl TreeNode {
    /// What `repository dump` lists directly below `parent`.
    pub fn from_events(ev: &[Event], parent: &str) -> Vec<TreeNode> {
        let mut v: Vec<TreeNode> = ev
            .iter()
            .filter(|e| e.is("repositoryStateDumpNode"))
            .map(|e| TreeNode {
                path: e.str("name").trim_end_matches('/').into(),
                dir: e.str("name").ends_with('/'),
                size: e.int("size").max(0) as u64,
            })
            .filter(|n| match n.path.rsplit_once('/') {
                Some((p, _)) => p == parent,
                None => parent.is_empty(),
            })
            .collect();
        v.sort_by_cached_key(|n| (!n.dir, n.path.to_lowercase()));
        v
    }
}

/// A working copy known to a store: Lore's instance, a workspace in the UI.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Instance {
    pub path: PathBuf,
    pub branch: String,
    pub revision: Option<String>,
    /// Its folder is gone, or holds something else now.
    pub stale: bool,
}

impl Instance {
    pub fn from_events(ev: &[Event]) -> Vec<Instance> {
        ev.iter()
            .filter(|e| e.is("repositoryInstance"))
            .map(|e| Instance {
                path: e.str("path").into(),
                branch: e.str("branchName").into(),
                revision: hash_or_none(e.str("revision")),
                stale: e.flag("stale"),
            })
            .collect()
    }
}

/// What a new workspace costs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CopyPlan {
    /// The files share their data blocks with the source.
    pub shares: bool,
    pub filesystem: String,
    /// What a full copy writes. This and the next two are 0 when it shares.
    pub size: u64,
    pub files: u64,
    /// Free space on the target volume.
    pub available: u64,
    /// Why nothing can be shared.
    pub reason: String,
}

impl CopyPlan {
    pub fn from_events(ev: &[Event]) -> Option<Self> {
        let e = ev.iter().find(|e| e.is("repositoryInstanceCloneBegin"))?;
        let size = |k: &str| e.int(k).max(0) as u64;
        Some(Self {
            shares: e.str("method") == "sharesBlocks",
            filesystem: e.str("filesystem").into(),
            size: size("size"),
            files: size("fileCount"),
            available: size("availableSize"),
            reason: e.str("reason").into(),
        })
    }
}

/// Something that happened on the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Notice {
    /// The server reports from now on.
    Listening,
    /// Revisions or branches came or went.
    Branches,
    Locks,
}

impl Notice {
    pub fn from_event(e: &Event) -> Option<Self> {
        Some(match e.tag.as_str() {
            "notificationSubscribed" => Notice::Listening,
            "notificationBranchPushed"
            | "notificationBranchCreated"
            | "notificationBranchDeleted" => Notice::Branches,
            "notificationResourceLocked" | "notificationResourceUnlocked" => Notice::Locks,
            _ => return None,
        })
    }
}

/// The default shared store of `server` in the output of `shared-store info`.
pub fn shared_store(ev: &[Event], server: &str) -> Option<PathBuf> {
    let host = |u: &str| {
        u.rsplit("://")
            .next()
            .unwrap_or(u)
            .trim_end_matches('/')
            .to_string()
    };
    let e = ev.iter().find(|e| e.is("sharedStoreInfo"))?;
    let list = |k: &str| {
        e.data
            .get(k)
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default()
    };
    let urls = list("remoteUrls");
    let i = urls
        .iter()
        .position(|u| u.as_str().is_some_and(|u| host(u) == host(server)))?;
    Some(list("paths").get(i)?.as_str()?.replace('\\', "/").into())
}

/// Display names of user ids (`authUserInfo` events).
pub fn user_names(ev: &[Event]) -> HashMap<String, String> {
    ev.iter()
        .filter(|e| e.is("authUserInfo") && !e.str("name").is_empty())
        .map(|e| (e.str("id").to_string(), e.str("name").to_string()))
        .collect()
}

/// Patch text of `path` in the output of `lore diff`; `None` when lore
/// reports no difference.
pub fn patch_of<'a>(ev: &'a [Event], path: &str) -> Option<&'a str> {
    let mut diffs = ev.iter().filter(|e| e.is("fileDiff"));
    let first = diffs.next()?;
    if first.str("path").replace('\\', "/") == path {
        return Some(first.str("patch"));
    }
    diffs
        .find(|e| e.str("path").replace('\\', "/") == path)
        .map(|e| e.str("patch"))
}

/// Conflicts left by `branch merge` or `sync`.
pub fn conflicts(ev: &[Event]) -> Vec<String> {
    ev.iter()
        .filter(|e| e.is("branchMergeConflictFile"))
        .map(|e| e.str("path").to_string())
        .collect()
}

/// The merge needs the user (`branchMergeStartEnd`).
pub fn has_conflicts(ev: &[Event]) -> bool {
    ev.iter()
        .any(|e| e.is("branchMergeStartEnd") && flag_of(&e.data, "hasConflicts"))
        || !conflicts(ev).is_empty()
}

#[cfg(test)]
mod tests;
