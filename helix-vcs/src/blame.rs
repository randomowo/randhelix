use std::path::Path;

use anyhow::Result;
use helix_core::{encoding::Encoding, line_ending::line_without_line_ending, Rope};
use imara_diff::{Algorithm, Diff, InternedInput, Interner};

#[derive(Clone, Debug)]
pub struct BlameCommit {
    pub id: String,
    pub author: String,
    pub email: String,
    pub date: String,
    pub summary: String,
    pub message: String,
}

impl BlameCommit {
    /// Load the changes against the commit's first parent, or against an empty tree for a root commit.
    pub fn patch(&self, file: &Path, trust_full: bool) -> Result<String> {
        #[cfg(feature = "git")]
        return crate::git::commit_patch(file, trust_full, &self.id);

        #[cfg(not(feature = "git"))]
        {
            let _ = (file, trust_full);
            anyhow::bail!("Git support is disabled");
        }
    }
}

#[derive(Debug, Default)]
pub struct Blame {
    pub(crate) text: Rope,
    pub(crate) commits: Vec<BlameCommit>,
    pub(crate) lines: Vec<usize>,
}

#[derive(Default)]
pub struct BlameLines(Vec<Option<usize>>);

impl BlameLines {
    pub fn get(&self, buffer_line: usize) -> Option<usize> {
        self.0.get(buffer_line).copied().flatten()
    }
}

pub(crate) const MAX_BLAME_LINES: usize = 1_000_000;
pub(crate) const MAX_BLAME_BYTES: usize = 64 * 1024 * 1024;

pub(crate) fn line_count(text: &Rope) -> usize {
    text.len_lines() - usize::from(text.line(text.len_lines() - 1).len_bytes() == 0)
}

impl Blame {
    pub fn load(file: &Path, trust_full: bool, encoding: &'static Encoding) -> Result<Self> {
        #[cfg(feature = "git")]
        return crate::git::blame(file, trust_full, encoding);

        #[cfg(not(feature = "git"))]
        {
            let _ = (file, trust_full, encoding);
            anyhow::bail!("Git support is disabled");
        }
    }

    pub fn line(&self, head_line: usize) -> Option<&BlameCommit> {
        self.commits.get(*self.lines.get(head_line)?)
    }

    /// Map only unchanged lines back to HEAD. Ignore line-ending conversions in the working tree.
    pub fn map_lines(&self, text: &Rope) -> BlameLines {
        if self.lines.is_empty()
            || text.len_lines() > MAX_BLAME_LINES
            || text.len_bytes() > MAX_BLAME_BYTES
        {
            return BlameLines::default();
        }

        let head = self.text.slice(..);
        let buffer = text.slice(..);
        let line_count = line_count(text);
        let mut input = InternedInput {
            before: Vec::with_capacity(self.lines.len()),
            after: Vec::with_capacity(line_count),
            interner: Interner::new(self.lines.len() + line_count),
        };
        input
            .update_before((0..self.lines.len()).map(|line| line_without_line_ending(&head, line)));
        input.update_after((0..line_count).map(|line| line_without_line_ending(&buffer, line)));
        let diff = Diff::compute(Algorithm::Histogram, &input);

        let mut lines = vec![None; line_count];
        let (mut before, mut after) = (0, 0);
        for hunk in diff.hunks() {
            for entry in &mut lines[after..hunk.after.start as usize] {
                *entry = Some(before);
                before += 1;
            }
            before = hunk.before.end as usize;
            after = hunk.after.end as usize;
        }
        for (index, entry) in lines[after..].iter_mut().enumerate() {
            *entry = Some(before + index);
        }
        BlameLines(lines)
    }
}
