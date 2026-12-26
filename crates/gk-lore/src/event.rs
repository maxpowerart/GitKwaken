//! The `--json` output of the lore CLI: one `{"tagName": …, "data": {…}}`
//! object per line.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use serde_json::Value;

/// Exit / error codes of lore 0.16 that the client treats specially.
pub mod code {
    pub const NOT_SUPPORTED: i64 = 9;
    pub const NOT_AUTHENTICATED: i64 = 16;
    pub const NOT_AUTHORIZED: i64 = 17;
    pub const TOKEN_NOT_FOUND: i64 = 18;
    pub const DISCONNECTED: i64 = 28;
    pub const NOT_CONNECTED: i64 = 29;
    pub const BRANCH_ADVANCED: i64 = 41;
    pub const LOCAL_MODIFICATIONS: i64 = 44;
    pub const DELETE_PROTECTED: i64 = 47;
}

/// One event. Accessors never fail: a missing or differently typed field
/// reads as empty, so a newer lore that renames something degrades instead
/// of breaking.
#[derive(Debug, Clone, PartialEq)]
pub struct Event {
    pub tag: String,
    pub data: Value,
}

impl Event {
    /// `None` for anything that is not an event (blank lines, plain text).
    pub fn parse(line: &str) -> Option<Event> {
        let line = line.trim().trim_start_matches('\u{feff}');
        if !line.starts_with('{') {
            return None;
        }
        let mut v: Value = serde_json::from_str(line).ok()?;
        let tag = v.get("tagName")?.as_str()?.to_string();
        let data = v.get_mut("data").map(Value::take).unwrap_or(Value::Null);
        Some(Event { tag, data })
    }

    pub fn is(&self, tag: &str) -> bool {
        self.tag == tag
    }

    pub fn str(&self, key: &str) -> &str {
        str_of(&self.data, key)
    }

    pub fn int(&self, key: &str) -> i64 {
        int_of(&self.data, key)
    }

    pub fn flag(&self, key: &str) -> bool {
        flag_of(&self.data, key)
    }
}

pub(crate) fn str_of<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or_default()
}

pub(crate) fn int_of(v: &Value, key: &str) -> i64 {
    match v.get(key) {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or(0),
        Some(Value::String(s)) => s.parse().unwrap_or(0),
        Some(Value::Bool(b)) => *b as i64,
        _ => 0,
    }
}

/// Lore writes booleans both as `true` and as `1`.
pub(crate) fn flag_of(v: &Value, key: &str) -> bool {
    int_of(v, key) != 0
}

/// All events of a finished command; lines that are not events are skipped.
pub fn parse_events(out: &str) -> Vec<Event> {
    out.lines().filter_map(Event::parse).collect()
}

/// Turns the events of one running command into the line of the status bar.
#[derive(Default)]
pub struct Progress {
    speed: Speed,
}

impl Progress {
    /// A short human line for the events worth showing.
    ///
    /// Lore counts files and bytes while it already works on them, and the
    /// totals grow until `discoveryComplete` is set. Until then only what is
    /// done is shown, and no remaining time.
    pub fn text(&mut self, e: &Event, now: Instant) -> Option<String> {
        match e.tag.as_str() {
            "log" if e.str("level") == "info" => {
                Some(e.str("message").lines().next()?.trim().to_string())
            }
            "revisionCommitProgress" => {
                let c = e.data.get("count")?;
                let total = Total::of(c, "fileTotal");
                files("Committed", int_of(c, "fileCount"), total)
            }
            "repositoryCloneProgress" => {
                let c = e.data.get("count")?;
                let total = Total::of(c, "fileCount");
                let line = files("Cloned", int_of(c, "fileComplete"), total)?;
                let done = int_of(c, "bytesTransferred");
                Some(line + &self.bytes(done, Total::of(c, "bytesTotal"), now))
            }
            "revisionSyncProgress" => {
                let mut total = Total::of(&e.data, "fileUpdateTotal");
                total.count += e.int("fileDeleteTotal");
                let done = e.int("fileUpdate") + e.int("fileDelete");
                let line = files("Updated", done, total)?;
                let total = Total::of(&e.data, "bytesUpdateTotal");
                if total.count <= 0 {
                    return Some(line);
                }
                Some(line + &self.bytes(e.int("bytesUpdate"), total, now))
            }
            "fileStageProgress" => {
                let n = int_of(e.data.get("count")?, "totalCount");
                (n > 0).then(|| format!("Staged {n} items"))
            }
            "repositoryInstanceCloneProgress" => {
                let n = e.int("clonedEntryCount") + e.int("copiedFileCount");
                (e.str("phase") == "copying").then(|| format!("Copied {n} files"))
            }
            // A push knows its totals before the first event.
            "branchPushFragmentProgress" => {
                let count = e.int("count");
                let total = Total {
                    count: e.int("bytesTotal"),
                    last: true,
                };
                (count > 0).then(|| {
                    format!("Pushed {} of {count} fragments", e.int("complete"))
                        + &self.bytes(e.int("bytesTransferred"), total, now)
                })
            }
            "authUrl" => Some(login_text(e)),
            _ => None,
        }
    }

    /// `, 1.0 GiB of 4.0 GiB, 50.0 MiB/s, 1 min left`, as far as it is known.
    fn bytes(&mut self, done: i64, total: Total, now: Instant) -> String {
        let speed = self.speed.at(done, now);
        let mut s = format!(", {}", size(done.max(0) as u64));
        if total.last {
            s += &format!(" of {}", size(total.count.max(0) as u64));
        }
        if let Some(v) = speed {
            s += &format!(", {}/s", size(v as u64));
            if total.last && total.count > done {
                s += &format!(", {} left", duration((total.count - done) as f64 / v));
            }
        }
        s
    }
}

/// A total of a progress event; not the `last` word while Lore still counts.
#[derive(Clone, Copy)]
struct Total {
    count: i64,
    last: bool,
}

impl Total {
    fn of(counts: &Value, key: &str) -> Total {
        Total {
            count: int_of(counts, key),
            last: flag_of(counts, "discoveryComplete"),
        }
    }
}

fn files(verb: &str, done: i64, total: Total) -> Option<String> {
    match total {
        Total { count: ..=0, .. } => None,
        Total { count, last: true } => Some(format!("{verb} {done} of {count} files")),
        _ => Some(format!("{verb} {done} files so far")),
    }
}

/// Bytes per second over the last seconds.
#[derive(Default)]
struct Speed {
    seen: VecDeque<(Instant, i64)>,
}

impl Speed {
    const STEP: Duration = Duration::from_millis(500);
    const FIRST: Duration = Duration::from_secs(2);
    const WINDOW: Duration = Duration::from_secs(15);

    /// Notes the bytes done `now`; `None` while there is nothing to tell.
    fn at(&mut self, done: i64, now: Instant) -> Option<f64> {
        // Another command, or another part of it, counts from the start.
        if self.seen.back().is_some_and(|&(_, b)| b > done) {
            self.seen.clear();
        }
        if self
            .seen
            .back()
            .is_none_or(|&(t, _)| now.saturating_duration_since(t) >= Self::STEP)
        {
            self.seen.push_back((now, done));
        }
        while self
            .seen
            .get(1)
            .is_some_and(|&(t, _)| now.saturating_duration_since(t) >= Self::WINDOW)
        {
            self.seen.pop_front();
        }
        let &(t, b) = self.seen.front()?;
        let time = now.saturating_duration_since(t);
        (time >= Self::FIRST && done > b).then(|| (done - b) as f64 / time.as_secs_f64())
    }
}

/// Where the user has to go for a browser login.
pub fn login_text(e: &Event) -> String {
    let code = e.str("userCode");
    if code.is_empty() {
        format!("Log in at {}", e.str("url"))
    } else {
        format!("Log in at {} with code {code}", e.str("url"))
    }
}

/// Powers of 1024, named like Lore names them.
pub fn size(n: u64) -> String {
    let n = n as f64;
    match n {
        ..1024.0 => format!("{n} bytes"),
        ..1048576.0 => format!("{:.1} KiB", n / 1024.0),
        ..1073741824.0 => format!("{:.1} MiB", n / 1048576.0),
        _ => format!("{:.1} GiB", n / 1073741824.0),
    }
}

/// Rounded up: a guess that ends early is the kinder one.
fn duration(seconds: f64) -> String {
    let s = seconds.ceil() as i64;
    let min = (s + 59) / 60;
    if s < 60 {
        format!("{s} s")
    } else if min < 60 {
        format!("{min} min")
    } else {
        format!("{} h {} min", min / 60, min % 60)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_events_and_skips_everything_else() {
        let out = "warning: plain text\n\n{\"tagName\":\"a\",\"data\":{\"x\":1}}\r\n{broken\n\
                   [1]\n{\"data\":{}}\n{\"tagName\":\"noData\"}\n";
        let ev = parse_events(out);
        assert_eq!(ev.len(), 2);
        assert!(ev[0].is("a") && ev[0].flag("x"));
        assert!(ev[1].is("noData") && ev[1].str("x").is_empty() && !ev[1].flag("x"));
    }

    #[test]
    fn accessors_tolerate_other_types() {
        let e = Event::parse(
            r#"{"tagName":"t","data":{"b":true,"n":0,"s":"12","o":{},"f":3.0},"new":1}"#,
        )
        .unwrap();
        assert!(e.flag("b") && !e.flag("n") && !e.flag("o") && !e.flag("gone"));
        assert_eq!((e.int("s"), e.int("f"), e.int("o")), (12, 3, 0));
        assert_eq!(e.str("n"), "");
    }

    #[test]
    fn progress_lines() {
        let p = |s: &str| Progress::default().text(&Event::parse(s).unwrap(), Instant::now());
        assert_eq!(
            p(r#"{"tagName":"revisionCommitProgress","data":{"count":{"fileCount":2,"fileTotal":4,"discoveryComplete":true}}}"#)
                .as_deref(),
            Some("Committed 2 of 4 files")
        );
        assert_eq!(
            p(r#"{"tagName":"revisionCommitProgress","data":{"count":{"fileTotal":0}}}"#),
            None
        );
        assert_eq!(p(r#"{"tagName":"somethingNew","data":{}}"#), None);
        assert_eq!(
            p(r#"{"tagName":"authUrl","data":{"url":"https://id.example/x","userCode":"AB-1"}}"#)
                .as_deref(),
            Some("Log in at https://id.example/x with code AB-1")
        );
    }
}
