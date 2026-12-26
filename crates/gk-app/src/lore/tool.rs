//! GitKwaken's own copy of the `lore` program: downloaded once, when a Lore
//! repository needs it and the user agrees.

use crate::dialogs::common::{error, hint};
use egui::Ui;
use gk_cli::{CancelToken, CommandLog};
use gk_lore::tool;
use parking_lot::Mutex;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock};

#[derive(Clone, Default)]
enum State {
    #[default]
    Idle,
    Running {
        cancel: CancelToken,
        done: u64,
        total: u64,
    },
    Failed(String),
}

#[derive(Default)]
struct Inner {
    state: State,
    /// Counts the downloads started: an abandoned one changes nothing.
    ticket: u64,
    /// Counts the copies installed.
    installed: u64,
}

/// One for the application: all tabs and dialogs show the same download.
#[derive(Clone, Default)]
pub struct Installer(Arc<Mutex<Inner>>);

/// The application's installer.
pub fn installer() -> &'static Installer {
    static ONE: LazyLock<Installer> = LazyLock::new(Installer::default);
    &ONE
}

/// Where to look for `lore`; true when that changed.
pub fn set_places(settings: &gk_settings::Settings) -> bool {
    gk_lore::client::set_connections(settings.lore_connections);
    tool::set_places(tool::Places {
        settings: settings.lore_path.clone(),
        tools: Some(gk_settings::Settings::config_dir().join("tools")),
    })
}

/// Installs the pinned release into `dest` and makes sure that it runs.
fn install(
    a: &tool::Archive,
    dest: &std::path::Path,
    log: CommandLog,
    cancel: &CancelToken,
    progress: impl FnMut(u64, u64),
) -> anyhow::Result<()> {
    let asset = gk_update::Asset {
        url: a.url.clone(),
        sha256: a.sha256.into(),
    };
    gk_update::install_files(&asset, &tool::FILES, dest, progress, &|| {
        cancel.is_cancelled()
    })?;
    let exe = dest.join(tool::EXE_NAME);
    let v = gk_lore::Lore::new(std::env::temp_dir(), log)
        .with_exe(exe)
        .version();
    if let Err(e) = v {
        // E.g. a Linux system older than the one it was built for.
        let _ = std::fs::remove_dir_all(dest);
        return Err(e.context("the downloaded lore does not run on this computer"));
    }
    Ok(())
}

impl Installer {
    /// Goes up with every copy installed.
    pub fn installed(&self) -> u64 {
        self.0.lock().installed
    }

    fn start(&self, ctx: &egui::Context, a: tool::Archive, dest: PathBuf, log: CommandLog) {
        let cancel = CancelToken::new();
        let ticket = {
            let mut i = self.0.lock();
            i.ticket += 1;
            i.state = State::Running {
                cancel: cancel.clone(),
                done: 0,
                total: a.bytes,
            };
            i.ticket
        };
        let (me, ctx) = (self.clone(), ctx.clone());
        std::thread::spawn(move || {
            let r = install(&a, &dest, log, &cancel, |n, all| {
                let mut i = me.0.lock();
                if i.ticket == ticket
                    && let State::Running { done, total, .. } = &mut i.state
                {
                    *done = n;
                    *total = if all > 0 { all } else { a.bytes };
                    drop(i);
                    ctx.request_repaint();
                }
            });
            let mut i = me.0.lock();
            if r.is_ok() {
                i.installed += 1;
            }
            if i.ticket == ticket {
                i.state = match r {
                    Ok(()) => State::Idle,
                    Err(_) if cancel.is_cancelled() => State::Idle,
                    Err(e) => State::Failed(format!("{e:#}")),
                };
            }
            drop(i);
            ctx.request_repaint();
        });
    }

    fn cancel(&self) {
        let mut i = self.0.lock();
        if let State::Running { cancel, .. } = &i.state {
            cancel.cancel();
        }
        i.ticket += 1;
        i.state = State::Idle;
    }

    /// The offer to download, its progress and what went wrong.
    pub fn show(&self, ui: &mut Ui, log: &CommandLog) {
        let (Some(a), Some(dest)) = (tool::archive(), tool::own_dir()) else {
            hint(
                ui,
                format!(
                    "Lore has no download for this system that GitKwaken knows. Install lore {} \
                     yourself and name it in Settings › General.",
                    tool::VERSION
                ),
            );
            ui.hyperlink(tool::RELEASES_URL);
            return;
        };
        let mb = |n: u64| n as f64 / (1024.0 * 1024.0);
        let state = self.0.lock().state.clone();
        match state {
            State::Running { done, total, .. } => {
                ui.horizontal(|ui| {
                    ui.add(
                        egui::ProgressBar::new(done as f32 / total.max(1) as f32)
                            .desired_width(260.0)
                            .text(format!("{:.1} of {:.1} MB", mb(done), mb(total))),
                    );
                    if ui.button("Cancel download").clicked() {
                        self.cancel();
                    }
                });
            }
            State::Idle | State::Failed(_) => {
                if let State::Failed(e) = &state {
                    error(ui, format!("The download failed: {e}"));
                }
                let label = format!("Download Lore {} ({:.0} MB)", tool::VERSION, mb(a.bytes));
                if ui.button(label).clicked() {
                    self.start(ui.ctx(), a, dest, log.clone());
                }
                hint(
                    ui,
                    "From the Lore releases on GitHub (MIT licence, Epic Games), checked, and kept \
                     in GitKwaken's own folder. Nothing else on this computer changes.",
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wait(i: &Installer) -> State {
        let end = std::time::Instant::now() + std::time::Duration::from_secs(60);
        loop {
            let s = i.0.lock().state.clone();
            if !matches!(s, State::Running { .. }) {
                return s;
            }
            assert!(std::time::Instant::now() < end, "timeout");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    #[test]
    fn a_wrong_file_is_never_installed() {
        let tmp = std::env::temp_dir().join(format!("gk-lore-tool-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let file = tmp.join("lore.zip");
        std::fs::write(&file, "not the release").unwrap();
        let archive = |url: String| tool::Archive {
            url,
            sha256: tool::archive().map_or("00", |a| a.sha256),
            bytes: 15,
        };
        let dest = tmp.join("tools/lore");
        let ctx = egui::Context::default();
        let i = Installer::default();
        for (url, why) in [
            (file.display().to_string(), "SHA-256 mismatch"),
            (tmp.join("gone.zip").display().to_string(), "gone.zip"),
            // Offline: nobody listens there.
            ("http://127.0.0.1:1/lore.zip".into(), "127.0.0.1:1"),
        ] {
            i.start(&ctx, archive(url), dest.clone(), CommandLog::default());
            match wait(&i) {
                State::Failed(e) => assert!(e.contains(why), "{e}"),
                _ => panic!("no error"),
            }
        }
        i.start(
            &ctx,
            archive(file.display().to_string()),
            dest.clone(),
            CommandLog::default(),
        );
        i.cancel();
        assert!(matches!(wait(&i), State::Idle));
        assert_eq!(i.installed(), 0);
        assert!(!dest.exists());
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
