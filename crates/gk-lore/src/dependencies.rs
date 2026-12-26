//! Files that need other files, and working copies that hold only some files
//! with what they need.
//!
//! Such a copy is made with a view (see [`crate::view`]), not with Lore's
//! `--root-file`: after that one Lore reports every file that is not there as
//! deleted, and nothing in the copy says that it is partial.

use crate::client::{Lore, OnEvent, arg_chunks};
use crate::event::Event;
use crate::view::View;
use anyhow::Result;
use gk_cli::CancelToken;
use std::collections::BTreeSet;

/// A file another one needs, or is needed by.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Dependency {
    pub path: String,
    /// Lore 0.16 tells them for direct dependencies only.
    pub tags: Vec<String>,
    /// 0 for a direct one.
    pub depth: i64,
}

impl Dependency {
    /// `file dependency list` for one or more files.
    pub fn from_events(ev: &[Event]) -> Vec<Dependency> {
        ev.iter()
            .filter(|e| e.is("fileDependencyListEntry"))
            .map(|e| Dependency {
                path: e.str("path").replace('\\', "/"),
                tags: e
                    .data
                    .get("tags")
                    .and_then(|t| t.as_array())
                    .map(|t| {
                        t.iter()
                            .filter_map(|t| t.as_str().map(Into::into))
                            .collect()
                    })
                    .unwrap_or_default(),
                depth: e.int("depth"),
            })
            .collect()
    }
}

/// How far dependencies are followed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Follow {
    /// Also what the needed files need.
    pub recursive: bool,
    /// Levels to follow; 0 is no limit.
    pub levels: u32,
    /// Only dependencies with one of these tags; empty is all.
    pub tags: Vec<String>,
}

const NOTE: &str = "# Files chosen in GitKwaken, with what they need";

/// The files a working copy was made for, and those it has because of them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KeptFiles {
    pub roots: Vec<String>,
    pub follow: Follow,
    /// Everything on disk, the roots included.
    pub files: BTreeSet<String>,
}

impl KeptFiles {
    /// Lore keeps the text of a view, so the choice can be read back.
    pub fn view(&self) -> View {
        let mut t = format!("{NOTE}\n");
        for r in &self.roots {
            t += &format!("# root: {r}\n");
        }
        if self.follow.recursive {
            t += &format!("# levels: {}\n", self.follow.levels);
        }
        for g in &self.follow.tags {
            t += &format!("# tag: {g}\n");
        }
        t += "/*\n";
        for f in &self.files {
            t += &format!("!/{}\n", escape(f));
        }
        View::Rules(t)
    }

    /// `None` for a view that was made in another way.
    pub fn of(v: &View) -> Option<Self> {
        let View::Rules(t) = v else {
            return None;
        };
        let mut lines = t.lines();
        if lines.next() != Some(NOTE) {
            return None;
        }
        let mut k = Self::default();
        for l in lines {
            if let Some(r) = l.strip_prefix("# root: ") {
                k.roots.push(r.into());
            } else if let Some(n) = l.strip_prefix("# levels: ") {
                k.follow.recursive = true;
                k.follow.levels = n.parse().ok()?;
            } else if let Some(g) = l.strip_prefix("# tag: ") {
                k.follow.tags.push(g.into());
            } else if let Some(f) = l.strip_prefix("!/") {
                k.files.insert(unescape(f));
            } else if l != "/*" {
                return None;
            }
        }
        (!k.roots.is_empty()).then_some(k)
    }
}

/// A path as a rule that means only itself.
fn escape(path: &str) -> String {
    let mut out = String::new();
    for c in path.chars() {
        if matches!(c, '*' | '?' | '[' | ']' | '{' | '}' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

fn unescape(rule: &str) -> String {
    let mut out = String::new();
    let mut c = rule.chars();
    while let Some(x) = c.next() {
        out.extend(if x == '\\' { c.next() } else { Some(x) });
    }
    out
}

/// The changed dependencies wait for a commit, and no file does: Lore shows
/// them nowhere and refuses an ordinary commit.
pub fn only_dependencies_staged(info: &crate::StatusInfo, files: &crate::Files) -> bool {
    info.staged.is_some() && !info.merging() && files.staged.is_empty() && files.unresolved() == 0
}

impl Lore {
    /// What `path` needs or, with `reverse`, what needs it; nearest first.
    /// Works for files that are not on disk.
    pub fn dependencies(
        &self,
        path: &str,
        reverse: bool,
        follow: &Follow,
    ) -> Result<Vec<Dependency>> {
        self.dependencies_of(&[path.to_string()], reverse, follow)
    }

    fn dependencies_of(
        &self,
        paths: &[String],
        reverse: bool,
        follow: &Follow,
    ) -> Result<Vec<Dependency>> {
        let levels = follow.levels.to_string();
        let mut args = vec!["file", "dependency", "list"];
        if reverse {
            args.push("--reverse");
        }
        if follow.recursive {
            args.extend(["--recursive", "--depth", &levels]);
        }
        for t in &follow.tags {
            args.extend(["--tag", t]);
        }
        args.push("--");
        let mut out = Vec::new();
        for chunk in arg_chunks(paths) {
            let mut all = args.clone();
            all.extend(chunk.iter().map(String::as_str));
            out.extend(Dependency::from_events(&self.read(&all)?));
        }
        out.sort_by(|a, b| (a.depth, &a.path).cmp(&(b.depth, &b.path)));
        Ok(out)
    }

    /// Notes that `path` needs the other files; a tag is added to those the
    /// dependency has. It waits for the next commit, like a staged file.
    pub fn add_dependencies(
        &self,
        path: &str,
        needs: &[String],
        tags: &[String],
        c: &CancelToken,
        e: OnEvent<'_>,
    ) -> Result<()> {
        let mut args = vec!["file", "dependency", "add"];
        for t in tags {
            args.extend(["--tag", t]);
        }
        args.extend(["--", path]);
        args.extend(needs.iter().map(String::as_str));
        self.run(&args, c, e).map(drop)
    }

    /// Returns whether there was such a dependency.
    pub fn remove_dependency(
        &self,
        path: &str,
        needs: &str,
        c: &CancelToken,
        e: OnEvent<'_>,
    ) -> Result<bool> {
        let args = ["file", "dependency", "remove", "--", path, needs];
        let ev = self.run(&args, c, e)?;
        Ok(ev
            .iter()
            .any(|e| e.is("fileDependencyRemoveEnd") && e.int("removedCount") > 0))
    }

    /// Commits changed dependencies when no file is staged, which Lore calls
    /// an empty commit. See [`only_dependencies_staged`].
    pub fn commit_dependencies(
        &self,
        message: &str,
        c: &CancelToken,
        e: OnEvent<'_>,
    ) -> Result<()> {
        self.run(&["--force", "commit", "--", message], c, e)
            .map(drop)
    }

    /// `roots` and what they need in the revision of this copy.
    pub fn with_needed(&self, roots: &[String], follow: &Follow) -> Result<KeptFiles> {
        let needed = self.dependencies_of(roots, false, follow)?;
        let files = needed.into_iter().map(|d| d.path);
        Ok(KeptFiles {
            roots: roots.to_vec(),
            follow: follow.clone(),
            files: files.chain(roots.iter().cloned()).collect(),
        })
    }

    /// Leaves only `roots` and what they need on disk. Syncs, like
    /// [`Lore::set_view`]; when the new revision has other dependencies, the
    /// files follow them. Returns whether conflicts are left to resolve.
    pub fn keep_files(
        &self,
        roots: &[String],
        follow: &Follow,
        c: &CancelToken,
        e: OnEvent<'_>,
    ) -> Result<bool> {
        let mut k = self.with_needed(roots, follow)?;
        for _ in 0..3 {
            if self.set_view(&k.view(), c, e)? {
                return Ok(true);
            }
            let now = self.with_needed(roots, follow)?;
            if now == k {
                break;
            }
            k = now;
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::parse_events;

    #[test]
    fn recorded_list() {
        let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/dependency-list.jsonl");
        let ev = parse_events(&std::fs::read_to_string(p).unwrap());
        let d = |path: &str, tags: &[&str], depth| Dependency {
            path: path.into(),
            tags: tags.iter().map(|t| t.to_string()).collect(),
            depth,
        };
        let mut got = Dependency::from_events(&ev);
        got.sort_by(|a, b| a.path.cmp(&b.path));
        assert_eq!(
            got,
            [
                d("docs/guide.md", &[], 0),
                d("maps/mat.txt", &[], 0),
                d("maps/tex.png", &[], 1),
            ]
        );
    }

    #[test]
    fn the_choice_is_read_back_from_the_view() {
        let k = KeptFiles {
            roots: vec!["maps/town.map".into()],
            follow: Follow {
                recursive: true,
                levels: 2,
                tags: vec!["art".into()],
            },
            files: ["maps/town.map".into(), "a/[x] {y}.txt".into()].into(),
        };
        let v = k.view();
        assert_eq!(
            v.text(),
            "# Files chosen in GitKwaken, with what they need\n# root: maps/town.map\n\
             # levels: 2\n# tag: art\n/*\n!/a/\\[x\\] \\{y\\}.txt\n!/maps/town.map\n"
        );
        assert_eq!(View::parse(&v.text()), v, "and lore's copy of it");
        assert_eq!(KeptFiles::of(&v), Some(k));
        assert_eq!(KeptFiles::of(&View::All), None);
        for other in ["/*\n!/a\n".to_string(), v.text() + "*.psd\n"] {
            assert_eq!(KeptFiles::of(&View::Rules(other)), None);
        }
    }
}
