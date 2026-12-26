//! Toolbar of a Lore tab: the git toolbar without what Lore does not have.

use super::{LoreCmd, LoreTab, LoreView, open_settings};
use crate::app::Shared;
use crate::icons::Icon;
use crate::views::toolbar::{COMPACT_BELOW, Tool, group_gap, tool};
use egui::Ui;
use gk_lore::LoreSnapshot;

pub fn show(ui: &mut Ui, tab: &mut LoreTab, snap: &LoreSnapshot, shared: &mut Shared) {
    let mut cmd = None;
    egui::Panel::top(egui::Id::new(("toolbar", &tab.path)))
        .frame(
            egui::Frame::side_top_panel(ui.style()).inner_margin(egui::Margin {
                left: 8,
                right: 8,
                top: 1,
                bottom: 1,
            }),
        )
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                let compact =
                    ui.available_width() < COMPACT_BELOW * crate::theme::text_scale(ui.style());
                let (ahead, behind) = snap.ahead_behind().unwrap_or_default();
                let mut add = |ui: &mut Ui, icon, label, hint, badge: usize, c: LoreCmd| {
                    let mut t = Tool::new(icon, label, hint);
                    t.badge = badge;
                    if tool(ui, compact, t) {
                        cmd = Some(c);
                    }
                };
                add(
                    ui,
                    Icon::Commit,
                    "Commit",
                    "Commit staged files",
                    snap.files.len(),
                    LoreCmd::Commit,
                );
                add(
                    ui,
                    Icon::Pull,
                    "Sync",
                    "Bring in the server's revisions of this branch",
                    behind as usize,
                    LoreCmd::Sync,
                );
                add(
                    ui,
                    Icon::Push,
                    "Push",
                    "Push your revisions to the server",
                    ahead as usize,
                    LoreCmd::Push,
                );
                add(
                    ui,
                    Icon::Fetch,
                    "Check",
                    "Read files, branches and locks again and ask the server for news",
                    0,
                    LoreCmd::Refresh,
                );
                group_gap(ui);
                add(
                    ui,
                    Icon::Branch,
                    "Branch",
                    "Create a branch",
                    0,
                    LoreCmd::NewBranch,
                );
                add(
                    ui,
                    Icon::Merge,
                    "Merge",
                    "Merge a branch into the current one",
                    0,
                    LoreCmd::Merge(None),
                );
                group_gap(ui);
                add(
                    ui,
                    Icon::Discard,
                    "Discard",
                    "Discard unstaged changes",
                    0,
                    LoreCmd::DiscardAll,
                );
                add(
                    ui,
                    Icon::Lock,
                    "Locks",
                    "Who has locked which files",
                    snap.remote.locks.len(),
                    LoreCmd::View(LoreView::Locks),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if tool(
                        ui,
                        compact,
                        Tool::new(Icon::Settings, "Settings", "Options"),
                    ) {
                        open_settings(shared);
                    }
                    let explorer = Tool::new(Icon::Explorer, "Explorer", "Show in Explorer");
                    if tool(ui, compact, explorer) {
                        cmd = Some(LoreCmd::Explorer);
                    }
                    let terminal = Tool::new(
                        Icon::Terminal,
                        "Terminal",
                        "Open a terminal in the repository",
                    );
                    if tool(ui, compact, terminal) {
                        cmd = Some(LoreCmd::Terminal);
                    }
                });
            });
        });
    if let Some(c) = cmd {
        // The menu disables these; a toolbar button says why instead.
        if snap.unfinished()
            && matches!(
                c,
                LoreCmd::Sync | LoreCmd::Push | LoreCmd::Merge(_) | LoreCmd::NewBranch
            )
        {
            tab.info(format!(
                "A {} is in progress: commit or abort it first.",
                tab.ops.unfinished(snap)
            ));
        } else {
            tab.exec(&ui.ctx().clone(), c, shared);
        }
    }
}
