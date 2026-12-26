//! Logging in to a Lore server: `lore login` runs in the background, the
//! page to approve it on opens in the browser, and the dialog shows the code
//! to compare until the server has answered.

use crate::dialogs::common::{Ctl, Outcome, Task, error, hint, modal};
use egui::{Context, RichText, Ui};
use gk_cli::{CancelToken, CommandLog};
use gk_lore::{Event, Lore};
use parking_lot::Mutex;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// What the server asks for, as told by the running login.
#[derive(Clone, Default)]
struct Asked {
    page: String,
    code: String,
    /// When the server gives up waiting.
    until: Option<Instant>,
}

struct Run {
    cancel: CancelToken,
    asked: Arc<Mutex<Asked>>,
    task: Task<Result<Option<String>, String>>,
}

impl Drop for Run {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

pub struct SignIn {
    /// `lore://host:port`, with or without a repository.
    url: String,
    /// The operation that waits for it.
    waiting: Option<String>,
    log: CommandLog,
    run: Option<Run>,
    error: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Step {
    Open,
    Cancelled,
    /// With the user's name, if the server tells one.
    Done(Option<String>),
}

fn note(asked: &mut Asked, e: &Event) -> bool {
    match e.tag.as_str() {
        "authUrl" => {
            asked.page = e.str("url").to_string();
            asked.code = e.str("userCode").to_string();
            true
        }
        "authPending" => {
            let left = Duration::from_secs(e.int("remainingSecs").clamp(0, 86_400) as u64);
            asked.until = Some(Instant::now() + left);
            false
        }
        _ => false,
    }
}

/// Only web pages: the address comes from the server.
fn is_web_page(url: &str) -> bool {
    let u = url.to_ascii_lowercase();
    (u.starts_with("https://") || u.starts_with("http://"))
        && !u.contains(|c: char| c.is_whitespace() || c.is_control() || c == '"')
}

/// Opens the browser, except in tests (`GITKWAKEN_NO_BROWSER`).
fn open_page(url: &str) {
    if is_web_page(url) && !cfg!(test) && std::env::var_os("GITKWAKEN_NO_BROWSER").is_none() {
        let _ = open::that_detached(url);
    }
}

impl SignIn {
    pub fn new(url: impl Into<String>, waiting: Option<String>, log: CommandLog) -> Self {
        Self {
            url: url.into(),
            waiting,
            log,
            run: None,
            error: None,
        }
    }

    fn start(&mut self, ctx: &Context) {
        let cancel = CancelToken::new();
        let asked: Arc<Mutex<Asked>> = Arc::default();
        // Not in the working copy: other commands there would have to wait.
        let lore = Lore::new(std::env::temp_dir(), self.log.clone());
        let (c, a, ctx2, url) = (cancel.clone(), asked.clone(), ctx.clone(), self.url.clone());
        let task = Task::spawn(ctx, move || {
            lore.login(Some(&url), &c, &mut |e| {
                let page = {
                    let mut a = a.lock();
                    note(&mut a, e).then(|| a.page.clone())
                };
                if let Some(p) = page {
                    open_page(&p);
                }
                ctx2.request_repaint();
            })
            .map_err(|e| format!("{e:#}"))
        });
        self.run = Some(Run {
            cancel,
            asked,
            task,
        });
    }

    pub fn show(&mut self, ctx: &Context) -> Step {
        if self.run.is_none() && self.error.is_none() {
            self.start(ctx);
        }
        if let Some(r) = self.run.as_mut().and_then(|r| r.task.take()) {
            self.run = None;
            match r {
                Ok(user) => return Step::Done(user),
                Err(e) => self.error = Some(e),
            }
        }
        let (out, ()) = modal(
            ctx,
            "lore-login",
            "Log in to the Lore server",
            480.0,
            "Try again",
            |ui, ctl| self.body(ui, ctl),
        );
        match out {
            Outcome::None => Step::Open,
            Outcome::Cancel => Step::Cancelled,
            Outcome::Ok => {
                self.error = None;
                Step::Open
            }
        }
    }

    fn body(&self, ui: &mut Ui, ctl: &mut Ctl) {
        ctl.show_ok = self.error.is_some();
        match &self.waiting {
            Some(w) => ui.label(format!("{w} continues after you log in to")),
            None => ui.label("Your login for"),
        };
        ui.label(RichText::new(&self.url).strong());
        ui.add_space(6.0);
        if let Some(e) = &self.error {
            error(ui, e.clone());
            return;
        }
        let asked = self
            .run
            .as_ref()
            .map(|r| r.asked.lock().clone())
            .unwrap_or_default();
        if asked.page.is_empty() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Asking the server how to log in…");
            });
            return;
        }
        ui.label("Your browser opens this page. Log in there and approve the request:");
        ui.horizontal(|ui| {
            if ui.button("Open in browser").clicked() {
                open_page(&asked.page);
            }
            if ui.button("Copy address").clicked() {
                ui.ctx().copy_text(asked.page.clone());
            }
        });
        ui.add(egui::Label::new(RichText::new(&asked.page).monospace()).selectable(true));
        if !asked.code.is_empty() {
            ui.add_space(6.0);
            ui.label("Enter this code there, or check that the page shows the same one:");
            ui.horizontal(|ui| {
                ui.add(
                    egui::Label::new(RichText::new(&asked.code).monospace().strong().size(22.0))
                        .selectable(true),
                );
                if ui.button("Copy code").clicked() {
                    ui.ctx().copy_text(asked.code.clone());
                }
            });
        }
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.spinner();
            ui.label("Waiting for you to approve the login…");
        });
        if let Some(t) = asked.until {
            let s = t.saturating_duration_since(Instant::now()).as_secs();
            hint(
                ui,
                format!("The code is valid for {}:{:02}.", s / 60, s % 60),
            );
        }
    }

    /// A dialog in the middle of a login, for UI tests.
    #[cfg(test)]
    pub fn fixed(events: &[Event], error: Option<&str>) -> Self {
        let mut a = Asked::default();
        for e in events {
            note(&mut a, e);
        }
        let mut s = Self::new(
            "lore://127.0.0.1:41337",
            Some("Push".into()),
            CommandLog::default(),
        );
        s.error = error.map(Into::into);
        s.run = s.error.is_none().then(|| Run {
            cancel: CancelToken::new(),
            asked: Arc::new(Mutex::new(a)),
            task: Task::pending(),
        });
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_web_pages_are_opened() {
        assert!(is_web_page("https://id.example.com/device?user_code=AB-1"));
        assert!(is_web_page("http://127.0.0.1:1/device"));
        for bad in [
            "",
            "file:///c:/x.exe",
            "C:\\x.exe",
            "ms-settings:",
            "https://a b",
            "https://a\"b",
        ] {
            assert!(!is_web_page(bad), "{bad}");
        }
    }
}
