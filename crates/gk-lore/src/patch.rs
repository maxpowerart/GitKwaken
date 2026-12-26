//! Turns the unified diff text lore prints into the display model of
//! [`gk_diff`], so Lore diffs render in the same viewer as git ones.

use gk_diff::{FileDiff, Hunk, Line, LineKind};

/// Parses a two-way patch of one file. "Binary files differ" gives a binary
/// diff; text that is no patch at all gives an error rather than an empty view.
pub fn parse(patch: &str, context: u32) -> anyhow::Result<FileDiff> {
    let mut d = FileDiff {
        context,
        ..Default::default()
    };
    if patch.trim().is_empty() {
        return Ok(d);
    }
    let mut in_hunk = false;
    // Lines left on each side of the current hunk: tells a removed line
    // starting with "-- " from a file header.
    let (mut old_left, mut new_left) = (0u32, 0u32);
    let (mut old_no, mut new_no) = (0u32, 0u32);
    for raw in patch.split_inclusive('\n') {
        let line = raw.strip_suffix('\n').unwrap_or(raw);
        if line.starts_with('\\') {
            // "\ No newline at end of file" belongs to the line before it.
            if let Some(l) = d.lines.last_mut() {
                match l.kind {
                    LineKind::Added => l.new_no_eol = true,
                    LineKind::Removed => l.old_no_eol = true,
                    LineKind::Context => {
                        l.old_no_eol = true;
                        l.new_no_eol = true;
                    }
                }
            }
            continue;
        }
        if in_hunk && (old_left > 0 || new_left > 0) {
            // Some tools drop the space of an empty context line.
            let (kind, text) = match line.as_bytes().first() {
                Some(b'+') => (LineKind::Added, &line[1..]),
                Some(b'-') => (LineKind::Removed, &line[1..]),
                Some(b' ') => (LineKind::Context, &line[1..]),
                None => (LineKind::Context, line),
                _ => anyhow::bail!("unexpected line in the diff from lore: {line:?}"),
            };
            let start = d.text.len() as u32;
            d.text.extend_from_slice(text.as_bytes());
            let range = (start, d.text.len() as u32);
            let (mut old, mut new) = (0, 0);
            if kind != LineKind::Added {
                old = old_no;
                old_no += 1;
                old_left = old_left.saturating_sub(1);
            }
            if kind != LineKind::Removed {
                new = new_no;
                new_no += 1;
                new_left = new_left.saturating_sub(1);
            }
            match kind {
                LineKind::Added => d.additions += 1,
                LineKind::Removed => d.deletions += 1,
                LineKind::Context => {}
            }
            let hunk = d.hunks.len() as u32 - 1;
            d.lines.push(Line {
                kind,
                old_no: old,
                new_no: new,
                text: range,
                old_text: range,
                old_no_eol: false,
                new_no_eol: false,
                hunk,
            });
            let end = d.lines.len();
            if let Some(h) = d.hunks.last_mut() {
                h.lines.end = end;
            }
            continue;
        }
        if let Some(h) = hunk_header(line) {
            let at = d.lines.len();
            (old_left, new_left) = (h.1, h.3);
            // "-0,0" (new file) has no first line.
            (old_no, new_no) = (h.0.max(1), h.2.max(1));
            in_hunk = true;
            d.hunks.push(Hunk {
                old_start: h.0,
                old_len: h.1,
                new_start: h.2,
                new_len: h.3,
                lines: at..at,
            });
        } else if line.starts_with("Binary files") {
            d.binary = true;
        }
    }
    // Lore prints small binary files as text.
    if d.text.contains(&0) {
        return Ok(FileDiff {
            binary: true,
            context,
            ..Default::default()
        });
    }
    if d.hunks.is_empty() && !d.binary {
        let first = patch.lines().next().unwrap_or_default();
        // Headers without hunks: only the name or mode changed.
        if !first.starts_with("--- ") {
            anyhow::bail!("lore returned something that is not a diff: {first}");
        }
    }
    if let Some(l) = d.lines.iter().rfind(|l| l.old_no > 0) {
        d.old_lines = l.old_no;
    }
    if let Some(l) = d.lines.iter().rfind(|l| l.new_no > 0) {
        d.new_lines = l.new_no;
    }
    Ok(d)
}

/// `@@ -old[,len] +new[,len] @@…`; an omitted length is 1.
fn hunk_header(line: &str) -> Option<(u32, u32, u32, u32)> {
    let body = line.strip_prefix("@@ -")?;
    let (ranges, _) = body.split_once(" @@")?;
    let (old, new) = ranges.split_once(" +")?;
    let range = |s: &str| -> Option<(u32, u32)> {
        match s.split_once(',') {
            Some((a, b)) => Some((a.parse().ok()?, b.parse().ok()?)),
            None => Some((s.parse().ok()?, 1)),
        }
    };
    let ((a, b), (c, d)) = (range(old)?, range(new)?);
    Some((a, b, c, d))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(d: &FileDiff) -> Vec<(LineKind, u32, u32, String)> {
        d.lines
            .iter()
            .map(|l| (l.kind, l.old_no, l.new_no, d.line_text(l).into_owned()))
            .collect()
    }

    #[test]
    fn matches_the_built_in_diff() {
        let old = "a\nb\nc\nd\ne\nf\ng\nh\ni\nj\nk\nl\n-- sql\nend";
        let new = "a\nB\nc\nd\ne\nf\ng\nh\ni\nj\nk\nl\nl2\nend";
        let want = gk_diff::diff(old.as_bytes(), new.as_bytes(), gk_diff::Options::default());
        let got = parse(&gk_diff::to_unified("x", "x", &want), 3).unwrap();
        assert_eq!(text(&got), text(&want));
        assert_eq!(got.hunks, want.hunks);
        assert_eq!(
            (got.additions, got.deletions),
            (want.additions, want.deletions)
        );
        let eol = |d: &FileDiff| -> Vec<(bool, bool)> {
            d.lines
                .iter()
                .map(|l| (l.old_no_eol, l.new_no_eol))
                .collect()
        };
        assert_eq!(eol(&got), eol(&want));
    }

    #[test]
    fn new_file_zero_context_and_binary() {
        let d = parse("--- /dev/null\n+++ n\n@@ -0,0 +1 @@\n+new\n", 3).unwrap();
        assert_eq!(text(&d), vec![(LineKind::Added, 0, 1, "new".into())]);
        let d = parse("--- a\n+++ a\n@@ -4,0 +5 @@\n+hi\n", 0).unwrap();
        assert_eq!(d.lines[0].new_no, 5);
        assert!(parse("Binary files differ\n", 3).unwrap().binary);
        assert!(parse("", 3).unwrap().is_empty());
        assert!(parse("surprise\n", 3).is_err());
    }
}
