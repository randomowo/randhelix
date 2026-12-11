use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use helix_core::{encoding::Encoding, Rope};
use helix_vcs::{Blame, BlameCommit, BlameLines};
use tokio::sync::watch;

#[derive(Default)]
struct Snapshot {
    text: Rope,
    lines: OnceLock<BlameLines>,
}

pub(super) struct DocumentBlame {
    pub trust_full: bool,
    head: Arc<OnceLock<Blame>>,
    snapshot: watch::Sender<Arc<Snapshot>>,
}

impl DocumentBlame {
    pub fn new(path: PathBuf, trust_full: bool, encoding: &'static Encoding, text: &Rope) -> Self {
        let head = Arc::new(OnceLock::new());
        let (snapshot, mut updates) = watch::channel(Arc::new(Snapshot {
            text: text.clone(),
            ..Default::default()
        }));
        let cache = Self {
            trust_full,
            head: head.clone(),
            snapshot,
        };
        tokio::spawn(async move {
            let result =
                tokio::task::spawn_blocking(move || Blame::load(&path, trust_full, encoding)).await;
            match result {
                Ok(Ok(blame)) => head.get_or_init(|| blame),
                Ok(Err(err)) => {
                    log::debug!("Could not load Git blame: {err:#}");
                    return;
                }
                Err(err) => {
                    log::error!("Git blame worker failed: {err}");
                    return;
                }
            };

            while updates.has_changed().is_ok() {
                let snapshot = updates.borrow_and_update().clone();
                let head = Arc::clone(&head);
                let mapped = tokio::task::spawn_blocking(move || {
                    snapshot
                        .lines
                        .get_or_init(|| head.wait().map_lines(&snapshot.text));
                })
                .await;
                if mapped.is_err() {
                    return;
                }
                helix_event::request_redraw();
                if updates.changed().await.is_err() {
                    return;
                }
                // Coalesce edits before diffing the new buffer against HEAD.
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
        });
        cache
    }

    pub fn update(&self, text: &Rope) {
        if !self.snapshot.is_closed() && !self.snapshot.borrow().text.is_instance(text) {
            self.snapshot.send_replace(Arc::new(Snapshot {
                text: text.clone(),
                ..Default::default()
            }));
        }
    }

    pub fn line(&self, text: &Rope, line: usize) -> Option<&BlameCommit> {
        let snapshot = self.snapshot.borrow();
        if !snapshot.text.is_instance(text) {
            return None;
        }
        self.head.get()?.line(snapshot.lines.get()?.get(line)?)
    }
}
