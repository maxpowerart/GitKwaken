//! Files Lore refuses to merge, and who decided that (`lore file unmergeable`).

use crate::event::Event;
use crate::model::{Action, FileEntry};
use std::collections::HashMap;

/// What decides whether a file can be merged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecidedBy {
    /// A decision of the file's own.
    File,
    /// The repository's list of extensions.
    List,
    /// Neither, so it can be merged.
    Nothing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MergeRule {
    pub unmergeable: bool,
    pub by: DecidedBy,
}

/// Rules by path.
pub type MergeRules = HashMap<String, MergeRule>;

pub fn from_events(ev: &[Event]) -> MergeRules {
    ev.iter()
        .filter(|e| e.is("fileUnmergeable"))
        .map(|e| {
            let rule = MergeRule {
                unmergeable: e.flag("unmergeable"),
                by: match e.str("source") {
                    "file" => DecidedBy::File,
                    "extensionList" => DecidedBy::List,
                    _ => DecidedBy::Nothing,
                },
            };
            (e.str("path").replace('\\', "/"), rule)
        })
        .collect()
}

/// Lore can be asked about `f`. It knows files of the staged revision only,
/// and one path outside it fails the question about all the others.
pub fn has_rule(f: &FileEntry) -> bool {
    !f.dir
        && match f.action {
            Action::Modify => true,
            Action::Add | Action::Move | Action::Copy => f.staged,
            Action::Delete => false,
        }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recorded_rules() {
        let text = include_str!("../tests/fixtures/unmergeable-show.jsonl");
        let r = from_events(&crate::event::parse_events(text));
        let of = |p: &str| (r[p].unmergeable, r[p].by);
        assert_eq!(r.len(), 4);
        assert_eq!(of("docs/guide.md"), (true, DecidedBy::File));
        assert_eq!(of("maps/forest.map"), (false, DecidedBy::File));
        assert_eq!(of("maps/town.map"), (true, DecidedBy::List));
        assert_eq!(of("notes.txt"), (false, DecidedBy::Nothing));
    }

    #[test]
    fn only_files_of_the_staged_revision_have_rules() {
        let f = |action, staged, dir| FileEntry {
            path: "a".into(),
            from: None,
            size: 1,
            action,
            dir,
            staged,
            unresolved: false,
            merged: false,
        };
        assert!(has_rule(&f(Action::Modify, false, false)));
        assert!(has_rule(&f(Action::Add, true, false)));
        assert!(!has_rule(&f(Action::Add, false, false)));
        assert!(!has_rule(&f(Action::Delete, false, false)));
        assert!(!has_rule(&f(Action::Delete, true, false)));
        assert!(!has_rule(&f(Action::Add, true, true)));
    }
}
