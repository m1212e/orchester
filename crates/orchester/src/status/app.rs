use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::widgets::{ListState, TableState};
use types::ContainerEntry;

use super::data::{ChosenReplica, View};

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Focus {
    Nodes,
    Spaces,
}

/// How many lines Page Up and Page Down move the logs.
const PAGE: usize = 10;

/// What the UI shows and which keys change it. Nothing here draws.
#[derive(Debug)]
pub struct App {
    pub view: View,
    pub focus: Focus,
    pub nodes: ListState,
    pub spaces: ListState,
    /// Whether the keys go to the containers of the selected node or space.
    pub in_containers: bool,
    pub containers: TableState,
    /// Whether the logs take the whole screen.
    pub only_logs: bool,
    /// How many lines the logs are scrolled up; they stand still while it
    /// is not 0.
    pub scrolled: usize,
    pub show_help: bool,
    pub quit: bool,
}

impl App {
    pub fn new() -> Self {
        Self {
            view: View::default(),
            focus: Focus::Nodes,
            nodes: ListState::default().with_selected(Some(0)),
            spaces: ListState::default().with_selected(Some(0)),
            in_containers: false,
            containers: TableState::default().with_selected(Some(0)),
            only_logs: false,
            scrolled: 0,
            show_help: false,
            quit: false,
        }
    }

    pub fn on_key(&mut self, key: KeyEvent) {
        // While the help is open, a key only closes it.
        if self.show_help && key.code != KeyCode::Char('?') {
            self.show_help = false;
            return;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Char('c') if ctrl => self.quit = true,
            KeyCode::Char('?') => self.show_help = !self.show_help,
            KeyCode::Tab => {
                self.in_containers = false;
                self.focus = match self.focus {
                    Focus::Nodes => Focus::Spaces,
                    Focus::Spaces => Focus::Nodes,
                };
                self.start_over();
            }
            KeyCode::Enter | KeyCode::Char('l') | KeyCode::Right => {
                self.only_logs = self.in_containers;
                self.in_containers = true;
            }
            KeyCode::Esc | KeyCode::Char('h') | KeyCode::Left => {
                self.in_containers = self.only_logs;
                self.only_logs = false;
            }
            KeyCode::PageUp => self.scrolled += PAGE,
            KeyCode::PageDown => self.scrolled = self.scrolled.saturating_sub(PAGE),
            KeyCode::Char('G') | KeyCode::End => self.scrolled = 0,
            KeyCode::Char('j') | KeyCode::Down => self.select(true),
            KeyCode::Char('k') | KeyCode::Up => self.select(false),
            _ => {}
        }
    }

    fn select(&mut self, next: bool) {
        if self.in_containers {
            match next {
                true => self.containers.select_next(),
                false => self.containers.select_previous(),
            }
            self.scrolled = 0;
            return;
        }
        let list = match self.focus {
            Focus::Nodes => &mut self.nodes,
            Focus::Spaces => &mut self.spaces,
        };
        match next {
            true => list.select_next(),
            false => list.select_previous(),
        }
        self.start_over();
    }

    /// Other containers are shown now.
    fn start_over(&mut self) {
        self.containers.select(Some(0));
        self.scrolled = 0;
    }

    /// Keeps the selections on rows there are: they may have stepped past
    /// the last one, or the last ones may be gone.
    pub fn clamp(&mut self) {
        let within = |selected: Option<usize>, len: usize| {
            Some(selected.unwrap_or(0).min(len.saturating_sub(1)))
        };
        let (nodes, spaces) = (self.view.nodes.len(), self.view.spaces().len());
        self.nodes.select(within(self.nodes.selected(), nodes));
        self.spaces.select(within(self.spaces.selected(), spaces));
        let containers = self.shown_containers().len();
        self.containers
            .select(within(self.containers.selected(), containers));
    }

    /// The containers of the selected node or space.
    pub fn shown_containers(&self) -> Vec<&ContainerEntry> {
        match self.focus {
            Focus::Nodes => self
                .nodes
                .selected()
                .and_then(|n| self.view.nodes.get(n))
                .map(|node| self.view.on_node(node))
                .unwrap_or_default(),
            Focus::Spaces => self
                .spaces
                .selected()
                .and_then(|n| self.view.spaces().into_values().nth(n))
                .unwrap_or_default(),
        }
    }

    /// The replica whose logs are shown.
    pub fn chosen_replica(&self) -> Option<ChosenReplica> {
        let shown = self.shown_containers();
        let chosen = shown.get(self.containers.selected()?)?;
        Some((chosen.container.clone(), chosen.replica))
    }
}

#[cfg(test)]
mod tests {
    use super::super::data::tests::view;
    use super::*;

    fn press(app: &mut App, code: KeyCode) {
        app.on_key(KeyEvent::new(code, KeyModifiers::NONE));
    }

    #[test]
    fn q_quits() {
        let mut app = App::new();

        press(&mut app, KeyCode::Char('q'));

        assert!(app.quit);
    }

    #[test]
    fn ctrl_c_quits() {
        let mut app = App::new();

        app.on_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));

        assert!(app.quit);
    }

    #[test]
    fn tab_switches_focus() {
        let mut app = App::new();

        press(&mut app, KeyCode::Tab);
        assert_eq!(app.focus, Focus::Spaces);

        press(&mut app, KeyCode::Tab);
        assert_eq!(app.focus, Focus::Nodes);
    }

    #[test]
    fn j_and_k_move_the_selection_of_the_focused_list() {
        let mut app = App::new();

        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Down);
        assert_eq!(app.nodes.selected(), Some(2));
        assert_eq!(app.spaces.selected(), Some(0));

        press(&mut app, KeyCode::Char('k'));
        assert_eq!(app.nodes.selected(), Some(1));

        press(&mut app, KeyCode::Tab);
        press(&mut app, KeyCode::Down);
        assert_eq!(app.spaces.selected(), Some(1));
        assert_eq!(app.nodes.selected(), Some(1));
    }

    #[test]
    fn any_key_closes_the_help() {
        let mut app = App::new();

        press(&mut app, KeyCode::Char('?'));
        assert!(app.show_help);

        // `q` only closes the help, it does not quit.
        press(&mut app, KeyCode::Char('q'));
        assert!(!app.show_help);
        assert!(!app.quit);
    }

    #[test]
    fn the_help_key_toggles_the_help() {
        let mut app = App::new();

        press(&mut app, KeyCode::Char('?'));
        press(&mut app, KeyCode::Char('?'));

        assert!(!app.show_help);
    }

    #[test]
    fn enter_goes_to_the_containers_and_on_to_their_logs() {
        let mut app = App::new();
        app.view = view();
        press(&mut app, KeyCode::Down);
        assert_eq!(
            app.chosen_replica(),
            Some(("my-app/web".parse().unwrap(), 1))
        );

        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Down);
        assert_eq!(app.nodes.selected(), Some(1));
        assert_eq!(
            app.chosen_replica(),
            Some(("my-app/web".parse().unwrap(), 2))
        );

        press(&mut app, KeyCode::Enter);
        assert!(app.only_logs);
        press(&mut app, KeyCode::Esc);
        assert!(!app.only_logs && app.in_containers);
        press(&mut app, KeyCode::Esc);
        assert!(!app.in_containers);
    }

    #[test]
    fn a_selection_stays_on_a_row_when_rows_go() {
        let mut app = App::new();
        app.view = view();
        app.focus = Focus::Spaces;
        app.containers.select(Some(2));
        app.view.containers.truncate(1);

        app.clamp();

        assert_eq!(
            app.chosen_replica(),
            Some(("my-app/web".parse().unwrap(), 0))
        );
    }
}
