//! Which part of a repository a working copy has on disk: Lore's view filter
//! (`.lore/view`).

use std::collections::BTreeMap;
use std::path::Path;

/// A working copy's view.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum View {
    /// Every file.
    #[default]
    All,
    /// The files of the top folder and some folders.
    Folders(Folders),
    /// Rules GitKwaken does not show as folders.
    Rules(String),
}

/// Folders in or out, each deciding for everything below it up to the next
/// decision. What nothing decides about is out.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Folders(BTreeMap<String, bool>);

impl Folders {
    pub fn of(paths: &[&str]) -> Self {
        let mut f = Self::default();
        for p in paths {
            f.set(p, true);
        }
        f
    }

    fn inherited(&self, path: &str) -> bool {
        path.rmatch_indices('/')
            .find_map(|(i, _)| self.0.get(&path[..i]).copied())
            .unwrap_or(false)
    }

    pub fn has(&self, path: &str) -> bool {
        self.0
            .get(path)
            .copied()
            .unwrap_or_else(|| self.inherited(path))
    }

    /// Something below `path` is decided differently than `path` itself.
    pub fn mixed(&self, path: &str) -> bool {
        let on = self.has(path);
        self.below(path).any(|(_, v)| *v != on)
    }

    fn below(&self, path: &str) -> impl Iterator<Item = (&String, &bool)> {
        let prefix = format!("{path}/");
        self.0.iter().filter(move |(k, _)| k.starts_with(&prefix))
    }

    /// Takes the folder with everything in it, or leaves it out.
    pub fn set(&mut self, path: &str, on: bool) {
        let below: Vec<String> = self.below(path).map(|(k, _)| k.clone()).collect();
        for k in below {
            self.0.remove(&k);
        }
        self.0.remove(path);
        if self.inherited(path) != on {
            self.0.insert(path.to_string(), on);
        }
    }

    /// Folders that are in, without the exceptions below them.
    pub fn chosen(&self) -> impl Iterator<Item = &str> {
        self.0.iter().filter(|(_, v)| **v).map(|(k, _)| k.as_str())
    }

    /// A folder whose name would mean something else in a rule cannot be
    /// chosen on its own.
    pub fn can_name(path: &str) -> bool {
        !path.contains(['*', '?', '[', ']', '\\', '{', '}', '\n', '\r'])
            && path.split('/').all(|c| !c.is_empty() && c.trim() == c)
    }
}

const NOTE: &str = "# Folders chosen in GitKwaken";

impl View {
    /// Reads the view of the working copy in `root`; none is everything.
    pub fn read(root: &Path) -> Self {
        std::fs::read_to_string(root.join(".lore").join("view"))
            .map(|t| Self::parse(&t))
            .unwrap_or_default()
    }

    pub fn parse(text: &str) -> Self {
        let mut rules = text
            .trim_start_matches('\u{feff}')
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'));
        let Some(first) = rules.next() else {
            return View::All;
        };
        let other = || View::Rules(text.to_string());
        if first != "/*/" {
            return other();
        }
        let mut f = Folders::default();
        for r in rules {
            let (on, r) = match r.strip_prefix('!') {
                Some(r) => (true, r),
                None => (false, r),
            };
            let Some(p) = r.strip_prefix('/').and_then(|r| r.strip_suffix('/')) else {
                return other();
            };
            // Later rules win: only an order from the top down can be shown.
            if !Folders::can_name(p) || f.below(p).next().is_some() {
                return other();
            }
            f.set(p, on);
        }
        View::Folders(f)
    }

    /// The text of the filter file; empty for everything.
    pub fn text(&self) -> String {
        match self {
            View::All => String::new(),
            View::Rules(t) => t.clone(),
            View::Folders(f) => {
                // `/*/` drops the top folders and keeps the files beside them.
                let mut t = format!("{NOTE}\n/*/\n");
                // A folder sorts before what is in it.
                for (p, on) in &f.0 {
                    t += &format!("{}/{p}/\n", if *on { "!" } else { "" });
                }
                t
            }
        }
    }

    pub fn is_partial(&self) -> bool {
        *self != View::All
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folders_and_their_exceptions() {
        let mut f = Folders::of(&["engine", "docs/user guide"]);
        assert!(f.has("engine") && f.has("engine/src/deep") && !f.has("docs"));
        assert!(!f.has("engine2") && f.mixed("docs") && !f.mixed("engine"));
        f.set("engine/src", false);
        f.set("engine/src/core", true);
        assert!(f.has("engine/x") && !f.has("engine/src/x") && f.has("engine/src/core/x"));
        let v = View::Folders(f.clone());
        assert_eq!(
            v.text(),
            "# Folders chosen in GitKwaken\n/*/\n!/docs/user guide/\n!/engine/\n/engine/src/\n\
             !/engine/src/core/\n"
        );
        assert_eq!(View::parse(&v.text()), v);
        assert!(v.is_partial());
        // Choosing the parent forgets the exceptions.
        f.set("engine", true);
        assert!(f.has("engine/src") && !f.mixed("engine"));
        f.set("engine", false);
        assert_eq!(f.chosen().collect::<Vec<_>>(), ["docs/user guide"]);
    }

    #[test]
    fn other_views() {
        assert_eq!(View::parse("\n# nothing\n"), View::All);
        assert_eq!(View::All.text(), "");
        assert_eq!(View::parse("/*/\n"), View::Folders(Folders::default()));
        for t in [
            "/*\n!/a/\n",
            "/*/\n!/a/*.txt\n",
            "*.psd\n",
            "/*/\n!/a/b/\n/a/\n",
            "/*/\n!a/\n",
        ] {
            assert_eq!(View::parse(t), View::Rules(t.into()), "{t}");
            assert!(View::parse(t).is_partial());
        }
        for bad in ["a*", "a/[b]", " a", "a/", "x\\y"] {
            assert!(!Folders::can_name(bad), "{bad}");
        }
        assert!(Folders::can_name("a b/#c!"));
    }
}
