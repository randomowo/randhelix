use std::{fmt::Write as _, ops::ControlFlow, path::Path};

use anyhow::{Context, Result};
use gix::{
    bstr::ByteSlice,
    diff::blob::{
        self, pipeline::Mode, platform::prepare_diff::Operation, unified_diff::ConsumeBinaryHunk,
    },
    object::tree::diff::Change,
    objs::tree::EntryKind,
};

use super::{display_commit_text, get_repo_dir, open_repo};

const MAX_PATCH_BYTES: usize = 32 * 1024;
const MAX_DIFF_BLOB_BYTES: u64 = 512 * 1024;

pub(crate) fn commit_patch(file: &Path, trust_full: bool, commit_id: &str) -> Result<String> {
    let file = gix::path::realpath(file).context("resolve file path")?;
    let repo = open_repo(get_repo_dir(&file)?, trust_full)?.to_thread_local();
    let commit = repo.find_commit(commit_id.parse::<gix::ObjectId>()?)?;
    let previous = match commit.parent_ids().next() {
        Some(parent) => repo.find_commit(parent)?.tree()?,
        None => repo.empty_tree(),
    };
    let mut blobs = repo.diff_resource_cache(Mode::ToGit, Default::default())?;
    blobs.options.skip_internal_diff_if_external_is_configured = false;
    blobs.filter.options.large_file_threshold_bytes = MAX_DIFF_BLOB_BYTES;

    let mut patch = String::new();
    previous
        .changes()?
        .options(|options| {
            options.track_rewrites(Some(gix::diff::Rewrites {
                percentage: None,
                ..Default::default()
            }));
        })
        .for_each_to_obtain_tree(&commit.tree()?, |change| -> Result<_> {
            append_change(&mut patch, change, &mut blobs)?;
            blobs.clear_resource_cache_keep_allocation();
            if patch.len() > MAX_PATCH_BYTES {
                let end = patch.as_bytes()[..MAX_PATCH_BYTES]
                    .iter()
                    .rposition(|&byte| byte == b'\n')
                    .unwrap_or(0);
                patch.truncate(end);
                patch.push_str("\n… Commit diff truncated\n");
                return Ok(ControlFlow::Break(()));
            }
            Ok(ControlFlow::Continue(()))
        })?;
    Ok(patch)
}

fn append_change(
    patch: &mut String,
    change: Change<'_, '_, '_>,
    blobs: &mut blob::Platform,
) -> Result<()> {
    let path = display_commit_text(&change.location().to_str_lossy(), false);
    let mode = change.entry_mode();
    let (old_mode, before, after) = match change {
        Change::Addition { .. } if mode.kind() == EntryKind::Tree => return Ok(()),
        Change::Deletion { .. } if mode.kind() == EntryKind::Tree => return Ok(()),
        Change::Addition { .. } => {
            writeln!(patch, "\nAdded {path} ({:06o})", mode.value())?;
            (mode, "/dev/null".into(), format!("b/{path}"))
        }
        Change::Deletion { .. } => {
            writeln!(patch, "\nDeleted {path} ({:06o})", mode.value())?;
            (mode, format!("a/{path}"), "/dev/null".into())
        }
        Change::Modification {
            previous_entry_mode,
            ..
        } => {
            if mode.kind() == EntryKind::Tree && previous_entry_mode.kind() == EntryKind::Tree {
                return Ok(());
            }
            writeln!(patch, "\nModified {path}")?;
            (
                previous_entry_mode,
                format!("a/{path}"),
                format!("b/{path}"),
            )
        }
        Change::Rewrite {
            source_location,
            source_entry_mode,
            ..
        } => {
            let source = display_commit_text(&source_location.to_str_lossy(), false);
            writeln!(patch, "\nRenamed {source} → {path}")?;
            (
                source_entry_mode,
                format!("a/{source}"),
                format!("b/{path}"),
            )
        }
    };
    if mode != old_mode {
        writeln!(
            patch,
            "Mode {:06o} → {:06o}",
            old_mode.value(),
            mode.value()
        )?;
    }
    if [old_mode.kind(), mode.kind()].contains(&EntryKind::Commit) {
        writeln!(patch, "Submodule commit {}", change.id())?;
    } else if ![old_mode.kind(), mode.kind()].contains(&EntryKind::Tree) {
        let diff = change.diff(blobs)?;
        let prepared = diff.resource_cache.prepare_diff()?;
        if let Operation::InternalDiff { algorithm } = prepared.operation {
            let input = prepared.interned_input();
            let diff = blob::diff_with_slider_heuristics(algorithm, &input);
            let hunks = blob::UnifiedDiff::new(
                &diff,
                &input,
                ConsumeBinaryHunk::new(Vec::new(), "\n"),
                Default::default(),
            )
            .consume()?;
            if !hunks.is_empty() {
                writeln!(patch, "--- {before}\n+++ {after}")?;
                patch.push_str(&display_commit_text(&hunks.to_str_lossy(), true));
            }
        } else {
            patch.push_str("Binary or large file\n");
        }
    }
    Ok(())
}
