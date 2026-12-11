use std::{fs, path::Path, process::Command, time::Duration};

use helix_term::application::Application;
use helix_view::input::parse_macro;

#[cfg(windows)]
use crossterm::event::Event;
#[cfg(not(windows))]
use termina::Event;

use super::helpers::{run_event_loop_until_idle, test_key_sequences, AppBuilder};

fn git(path: &Path, args: &[&str]) -> anyhow::Result<()> {
    let output = Command::new("git")
        .current_dir(path)
        .args([
            "-c",
            "user.name=Blame Author",
            "-c",
            "user.email=blame@example.com",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()?;
    anyhow::ensure!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

fn screen_contains(app: &Application, text: &str) -> bool {
    let buffer = app.terminal_buffer();
    buffer
        .content
        .chunks(usize::from(buffer.area.width))
        .any(|row| {
            row.iter()
                .map(|cell| cell.symbol.as_str())
                .collect::<String>()
                .contains(text)
        })
}

#[tokio::test(flavor = "multi_thread")]
async fn scroll_long_commit_message_and_patch() -> anyhow::Result<()> {
    let repo = tempfile::tempdir()?;
    let path = repo.path().join("tracked.txt");
    git(repo.path(), &["init"])?;
    fs::write(&path, "committed line\n")?;
    git(repo.path(), &["add", "tracked.txt"])?;
    let body = format!(
        "{}End of the long commit message",
        "A line of commit details that takes up a row.\n".repeat(180)
    );
    git(
        repo.path(),
        &["commit", "-m", "Commit subject", "-m", &body],
    )?;

    let mut app = AppBuilder::new().with_file(&path, None).build()?;
    for key in parse_macro("<space>B")? {
        app.handle_terminal_events(Ok(Event::Key(key.into()))).await;
    }
    tokio::time::timeout(Duration::from_secs(5), async {
        while !screen_contains(&app, "Commit subject") {
            run_event_loop_until_idle(&mut app).await;
        }
    })
    .await?;

    assert!(screen_contains(&app, "Author: Blame Author"));
    assert!(screen_contains(&app, "Date:"));
    assert!(!screen_contains(&app, "End of the long commit message"));
    assert!(!screen_contains(&app, "+committed line"));

    let down = "<C-d>".repeat(24);
    let up = "<C-u>".repeat(24);
    test_key_sequences(
        &mut app,
        vec![
            (
                Some(&down),
                Some(&|app| {
                    assert!(screen_contains(app, "End of the long commit message"));
                    assert!(screen_contains(app, "+committed line"));
                    assert!(!screen_contains(app, "Commit subject"));
                }),
            ),
            (
                Some(&up),
                Some(&|app| {
                    assert!(screen_contains(app, "Commit subject"));
                    assert!(!screen_contains(app, "End of the long commit message"));
                }),
            ),
        ],
        false,
    )
    .await
}
