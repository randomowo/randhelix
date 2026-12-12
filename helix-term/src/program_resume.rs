use std::{
    fmt::Write as _,
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, BufReader, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use base64::{engine::general_purpose::STANDARD, Engine};
use helix_core::{coords_at_pos, Position};
use helix_stdx::env::{current_working_dir, OSC7577_TOKEN};
use helix_view::Editor;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tempfile::Builder;
use tokio::time::{self, Instant, Interval, MissedTickBehavior};

use crate::args::Args;

const MAX_REPORT_BYTES: usize = 2048;
const SESSION_PREFIX: &str = "session-";
const SESSION_ID_LEN: usize = 16;
const SESSION_MAX_AGE: Duration = Duration::from_secs(30 * 24 * 60 * 60);
const SESSION_REFRESH: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct OpenFile {
    path: PathBuf,
    row: usize,
    col: usize,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Snapshot {
    cwd: PathBuf,
    files: Vec<OpenFile>,
}

impl Snapshot {
    fn capture(editor: &Editor) -> Self {
        let focused_view = editor.tree.try_get(editor.tree.focus);
        let mut files: Vec<_> = editor
            .documents()
            .filter_map(|doc| {
                let path = doc.path()?;
                path.to_str()?;
                let text = doc.text().slice(..);
                let selections = doc.selections();
                let visible_view = focused_view
                    .filter(|view| view.doc == doc.id())
                    .or_else(|| {
                        editor
                            .tree
                            .views()
                            .find_map(|(view, _)| (view.doc == doc.id()).then_some(view))
                    });
                let selection = visible_view
                    .and_then(|view| selections.get(&view.id))
                    .or_else(|| selections.get(&editor.tree.focus))
                    .or_else(|| selections.values().next());
                let Position { row, col } = selection
                    .map(|sel| coords_at_pos(text, sel.primary().cursor(text)))
                    .unwrap_or_default();
                Some((
                    doc.id(),
                    OpenFile {
                        path: path.into(),
                        row,
                        col,
                    },
                ))
            })
            .collect();
        files.sort_by_key(|(id, _)| Some(*id) != focused_view.map(|view| view.doc));
        Self {
            cwd: current_working_dir(),
            files: files.into_iter().map(|(_, file)| file).collect(),
        }
    }

    fn apply(self, args: &mut Args) {
        if self.cwd.is_absolute() && self.cwd.is_dir() {
            args.working_directory = Some(self.cwd);
        }
        args.files = self
            .files
            .into_iter()
            .filter(|file| file.path.is_absolute() && file.path.is_file())
            .map(|file| (file.path, vec![Position::new(file.row, file.col)]))
            .collect();
    }
}

fn state_dir() -> io::Result<PathBuf> {
    let path = helix_loader::data_dir().join("program-resume");
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&path)?;
    let metadata = fs::symlink_metadata(&path)?;
    // SAFETY: geteuid has no preconditions.
    if !metadata.is_dir()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o077 != 0
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "resume directory is not private",
        ));
    }
    Ok(path)
}

fn is_session_id(id: &str) -> bool {
    id.strip_prefix(SESSION_PREFIX).is_some_and(|suffix| {
        suffix.len() == SESSION_ID_LEN && suffix.bytes().all(|b| b.is_ascii_alphanumeric())
    })
}

pub(crate) fn load_snapshot(id: &str, args: &mut Args) -> anyhow::Result<()> {
    anyhow::ensure!(is_session_id(id), "invalid resume session ID");
    let file = match File::open(state_dir()?.join(id)) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.into()),
    };
    let snapshot: Snapshot = serde_json::from_reader(BufReader::new(file))?;
    snapshot.apply(args);
    Ok(())
}

fn prune_sessions(dir: &Path) {
    let Ok(entries) = dir.read_dir() else { return };
    for entry in entries.flatten() {
        if entry.file_name().to_str().is_some_and(is_session_id)
            && entry
                .metadata()
                .and_then(|meta| meta.modified())
                .is_ok_and(|mtime| mtime.elapsed().is_ok_and(|age| age > SESSION_MAX_AGE))
        {
            let _ = fs::remove_file(entry.path());
        }
    }
}

pub(crate) struct ProgramResume {
    token: String,
    tty: File,
    executable: PathBuf,
    dir: PathBuf,
    path: Option<PathBuf>,
    saved: Option<(Snapshot, Instant)>,
    last_report_cwd: Option<PathBuf>,
    timer: Interval,
}

impl ProgramResume {
    pub(crate) fn detect() -> Option<Self> {
        if cfg!(feature = "integration") {
            return None;
        }
        let token = std::env::var(OSC7577_TOKEN).ok()?;
        if !(22..=64).contains(&token.len())
            || !token
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        {
            return None;
        }
        let tty = OpenOptions::new().write(true).open("/dev/tty").ok()?;
        let executable = std::env::current_exe().ok()?;
        let dir = state_dir()
            .inspect_err(|err| log::warn!("Program resume disabled: {err}"))
            .ok()?;
        prune_sessions(&dir);
        let period = Duration::from_secs(1);
        let mut timer = time::interval_at(Instant::now() + period, period);
        timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
        Some(Self {
            token,
            tty,
            executable,
            dir,
            path: None,
            saved: None,
            last_report_cwd: None,
            timer,
        })
    }

    pub(crate) async fn tick(resume: &mut Option<Self>) {
        match resume {
            Some(resume) => {
                resume.timer.tick().await;
            }
            None => std::future::pending().await,
        }
    }

    pub(crate) fn update(&mut self, editor: &Editor, force_report: bool) -> anyhow::Result<()> {
        let snapshot = Snapshot::capture(editor);
        if snapshot.cwd.to_str().is_none() {
            if self.last_report_cwd.as_ref() != Some(&snapshot.cwd) {
                self.clear_report()?;
                self.last_report_cwd = Some(snapshot.cwd);
            }
            return Ok(());
        }
        if self
            .saved
            .as_ref()
            .is_none_or(|(saved, when)| *saved != snapshot || when.elapsed() >= SESSION_REFRESH)
        {
            let mut file = Builder::new()
                .prefix(SESSION_PREFIX)
                .rand_bytes(SESSION_ID_LEN)
                .tempfile_in(&self.dir)?;
            serde_json::to_writer(&mut file, &snapshot)?;
            if let Some(path) = &self.path {
                file.persist(path).map_err(|err| err.error)?;
            } else {
                self.path = Some(file.keep().map_err(|err| err.error)?.1);
            }
            self.saved = Some((snapshot, Instant::now()));
        }

        let cwd = &self.saved.as_ref().unwrap().0.cwd;
        if force_report || self.last_report_cwd.as_ref() != Some(cwd) {
            let cwd = cwd.clone();
            let id = self
                .path
                .as_ref()
                .unwrap()
                .file_name()
                .unwrap()
                .to_str()
                .unwrap();
            let now = timestamp()?;
            let command = self
                .executable
                .to_str()
                .zip(cwd.to_str())
                .and_then(|(exe, cwd)| resume_fields([exe, "--resume", id], cwd));
            if let Some(report) = command
                .map(|fields| report(&self.token, std::process::id(), now, &fields))
                .filter(|report| report.len() <= MAX_REPORT_BYTES)
            {
                self.tty.write_all(report.as_bytes())?;
            } else {
                self.clear_report()?;
            }
            self.last_report_cwd = Some(cwd);
        }
        Ok(())
    }

    fn clear_report(&mut self) -> io::Result<()> {
        let report = report(&self.token, std::process::id(), timestamp()?, "clear=1");
        self.tty.write_all(report.as_bytes())
    }

    pub(crate) fn clear(&mut self) -> io::Result<()> {
        self.clear_report()?;
        if let Some(path) = self.path.take() {
            fs::remove_file(path)?;
        }
        Ok(())
    }
}

fn timestamp() -> io::Result<u64> {
    SystemTime::UNIX_EPOCH
        .elapsed()
        .map(|time| time.as_secs())
        .map_err(io::Error::other)
}

fn resume_fields(argv: [&str; 3], cwd: &str) -> Option<String> {
    if !Path::new(argv[0]).is_absolute()
        || !Path::new(cwd).is_absolute()
        || argv
            .iter()
            .chain([&cwd])
            .any(|text| text.chars().any(char::is_control))
    {
        return None;
    }
    let args = argv.map(|arg| STANDARD.encode(arg)).join(",");
    Some(format!("argv={args}:cwd={}", STANDARD.encode(cwd)))
}

fn report(token: &str, pid: u32, time: u64, fields: &str) -> String {
    let body = format!("pid={pid}:time={time}:{fields}");
    let mut sha = Sha256::new();
    sha.update(&body);
    sha.update(b":");
    sha.update(token);
    let mut sequence = format!("\x1b]7577;{body}:mac=");
    for byte in sha.finalize() {
        write!(sequence, "{byte:02x}").unwrap();
    }
    sequence.push_str("\x1b\\");
    sequence
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clear_report_matches_the_specification_example() {
        assert_eq!(report("dummy-token-replace-me", 74877, 1795543200, "clear=1"), "\x1b]7577;pid=74877:time=1795543200:clear=1:mac=c30603369f98fef581a4098be889175b0c74f0641e49f8b25f4326cb38f97c93\x1b\\");
    }

    #[test]
    fn resume_fields_encode_arguments_and_cwd_separately() {
        assert_eq!(
            resume_fields(["/hx", "--resume", "a b"], "/a b").as_deref(),
            Some("argv=L2h4,LS1yZXN1bWU=,YSBi:cwd=L2EgYg==")
        );
        assert!(resume_fields(["/hx", "--resume", "a\x1b"], "/").is_none());
        assert!(resume_fields(["/hx", "--resume", "a"], "relative").is_none());
    }

    #[test]
    fn snapshot_restores_existing_files_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("focused.rs");
        let second = dir.path().join("other file.rs");
        fs::write(&first, "").unwrap();
        fs::write(&second, "").unwrap();
        let snapshot = Snapshot {
            cwd: dir.path().into(),
            files: vec![
                OpenFile {
                    path: first.clone(),
                    row: 7,
                    col: 3,
                },
                OpenFile {
                    path: dir.path().join("deleted.rs"),
                    row: 0,
                    col: 0,
                },
                OpenFile {
                    path: second.clone(),
                    row: 2,
                    col: 0,
                },
            ],
        };
        let data = serde_json::to_vec(&snapshot).unwrap();
        let restored: Snapshot = serde_json::from_slice(&data).unwrap();
        assert_eq!(restored, snapshot);
        let mut args = Args::default();
        restored.apply(&mut args);
        assert_eq!(args.working_directory.as_deref(), Some(dir.path()));
        assert_eq!(
            args.files.into_iter().collect::<Vec<_>>(),
            vec![
                (first, vec![Position::new(7, 3)]),
                (second, vec![Position::new(2, 0)])
            ]
        );
    }

    #[test]
    fn resume_id_cannot_be_a_path() {
        assert!(is_session_id("session-0123456789abcdef"));
        assert!(!is_session_id("session-../../abcdefghij"));
        assert!(!is_session_id("../../session-0123456789abcdef"));
    }
}
