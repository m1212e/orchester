mod app;
mod placeholder;
mod ui;

use anyhow::Context;
use ratatui::crossterm::event::{self, Event, KeyEventKind};
use std::io::IsTerminal;
use std::time::Duration;

use app::App;

/// How long to wait for a key press before drawing the next frame.
const FRAME: Duration = Duration::from_millis(33);

pub async fn handle() -> anyhow::Result<()> {
    anyhow::ensure!(
        std::io::stdout().is_terminal(),
        "`orchester status` needs a terminal"
    );
    tokio::task::spawn_blocking(run)
        .await
        .context("The terminal UI stopped unexpectedly")?
}

/// Draws the UI until the user quits.
fn run() -> anyhow::Result<()> {
    let mut terminal = ratatui::init();
    let result = event_loop(&mut terminal);
    ratatui::restore();
    result
}

fn event_loop(terminal: &mut ratatui::DefaultTerminal) -> anyhow::Result<()> {
    let mut app = App::new();
    while !app.quit {
        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        if event::poll(FRAME)?
            && let Event::Key(key) = event::read()?
            && key.kind == KeyEventKind::Press
        {
            app.on_key(key);
        }
    }
    Ok(())
}
