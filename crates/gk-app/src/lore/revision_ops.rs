//! What a Lore tab does with a revision of the history: compare, revert,
//! cherry-pick, restore, reword and search by halves.

use super::dialogs::{LoreDialog, file_list};
use super::{LoreTab, pages, plural};
use crate::dialogs::common::{Ctl, Outcome, Task, error, hint, modal, warning};
use egui::{Context, RichText, Ui};
use gk_core::Load;
use gk_lore::revisions::{Apply, BisectStep, MISSING_FOLDERS, in_missing_folders};
use gk_lore::{LoreSession, LoreSnapshot, Refresh, Revision, RevisionFile, View};
use parking_lot::Mutex;
use std::sync::Arc;

/// The result of an operation of the session. The operation holds the other
/// end until it is over; without a result by then, it failed, and the session
/// has told why. (It may run twice, with a login in between.)
struct Answer<T>(Arc<Mutex<Option<T>>>);

impl<T> Answer<T> {
    fn new() -> (Self, Arc<Mutex<Option<T>>>) {
        let slot = Arc::new(Mutex::new(None));
        (Self(slot.clone()), slot)
    }

    /// `None` while it runs, `Some(None)` when it failed.
    fn poll(&self) -> Option<Option<T>> {
        // Before the look at the value: it may come in between.
        let over = Arc::strong_count(&self.0) == 1;
        let value = self.0.lock().take();
        (over || value.is_some()).then_some(value)
    }
}

/// What goes on over several frames.
#[derive(Default)]
pub struct Ops {
    /// First revision of a comparison.
    mark: Option<Revision>,
    /// The revert or cherry-pick started here, with its message.
    started: Option<Started>,
    pub bisect: Option<Bisect>,
}

struct Started {
    what: Apply,
    message: String,
    /// Whether it stopped at conflicts.
    answer: Option<Answer<bool>>,
    /// It has shown up in the status.
    seen: bool,
}

/// A revision as the search names it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Point {
    hash: String,
    number: i64,
}

impl Point {
    fn of(r: &Revision) -> Self {
        Self {
            hash: r.hash.clone(),
            number: r.number,
        }
    }
}

/// Lore only goes to the middle of a range; the range is kept here.
pub struct Bisect {
    /// Where to go back to at the end.
    branch: String,
    head: String,
    good: Point,
    bad: Point,
    step: Option<BisectStep>,
    /// The range that is asked for, and the answer.
    pending: Option<Pending>,
    ending: Option<Answer<()>>,
}

struct Pending {
    good: Point,
    bad: Point,
    answer: Answer<BisectStep>,
}

/// What the banner of a search offers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BisectState {
    Busy,
    Test,
    /// The user went to another revision meanwhile.
    Elsewhere,
    Found,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BisectAct {
    Good,
    Bad,
    Show,
    End,
}

impl Ops {
    pub fn poll(&mut self, snap: &LoreSnapshot) {
        if let Some(s) = &mut self.started {
            let answer = s.answer.as_ref().and_then(Answer::poll);
            if answer.is_some() {
                s.answer = None;
            }
            s.seen |= snap.applying();
            let over = s.seen && s.answer.is_none() && !snap.applying();
            if over || matches!(answer, Some(None | Some(false))) {
                self.started = None;
            }
        }
        let Some(b) = &mut self.bisect else { return };
        if let Some(answer) = b.pending.as_ref().and_then(|p| p.answer.poll())
            && let Some(p) = b.pending.take()
            && let Some(step) = answer
        {
            (b.good, b.bad, b.step) = (p.good, p.bad, Some(step));
        }
        let ended = b.ending.as_ref().and_then(Answer::poll);
        if ended.is_some() {
            b.ending = None;
        }
        let never_started = b.step.is_none() && b.pending.is_none();
        if ended == Some(Some(())) || never_started {
            self.bisect = None;
        }
    }

    /// The name of what waits for its commit.
    pub fn unfinished(&self, snap: &LoreSnapshot) -> &'static str {
        match self.started.as_ref().map(|s| s.what) {
            _ if !snap.applying() => "merge",
            Some(Apply::Revert) => "revert",
            Some(Apply::CherryPick) => "cherry-pick",
            None => "revert or cherry-pick",
        }
    }

    /// The message to finish a revert or cherry-pick with; empty when it was
    /// started elsewhere.
    pub fn message(&self, snap: &LoreSnapshot) -> Option<String> {
        snap.applying().then(|| {
            self.started
                .as_ref()
                .map(|s| s.message.clone())
                .unwrap_or_default()
        })
    }

    pub fn bisect_text(&self, snap: &LoreSnapshot) -> Option<(String, BisectState)> {
        let b = self.bisect.as_ref()?;
        let Some(step) = b
            .step
            .as_ref()
            .filter(|_| b.pending.is_none() && b.ending.is_none())
        else {
            return Some((
                "Bisect: going to the next revision…".into(),
                BisectState::Busy,
            ));
        };
        let summary = snap
            .history
            .iter()
            .find(|r| r.hash == step.hash)
            .map(|r| format!(" \"{}\"", r.summary()))
            .unwrap_or_default();
        let n = step.number;
        if step.found {
            let t = format!("Bisect: revision #{n}{summary} brought the change.");
            return Some((t, BisectState::Found));
        }
        if snap.op.is_none() && snap.info.revision.as_ref() != Some(&step.hash) && !snap.scanning {
            let t = format!("Bisect: the working copy is not on #{n}, the revision to test.");
            return Some((t, BisectState::Elsewhere));
        }
        let t = format!(
            "Bisect between #{} (good) and #{} (bad): test #{n}{summary}.",
            b.good.number, b.bad.number
        );
        Some((t, BisectState::Test))
    }
}

pub fn bisect_buttons(ui: &mut Ui, state: BisectState) -> Option<BisectAct> {
    let mut act = None;
    // From the right to the left.
    ui.add_enabled_ui(state != BisectState::Busy, |ui| {
        let end = ui
            .button("End bisect")
            .on_hover_text("Go back to the newest revision of the branch");
        if end.clicked() {
            act = Some(BisectAct::End);
        }
    });
    if state == BisectState::Found && ui.button("Show in History").clicked() {
        act = Some(BisectAct::Show);
    }
    if state == BisectState::Test {
        for (label, tip, a) in [
            ("Bad", "This revision has the change", BisectAct::Bad),
            (
                "Good",
                "This revision does not have it yet",
                BisectAct::Good,
            ),
        ] {
            if ui.button(label).on_hover_text(tip).clicked() {
                act = Some(a);
            }
        }
    }
    if state == BisectState::Busy {
        ui.spinner();
    }
    act
}

pub fn bisect_step(tab: &mut LoreTab, act: BisectAct) {
    let Some(b) = &mut tab.ops.bisect else { return };
    let Some(step) = b.step.clone() else { return };
    let here = Point {
        hash: step.hash.clone(),
        number: step.number,
    };
    match act {
        BisectAct::Good => ask_step(&tab.session, b, here, b.bad.clone()),
        BisectAct::Bad => ask_step(&tab.session, b, b.good.clone(), here),
        BisectAct::Show => {
            let snap = tab.session.snapshot();
            pages::jump(tab, &snap, step.hash);
        }
        BisectAct::End => {
            let (answer, done) = Answer::new();
            b.ending = Some(answer);
            let (branch, head) = (b.branch.clone(), b.head.clone());
            tab.session
                .run_op("End bisect", Refresh::ALL, move |l, c, e| {
                    l.go_to_newest(&branch, &head, c, e)?;
                    *done.lock() = Some(());
                    Ok(String::new())
                });
        }
    }
}

fn ask_step(s: &LoreSession, b: &mut Bisect, good: Point, bad: Point) {
    let (answer, out) = Answer::new();
    let (g, h) = (good.hash.clone(), bad.hash.clone());
    b.pending = Some(Pending { good, bad, answer });
    s.run_op("Bisect", Refresh::ALL, move |l, c, e| {
        *out.lock() = Some(l.bisect(&g, &h, c, e)?);
        Ok(String::new())
    });
}

/// Back to the newest revision of the branch.
pub fn newest(tab: &LoreTab, snap: &LoreSnapshot) {
    let Some((hash, _)) = snap.newer_here() else {
        return;
    };
    let (branch, hash) = (snap.info.branch.clone(), hash.to_string());
    tab.session.run_op(
        format!("Go to the newest revision of {branch}"),
        Refresh::ALL,
        move |l, c, e| l.go_to_newest(&branch, &hash, c, e).map(|_| String::new()),
    );
}

/// What the menu of a revision offers.
#[derive(Debug, Clone, PartialEq)]
pub enum Act {
    Mark,
    Compare(Box<(Revision, Revision)>),
    Apply(Apply),
    Restore,
    Amend,
    Bisect,
}

/// The list shows revisions of the current branch that are here.
fn on_branch(snap: &LoreSnapshot) -> bool {
    let q = &snap.history_query;
    !q.remote && q.branch.as_ref().is_none_or(|b| *b == snap.info.branch)
}

/// Why the message of `r` cannot be changed.
fn why_no_amend(snap: &LoreSnapshot, r: &Revision) -> Option<&'static str> {
    let i = &snap.info;
    if i.revision.as_ref() != Some(&r.hash) || i.revision != i.local {
        return Some("Lore can change only the message of the newest revision");
    }
    if snap.unfinished() {
        return Some("Finish what is in progress first");
    }
    let Some(s) = snap.remote.status.as_ref().filter(|_| snap.remote.online()) else {
        return Some("Only the server can tell whether this revision is pushed");
    };
    let pushed = s.remote_branch_exists && !s.local_ahead
        || s.remote.as_ref() == Some(&r.hash)
        || r.branch_id != i.branch_id
        || snap
            .remote
            .branches
            .iter()
            .any(|b| b.latest.as_ref() == Some(&r.hash));
    pushed.then_some("This revision is on the server already")
}

pub fn menu(ui: &mut Ui, ops: &Ops, snap: &LoreSnapshot, r: &Revision) -> Option<Act> {
    let mut act = None;
    let mut entry = |ui: &mut Ui, label: String, why_not: Option<&str>, a: Act| {
        let e = ui
            .add_enabled(why_not.is_none(), egui::Button::new(label))
            .on_disabled_hover_text(why_not.unwrap_or_default());
        if e.clicked() {
            act = Some(a);
            ui.close();
        }
    };
    let here = snap.info.revision.as_ref() == Some(&r.hash);
    let current = snap
        .history
        .iter()
        .find(|x| Some(&x.hash) == snap.info.revision.as_ref());
    if let Some(cur) = current.filter(|_| !here) {
        let label = format!("Compare with #{} (the working copy's)", cur.number);
        entry(
            ui,
            label,
            None,
            Act::Compare(Box::new((r.clone(), cur.clone()))),
        );
    }
    if let Some(m) = ops.mark.as_ref().filter(|m| m.hash != r.hash) {
        // The older one first, whichever was chosen first.
        let (a, b) = if m.number <= r.number { (m, r) } else { (r, m) };
        let label = format!("Compare with #{} (selected)", m.number);
        entry(
            ui,
            label,
            None,
            Act::Compare(Box::new((a.clone(), b.clone()))),
        );
    }
    entry(ui, "Select for comparison".into(), None, Act::Mark);
    ui.separator();
    let incoming = snap.is_incoming(&r.hash);
    let mine = on_branch(snap) && !incoming;
    let not_mine = if incoming {
        "This revision is only on the server: sync first"
    } else {
        "Only for the revisions of the branch you are on"
    };
    let no = (!mine).then_some(not_mine);
    entry(ui, "Revert…".into(), no, Act::Apply(Apply::Revert));
    let no = mine.then_some("It is on this branch already: choose another branch above");
    entry(ui, "Cherry-pick…".into(), no, Act::Apply(Apply::CherryPick));
    let no = if !mine {
        Some(not_mine)
    } else if here {
        Some("The working copy is on this revision")
    } else if r.branch_id != snap.info.branch_id {
        Some("It was made on another branch, and Lore would restore it there")
    } else {
        None
    };
    entry(ui, "Restore this revision…".into(), no, Act::Restore);
    let no = why_no_amend(snap, r);
    entry(ui, "Change the message…".into(), no, Act::Amend);
    let no = if ops.bisect.is_some() {
        Some("A bisect is running")
    } else if !mine || here {
        Some("Choose an older revision of the branch you are on")
    } else {
        None
    };
    entry(ui, "Bisect from here…".into(), no, Act::Bisect);
    act
}

pub fn run(ctx: &Context, tab: &mut LoreTab, snap: &LoreSnapshot, act: Act) {
    let Some(r) = tab
        .history
        .selected
        .as_ref()
        .and_then(|h| snap.revision(h))
        .cloned()
    else {
        return;
    };
    let block = blocked(tab, snap);
    let d = match act {
        Act::Mark => {
            tab.ops.mark = Some(r);
            return;
        }
        Act::Compare(two) => return pages::open_compare(ctx, tab, two.0, two.1),
        Act::Bisect => return ask_bisect(tab, snap, Some(&r)),
        Act::Apply(what) => RevisionDialog::Apply {
            what,
            message: apply_message(what, &r),
            r,
            block,
        },
        Act::Restore => {
            let lore = tab.session.lore().clone();
            let head = snap.info.revision.clone().unwrap_or_default();
            let to = r.hash.clone();
            RevisionDialog::Restore {
                message: format!("Restore revision #{}: {}", r.number, r.summary()),
                files: Task::spawn(ctx, move || {
                    lore.compare(&head, &to).map_err(|e| format!("{e:#}"))
                }),
                block: block.or_else(|| not_equal(snap)),
                r,
            }
        }
        Act::Amend => RevisionDialog::Amend {
            message: r.message.clone(),
            r,
        },
    };
    tab.dialog = Some(LoreDialog::Revision(d));
}

/// Opens the start of a search, from `good` or the oldest loaded revision to
/// the newest one.
pub fn ask_bisect(tab: &mut LoreTab, snap: &LoreSnapshot, good: Option<&Revision>) {
    if !on_branch(snap) {
        tab.info("Choose the branch you are on in History first.");
        return;
    }
    let block = blocked(tab, snap);
    tab.dialog = Some(LoreDialog::Revision(RevisionDialog::Bisect {
        good: good.map(|g| g.number.to_string()).unwrap_or_default(),
        bad: snap.info.number.to_string(),
        block,
    }));
}

fn apply_message(what: Apply, r: &Revision) -> String {
    match what {
        Apply::Revert => format!(
            "Revert \"{}\"\n\nThis takes back revision #{} ({}).",
            r.summary(),
            r.number,
            crate::util::short_id(&r.hash)
        ),
        Apply::CherryPick => r.message.trim().to_string(),
    }
}

/// Why nothing can be committed on top of the working copy now.
fn blocked(tab: &LoreTab, snap: &LoreSnapshot) -> Option<String> {
    let i = &snap.info;
    if let Some(e) = &snap.status_error {
        return Some(format!("The state of the files is not known: {e}"));
    }
    if snap.unfinished() {
        return Some(format!(
            "A {} is in progress. Commit or abort it first.",
            tab.ops.unfinished(snap)
        ));
    }
    if i.revision != i.local {
        return Some(format!(
            "The working copy is not on the newest revision of {}.",
            i.branch
        ));
    }
    if !snap.files.staged.is_empty() {
        return Some("Files are staged. Commit or unstage them first.".into());
    }
    let gone = in_missing_folders(&tab.root, &snap.files);
    (!gone.is_empty()).then(|| MISSING_FOLDERS.to_string())
}

/// Lore restores on the server as well.
fn not_equal(snap: &LoreSnapshot) -> Option<String> {
    let r = &snap.remote;
    if !r.online() {
        return Some("Lore needs the server to restore a revision, and it does not answer.".into());
    }
    let same = r
        .status
        .as_ref()
        .is_some_and(|s| s.remote == snap.info.revision);
    (!same).then(|| {
        format!(
            "{} is not the same here and on the server. Sync and push first.",
            snap.info.branch
        )
    })
}

/// Files of a revision this copy does not have on disk. Lore leaves them out
/// without a word.
fn outside<'a>(view: &View, files: &'a [RevisionFile]) -> Vec<&'a str> {
    let View::Folders(f) = view else {
        return Vec::new();
    };
    files
        .iter()
        .filter(|x| x.path.rsplit_once('/').is_some_and(|(d, _)| !f.has(d)))
        .map(|x| x.path.as_str())
        .collect()
}

pub enum RevisionDialog {
    Apply {
        what: Apply,
        r: Revision,
        message: String,
        /// Why it cannot be done.
        block: Option<String>,
    },
    Restore {
        r: Revision,
        message: String,
        /// What it changes.
        files: Task<Result<Vec<RevisionFile>, String>>,
        block: Option<String>,
    },
    Amend {
        r: Revision,
        message: String,
    },
    Bisect {
        good: String,
        bad: String,
        block: Option<String>,
    },
}

fn name(r: &Revision) -> RichText {
    RichText::new(format!("#{}  {}", r.number, r.summary())).strong()
}

fn message_box(ui: &mut Ui, ctl: &mut Ctl, message: &mut String) {
    ui.add_space(4.0);
    ui.label("Message:");
    let e = ui.add(
        egui::TextEdit::multiline(message)
            .desired_rows(4)
            .desired_width(f32::INFINITY),
    );
    ctl.focus(&e);
    ctl.multiline(&e);
    if message.trim().is_empty() {
        ctl.invalid();
    }
}

fn show_block(ui: &mut Ui, ctl: &mut Ctl, block: &Option<String>) {
    if let Some(b) = block {
        error(ui, b.clone());
        ctl.invalid();
    }
}

impl RevisionDialog {
    /// Returns false when it should close.
    pub fn show(&mut self, ctx: &Context, tab: &mut LoreTab, snap: &LoreSnapshot) -> bool {
        let out = match self {
            RevisionDialog::Apply {
                what,
                r,
                message,
                block,
            } => {
                let (what, branch) = (*what, &snap.info.branch);
                let details = snap
                    .view
                    .is_partial()
                    .then(|| tab.session.revision_details(&r.hash));
                let label = what.label();
                let (out, ()) = modal(ctx, "lore-apply", label, 520.0, label, |ui, ctl| {
                    ui.label(match what {
                        Apply::Revert => {
                            format!("Takes the change of this revision back on {branch}:")
                        }
                        Apply::CherryPick => {
                            format!("Makes the change of this revision on {branch} too:")
                        }
                    });
                    ui.label(name(r));
                    if r.is_merge() {
                        hint(
                            ui,
                            "A merge: this is everything it brought into its branch.",
                        );
                    }
                    message_box(ui, ctl, message);
                    hint(
                        ui,
                        "Lore commits it at once, here only. With conflicts the files wait for \
                         you in File Status.",
                    );
                    show_block(ui, ctl, block);
                    partial_note(ui, ctl, &snap.view, details);
                });
                if out == Outcome::Ok {
                    let (hash, m) = (r.hash.clone(), message.trim().to_string());
                    let (answer, done) = Answer::new();
                    tab.ops.started = Some(Started {
                        what,
                        message: m.clone(),
                        answer: Some(answer),
                        seen: false,
                    });
                    let label = format!("{} #{}", what.label(), r.number);
                    tab.session.run_op(label, Refresh::ALL, move |l, c, e| {
                        // Conflicts are told by the banner.
                        *done.lock() = Some(l.apply(what, &hash, &m, c, e)?);
                        Ok(String::new())
                    });
                }
                out
            }
            RevisionDialog::Restore {
                r,
                message,
                files,
                block,
            } => {
                let branch = &snap.info.branch;
                let title = "Restore a revision";
                let ok = "Restore and push";
                let (out, ()) = modal(ctx, "lore-restore", title, 520.0, ok, |ui, ctl| {
                    ctl.danger = true;
                    ctl.enter_ok = false;
                    ui.label(format!("{branch} gets the files as they were in:"));
                    ui.label(name(r));
                    match files.poll() {
                        None => {
                            ui.spinner();
                            ctl.invalid();
                        }
                        Some(Err(e)) => {
                            error(ui, e.clone());
                            ctl.invalid();
                        }
                        Some(Ok(f)) => {
                            let n = f.len();
                            ui.label(format!(
                                "{n} file{} change{}:",
                                plural(n),
                                if n == 1 { "s" } else { "" }
                            ));
                            file_list(ui, f.iter().map(|f| f.path.clone()));
                        }
                    }
                    message_box(ui, ctl, message);
                    warning(
                        ui,
                        "Lore puts the new revision on the server at once: everybody gets it \
                         with the next sync. The revisions in between stay in the history.",
                    );
                    if snap.view.is_partial() {
                        warning(ui, "Only the folders this copy has on disk are restored.");
                    }
                    show_block(ui, ctl, block);
                });
                if out == Outcome::Ok {
                    let (hash, m) = (r.hash.clone(), message.trim().to_string());
                    let label = format!("Restore #{}", r.number);
                    tab.session.run_op(label, Refresh::ALL, move |l, c, e| {
                        l.restore(&hash, &m, c, e).map(|_| String::new())
                    });
                }
                out
            }
            RevisionDialog::Amend { r, message } => {
                let title = "Change the message";
                let (out, ()) = modal(ctx, "lore-amend", title, 520.0, "Change", |ui, ctl| {
                    ui.label(name(r));
                    message_box(ui, ctl, message);
                    hint(
                        ui,
                        "Only the message changes: Lore cannot add files to a revision. \
                         Staged files stay staged.",
                    );
                    if message.trim() == r.message.trim() {
                        ctl.invalid();
                    }
                    // Pushed or committed over while the dialog was open.
                    show_block(ui, ctl, &why_no_amend(snap, r).map(str::to_string));
                });
                if out == Outcome::Ok {
                    let m = message.trim().to_string();
                    tab.session
                        .run_op("Change the message", Refresh::ALL, move |l, c, e| {
                            l.amend(&m, c, e).map(|_| String::new())
                        });
                }
                out
            }
            RevisionDialog::Bisect { good, bad, block } => {
                let find = |t: &str| {
                    let n: i64 = t.trim().trim_start_matches('#').parse().ok()?;
                    snap.history.iter().find(|r| r.number == n)
                };
                let (out, ()) = modal(ctx, "lore-bisect", "Bisect", 520.0, "Start", |ui, ctl| {
                    ui.label(
                        "Finds the revision that brought a change, for example a bug: Lore goes \
                         to the middle between two revisions, you test it, and so on.",
                    );
                    ui.add_space(4.0);
                    egui::Grid::new("lore-bisect-grid")
                        .num_columns(3)
                        .spacing([8.0, 6.0])
                        .show(ui, |ui| {
                            for (i, (label, t)) in [
                                ("Good (without it):", &mut *good),
                                ("Bad (with it):", &mut *bad),
                            ]
                            .into_iter()
                            .enumerate()
                            {
                                ui.label(label);
                                let e = ui.add(
                                    egui::TextEdit::singleline(t)
                                        .hint_text("number")
                                        .desired_width(70.0),
                                );
                                if i == 0 {
                                    ctl.focus(&e);
                                }
                                match find(t) {
                                    Some(r) => ui.label(r.summary()),
                                    None if t.trim().is_empty() => ui.label(""),
                                    None => ui.label("not in the loaded history"),
                                };
                                ui.end_row();
                            }
                        });
                    match (find(good), find(bad)) {
                        (Some(g), Some(b)) if g.number >= b.number => {
                            error(ui, "The good revision must be older than the bad one.");
                            ctl.invalid();
                        }
                        (Some(_), Some(_)) => {}
                        _ => ctl.invalid(),
                    }
                    if !snap.files.is_clean() {
                        warning(
                            ui,
                            "You have uncommitted changes. They stay, and Lore stops when a \
                             revision to test changes the same files.",
                        );
                    }
                    show_block(ui, ctl, block);
                });
                if out == Outcome::Ok
                    && let (Some(g), Some(b)) = (find(good), find(bad))
                {
                    let (g, b) = (Point::of(g), Point::of(b));
                    let mut run = Bisect {
                        branch: snap.info.branch.clone(),
                        head: snap.info.revision.clone().unwrap_or_default(),
                        good: g.clone(),
                        bad: b.clone(),
                        step: None,
                        pending: None,
                        ending: None,
                    };
                    ask_step(&tab.session, &mut run, g, b);
                    tab.ops.bisect = Some(run);
                }
                out
            }
        };
        out == Outcome::None
    }
}

/// Lore applies only the part of a revision that is on disk here.
fn partial_note(
    ui: &mut Ui,
    ctl: &mut Ctl,
    view: &View,
    details: Option<Load<gk_lore::RevisionDetails>>,
) {
    let Some(d) = details else { return };
    let left_out = match (&d, view) {
        (Load::Ready(d), View::Folders(_)) => {
            let v = outside(view, &d.files);
            if v.is_empty() {
                return;
            }
            v.into_iter().map(str::to_string).collect()
        }
        _ => Vec::new(),
    };
    ctl.enter_ok = false;
    warning(
        ui,
        "This copy has only a part of the repository on disk, and Lore leaves out the rest of \
         the change without a word. To take all of it, choose the folders under Folders on disk \
         first.",
    );
    if !left_out.is_empty() {
        ui.label("Left out:");
        file_list(ui, left_out);
    }
}

#[cfg(test)]
impl Ops {
    /// A search at `step`, for UI tests.
    pub fn sample_bisect(good: &Revision, bad: &Revision, step: BisectStep) -> Self {
        Self {
            bisect: Some(Bisect {
                branch: "main".into(),
                head: bad.hash.clone(),
                good: Point::of(good),
                bad: Point::of(bad),
                step: Some(step),
                pending: None,
                ending: None,
            }),
            ..Default::default()
        }
    }

    /// A revert or cherry-pick that stopped at conflicts.
    pub fn sample_started(what: Apply, message: &str) -> Self {
        Self {
            started: Some(Started {
                what,
                message: message.into(),
                answer: None,
                seen: true,
            }),
            ..Default::default()
        }
    }

    pub fn marked(&self) -> Option<&Revision> {
        self.mark.as_ref()
    }
}
