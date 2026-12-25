//! Comparing, protecting, archiving and moving back branches.

use crate::client::{Lore, OnEvent};
use crate::event::{Event, str_of};
use crate::model::{Action, Branch, Revision, hash_or_none};
use crate::session::LoreTarget;
use anyhow::{Context as _, Result};
use gk_cli::CancelToken;
use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// How a merge would treat a file of a [`BranchDiff`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeOutcome {
    /// Only the source changed it.
    Clean,
    /// Both changed it, in different places.
    Automatic,
    /// The user would have to decide.
    Conflict,
}

/// A file the source branch changed.
#[derive(Debug, Clone, PartialEq)]
pub struct BranchFile {
    pub path: String,
    /// Old path of a moved file.
    pub from: Option<String>,
    pub action: Action,
    pub merge: MergeOutcome,
}

/// What a branch has changed since it and another one parted, without what
/// the other one has as well.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct BranchDiff {
    pub source: String,
    /// Newest revision of the source.
    pub revision: String,
    pub target: String,
    pub target_revision: String,
    /// Where they parted.
    pub base: Option<String>,
    /// Sorted by path.
    pub files: Vec<BranchFile>,
}

impl BranchDiff {
    pub fn from_events(ev: &[Event]) -> Option<Self> {
        let b = ev.iter().find(|e| e.is("branchDiffBegin"))?;
        let mut files: Vec<BranchFile> = ev
            .iter()
            .filter_map(|e| match e.tag.as_str() {
                "branchDiffChange" => Some((e.data.get("change")?, false)),
                "branchDiffConflict" => Some((e.data.get("sourceChange")?, true)),
                _ => None,
            })
            .map(|(c, conflict)| BranchFile {
                path: str_of(c, "path").replace('\\', "/"),
                from: Some(str_of(c, "fromPath").replace('\\', "/")).filter(|f| !f.is_empty()),
                action: Action::parse(str_of(c, "action")),
                merge: if conflict {
                    MergeOutcome::Conflict
                } else if crate::event::flag_of(c, "automerged") {
                    MergeOutcome::Automatic
                } else {
                    MergeOutcome::Clean
                },
            })
            .collect();
        files.sort_by(|a, b| a.path.cmp(&b.path));
        Some(Self {
            source: b.str("sourceBranchName").into(),
            revision: b.str("sourceRevision").into(),
            target: b.str("targetBranchName").into(),
            target_revision: b.str("targetRevision").into(),
            base: hash_or_none(b.str("baseRevision")),
            files,
        })
    }

    /// What the source did to `f`, for [`crate::LoreSession::diff`].
    pub fn diff_of(&self, f: &BranchFile) -> LoreTarget {
        LoreTarget::Revision {
            path: f.path.clone(),
            from: f.from.clone(),
            old: self.base.clone(),
            new: self.revision.clone(),
            deleted: f.action == Action::Delete,
        }
    }

    pub fn conflicts(&self) -> usize {
        self.files
            .iter()
            .filter(|f| f.merge == MergeOutcome::Conflict)
            .count()
    }
}

/// Revisions a branch would no longer lead to, newest first.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LeftBehind {
    pub revisions: Vec<Revision>,
    /// Those of them the server has; `None` when it could not be asked.
    pub on_server: Option<HashSet<String>>,
}

impl LeftBehind {
    /// How many exist only here, as far as that is known.
    pub fn only_here(&self) -> Option<usize> {
        let s = self.on_server.as_ref()?;
        Some(
            self.revisions
                .iter()
                .filter(|r| !s.contains(&r.hash))
                .count(),
        )
    }
}

/// The value of `branch metadata get protect`.
pub fn protected(ev: &[Event]) -> bool {
    ev.iter()
        .filter(|e| e.is("metadata") && e.str("key") == "protect")
        .any(|e| {
            e.data
                .get("value")
                .is_some_and(|v| crate::event::flag_of(v, "data"))
        })
}

/// Longest history looked through for the target of a reset.
const FAR: usize = 20_000;

impl Lore {
    /// What `source` has changed and `target` does not have.
    pub fn compare_branches(&self, source: &str, target: &str) -> Result<BranchDiff> {
        let s = format!("--source={source}");
        let ev = self.read(&["branch", "diff", "--auto-resolve", &s, "--", target])?;
        BranchDiff::from_events(&ev).context("lore branch diff returned nothing GitKwaken knows")
    }

    /// Hides a branch here and, when it is there, on the server. Returns
    /// whether the server was part of it. Lore cannot undo it.
    pub fn archive_branch(&self, name: &str, c: &CancelToken, e: OnEvent<'_>) -> Result<bool> {
        let ev = self.run(&["branch", "archive", "--", name], c, e)?;
        Ok(ev.iter().any(|e| e.is("branchArchive") && e.flag("remote")))
    }

    /// Makes the server refuse pushes to a branch, or accept them again.
    pub fn protect_branch(
        &self,
        name: &str,
        on: bool,
        c: &CancelToken,
        e: OnEvent<'_>,
    ) -> Result<()> {
        let what = if on { "protect" } else { "unprotect" };
        self.run(&["branch", what, "--", name], c, e).map(drop)
    }

    /// Whether the server protects a branch.
    pub fn is_protected(&self, name: &str) -> Result<bool> {
        let b = format!("--branch={name}");
        let ev = self.read(&["--remote", "branch", "metadata", "get", &b, "protect"])?;
        Ok(protected(&ev))
    }

    /// Lets the local branch end at `revision`. The current branch takes the
    /// working copy along; Lore refuses when that would overwrite changes.
    pub fn reset_branch(
        &self,
        name: &str,
        revision: &str,
        c: &CancelToken,
        e: OnEvent<'_>,
    ) -> Result<()> {
        let b = format!("--branch={name}");
        self.run(&["branch", "reset", &b, "--", revision], c, e)
            .map(drop)
    }

    /// The local revisions of `branch` after `target`, and which of them the
    /// server has.
    pub fn left_behind(&self, branch: &str, target: &str) -> Result<LeftBehind> {
        let mut limit = 200;
        let revisions = loop {
            let mut h = self.history(Some(branch), false, limit)?;
            if let Some(i) = h.iter().position(|r| r.hash == target) {
                h.truncate(i);
                break h;
            }
            anyhow::ensure!(
                h.len() >= limit && limit < FAR,
                "The local branch {branch} does not contain this revision."
            );
            limit *= 10;
        };
        // The server's branch may have gone on: look as far back as needed.
        let on_server = self
            .history(Some(branch), true, revisions.len() + 200)
            .ok()
            .map(|h| h.into_iter().map(|r| r.hash).collect());
        Ok(LeftBehind {
            revisions,
            on_server,
        })
    }
}

/// Which branches the server protects. Lore tells it for one branch per
/// command, so all of them are asked only now and then.
#[derive(Default)]
pub(crate) struct Protection {
    known: HashMap<String, bool>,
    all: Option<Instant>,
}

/// Pause between two looks at every branch.
const LOOK_AGAIN: Duration = Duration::from_secs(300);

/// Commands at the same time.
const ASKING: usize = 4;

impl Protection {
    /// The branches to ask about now: the current one, new ones, and all of
    /// them after a while or when `changed`.
    fn due(&self, all: &[Branch], current: &str, changed: bool, now: Instant) -> Vec<String> {
        let everything = changed || self.all.is_none_or(|t| now - t >= LOOK_AGAIN);
        all.iter()
            .filter(|b| everything || b.name == current || !self.known.contains_key(&b.name))
            .map(|b| b.name.clone())
            .collect()
    }

    /// Names of the protected ones among `all`. What cannot be read now
    /// keeps its last value.
    pub fn read(
        &mut self,
        lore: &Lore,
        all: &[Branch],
        current: &str,
        changed: bool,
    ) -> HashSet<String> {
        let now = Instant::now();
        let due = self.due(all, current, changed, now);
        if due.len() == all.len() {
            self.all = Some(now);
        }
        let next = AtomicUsize::new(0);
        let found = Mutex::new(Vec::new());
        std::thread::scope(|s| {
            for _ in 0..ASKING.min(due.len()) {
                s.spawn(|| {
                    while let Some(n) = due.get(next.fetch_add(1, Ordering::Relaxed)) {
                        if let Ok(p) = lore.is_protected(n) {
                            found
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .push((n.clone(), p));
                        }
                    }
                });
            }
        });
        self.known
            .extend(found.into_inner().unwrap_or_else(|e| e.into_inner()));
        self.known.retain(|n, _| all.iter().any(|b| b.name == *n));
        self.known
            .iter()
            .filter(|(_, p)| **p)
            .map(|(n, _)| n.clone())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::parse_events;

    fn load(name: &str) -> Vec<Event> {
        let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(format!("tests/fixtures/{name}.jsonl"));
        parse_events(&std::fs::read_to_string(p).unwrap())
    }

    #[test]
    fn recorded_comparison() {
        let d = BranchDiff::from_events(&load("branch-diff")).unwrap();
        assert_eq!((&*d.source, &*d.target), ("feature/trees", "main"));
        assert_eq!((d.revision.len(), d.target_revision.len()), (64, 64));
        assert!(d.base.is_some());
        use MergeOutcome::*;
        let files: Vec<_> = d
            .files
            .iter()
            .map(|f| (&*f.path, f.from.as_deref(), f.action, f.merge))
            .collect();
        assert_eq!(
            files,
            [
                ("added.txt", None, Action::Add, Clean),
                ("docs/guide.md", None, Action::Modify, Conflict),
                ("docs/list.txt", None, Action::Modify, Automatic),
                ("gone.txt", None, Action::Delete, Clean),
                ("maps/new.txt", Some("old.txt"), Action::Move, Clean),
            ]
        );
        assert_eq!(d.conflicts(), 1);
        let LoreTarget::Revision {
            old, new, deleted, ..
        } = d.diff_of(&d.files[3])
        else {
            panic!("not of a revision");
        };
        assert_eq!((old, new, deleted), (d.base.clone(), d.revision, true));
        assert_eq!(BranchDiff::from_events(&load("push")), None);
    }

    #[test]
    fn recorded_protection() {
        assert!(protected(&load("branch-metadata-protect")));
        assert!(protected(&load("branch-protect")));
        assert!(!protected(&load("branch-unprotect")));
        assert!(!protected(&load("branch-list")));
    }

    #[test]
    fn all_branches_are_asked_only_now_and_then() {
        let b = |n: &str| Branch {
            name: n.into(),
            ..Default::default()
        };
        let all = [b("main"), b("a"), b("b")];
        let now = Instant::now();
        let mut p = Protection::default();
        assert_eq!(p.due(&all, "main", false, now).len(), 3);
        p.all = Some(now);
        p.known = [("main".into(), true), ("a".into(), false)].into();
        assert_eq!(p.due(&all, "main", false, now), ["main", "b"]);
        assert_eq!(p.due(&all, "main", true, now).len(), 3);
        assert_eq!(p.due(&all, "main", false, now + LOOK_AGAIN).len(), 3);
    }

    #[test]
    fn only_here() {
        let r = |h: &str| Revision {
            hash: h.into(),
            ..Default::default()
        };
        let mut l = LeftBehind {
            revisions: vec![r("c"), r("b")],
            on_server: None,
        };
        assert_eq!(l.only_here(), None);
        l.on_server = Some(["b".to_string(), "a".to_string()].into());
        assert_eq!(l.only_here(), Some(1));
    }
}
