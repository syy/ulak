//! The dialogs over the dashboard, and what keys do in them.
//!
//! A question, the filter, search and command prompts, the tasks list
//! and the server picker. `app.rs` routes every key here while one is
//! open (`App::on_key`) and `popup.rs` draws them. A question asks with
//! No selected: Enter on a fresh dialog, Esc, `q` and a click outside it
//! all decline, the same contract as `ui::confirm`, and a declined
//! action says so rather than leaving a silence that reads as success.

use std::time::Instant;

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::app::{App, Effect, Screen, Tone};
use crate::detail::{Pane, Subject};
use crate::verbs::{self, Action};

#[derive(Debug, Clone, PartialEq)]
pub enum Then {
    Run(Action),
    Quit,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Confirm {
    pub question: String,
    pub then: Then,
    pub yes: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Prompt {
    Filter,
    Search,
    Command,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Input {
    pub prompt: Prompt,
    pub text: String,
    /// What the filter was before typing began, for Esc.
    pub before: String,
}

/// The ports list: what Ulak forwards for one stack, by its id, or for
/// one service of it when `service` is not empty (`App::forwards`).
#[derive(Debug, Clone, PartialEq)]
pub struct Ports {
    pub stack: String,
    pub service: String,
    pub selected: usize,
}

/// `Leaving` is quitting while the tasks that were running stop: `App::leave`.
#[derive(Debug, Clone, PartialEq)]
pub enum Overlay {
    None,
    Help { scroll: usize },
    Confirm(Confirm),
    Input(Input),
    Tasks { selected: usize, scroll: usize },
    Servers { selected: usize },
    Leaving { since: Instant },
    Ports(Ports),
}

impl App {
    pub(crate) fn on_confirm_key(
        &mut self,
        mut c: Confirm,
        key: KeyEvent,
        now: Instant,
    ) -> Vec<Effect> {
        let decided = match key.code {
            KeyCode::Char('y') | KeyCode::Char('Y') => Some(true),
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc | KeyCode::Char('q') => {
                Some(false)
            }
            KeyCode::Enter => Some(c.yes),
            KeyCode::Left
            | KeyCode::Right
            | KeyCode::Tab
            | KeyCode::BackTab
            | KeyCode::Char('h')
            | KeyCode::Char('l') => {
                c.yes = !c.yes;
                self.overlay = Overlay::Confirm(c);
                return Vec::new();
            }
            _ => None,
        };
        match decided {
            None => Vec::new(),
            Some(false) => {
                self.overlay = Overlay::None;
                // Said, so an Enter on the default reads as the No it is
                // and not as a command that ran and did nothing.
                if let Then::Run(action) = &c.then {
                    self.toast(Tone::Note, format!("{}: cancelled", action.title), now);
                }
                Vec::new()
            }
            Some(true) => {
                self.overlay = Overlay::None;
                match c.then {
                    Then::Quit => self.leave(now),
                    Then::Run(action) => {
                        let deleting_here = matches!(
                            (&self.screen, &action.plan),
                            (Screen::Detail(d), verbs::Plan::Daemon(argv))
                                if matches!(&d.subject, Subject::Container(id) if argv.first().map(String::as_str) == Some("rm") && argv.contains(id))
                        );
                        let mut fx = self.run(action, now);
                        if deleting_here {
                            fx.extend(self.back());
                        }
                        fx
                    }
                }
            }
        }
    }

    pub(crate) fn on_input_key(
        &mut self,
        mut input: Input,
        key: KeyEvent,
        now: Instant,
    ) -> Vec<Effect> {
        match key.code {
            KeyCode::Esc => {
                if input.prompt == Prompt::Filter {
                    self.filter = input.before.clone();
                    self.fix_selection();
                }
                self.overlay = Overlay::None;
                return Vec::new();
            }
            KeyCode::Enter => {
                self.overlay = Overlay::None;
                return self.submit(input, now);
            }
            KeyCode::Backspace => {
                input.text.pop();
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                input.text.clear()
            }
            KeyCode::Char(ch) => input.text.push(ch),
            _ => {}
        }
        if input.prompt == Prompt::Filter {
            // Live: the list narrows as you type.
            self.filter = input.text.clone();
            self.fix_selection();
            self.select(0);
        }
        self.overlay = Overlay::Input(input);
        Vec::new()
    }

    fn submit(&mut self, input: Input, now: Instant) -> Vec<Effect> {
        match input.prompt {
            Prompt::Filter => {
                self.filter = input.text;
                self.fix_selection();
                Vec::new()
            }
            Prompt::Search => {
                let term = (!input.text.is_empty()).then_some(input.text);
                let mut missed = None;
                if let Screen::Detail(d) = &mut self.screen {
                    match d.pane {
                        Pane::Logs => {
                            if let Some(logs) = d.logs.as_mut() {
                                logs.search = term.clone();
                                logs.hit = None;
                                if term.is_some() && !logs.jump(true) && !logs.jump(false) {
                                    missed = term.clone();
                                }
                            }
                        }
                        Pane::Inspect => {
                            d.inspect.search = term.clone();
                            if term.is_some() {
                                d.inspect.scroll = 0;
                                let first = d.inspect.lines.first().is_some_and(|l| {
                                    l.to_lowercase()
                                        .contains(&term.clone().unwrap_or_default().to_lowercase())
                                });
                                if !first && !d.inspect.jump(true) {
                                    missed = term.clone();
                                }
                            }
                        }
                        Pane::Stats => {}
                    }
                }
                if let Some(term) = missed {
                    self.toast(Tone::Note, format!("no match for “{term}”"), now);
                }
                Vec::new()
            }
            Prompt::Command => {
                if input.text.trim().is_empty() {
                    return Vec::new();
                }
                let (cwd, env) = match self.here.as_ref().filter(|h| h.dest == self.dest) {
                    Some(h) => (h.driver.cwd.clone(), h.driver.env.clone()),
                    None => (
                        std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("/")),
                        crate::config::env_var_for("host").map(|v| (v, self.dest.clone())),
                    ),
                };
                match verbs::typed(cwd, env, &input.text) {
                    Ok(action) => {
                        let fx = self.run(action, now);
                        self.overlay = Overlay::Tasks {
                            selected: self.tasks.len().saturating_sub(1),
                            scroll: 0,
                        };
                        fx
                    }
                    Err(e) => {
                        self.toast(Tone::Bad, crate::ui::flatten(&e), now);
                        Vec::new()
                    }
                }
            }
        }
    }

    pub(crate) fn on_tasks_key(
        &mut self,
        selected: usize,
        scroll: usize,
        key: KeyEvent,
    ) -> Vec<Effect> {
        let len = self.tasks.len();
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('T') => self.overlay = Overlay::None,
            KeyCode::Up | KeyCode::Char('k') => {
                self.overlay = Overlay::Tasks {
                    selected: selected.saturating_sub(1),
                    scroll: 0,
                }
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.overlay = Overlay::Tasks {
                    selected: (selected + 1).min(len.saturating_sub(1)),
                    scroll: 0,
                }
            }
            KeyCode::PageUp => {
                self.overlay = Overlay::Tasks {
                    selected,
                    scroll: scroll + 10,
                }
            }
            KeyCode::PageDown => {
                self.overlay = Overlay::Tasks {
                    selected,
                    scroll: scroll.saturating_sub(10),
                }
            }
            KeyCode::Char('x') => {
                if let Some(t) = self.tasks.get(selected).filter(|t| t.running()) {
                    return vec![Effect::Cancel { task: t.id }];
                }
            }
            _ => {}
        }
        Vec::new()
    }

    pub(crate) fn on_servers_key(
        &mut self,
        selected: usize,
        key: KeyEvent,
        now: Instant,
    ) -> Vec<Effect> {
        let servers = self.servers();
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('@') => self.overlay = Overlay::None,
            KeyCode::Up | KeyCode::Char('k') => {
                self.overlay = Overlay::Servers {
                    selected: selected.saturating_sub(1),
                }
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.overlay = Overlay::Servers {
                    selected: (selected + 1).min(servers.len().saturating_sub(1)),
                }
            }
            KeyCode::Enter => {
                self.overlay = Overlay::None;
                if let Some(dest) = servers.get(selected).cloned() {
                    return self.switch(dest, now);
                }
            }
            _ => {}
        }
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::layout::Rect;

    use crate::app::Hits;
    use crate::app::tests::{app, code, key, left_click, names};

    #[test]
    fn a_destructive_verb_asks_and_enter_on_a_fresh_dialog_is_no() {
        let mut a = app();
        a.on_key(code(KeyCode::Down), Instant::now());
        assert!(a.on_key(key('d'), Instant::now()).is_empty());
        assert!(matches!(a.overlay, Overlay::Confirm(_)));
        assert!(a.on_key(code(KeyCode::Enter), Instant::now()).is_empty());
        assert_eq!(a.overlay, Overlay::None);
        assert!(a.tasks.is_empty(), "No must run nothing");

        a.on_key(key('d'), Instant::now());
        let fx = a.on_key(key('y'), Instant::now());
        let [Effect::Run { action, .. }] = fx.as_slice() else {
            panic!("{fx:?}");
        };
        assert!(matches!(&action.plan, verbs::Plan::Daemon(argv) if argv[0] == "rm"));
        assert_eq!(a.running_tasks(), 1);
    }

    #[test]
    fn the_filter_narrows_live_and_esc_puts_it_back() {
        let mut a = app();
        a.on_key(key('/'), Instant::now());
        for c in "web".chars() {
            a.on_key(key(c), Instant::now());
        }
        assert_eq!(names(&a), vec!["[demo]", "demo-web-1"]);
        a.on_key(code(KeyCode::Esc), Instant::now());
        assert_eq!(a.filter, "");
        assert_eq!(names(&a).len(), 7);
    }

    #[test]
    fn a_click_outside_a_confirm_dialog_answers_no() {
        let mut a = app();
        a.select(1);
        a.on_key(KeyEvent::from(KeyCode::Char('d')), Instant::now());
        assert!(matches!(a.overlay, Overlay::Confirm(_)), "{:?}", a.overlay);
        let hits = Hits {
            dialog: Some(Rect::new(20, 8, 40, 7)),
            ..Hits::default()
        };
        let inside = a.on_mouse(left_click(30, 10), &hits, Instant::now());
        assert!(inside.is_empty());
        assert!(matches!(a.overlay, Overlay::Confirm(_)));
        let outside = a.on_mouse(left_click(2, 2), &hits, Instant::now());
        assert!(outside.is_empty(), "{outside:?}");
        assert_eq!(a.overlay, Overlay::None);
    }

    #[test]
    fn a_confirm_button_click_is_its_answer() {
        let mut a = app();
        a.select(1);
        a.on_key(KeyEvent::from(KeyCode::Char('d')), Instant::now());
        let hits = Hits {
            keys: vec![
                (Rect::new(30, 12, 4, 1), "n".into()),
                (Rect::new(37, 12, 5, 1), "y".into()),
            ],
            dialog: Some(Rect::new(20, 8, 40, 7)),
            ..Hits::default()
        };
        let fx = a.on_mouse(left_click(38, 12), &hits, Instant::now());
        assert!(matches!(fx.as_slice(), [Effect::Run { .. }]), "{fx:?}");
        assert_eq!(a.overlay, Overlay::None);
    }

    #[test]
    fn declining_a_question_says_nothing_was_done() {
        for no in [key('n'), code(KeyCode::Esc), code(KeyCode::Enter)] {
            let mut a = app();
            a.on_key(key('2'), Instant::now());
            a.on_key(key('P'), Instant::now());
            let fx = a.on_key(no, Instant::now());
            assert!(fx.is_empty(), "{no:?}: {fx:?}");
            assert_eq!(a.overlay, Overlay::None);
            let toast = a.toasts.last().expect("a word about it");
            assert_eq!(toast.text, "prune unused images: cancelled", "{no:?}");
        }
    }
}
