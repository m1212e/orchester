use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, List, ListItem, ListState, Paragraph, Row, Table};
use types::{ContainerEntry, Liveness, NodeState, NodeStatusEntry};

use super::app::{App, Focus};
use super::data::{Health, LogView, node_health, node_name, replica_health};

const HELP: &[&str] = &[
    "Tab            switch between nodes and spaces",
    "j/k, ↓/↑       move the selection",
    "Enter, l, →    go to the containers, then to the logs",
    "Esc, h, ←      go back",
    "PgUp/PgDn      scroll the logs; G follows them again",
    "?              show or hide this help",
    "q, Ctrl-C      quit",
];

pub fn draw(frame: &mut Frame, app: &mut App, logs: &LogView) {
    app.clamp();
    let [alerts, main, status] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(0),
        Constraint::Length(1),
    ])
    .areas(frame.area());
    frame.render_widget(alert_bar(app), alerts);

    if app.only_logs {
        draw_logs(frame, main, app, logs);
    } else {
        let [left, right] =
            Layout::horizontal([Constraint::Percentage(35), Constraint::Percentage(65)])
                .areas(main);
        let [nodes, spaces] =
            Layout::vertical([Constraint::Percentage(50), Constraint::Percentage(50)]).areas(left);
        let [containers, below] =
            Layout::vertical([Constraint::Percentage(50), Constraint::Percentage(50)]).areas(right);
        draw_lists(frame, nodes, spaces, app);
        draw_containers(frame, containers, app);
        draw_logs(frame, below, app, logs);
    }

    let [crumbs, keys] =
        Layout::horizontal([Constraint::Min(0), Constraint::Length(16)]).areas(status);
    frame.render_widget(Paragraph::new(breadcrumb(app)), crumbs);
    frame.render_widget(Paragraph::new("q quit · ? help").right_aligned(), keys);

    if app.show_help {
        let area = frame.area().centered(
            Constraint::Length(58),
            Constraint::Length(HELP.len() as u16 + 2),
        );
        frame.render_widget(Clear, area);
        frame.render_widget(
            Paragraph::new(
                HELP.iter()
                    .map(|line| Line::from(*line))
                    .collect::<Vec<_>>(),
            )
            .block(Block::bordered().title("Keys (press any key to close)")),
            area,
        );
    }
}

/// What needs attention, or that nothing does.
fn alert_bar(app: &App) -> Paragraph<'static> {
    if let Some((error, since)) = &app.view.lost {
        let seconds = since.elapsed().as_secs();
        return Paragraph::new(format!("✗ No answer for {seconds} s: {error}"))
            .style(Style::new().white().on_red());
    }
    let alerts = app.view.alerts();
    if alerts.is_empty() {
        let (nodes, replicas) = (app.view.nodes.len(), app.view.containers.len());
        return Paragraph::new(format!(
            "● {nodes} nodes, {replicas} containers, no problems"
        ))
        .green();
    }
    let more = match alerts.len() {
        1 => String::new(),
        n => format!("({n} problems) "),
    };
    Paragraph::new(format!("✗ {more}{}", alerts.join(" · "))).style(Style::new().white().on_red())
}

fn breadcrumb(app: &App) -> String {
    let mut crumbs = match app.focus {
        Focus::Nodes => "cluster › nodes",
        Focus::Spaces => "cluster › spaces",
    }
    .to_owned();
    let replica = app.chosen_replica().filter(|_| app.in_containers);
    if let Some((container, replica)) = replica {
        crumbs.push_str(&format!(" › {container}/{replica}"));
    }
    if app.only_logs {
        crumbs.push_str(" › logs");
    }
    crumbs
}

/// A mark that can be told apart without its color, too.
fn mark(health: Health) -> Span<'static> {
    match health {
        Health::Good => "● ".green(),
        Health::Waiting => "◌ ".yellow(),
        Health::Bad => "✗ ".red(),
    }
}

fn draw_lists(frame: &mut Frame, nodes: Rect, spaces: Rect, app: &mut App) {
    let node_items: Vec<ListItem> = app
        .view
        .nodes
        .iter()
        .map(|node| {
            let text = format!(
                "{}  {}  ({})",
                node_name(node),
                node_state(node),
                app.view.on_node(node).len()
            );
            ListItem::new(Line::from(vec![mark(node_health(node)), text.into()]))
        })
        .collect();
    let space_items: Vec<ListItem> = app
        .view
        .spaces()
        .into_iter()
        .map(|(space, replicas)| {
            let health = replicas.iter().map(|replica| replica_health(replica));
            let good = health.clone().filter(|h| *h == Health::Good).count();
            let text = format!("{space}  ({good}/{})", replicas.len());
            let worst = health.max().unwrap_or(Health::Good);
            ListItem::new(Line::from(vec![mark(worst), text.into()]))
        })
        .collect();
    let focus = (!app.in_containers).then_some(app.focus);
    let on_nodes = focus == Some(Focus::Nodes);
    list(frame, nodes, "Nodes", node_items, &mut app.nodes, on_nodes);
    let on_spaces = focus == Some(Focus::Spaces);
    list(
        frame,
        spaces,
        "Spaces",
        space_items,
        &mut app.spaces,
        on_spaces,
    );
}

fn node_state(node: &NodeStatusEntry) -> &'static str {
    match (node.liveness, node.state) {
        (Liveness::Dead, _) => "dead",
        (Liveness::Suspect, _) => "suspect",
        (_, NodeState::Draining) => "draining",
        (_, NodeState::Cordoned) => "cordoned",
        (Liveness::Alive, NodeState::Active) => "alive",
    }
}

fn draw_containers(frame: &mut Frame, area: Rect, app: &mut App) {
    let on_nodes = app.focus == Focus::Nodes;
    let rows: Vec<Row> = app
        .shown_containers()
        .into_iter()
        .map(|replica| container_row(replica, on_nodes))
        .collect();
    let widths = [
        Constraint::Fill(2),
        Constraint::Fill(1),
        Constraint::Fill(3),
    ];
    let table = Table::new(rows, widths)
        .header(Row::new(["  Container", "Node", "Status"]).dim())
        .block(bordered("Containers", app.in_containers))
        .row_highlight_style(selected(app.in_containers));
    frame.render_stateful_widget(table, area, &mut app.containers);
}

/// Below a node the space is not on the screen yet.
fn container_row(replica: &ContainerEntry, with_space: bool) -> Row<'static> {
    let name = match with_space {
        true => format!("{}/{}", replica.container, replica.replica),
        false => format!("{}/{}", replica.container.name, replica.replica),
    };
    let status = match (replica.node, replica.status) {
        (None, _) => "Unplaced",
        (_, None) => "Pending",
        (_, Some(status)) => crate::ps::status_name(status),
    };
    let status = match &replica.message {
        Some(message) => format!("{status}: {message}"),
        None => status.to_owned(),
    };
    Row::new([
        Line::from(vec![mark(replica_health(replica)), name.into()]),
        Line::from(replica.node_name.clone().unwrap_or_else(|| "-".to_owned())),
        Line::from(status),
    ])
}

fn draw_logs(frame: &mut Frame, area: Rect, app: &mut App, logs: &LogView) {
    let height = usize::from(area.height.saturating_sub(2));
    let furthest = logs.lines.len().saturating_sub(height);
    app.scrolled = app.scrolled.min(furthest);
    let shown = logs.lines.iter().skip(furthest - app.scrolled).take(height);
    let lines: Vec<Line> = shown.map(|line| Line::from(line.as_str())).collect();
    let title = match &logs.of {
        Some((container, replica)) => format!("Logs of {container}/{replica}"),
        None => "Logs".to_owned(),
    };
    let title = match app.scrolled {
        0 => title,
        lines => format!("{title} ({lines} lines up, G follows)"),
    };
    frame.render_widget(
        Paragraph::new(lines).block(bordered(title, app.only_logs)),
        area,
    );
}

fn bordered<'a>(title: impl Into<Line<'a>>, focused: bool) -> Block<'a> {
    let block = Block::bordered().title(title);
    match focused {
        true => block.border_style(Style::new().fg(Color::Cyan)),
        false => block,
    }
}

/// The selection is seen in every list, and stands out where the keys go.
fn selected(focused: bool) -> Style {
    match focused {
        true => Style::new().add_modifier(Modifier::REVERSED),
        false => Style::new().add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
    }
}

fn list(
    frame: &mut Frame,
    area: Rect,
    title: &str,
    items: Vec<ListItem>,
    state: &mut ListState,
    focused: bool,
) {
    let list = List::new(items)
        .block(bordered(title, focused))
        .highlight_style(selected(focused));
    frame.render_stateful_widget(list, area, state);
}

#[cfg(test)]
mod tests {
    use super::super::data::tests::view;
    use super::*;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn with_data() -> App {
        let mut app = App::new();
        app.view = view();
        app
    }

    fn screen(app: &mut App) -> String {
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal
            .draw(|frame| draw(frame, app, &LogView::default()))
            .unwrap();
        terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect()
    }

    #[test]
    fn shows_the_nodes_spaces_and_logs() {
        let screen = screen(&mut with_data());

        for text in [
            "Nodes",
            "Spaces",
            "Logs",
            "node-1",
            "my-app",
            "cluster › nodes",
        ] {
            assert!(screen.contains(text), "{text} is missing:\n{screen}");
        }
        assert!(!screen.contains("Keys"));
    }

    #[test]
    fn shows_the_help_when_asked() {
        let mut app = with_data();
        app.show_help = true;

        assert!(screen(&mut app).contains("Keys"));
    }

    #[test]
    fn the_breadcrumb_follows_the_focus() {
        let mut app = with_data();
        app.focus = Focus::Spaces;

        assert!(screen(&mut app).contains("cluster › spaces"));
    }

    #[test]
    fn a_selection_past_the_last_row_is_clamped() {
        let mut app = with_data();
        for _ in 0..10 {
            app.nodes.select_next();
        }

        screen(&mut app);

        assert_eq!(app.nodes.selected(), Some(app.view.nodes.len() - 1));
    }

    #[test]
    fn the_first_line_says_whether_something_is_wrong() {
        let mut app = with_data();
        let shown = screen(&mut app);
        assert!(
            shown.contains("(2 problems) node-3 is dead · shop/db/0 has no node"),
            "{shown}"
        );

        app.view.nodes.pop();
        app.view.containers.pop();
        assert!(screen(&mut app).contains("2 nodes, 3 containers, no problems"));

        app.view.lost = Some(("ssh broke".to_owned(), std::time::Instant::now()));
        assert!(screen(&mut app).contains("No answer for 0 s: ssh broke"));
    }

    #[test]
    fn a_space_shows_its_containers_and_where_they_run() {
        let mut app = with_data();
        app.focus = Focus::Spaces;
        let shown = screen(&mut app);

        for text in ["my-app  (2/3)", "web/2", "node-2", "Starting"] {
            assert!(shown.contains(text), "{text} is missing:\n{shown}");
        }
        assert!(!shown.contains("db/0  "), "{shown}");
    }
}
