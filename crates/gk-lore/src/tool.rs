//! Which `lore` program runs, and where GitKwaken's own copy of it comes from.

use parking_lot::RwLock;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// The release this client was written and tested against, and the one that
/// is downloaded on request.
pub const VERSION: &str = "0.16.0";

/// Names another `lore`, before everything else (development, tests).
pub const EXE_VAR: &str = "GITKWAKEN_LORE";

/// Replaces the folder releases are downloaded from (tests). What comes from
/// there has to pass the same check.
pub const DOWNLOAD_VAR: &str = "GITKWAKEN_LORE_DOWNLOAD";

pub const RELEASES_URL: &str = "https://github.com/EpicGames/lore/releases";

pub const EXE_NAME: &str = if cfg!(windows) { "lore.exe" } else { "lore" };

/// What is unpacked from a release: the program and its licences.
pub const FILES: [&str; 3] = [EXE_NAME, "LICENSE.txt", "THIRD-PARTY-NOTICES.txt"];

/// A release archive with the hash it must have.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Archive {
    pub url: String,
    pub sha256: &'static str,
    pub bytes: u64,
}

/// The release archive for this computer, if Lore has one that is known here.
pub fn archive() -> Option<Archive> {
    archive_for(std::env::consts::OS, std::env::consts::ARCH)
}

fn archive_for(os: &str, arch: &str) -> Option<Archive> {
    let (file, sha256, bytes) = match (os, arch) {
        ("windows", "x86_64") => (
            "x86_64-pc-windows-msvc.zip",
            "ec89e5a9112924f9c0c0add8b68f7121b6d093e6fbe30d778b8ab145b7664324",
            27_641_946,
        ),
        ("linux", "x86_64") => (
            "x86_64-unknown-linux-gnu.tar.gz",
            "f07340b06324b583e130280a0da0f7e3c3d78ed1b48c944ab10d28b52274eb04",
            30_980_296,
        ),
        _ => return None,
    };
    let base = std::env::var(DOWNLOAD_VAR)
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| format!("{RELEASES_URL}/download/v{VERSION}"));
    Some(Archive {
        url: format!("{}/lore-v{VERSION}-{file}", base.trim_end_matches('/')),
        sha256,
        bytes,
    })
}

/// Where a program was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// [`EXE_VAR`].
    Environment,
    /// Named in Settings.
    Settings,
    /// Downloaded by GitKwaken.
    Own,
    /// `PATH`, or the folders lore's installer uses.
    System,
}

/// Where to look, set by the application.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Places {
    /// The program named in Settings.
    pub settings: Option<PathBuf>,
    /// GitKwaken's folder for downloaded tools.
    pub tools: Option<PathBuf>,
}

static PLACES: RwLock<Places> = RwLock::new(Places {
    settings: None,
    tools: None,
});

/// Sets where to look; returns whether that changed anything.
pub fn set_places(p: Places) -> bool {
    let mut cur = PLACES.write();
    let changed = *cur != p;
    *cur = p;
    changed
}

/// The folder GitKwaken's own copy goes to, one per version.
pub fn own_dir() -> Option<PathBuf> {
    PLACES.read().tools.as_deref().map(own_dir_in)
}

fn own_dir_in(tools: &Path) -> PathBuf {
    tools.join(format!("lore-{VERSION}"))
}

/// The program to run: [`EXE_VAR`], the one from Settings, GitKwaken's own
/// copy, then the system's.
pub fn find() -> Option<(PathBuf, Source)> {
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" });
    find_in(
        std::env::var_os(EXE_VAR),
        &PLACES.read(),
        std::env::var_os("PATH"),
        home.map(PathBuf::from),
    )
}

fn find_in(
    var: Option<OsString>,
    places: &Places,
    path: Option<OsString>,
    home: Option<PathBuf>,
) -> Option<(PathBuf, Source)> {
    // Named by the user: a wrong path is an error to show, not a reason to
    // run some other lore.
    if let Some(p) = var.filter(|v| !v.is_empty()) {
        return Some((p.into(), Source::Environment));
    }
    if let Some(p) = places
        .settings
        .as_ref()
        .filter(|p| !p.as_os_str().is_empty())
    {
        return Some((p.clone(), Source::Settings));
    }
    if let Some(t) = &places.tools {
        let own = own_dir_in(t).join(EXE_NAME);
        if own.is_file() {
            return Some((own, Source::Own));
        }
    }
    let mut dirs: Vec<PathBuf> = path
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    if let Some(h) = home {
        dirs.extend(["bin", ".local/bin", ".lore/bin"].map(|d| h.join(d)));
    }
    dirs.into_iter()
        .filter(|d| d.is_absolute())
        .map(|d| d.join(EXE_NAME))
        .find(|p| p.is_file())
        .map(|p| (p, Source::System))
}

/// There is no `lore` on this computer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Missing;

impl std::fmt::Display for Missing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "The lore program, which GitKwaken needs for Lore repositories, was not found."
        )
    }
}

impl std::error::Error for Missing {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lookup_order() {
        let tmp = tempfile::tempdir().unwrap();
        let put = |dir: PathBuf| {
            std::fs::create_dir_all(&dir).unwrap();
            let p = dir.join(EXE_NAME);
            std::fs::write(&p, "").unwrap();
            p
        };
        let home = tmp.path().join("home");
        let tools = tmp.path().join("tools");
        let in_home = put(home.join(".local/bin"));
        let in_path = put(tmp.path().join("bin"));
        let own = put(own_dir_in(&tools));
        // Another version's copy is not used.
        put(tools.join("lore-0.0.1"));
        let set = tmp.path().join("set").join(EXE_NAME);

        let path = std::env::join_paths([tmp.path().join("empty"), tmp.path().join("bin")]).ok();
        let mut places = Places {
            settings: Some(set.clone()),
            tools: Some(tools),
        };
        let find = |var: Option<&str>, places: &Places, path: &Option<OsString>| {
            find_in(
                var.map(Into::into),
                places,
                path.clone(),
                Some(home.clone()),
            )
        };
        assert_eq!(
            find(Some("x"), &places, &path),
            Some(("x".into(), Source::Environment))
        );
        // Even though it does not exist: the user named it.
        assert_eq!(
            find(Some(""), &places, &path),
            Some((set, Source::Settings))
        );
        places.settings = None;
        assert_eq!(find(None, &places, &path), Some((own.clone(), Source::Own)));
        std::fs::remove_file(own).unwrap();
        assert_eq!(find(None, &places, &path), Some((in_path, Source::System)));
        assert_eq!(
            find(None, &places, &None),
            Some((in_home.clone(), Source::System))
        );
        std::fs::remove_file(in_home).unwrap();
        assert_eq!(find(None, &places, &None), None);
    }

    #[test]
    fn archives_are_pinned() {
        for (os, end) in [("windows", ".zip"), ("linux", ".tar.gz")] {
            let a = archive_for(os, "x86_64").unwrap();
            assert!(a.url.contains(&format!("lore-v{VERSION}-x86_64")) && a.url.ends_with(end));
            assert!(a.sha256.len() == 64 && a.bytes > 1_000_000);
        }
        assert_eq!(archive_for("linux", "aarch64"), None);
        assert!(VERSION.starts_with(&format!(
            "{}.{}.",
            crate::client::TESTED.0,
            crate::client::TESTED.1
        )));
    }
}
