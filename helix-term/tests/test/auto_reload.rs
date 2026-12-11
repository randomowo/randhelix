use std::{fs, io::Write, path::Path, time::Duration};

use helix_core::diagnostic::Severity;
use helix_term::application::Application;
use helix_view::{doc, editor::EditorEvent, input::parse_macro};
use tokio_stream::wrappers::UnboundedReceiverStream;

#[cfg(windows)]
use crossterm::event::{Event, KeyEvent};
#[cfg(not(windows))]
use termina::event::{Event, KeyEvent};

use super::helpers::{test_config, AppBuilder};

fn app_with_auto_reload(path: &Path) -> anyhow::Result<Application> {
    let mut config = test_config();
    config.editor.auto_reload = true;
    AppBuilder::new()
        .with_config(config)
        .with_file(path, None)
        .build()
}

async fn handle_file_changes(app: &mut Application) -> anyhow::Result<()> {
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            let event = app.editor.wait_event().await;
            let files_changed = matches!(event, EditorEvent::FilesChanged(_));
            app.handle_editor_event(event).await;
            if files_changed {
                return;
            }
        }
    })
    .await?;
    Ok(())
}

async fn send_keys(app: &mut Application, keys: &str) -> anyhow::Result<()> {
    let (send, recv) = tokio::sync::mpsc::unbounded_channel();
    for key in parse_macro(keys)? {
        send.send(Ok(Event::Key(KeyEvent::from(key))))?;
    }
    let mut input = UnboundedReceiverStream::new(recv);
    assert!(app.event_loop_until_idle(&mut input).await);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn external_replacements_have_separate_undo_steps() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("watched.txt");
    fs::write(&path, "original\n")?;
    let mut app = app_with_auto_reload(&path)?;
    handle_file_changes(&mut app).await?;

    for text in ["first replacement\n", "second replacement\n"] {
        let mut replacement = tempfile::NamedTempFile::new_in(dir.path())?;
        replacement.write_all(text.as_bytes())?;
        replacement.persist(&path)?;
        handle_file_changes(&mut app).await?;
        let doc = doc!(app.editor);
        assert_eq!(doc.text(), text);
        assert!(!doc.is_modified());
    }

    send_keys(&mut app, "u").await?;
    assert_eq!(doc!(app.editor).text(), "first replacement\n");
    assert!(doc!(app.editor).is_modified());
    send_keys(&mut app, "u").await?;
    assert_eq!(doc!(app.editor).text(), "original\n");
    send_keys(&mut app, "UU").await?;
    assert_eq!(doc!(app.editor).text(), "second replacement\n");
    assert!(!doc!(app.editor).is_modified());
    assert_eq!(fs::read_to_string(path)?, "second replacement\n");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn external_change_preserves_unsaved_edits() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("watched.txt");
    fs::write(&path, "original\n")?;
    let mut app = app_with_auto_reload(&path)?;
    handle_file_changes(&mut app).await?;

    send_keys(&mut app, "ilocal <esc>").await?;
    let original_mtime = fs::metadata(&path)?.modified()?;
    fs::write(&path, "external\n")?;
    fs::File::options()
        .write(true)
        .open(&path)?
        .set_modified(original_mtime)?;
    handle_file_changes(&mut app).await?;
    assert_eq!(doc!(app.editor).text(), "local original\n");
    assert!(doc!(app.editor).is_modified());
    let (message, severity) = app.editor.status_msg.as_ref().unwrap();
    assert_eq!(*severity, Severity::Warning);
    assert!(message.contains("changed on disk with unsaved edits"));

    app.editor.clear_status();
    fs::write(&path, "external\n")?;
    fs::File::options()
        .write(true)
        .open(&path)?
        .set_modified(original_mtime)?;
    handle_file_changes(&mut app).await?;
    assert!(app.editor.status_msg.is_none());

    send_keys(&mut app, ":w<ret>").await?;
    assert_eq!(fs::read_to_string(&path)?, "external\n");
    assert!(doc!(app.editor).is_modified());

    send_keys(&mut app, ":w!<ret>").await?;
    assert!(!doc!(app.editor).is_modified());
    assert_eq!(fs::read_to_string(path)?, "local original\n");
    send_keys(&mut app, "u").await?;
    assert_eq!(doc!(app.editor).text(), "original\n");
    Ok(())
}
