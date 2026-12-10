#[cfg(any(target_arch = "wasm32", test))]
use std::cell::RefCell;
#[cfg(any(target_arch = "wasm32", test))]
use std::fmt;

#[cfg(any(target_arch = "wasm32", test))]
use anyhow::Result;
#[cfg(not(target_arch = "wasm32"))]
use gix::diff::blob::unified_diff::{ConsumeHunk, DiffLineKind as GixLineKind, HunkHeader};
#[cfg(any(target_arch = "wasm32", test))]
use gix_imara_diff::{
    Algorithm, Diff, InternedInput, Interner, Token, UnifiedDiffConfig, UnifiedDiffPrinter,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffLineKind {
    Context,
    Addition,
    Deletion,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffStatus {
    Added,
    Modified,
    Deleted,
    Renamed,
    Copied,
}

#[derive(Debug, Clone)]
pub struct DiffLine {
    pub kind: DiffLineKind,
    pub old: Option<u32>,
    pub new: Option<u32>,
    pub text: String,
}

impl DiffLine {
    /// Creates a diff line with its kind, optional line numbers, and text.
    pub fn new(kind: DiffLineKind, old: Option<u32>, new: Option<u32>, text: String) -> Self {
        Self {
            kind,
            old,
            new,
            text,
        }
    }
}

#[derive(Debug, Clone)]
pub struct DiffHunk {
    pub old_start: u32,
    pub old_lines: u32,
    pub new_start: u32,
    pub new_lines: u32,
    pub lines: Vec<DiffLine>,
}

impl DiffHunk {
    /// Creates a hunk spanning the given old and new ranges.
    pub fn new(
        old_start: u32,
        old_lines: u32,
        new_start: u32,
        new_lines: u32,
        lines: Vec<DiffLine>,
    ) -> Self {
        Self {
            old_start,
            old_lines,
            new_start,
            new_lines,
            lines,
        }
    }
}

#[derive(Debug, Clone)]
pub struct FileDiff {
    pub path: String,
    pub old_path: Option<String>,
    pub status: DiffStatus,
    pub insertions: usize,
    pub deletions: usize,
    pub binary: bool,
    pub hunks: Vec<DiffHunk>,
}

impl FileDiff {
    /// Creates a file diff; `old_path` is the rename or copy source and `binary` files have no hunks.
    pub fn new(
        path: String,
        old_path: Option<String>,
        status: DiffStatus,
        insertions: usize,
        deletions: usize,
        binary: bool,
        hunks: Vec<DiffHunk>,
    ) -> Self {
        Self {
            path,
            old_path,
            status,
            insertions,
            deletions,
            binary,
            hunks,
        }
    }
}

#[derive(Debug, Clone)]
pub struct CommitDiff {
    pub files: Vec<FileDiff>,
}

impl CommitDiff {
    /// Creates a commit diff from its files.
    pub fn new(files: Vec<FileDiff>) -> Self {
        Self { files }
    }
}

pub(crate) struct HunkBuilder {
    old_start: u32,
    old_lines: u32,
    new_start: u32,
    new_lines: u32,
    old: u32,
    new: u32,
    lines: Vec<DiffLine>,
    insertions: usize,
    deletions: usize,
}

impl HunkBuilder {
    /// Starts a hunk spanning the given old and new ranges.
    pub(crate) fn new(old_start: u32, old_lines: u32, new_start: u32, new_lines: u32) -> Self {
        Self {
            old_start,
            old_lines,
            new_start,
            new_lines,
            old: old_start,
            new: new_start,
            lines: Vec::new(),
            insertions: 0,
            deletions: 0,
        }
    }

    /// Appends a line, numbering it and counting insertions and deletions.
    pub(crate) fn push(&mut self, kind: DiffLineKind, text: impl Into<String>) {
        let (old_no, new_no) = match kind {
            DiffLineKind::Context => {
                let numbers = (Some(self.old), Some(self.new));
                self.old += 1;
                self.new += 1;
                numbers
            }
            DiffLineKind::Addition => {
                self.insertions += 1;
                let number = Some(self.new);
                self.new += 1;
                (None, number)
            }
            DiffLineKind::Deletion => {
                self.deletions += 1;
                let number = Some(self.old);
                self.old += 1;
                (number, None)
            }
        };

        self.lines
            .push(DiffLine::new(kind, old_no, new_no, text.into()));
    }

    /// Finishes the hunk and returns it with its insertion and deletion counts.
    pub(crate) fn finish(self) -> (DiffHunk, usize, usize) {
        let hunk = DiffHunk::new(
            self.old_start,
            self.old_lines,
            self.new_start,
            self.new_lines,
            self.lines,
        );
        (hunk, self.insertions, self.deletions)
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) struct HunkCollector<'a> {
    hunks: &'a mut Vec<DiffHunk>,
    insertions: &'a mut usize,
    deletions: &'a mut usize,
}

#[cfg(not(target_arch = "wasm32"))]
impl<'a> HunkCollector<'a> {
    /// Collects hunks into `hunks` while counting `insertions` and `deletions`.
    pub(crate) fn new(
        hunks: &'a mut Vec<DiffHunk>,
        insertions: &'a mut usize,
        deletions: &'a mut usize,
    ) -> Self {
        Self {
            hunks,
            insertions,
            deletions,
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl ConsumeHunk for HunkCollector<'_> {
    type Out = ();

    /// Consumes one hunk, tracking line numbers and insertion/deletion counts.
    fn consume_hunk(
        &mut self,
        header: HunkHeader,
        lines: &[(GixLineKind, &[u8])],
    ) -> std::io::Result<()> {
        let mut builder = HunkBuilder::new(
            header.before_hunk_start,
            header.before_hunk_len,
            header.after_hunk_start,
            header.after_hunk_len,
        );

        for (kind, content) in lines {
            let kind = match kind {
                GixLineKind::Context => DiffLineKind::Context,
                GixLineKind::Remove => DiffLineKind::Deletion,
                GixLineKind::Add => DiffLineKind::Addition,
            };
            builder.push(kind, String::from_utf8_lossy(content).into_owned());
        }

        let (hunk, insertions, deletions) = builder.finish();
        *self.insertions += insertions;
        *self.deletions += deletions;
        self.hunks.push(hunk);

        Ok(())
    }

    /// Marks the end of the unified diff stream.
    fn finish(self) {}
}

/// Diffs two blob versions into unified hunks; binary files report no hunks.
#[cfg(any(target_arch = "wasm32", test))]
pub(crate) fn blob_diff(old: &[u8], new: &[u8]) -> Result<(bool, Vec<DiffHunk>, usize, usize)> {
    use crate::protocol::is_binary;

    if is_binary(old) || is_binary(new) {
        return Ok((true, Vec::new(), 0, 0));
    }

    let input = InternedInput::new(old, new);
    let mut diff = Diff::compute(Algorithm::Histogram, &input);
    diff.postprocess_lines(&input);
    let sink = HunkSink {
        interner: &input.interner,
        state: RefCell::new(HunkSinkState::default()),
    };
    diff.unified_diff(&sink, UnifiedDiffConfig::default(), &input)
        .to_string();

    let mut state = sink.state.into_inner();
    state.close_group();
    Ok((false, state.hunks, state.insertions, state.deletions))
}

#[cfg(any(target_arch = "wasm32", test))]
#[derive(Default)]
struct HunkSinkState {
    /// The header of the group being collected.
    header: Option<(u32, u32, u32, u32)>,
    /// Context lines still owed to the open group; its header precedes them.
    trailing: u32,
    lines: Vec<(DiffLineKind, String)>,
    hunks: Vec<DiffHunk>,
    insertions: usize,
    deletions: usize,
}

#[cfg(any(target_arch = "wasm32", test))]
impl HunkSinkState {
    fn push(&mut self, kind: DiffLineKind, token: &[u8]) {
        self.lines
            .push((kind, String::from_utf8_lossy(token).into_owned()));
    }

    fn context(&mut self, token: &[u8]) {
        self.push(DiffLineKind::Context, token);
        if self.header.is_some() {
            self.trailing = self.trailing.saturating_sub(1);
            if self.trailing == 0 {
                self.close_group();
            }
        }
    }

    /// A header arrives before its group's trailing context lines, so the group stays open.
    fn open_group(&mut self, header: (u32, u32, u32, u32)) {
        let context = self
            .lines
            .iter()
            .filter(|(kind, _)| *kind == DiffLineKind::Context)
            .count() as u32;
        let deletions = self
            .lines
            .iter()
            .filter(|(kind, _)| *kind == DiffLineKind::Deletion)
            .count() as u32;
        self.trailing = header.1.saturating_sub(context + deletions);
        self.header = Some(header);
        if self.trailing == 0 {
            self.close_group();
        }
    }

    fn close_group(&mut self) {
        let Some((start_before, len_before, start_after, len_after)) = self.header.take() else {
            return;
        };
        // Header offsets are zero-based, the builder numbers its first line `old_start`.
        let mut builder =
            HunkBuilder::new(start_before + 1, len_before, start_after + 1, len_after);
        for (kind, text) in self.lines.drain(..) {
            builder.push(kind, text);
        }
        let (hunk, insertions, deletions) = builder.finish();
        self.hunks.push(hunk);
        self.insertions += insertions;
        self.deletions += deletions;
    }
}

#[cfg(any(target_arch = "wasm32", test))]
struct HunkSink<'a> {
    interner: &'a Interner<&'a [u8]>,
    state: RefCell<HunkSinkState>,
}

#[cfg(any(target_arch = "wasm32", test))]
impl UnifiedDiffPrinter for HunkSink<'_> {
    fn display_header(
        &self,
        _: impl fmt::Write,
        start_before: u32,
        start_after: u32,
        len_before: u32,
        len_after: u32,
    ) -> fmt::Result {
        self.state
            .borrow_mut()
            .open_group((start_before, len_before, start_after, len_after));
        Ok(())
    }

    fn display_context_token(&self, _: impl fmt::Write, token: Token) -> fmt::Result {
        self.state.borrow_mut().context(self.interner[token]);
        Ok(())
    }

    fn display_hunk(
        &self,
        mut f: impl fmt::Write,
        before: &[Token],
        after: &[Token],
    ) -> fmt::Result {
        // The printer shows a group's header only once the group's buffer holds output.
        f.write_str("\n")?;
        let mut state = self.state.borrow_mut();
        for token in before {
            state.push(DiffLineKind::Deletion, self.interner[*token]);
        }
        for token in after {
            state.push(DiffLineKind::Addition, self.interner[*token]);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use anyhow::Result;

    use super::{DiffHunk, DiffLineKind, blob_diff};

    fn outline(hunk: &DiffHunk) -> Vec<(DiffLineKind, Option<u32>, Option<u32>, &str)> {
        hunk.lines
            .iter()
            .map(|line| (line.kind, line.old, line.new, line.text.as_str()))
            .collect()
    }

    #[test]
    fn blob_diff_groups_hunks_with_context_and_line_numbers() -> Result<()> {
        let old = (1..=10)
            .map(|line| format!("l{line}\n"))
            .collect::<String>();
        let mut new: Vec<String> = (1..=10).map(|line| format!("l{line}\n")).collect();
        new[0] = "L1\n".to_owned();
        new[9] = "L10\n".to_owned();
        let new = new.concat();
        let (binary, hunks, insertions, deletions) = blob_diff(old.as_bytes(), new.as_bytes())?;
        assert!(!binary);
        assert_eq!((insertions, deletions), (2, 2));
        assert_eq!(hunks.len(), 2);

        let (first, last) = (&hunks[0], &hunks[1]);
        assert_eq!(
            (
                first.old_start,
                first.old_lines,
                first.new_start,
                first.new_lines
            ),
            (1, 4, 1, 4)
        );
        assert_eq!(
            (
                last.old_start,
                last.old_lines,
                last.new_start,
                last.new_lines
            ),
            (7, 4, 7, 4)
        );
        assert_eq!(
            outline(first),
            [
                (DiffLineKind::Deletion, Some(1), None, "l1\n"),
                (DiffLineKind::Addition, None, Some(1), "L1\n"),
                (DiffLineKind::Context, Some(2), Some(2), "l2\n"),
                (DiffLineKind::Context, Some(3), Some(3), "l3\n"),
                (DiffLineKind::Context, Some(4), Some(4), "l4\n"),
            ]
        );
        assert_eq!(
            outline(last),
            [
                (DiffLineKind::Context, Some(7), Some(7), "l7\n"),
                (DiffLineKind::Context, Some(8), Some(8), "l8\n"),
                (DiffLineKind::Context, Some(9), Some(9), "l9\n"),
                (DiffLineKind::Deletion, Some(10), None, "l10\n"),
                (DiffLineKind::Addition, None, Some(10), "L10\n"),
            ]
        );
        Ok(())
    }

    #[test]
    fn blob_diff_marks_binary_and_identical_files() -> Result<()> {
        let (binary, hunks, insertions, deletions) = blob_diff(b"a\0b", b"c")?;
        assert!(binary);
        assert!(hunks.is_empty());
        assert_eq!((insertions, deletions), (0, 0));
        let (binary, hunks, insertions, deletions) = blob_diff(b"same\n", b"same\n")?;
        assert!(!binary);
        assert_eq!((hunks.len(), insertions, deletions), (0, 0, 0));
        let (_, hunks, _, _) = blob_diff(b"a\n", b"")?;
        assert_eq!(hunks.len(), 1);
        assert_eq!((hunks[0].old_start, hunks[0].old_lines), (1, 1));
        Ok(())
    }
}
