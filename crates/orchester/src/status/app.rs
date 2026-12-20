use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::widgets::ListState;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Focus {
    Nodes,
    Spaces,
}

/// What the UI shows and which keys change it. Nothing here draws.
#[derive(Debug)]
pub struct App {
    pub focus: Focus,
    pub nodes: ListState,
    pub spaces: ListState,
    pub show_help: bool,
    pub quit: bool,
}

impl App {
    pub fn new() -> Self {
        Self {
            focus: Focus::Nodes,
            nodes: ListState::default().with_selected(Some(0)),
            spaces: ListState::default().with_selected(Some(0)),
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
                self.focus = match self.focus {
                    Focus::Nodes => Focus::Spaces,
                    Focus::Spaces => Focus::Nodes,
                }
            }
            KeyCode::Char('j') | KeyCode::Down => self.focused_list().select_next(),
            KeyCode::Char('k') | KeyCode::Up => self.focused_list().select_previous(),
            _ => {}
        }
    }

    fn focused_list(&mut self) -> &mut ListState {
        match self.focus {
            Focus::Nodes => &mut self.nodes,
            Focus::Spaces => &mut self.spaces,
        }
    }
}

#[cfg(test)]
mod tests {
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
}
