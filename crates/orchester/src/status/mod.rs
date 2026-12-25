//! `orchester status`: the cluster in a terminal, live. One task asks a node
//! how things are, another follows the logs of the chosen replica; the draw
//! loop reads what they last found out.

mod app;
mod data;
mod ui;

use anyhow::Context;
use clap::Args;
use orchester_config::AppConfig;
use ratatui::crossterm::event::{self, Event, KeyEventKind};
use std::fs::File;
use std::io::IsTerminal;
use std::time::Duration;
use tokio::sync::watch;

use crate::connection::Connection;
use crate::remote::TargetArgs;
use crate::root_key::RootKeyArgs;
use app::App;
use data::{ChosenReplica, LogView, View};

/// How long to wait for a key press before drawing the next frame.
const FRAME: Duration = Duration::from_millis(33);

#[derive(Args, Debug, Clone)]
pub struct StatusArgs {
    #[command(flatten)]
    pub target: TargetArgs,
    /// Signs the session with --iroh.
    #[command(flatten)]
    pub root_key: RootKeyArgs,
}

pub async fn handle(args: &StatusArgs, config: &AppConfig) -> anyhow::Result<()> {
    anyhow::ensure!(
        std::io::stdout().is_terminal(),
        "`orchester status` needs a terminal. Scripts can use `orchester nodes --json` and `orchester ps --json`."
    );
    // What is wrong here is shown before the terminal is taken over.
    let connection = Connection::open(&args.target, &args.root_key, config).await?;
    let (views, view) = watch::channel(data::ask(&connection).await?);
    let (log_views, logs) = watch::channel(LogView::default());
    let (chosen, choice) = watch::channel(None);

    let mut background = tokio::task::JoinSet::new();
    background.spawn(data::watch_cluster(connection, views));
    background.spawn(data::watch_logs(
        args.clone(),
        config.clone(),
        choice,
        log_views,
    ));
    tokio::task::spawn_blocking(move || run(&view, &logs, &chosen))
        .await
        .context("The terminal UI stopped unexpectedly")?
}

/// Draws the UI until the user quits.
fn run(
    view: &watch::Receiver<View>,
    logs: &watch::Receiver<LogView>,
    chosen: &watch::Sender<Option<ChosenReplica>>,
) -> anyhow::Result<()> {
    // What ssh complains about would be drawn over the UI, which shows
    // itself when there is no answer.
    let stderr = nix::unistd::dup(std::io::stderr())?;
    nix::unistd::dup2_stderr(File::options().write(true).open("/dev/null")?)?;
    let mut terminal = ratatui::init();
    let result = event_loop(&mut terminal, view, logs, chosen);
    ratatui::restore();
    nix::unistd::dup2_stderr(stderr)?;
    result
}

fn event_loop(
    terminal: &mut ratatui::DefaultTerminal,
    view: &watch::Receiver<View>,
    logs: &watch::Receiver<LogView>,
    chosen: &watch::Sender<Option<ChosenReplica>>,
) -> anyhow::Result<()> {
    let mut app = App::new();
    while !app.quit {
        app.view = view.borrow().clone();
        let replica = app.chosen_replica();
        chosen.send_if_modified(|chosen| {
            let changed = *chosen != replica;
            chosen.clone_from(&replica);
            changed
        });
        terminal.draw(|frame| ui::draw(frame, &mut app, &logs.borrow()))?;
        if event::poll(FRAME)?
            && let Event::Key(key) = event::read()?
            && key.kind == KeyEventKind::Press
        {
            app.on_key(key);
        }
    }
    Ok(())
}
