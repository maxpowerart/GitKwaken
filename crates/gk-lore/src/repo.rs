//! Finding Lore working copies and reading their configuration.

use std::path::{Path, PathBuf};

/// `lore://host:port/repository` or the TLS form `lores://`.
pub fn is_lore_url(url: &str) -> bool {
    let u = url.trim().to_ascii_lowercase();
    u.starts_with("lore://") || u.starts_with("lores://")
}

/// Repository name of a Lore URL, the default folder name of a clone.
pub fn url_name(url: &str) -> Option<&str> {
    if !is_lore_url(url) {
        return None;
    }
    let (_, rest) = url.trim().split_once("://")?;
    let (_, path) = rest.split_once('/')?;
    path.trim_end_matches('/')
        .rsplit('/')
        .next()
        .filter(|n| !n.is_empty())
}

fn has_lore(dir: &Path) -> bool {
    dir.join(".lore").join("config.toml").is_file()
}

/// Root of the Lore working copy `path` is in, whatever else is there.
pub fn find_lore_dir(path: &Path) -> Option<PathBuf> {
    let start = if path.file_name().is_some_and(|n| n == ".lore") {
        path.parent()?
    } else {
        path
    };
    start
        .ancestors()
        .find(|d| has_lore(d))
        .map(Path::to_path_buf)
}

/// Whether opening `path` means a Lore working copy: the nearest repository
/// around it is a Lore one. A folder that is both opens as git, as it always
/// did; naming its `.lore` folder asks for Lore explicitly.
pub fn wants_lore(path: &Path) -> Option<PathBuf> {
    if path.file_name().is_some_and(|n| n == ".lore") {
        return find_lore_dir(path);
    }
    for d in path.ancestors() {
        if d.join(".git").exists() {
            return None;
        }
        if has_lore(d) {
            return Some(d.to_path_buf());
        }
    }
    None
}

/// An opened Lore working copy.
#[derive(Debug, Clone, PartialEq)]
pub struct LoreRepo {
    /// Folder that holds `.lore`.
    pub root: PathBuf,
    /// Server address without the repository name; empty for a local one.
    pub remote_url: String,
    /// Identity commits are made with, when the working copy sets one.
    pub identity: Option<String>,
    pub store: Store,
}

/// Where the data of a working copy is, apart from its files.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Store {
    /// In its own `.lore` folder.
    #[default]
    Own,
    /// In a store all clones from the server on this computer can use; at
    /// Lore's usual place without a path.
    Shared(Option<PathBuf>),
}

impl LoreRepo {
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        let root = find_lore_dir(path)
            .ok_or_else(|| anyhow::anyhow!("not a Lore working copy: no .lore folder"))?;
        let mut repo = Self {
            root,
            remote_url: String::new(),
            identity: None,
            store: Store::Own,
        };
        repo.read_config();
        Ok(repo)
    }

    /// The configuration only decorates the UI: a file this version cannot
    /// read leaves the fields empty.
    fn read_config(&mut self) {
        let Ok(text) = std::fs::read_to_string(self.root.join(".lore").join("config.toml")) else {
            return;
        };
        let Ok(t) = text.trim_start_matches('\u{feff}').parse::<toml::Table>() else {
            return;
        };
        let get = |k: &str| {
            t.get(k)
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };
        self.remote_url = get("remote_url").unwrap_or_default();
        self.identity = get("identity");
        if let Some(s) = t.get("shared_store_to_use").and_then(|v| v.as_table())
            && s.get("use_shared_store").and_then(|v| v.as_bool()) == Some(true)
        {
            let path = s.get("shared_store_path").and_then(|v| v.as_str());
            self.store = Store::Shared(path.filter(|p| !p.is_empty()).map(Into::into));
        }
    }

    pub fn abs(&self, rel: &str) -> PathBuf {
        rel.split('/').fold(self.root.clone(), |p, c| p.join(c))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls() {
        assert!(is_lore_url("lore://127.0.0.1:1/my-project"));
        assert!(is_lore_url(" LORES://host/x "));
        assert!(!is_lore_url("https://host/lore://x"));
        assert_eq!(
            url_name("lores://host:1/team/my-project/"),
            Some("my-project")
        );
        assert_eq!(url_name("lore://host:1"), None);
        assert_eq!(url_name("https://host/x"), None);
    }

    #[test]
    fn nearest_repository_decides() {
        let t = tempfile::tempdir().unwrap();
        let mk = |p: &str| std::fs::create_dir_all(t.path().join(p)).unwrap();
        let lore = |p: &str| {
            mk(&format!("{p}/.lore"));
            std::fs::write(
                t.path().join(p).join(".lore/config.toml"),
                "remote_url = \"lore://127.0.0.1:1\"\nidentity = \"alice@example.com\"\nnew = [1]\n",
            )
            .unwrap();
        };
        lore("a");
        mk("a/src/deep");
        mk("a/tools/.git");
        lore("both");
        mk("both/.git");
        mk("plain/.lore");
        let p = |s: &str| t.path().join(s);
        assert_eq!(wants_lore(&p("a/src/deep")), Some(p("a")));
        assert_eq!(wants_lore(&p("a/.lore")), Some(p("a")));
        assert_eq!(wants_lore(&p("a/tools")), None, "git repository inside");
        assert_eq!(wants_lore(&p("both")), None);
        assert_eq!(wants_lore(&p("both/.lore")), Some(p("both")));
        assert_eq!(wants_lore(&p("plain")), None, "no config: not a repository");

        let r = LoreRepo::open(&p("a/src")).unwrap();
        assert_eq!(r.root, p("a"));
        assert_eq!(r.remote_url, "lore://127.0.0.1:1");
        assert_eq!(r.identity.as_deref(), Some("alice@example.com"));
        assert_eq!(r.abs("src/x.rs"), p("a").join("src").join("x.rs"));
        assert_eq!(r.store, Store::Own);
        for (path, want) in [("", None), ("shared_store_path = \"D:/s\"", Some("D:/s"))] {
            let t = format!("[shared_store_to_use]\nuse_shared_store = true\n{path}\n");
            std::fs::write(p("a/.lore/config.toml"), t).unwrap();
            let r = LoreRepo::open(&p("a")).unwrap();
            assert_eq!(r.store, Store::Shared(want.map(Into::into)));
        }
        std::fs::write(p("a/.lore/config.toml"), "= broken").unwrap();
        assert!(LoreRepo::open(&p("a")).is_ok());
    }
}
