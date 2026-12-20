use ratatui::Frame;
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Modifier, Style};
use ratatui::text::Line;
use ratatui::widgets::{Block, Clear, List, ListItem, ListState, Paragraph};

use super::app::{App, Focus};
use super::placeholder::{LOG_LINES, NODES, SPACES};

pub fn draw(frame: &mut Frame, app: &mut App) {
    let [alerts, main, status] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(0),
        Constraint::Length(1),
    ])
    .areas(frame.area());
    frame.render_widget(Paragraph::new(""), alerts);

    let [left, right] =
        Layout::horizontal([Constraint::Percentage(35), Constraint::Percentage(65)]).areas(main);
    let [nodes, spaces] =
        Layout::vertical([Constraint::Percentage(50), Constraint::Percentage(50)]).areas(left);

    let node_items = NODES
        .iter()
        .map(|(name, state, ip)| ListItem::new(format!("{name}  {state}  {ip}")));
    let space_items = SPACES
        .iter()
        .map(|(name, count)| ListItem::new(format!("{name}  ({count})")));
    list(
        frame,
        nodes,
        "Nodes",
        node_items,
        NODES.len(),
        &mut app.nodes,
        app.focus == Focus::Nodes,
    );
    list(
        frame,
        spaces,
        "Spaces",
        space_items,
        SPACES.len(),
        &mut app.spaces,
        app.focus == Focus::Spaces,
    );

    let logs = LOG_LINES.iter().map(|line| Line::from(*line));
    frame.render_widget(
        Paragraph::new(logs.collect::<Vec<_>>()).block(Block::bordered().title("Logs")),
        right,
    );

    let breadcrumb = match app.focus {
        Focus::Nodes => "cluster › nodes",
        Focus::Spaces => "cluster › spaces",
    };
    let [crumbs, keys] =
        Layout::horizontal([Constraint::Min(0), Constraint::Length(16)]).areas(status);
    frame.render_widget(Paragraph::new(breadcrumb), crumbs);
    frame.render_widget(Paragraph::new("q quit · ? help").right_aligned(), keys);

    if app.show_help {
        let area = frame
            .area()
            .centered(Constraint::Percentage(50), Constraint::Percentage(50));
        frame.render_widget(Clear, area);
        frame.render_widget(
            Paragraph::new(vec![
                Line::from("q, Ctrl-C   quit"),
                Line::from("?           show or hide this help"),
                Line::from("Tab         switch between nodes and spaces"),
                Line::from("j/k, ↓/↑    move the selection"),
            ])
            .block(Block::bordered().title("Keys (press any key to close)")),
            area,
        );
    }
}

/// Draws a selectable list. The selection may have stepped past the last
/// row, so it is clamped first.
fn list<'a>(
    frame: &mut Frame,
    area: ratatui::layout::Rect,
    title: &'a str,
    items: impl Iterator<Item = ListItem<'a>>,
    len: usize,
    state: &mut ListState,
    focused: bool,
) {
    if let Some(selected) = state.selected() {
        state.select(Some(selected.min(len.saturating_sub(1))));
    }
    let block = Block::bordered().title(title);
    let block = if focused {
        block.border_style(Style::new().cyan())
    } else {
        block
    };
    let list = List::new(items)
        .block(block)
        .highlight_style(Style::new().add_modifier(Modifier::REVERSED));
    frame.render_stateful_widget(list, area, state);
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn screen(app: &mut App) -> String {
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal.draw(|frame| draw(frame, app)).unwrap();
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
        let screen = screen(&mut App::new());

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
        let mut app = App::new();
        app.show_help = true;

        assert!(screen(&mut app).contains("Keys"));
    }

    #[test]
    fn the_breadcrumb_follows_the_focus() {
        let mut app = App::new();
        app.focus = Focus::Spaces;

        assert!(screen(&mut app).contains("cluster › spaces"));
    }

    #[test]
    fn a_selection_past_the_last_row_is_clamped() {
        let mut app = App::new();
        for _ in 0..10 {
            app.nodes.select_next();
        }

        screen(&mut app);

        assert_eq!(app.nodes.selected(), Some(NODES.len() - 1));
    }
}
