//! What each key press and mouse action does to the office.
//!
//! Pure: a key changes the [`App`] and returns, as [`Effect`]s, what the shell must do.

use crossterm::event::{Event, KeyCode, KeyEventKind, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::Position;

use crate::{
    app::{App, Overlay},
    config::Station,
    events::WireDecision,
    ui::UiHitTargets,
};

/// Log entries one `PgUp`/`PgDn` (or `[`/`]`) scrolls.
const LOG_PAGE: isize = 5;
/// Lines one step of the mouse wheel scrolls.
const WHEEL: isize = 3;

/// What a key asks of the shell.
#[derive(Clone, Debug, PartialEq)]
pub enum Effect {
    /// Hand this answer to the agent that asked.
    Record(WireDecision),
    /// Draw with the next graphics protocol.
    NextProtocol,
}

type Act = fn(&mut App);

/// With the completion list open. These come before every other key.
const COMPLETING: &[(KeyCode, Act)] = &[
    (KeyCode::Tab, |app| {
        app.accept_completion();
    }),
    (KeyCode::Up, |app| app.move_completion(-1)),
    (KeyCode::Down, |app| app.move_completion(1)),
];

/// The keys that aren't characters: they work while you type, too.
const CONTROLS: &[(KeyCode, Act)] = &[
    (KeyCode::Tab, |app| app.cycle_focus(false)),
    (KeyCode::BackTab, |app| app.cycle_focus(true)),
    (KeyCode::Esc, |app| {
        if app.input.is_empty() {
            app.set_focus(None);
        } else {
            app.input.clear();
        }
    }),
    (KeyCode::PageUp, |app| app.scroll_log(LOG_PAGE)),
    (KeyCode::PageDown, |app| app.scroll_log(-LOG_PAGE)),
    (KeyCode::End, |app| app.scroll_log(isize::MIN)),
    (KeyCode::Enter, |app| app.submit_command()),
    (KeyCode::Backspace, |app| app.backspace()),
];

/// Characters that do something while the prompt is empty. `p` is in [`shortcut`]. None may be
/// an answer key ([`App::is_answer_key`]).
const SHORTCUTS: &[(KeyCode, Act)] = &[
    (KeyCode::Char('['), |app| app.scroll_log(LOG_PAGE)),
    (KeyCode::Char(']'), |app| app.scroll_log(-LOG_PAGE)),
    (KeyCode::Char('d'), |app| {
        let idx = app.default_inspect_agent();
        app.open_diff_for(idx);
    }),
    (KeyCode::Char('o'), |app| {
        if let Some(idx) = app.default_inspect_agent() {
            app.open_output_for(idx);
        }
    }),
    (KeyCode::Char('g'), |app| {
        let idx = usize::from(app.agents.len() > 1);
        app.send_agent_to(idx, Station::ApprovalGate);
    }),
    (KeyCode::Char('c'), |app| {
        for idx in 0..app.agents.len() {
            app.send_agent_to(idx, Station::Lounge);
        }
    }),
    (KeyCode::Char('b'), |app| {
        app.hide_sidebar = !app.hide_sidebar
    }),
    (KeyCode::Char('z'), |app| {
        app.hide_sidebar = !app.hide_sidebar
    }),
    (KeyCode::Char('t'), |app| {
        app.midnight_mode = !app.midnight_mode
    }),
    (KeyCode::Char('q'), |app| app.should_quit = true),
];

/// With an overlay open, whichever it is.
const OVERLAY: &[(KeyCode, Act)] = &[
    (KeyCode::Esc, |app| app.close_overlay()),
    (KeyCode::Char('q'), |app| app.close_overlay()),
    (KeyCode::Up, |app| app.scroll_overlay(1)),
    (KeyCode::Char('k'), |app| app.scroll_overlay(1)),
    (KeyCode::Down, |app| app.scroll_overlay(-1)),
    (KeyCode::Char('j'), |app| app.scroll_overlay(-1)),
    (KeyCode::PageUp, |app| app.scroll_overlay(10)),
    (KeyCode::Char('['), |app| app.scroll_overlay(10)),
    (KeyCode::PageDown, |app| app.scroll_overlay(-10)),
    (KeyCode::Char(']'), |app| app.scroll_overlay(-10)),
    (KeyCode::End, |app| app.scroll_overlay(isize::MIN)),
    (KeyCode::Char('G'), |app| app.scroll_overlay(isize::MIN)),
];

const DIFF_OVERLAY: &[(KeyCode, Act)] = &[
    (KeyCode::Char('d'), |app| app.close_overlay()),
    (KeyCode::Char('r'), |app| app.refresh_diff()),
];

const OUTPUT_OVERLAY: &[(KeyCode, Act)] = &[(KeyCode::Char('o'), |app| app.close_overlay())];

/// Does what `event` asks for; `hits` says where things were on the screen it was made on.
pub fn handle(app: &mut App, event: &Event, hits: &UiHitTargets) -> Vec<Effect> {
    match event {
        Event::Key(key) if key.kind == KeyEventKind::Press => return press(app, key.code),
        Event::Mouse(m) => mouse(app, m, hits),
        _ => {}
    }
    Vec::new()
}

/// Does what `code` stands for in `table`. `false` when it isn't there.
fn act(table: &[(KeyCode, Act)], app: &mut App, code: KeyCode) -> bool {
    let found = table.iter().find(|(key, _)| *key == code);
    if let Some((_, act)) = found {
        act(app);
    }
    found.is_some()
}

fn press(app: &mut App, code: KeyCode) -> Vec<Effect> {
    if app.has_overlay() {
        return press_on_overlay(app, code);
    }
    let completing = !app.completions().is_empty() && act(COMPLETING, app, code);
    if completing || act(CONTROLS, app, code) {
        return Vec::new();
    }
    code.as_char().map_or_else(Vec::new, |c| press_char(app, c))
}

fn press_on_overlay(app: &mut App, code: KeyCode) -> Vec<Effect> {
    if act(own_keys(&app.overlay), app, code) || act(OVERLAY, app, code) {
        return Vec::new();
    }
    let c = code.as_char().filter(|c| app.is_answer_key(*c));
    c.map_or_else(Vec::new, |c| answer(app, c))
}

/// The keys only this kind of overlay has.
fn own_keys(overlay: &Overlay) -> &'static [(KeyCode, Act)] {
    match overlay {
        Overlay::Diff { .. } => DIFF_OVERLAY,
        Overlay::Output { .. } => OUTPUT_OVERLAY,
        Overlay::None => &[],
    }
}

fn press_char(app: &mut App, c: char) -> Vec<Effect> {
    if !app.input.is_empty() || c == '/' {
        app.type_char(c);
        return Vec::new();
    }
    // An agent's own key goes before the office's.
    if app.trigger_hotkey(c) {
        return Vec::new();
    }
    shortcut(app, c)
}

fn shortcut(app: &mut App, c: char) -> Vec<Effect> {
    if app.is_answer_key(c) {
        return answer(app, c);
    }
    if c == 'p' {
        return vec![Effect::NextProtocol];
    }
    if !act(SHORTCUTS, app, KeyCode::Char(c)) {
        app.type_char(c);
    }
    Vec::new()
}

fn answer(app: &mut App, c: char) -> Vec<Effect> {
    app.answer_key(c).into_iter().map(Effect::Record).collect()
}

fn mouse(app: &mut App, m: &MouseEvent, hits: &UiHitTargets) {
    match m.kind {
        MouseEventKind::ScrollUp => scroll(app, WHEEL),
        MouseEventKind::ScrollDown => scroll(app, -WHEEL),
        MouseEventKind::Down(MouseButton::Left) => {
            click(app, Position::new(m.column, m.row), hits);
        }
        _ => {}
    }
}

fn scroll(app: &mut App, lines: isize) {
    if app.has_overlay() {
        app.scroll_overlay(lines);
    } else {
        app.scroll_log(lines);
    }
}

/// A click on an agent's row in the team list focuses it, or stops focusing it.
fn click(app: &mut App, at: Position, hits: &UiHitTargets) {
    if app.has_overlay() {
        return;
    }
    let row = hits.team_rows.iter().find(|(rect, _)| rect.contains(at));
    if let Some(&(_, idx)) = row {
        app.set_focus((app.focus != Some(idx)).then_some(idx));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::StudioConfig, events::StudioEvent};
    use crossterm::event::{KeyEvent, KeyModifiers};
    use ratatui::layout::Rect;

    fn office() -> App {
        App::from_config(&StudioConfig::default())
    }

    fn key(app: &mut App, code: KeyCode) -> Vec<Effect> {
        let event = Event::Key(KeyEvent::new(code, KeyModifiers::NONE));
        handle(app, &event, &UiHitTargets::default())
    }

    fn keys(app: &mut App, text: &str) {
        for c in text.chars() {
            assert_eq!(key(app, KeyCode::Char(c)), []);
        }
    }

    fn mouse_at(app: &mut App, kind: MouseEventKind, (column, row): (u16, u16)) {
        let hits = UiHitTargets {
            team_rows: vec![(Rect::new(10, 5, 4, 1), 0), (Rect::new(10, 6, 4, 1), 1)],
        };
        let modifiers = KeyModifiers::NONE;
        let event = MouseEvent {
            kind,
            column,
            row,
            modifiers,
        };
        assert_eq!(handle(app, &Event::Mouse(event), &hits), []);
    }

    fn ask(app: &mut App) {
        let wire = serde_json::json!({
            "v": 1, "agent": "dev", "station": "gate", "request_id": "r1", "approval": "Deploy"
        });
        let event = StudioEvent::from_wire(serde_json::from_value(wire).unwrap()).unwrap();
        app.apply_event(event);
        assert!(app.current_approval().is_some());
    }

    #[test]
    fn a_key_is_in_a_table_once_and_no_shortcut_is_an_answer() {
        let tables = [
            COMPLETING,
            CONTROLS,
            SHORTCUTS,
            &[OVERLAY, DIFF_OVERLAY, OUTPUT_OVERLAY].concat(),
        ];
        for table in tables {
            for (i, (key, _)) in table.iter().enumerate() {
                assert!(table[..i].iter().all(|(k, _)| k != key), "{key} twice");
            }
        }
        let mut app = office();
        ask(&mut app);
        for (key, _) in SHORTCUTS.iter().chain(OVERLAY) {
            assert!(!key.as_char().is_some_and(|c| app.is_answer_key(c)));
        }
    }

    #[test]
    fn characters_are_shortcuts_until_you_type() {
        let mut app = office();
        keys(&mut app, "btz");
        assert!(!app.hide_sidebar && app.midnight_mode != office().midnight_mode);
        assert_eq!(key(&mut app, KeyCode::Char('p')), [Effect::NextProtocol]);
        assert!(app.input.is_empty());

        keys(&mut app, "x/ qp");
        assert_eq!(app.input, "x/ qp");
        assert!(!app.should_quit);
        key(&mut app, KeyCode::Backspace);
        assert_eq!(app.input, "x/ q");
        key(&mut app, KeyCode::Esc);
        assert_eq!(app.input, "");
        keys(&mut app, "q");
        assert!(app.should_quit);
    }

    #[test]
    fn tab_and_arrows_complete_while_the_list_is_open_and_tab_focuses_otherwise() {
        let mut app = office();
        key(&mut app, KeyCode::Tab);
        assert_eq!(app.focus, Some(0));
        key(&mut app, KeyCode::BackTab);
        assert_eq!(app.focus, None);
        key(&mut app, KeyCode::Tab);
        key(&mut app, KeyCode::Esc);
        assert_eq!(app.focus, None);

        keys(&mut app, "/");
        let list = app.completions();
        key(&mut app, KeyCode::Down);
        key(&mut app, KeyCode::Down);
        key(&mut app, KeyCode::Up);
        key(&mut app, KeyCode::Tab);
        assert_eq!(app.input, format!("{} ", list[1].text));
        assert_eq!(app.focus, None);
    }

    #[test]
    fn an_agents_own_key_goes_first_and_g_and_c_send_agents() {
        let mut app = office();
        let hotkey = app.agents[1].hotkey.unwrap();
        keys(&mut app, &hotkey.to_string());
        assert_eq!(app.agents[1].station, app.agents[1].hotkey_station);
        app.agents[0].hotkey = Some('q');
        keys(&mut app, "q");
        assert!(!app.should_quit);
        keys(&mut app, "g");
        assert_eq!(app.agents[1].station, Station::ApprovalGate);
        keys(&mut app, "c");
        assert!(app.agents.iter().all(|a| a.station == Station::Lounge));
    }

    #[test]
    fn answers_are_returned_to_record_with_or_without_an_overlay() {
        for overlay in ["", "o"] {
            let mut app = office();
            ask(&mut app);
            keys(&mut app, overlay);
            let effects = key(&mut app, KeyCode::Char('y'));
            assert!(
                matches!(&effects[..], [Effect::Record(d)] if d.accepted),
                "{effects:?}"
            );
            assert!(app.current_approval().is_none() && app.input.is_empty());
        }
    }

    #[test]
    fn an_overlay_has_keys_of_its_own() {
        let mut app = office();
        for (open, close) in [("d", "d"), ("o", "o"), ("d", "q"), ("o", "q")] {
            keys(&mut app, open);
            assert!(app.has_overlay());
            // Neither quits, types, nor closes the other kind.
            keys(&mut app, if open == "d" { "ogy" } else { "dgy" });
            assert!(app.has_overlay() && app.input.is_empty());
            keys(&mut app, close);
            assert!(!app.has_overlay() && !app.should_quit);
        }
        let before = app.take_diff_requests().len();
        keys(&mut app, "dr");
        assert_eq!((before, app.take_diff_requests().len()), (2, 2));
        key(&mut app, KeyCode::Esc);

        app.info[0].output = (0..50).map(|n| n.to_string()).collect();
        keys(&mut app, "o");
        let scroll = |app: &App| match app.overlay {
            Overlay::Output { scroll, .. } => scroll,
            _ => panic!("no output shown"),
        };
        key(&mut app, KeyCode::PageUp);
        key(&mut app, KeyCode::Up);
        keys(&mut app, "[kj]");
        assert_eq!(scroll(&app), 11);
        mouse_at(&mut app, MouseEventKind::ScrollUp, (0, 0));
        mouse_at(&mut app, MouseEventKind::Down(MouseButton::Left), (11, 5));
        assert_eq!((scroll(&app), app.focus), (14, None));
        key(&mut app, KeyCode::PageDown);
        key(&mut app, KeyCode::Down);
        assert_eq!(scroll(&app), 3);
        keys(&mut app, "G");
        assert_eq!(scroll(&app), 0);
        key(&mut app, KeyCode::Up);
        key(&mut app, KeyCode::End);
        assert_eq!(scroll(&app), 0);
    }

    #[test]
    fn the_log_scrolls_by_key_and_wheel() {
        let mut app = office();
        for n in 0..40 {
            app.push_log(n.to_string());
        }
        key(&mut app, KeyCode::PageUp);
        keys(&mut app, "[");
        assert_eq!(app.log_scroll, 10);
        mouse_at(&mut app, MouseEventKind::ScrollUp, (0, 0));
        mouse_at(&mut app, MouseEventKind::Moved, (0, 0));
        assert_eq!(app.log_scroll, 13);
        mouse_at(&mut app, MouseEventKind::ScrollDown, (0, 0));
        keys(&mut app, "]");
        key(&mut app, KeyCode::PageDown);
        assert_eq!(app.log_scroll, 0);
        key(&mut app, KeyCode::PageUp);
        key(&mut app, KeyCode::End);
        assert_eq!(app.log_scroll, 0);
    }

    #[test]
    fn a_click_on_an_agents_row_toggles_its_focus() {
        let mut app = office();
        let left = MouseEventKind::Down(MouseButton::Left);
        for (at, focus) in [
            ((13, 6), Some(1)),
            ((10, 5), Some(0)),
            ((14, 5), Some(0)),
            ((10, 7), Some(0)),
            ((10, 5), None),
        ] {
            mouse_at(&mut app, left, at);
            assert_eq!(app.focus, focus, "{at:?}");
        }
    }

    #[test]
    fn a_released_key_and_an_unknown_one_do_nothing() {
        let mut app = office();
        let mut release = KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE);
        release.kind = KeyEventKind::Release;
        let none = UiHitTargets::default();
        assert_eq!(handle(&mut app, &Event::Key(release), &none), []);
        assert_eq!(key(&mut app, KeyCode::F(5)), []);
        assert!(!app.should_quit);
        // Enter submits what was typed.
        keys(&mut app, "hello");
        key(&mut app, KeyCode::Enter);
        assert_eq!(app.input, "");
    }
}
