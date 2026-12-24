//! What each key press and mouse action does to the office.
//!
//! Pure: a key changes the [`App`] and returns, as [`Effect`]s, what the shell must do.

use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Position;

use crate::{
    app::{App, List, Overlay, Zoom},
    config::Station,
    events::WireDecision,
    prompt::Prompt,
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

/// While typing. Every other character is typed.
const TYPING: &[(KeyCode, Act)] = &[
    (KeyCode::Enter, |app| app.submit_command()),
    (KeyCode::Esc, |app| app.typing = false),
    (KeyCode::Backspace, |app| app.edit(Prompt::backspace)),
    (KeyCode::Left, |app| app.edit(Prompt::left)),
    (KeyCode::Right, |app| app.edit(Prompt::right)),
    (KeyCode::Up, |app| app.edit(Prompt::older)),
    (KeyCode::Down, |app| app.edit(Prompt::newer)),
];

/// While not typing. These come before an agent's own key.
const OFFICE: &[(KeyCode, Act)] = &[
    (KeyCode::Enter, |app| app.typing = true),
    (KeyCode::Char('/'), |app| {
        // What was typed before isn't lost or added to.
        if app.input.is_empty() {
            app.type_char('/');
        }
        app.typing = true;
    }),
    (KeyCode::Char('?'), |app| app.open_list(List::Help)),
    (KeyCode::Up, |app| {
        app.edit(Prompt::older);
        // Nothing was sent yet: a stray key shouldn't turn the shortcuts off.
        app.typing = app.input.is_recalled();
    }),
    (KeyCode::Esc, |app| {
        if app.input.is_empty() {
            app.set_focus(None);
        } else {
            app.edit(Prompt::clear);
        }
    }),
];

/// While typing or not.
const ALWAYS: &[(KeyCode, Act)] = &[
    (KeyCode::Tab, |app| app.cycle_focus(false)),
    (KeyCode::BackTab, |app| app.cycle_focus(true)),
    (KeyCode::PageUp, |app| app.scroll_log(LOG_PAGE)),
    (KeyCode::PageDown, |app| app.scroll_log(-LOG_PAGE)),
    (KeyCode::End, |app| app.scroll_log(isize::MIN)),
];

/// Characters with `Ctrl`, as in a shell.
const WITH_CTRL: &[(KeyCode, Act)] = &[
    (KeyCode::Char('u'), |app| app.edit(Prompt::delete_to_start)),
    (KeyCode::Char('w'), |app| app.edit(Prompt::delete_word)),
];

/// Characters that do something while not typing. `p` is in [`shortcut`]. None may be
/// an answer key ([`App::is_answer_key`]).
const SHORTCUTS: &[(KeyCode, Act)] = &[
    (KeyCode::Char('i'), |app| app.typing = true),
    (KeyCode::Char(':'), |app| app.typing = true),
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
    (KeyCode::Char('v'), |app| app.open_requests()),
    (KeyCode::Char('r'), |app| app.open_list(List::Reviews)),
    (KeyCode::Char('g'), |app| {
        app.send_agent_to(app.default_gate_agent(), Station::ApprovalGate);
    }),
    (KeyCode::Char('c'), |app| app.send_all_to_lounge()),
    (KeyCode::Char('b'), |app| app.toggle_zoom(Zoom::Office)),
    (KeyCode::Char('z'), |app| app.toggle_zoom(Zoom::Office)),
    (KeyCode::Char('l'), |app| app.toggle_zoom(Zoom::Log)),
    (KeyCode::Char('t'), |app| {
        app.midnight_mode = !app.midnight_mode
    }),
    (KeyCode::Char('q'), |app| app.ask_to_quit()),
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

const REQUESTS_OVERLAY: &[(KeyCode, Act)] = &[
    (KeyCode::Char('v'), |app| app.close_overlay()),
    (KeyCode::Char('r'), |app| app.open_list(List::Reviews)),
];

const HELP_OVERLAY: &[(KeyCode, Act)] = &[(KeyCode::Char('?'), |app| app.close_overlay())];

const REVIEWS_OVERLAY: &[(KeyCode, Act)] = &[(KeyCode::Char('r'), |app| app.close_overlay())];

/// Does what `event` asks for; `hits` says where things were on the screen it was made on.
pub fn handle(app: &mut App, event: &Event, hits: &UiHitTargets) -> Vec<Effect> {
    match event {
        Event::Key(key) if key.kind == KeyEventKind::Press => return press(app, key),
        Event::Mouse(m) => return mouse(app, m, hits),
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

fn press(app: &mut App, key: &KeyEvent) -> Vec<Effect> {
    let code = key.code;
    // Any other key takes a `q` that waits for a second one back.
    app.quit_asked &= code == KeyCode::Char('q') && !is_ctrl_char(key);
    if is_ctrl_char(key) {
        press_ctrl(app, code);
    } else if app.has_overlay() {
        return press_on_overlay(app, code);
    } else if app.typing {
        press_typing(app, code);
    } else {
        return press_in_office(app, code);
    }
    Vec::new()
}

fn press_ctrl(app: &mut App, code: KeyCode) {
    // An overlay hides the prompt.
    if app.typing && !app.has_overlay() {
        act(WITH_CTRL, app, code);
    }
}

/// `Ctrl` with a character. With `Alt` too it is AltGr, which types one on some keyboards.
fn is_ctrl_char(key: &KeyEvent) -> bool {
    let ctrl_alt = KeyModifiers::CONTROL | KeyModifiers::ALT;
    key.code.as_char().is_some() && key.modifiers & ctrl_alt == KeyModifiers::CONTROL
}

fn press_typing(app: &mut App, code: KeyCode) {
    if act_on_list(app, code) || act(TYPING, app, code) || act(ALWAYS, app, code) {
        return;
    }
    if let Some(c) = code.as_char() {
        app.type_char(c);
    }
}

/// Does what `code` stands for in the completion list. `false` when none is open.
fn act_on_list(app: &mut App, code: KeyCode) -> bool {
    !app.completions().is_empty() && act(COMPLETING, app, code)
}

fn press_in_office(app: &mut App, code: KeyCode) -> Vec<Effect> {
    if act(OFFICE, app, code) || act(ALWAYS, app, code) {
        return Vec::new();
    }
    code.as_char().map_or_else(Vec::new, |c| shortcut(app, c))
}

fn press_on_overlay(app: &mut App, code: KeyCode) -> Vec<Effect> {
    if act(own_keys(&app.overlay), app, code) || act(OVERLAY, app, code) {
        return Vec::new();
    }
    // The help says what the answer keys do, and hides the request they would answer.
    let help = matches!(
        app.overlay,
        Overlay::List {
            list: List::Help,
            ..
        }
    );
    let c = code.as_char().filter(|c| !help && app.is_answer_key(*c));
    c.map_or_else(Vec::new, |c| answer(app, c))
}

/// The keys only this kind of overlay has.
fn own_keys(overlay: &Overlay) -> &'static [(KeyCode, Act)] {
    match overlay {
        Overlay::Diff { .. } => DIFF_OVERLAY,
        Overlay::Output { .. } => OUTPUT_OVERLAY,
        Overlay::List { list, .. } => list_keys(*list),
        Overlay::None => &[],
    }
}

fn list_keys(list: List) -> &'static [(KeyCode, Act)] {
    match list {
        List::Requests => REQUESTS_OVERLAY,
        List::Help => HELP_OVERLAY,
        List::Reviews => REVIEWS_OVERLAY,
    }
}

fn shortcut(app: &mut App, c: char) -> Vec<Effect> {
    // An agent's own key goes before the office's.
    if app.trigger_hotkey(c) {
        return Vec::new();
    }
    if app.is_answer_key(c) {
        return answer(app, c);
    }
    if c == 'p' {
        return vec![Effect::NextProtocol];
    }
    act(SHORTCUTS, app, KeyCode::Char(c));
    Vec::new()
}

fn answer(app: &mut App, c: char) -> Vec<Effect> {
    app.answer_key(c).into_iter().map(Effect::Record).collect()
}

fn mouse(app: &mut App, m: &MouseEvent, hits: &UiHitTargets) -> Vec<Effect> {
    match m.kind {
        MouseEventKind::ScrollUp => scroll(app, WHEEL),
        MouseEventKind::ScrollDown => scroll(app, -WHEEL),
        MouseEventKind::Down(MouseButton::Left) => {
            return click(app, Position::new(m.column, m.row), hits);
        }
        _ => {}
    }
    Vec::new()
}

fn scroll(app: &mut App, lines: isize) {
    if app.has_overlay() {
        app.scroll_overlay(lines);
    } else {
        app.scroll_log(lines);
    }
}

/// A click on a key on the screen presses it, so it does what the key does and no more. One
/// elsewhere may change who is inspected. A window covers all of that.
fn click(app: &mut App, at: Position, hits: &UiHitTargets) -> Vec<Effect> {
    if app.has_overlay() {
        return Vec::new();
    }
    let key = hits.keys.iter().find(|(rect, _)| rect.contains(at));
    if let Some(&(_, c)) = key {
        return press(app, &KeyEvent::from(KeyCode::Char(c)));
    }
    inspect_at(app, at, hits);
    Vec::new()
}

/// An agent's row in the team list focuses it, or stops focusing it. So does empty space.
fn inspect_at(app: &mut App, at: Position, hits: &UiHitTargets) {
    let row = hits.team_rows.iter().find(|(rect, _)| rect.contains(at));
    if let Some(&(_, idx)) = row {
        app.set_focus((app.focus != Some(idx)).then_some(idx));
    } else if app.focus.is_some() && hits.empty.iter().any(|rect| rect.contains(at)) {
        // Only then: it also takes the log back to its newest line.
        app.set_focus(None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::StudioConfig, events::StudioEvent};
    use ratatui::layout::Rect;

    fn office() -> App {
        App::from_config(&StudioConfig::default())
    }

    fn key(app: &mut App, code: KeyCode) -> Vec<Effect> {
        let event = Event::Key(KeyEvent::new(code, KeyModifiers::NONE));
        handle(app, &event, &UiHitTargets::default())
    }

    fn ctrl(app: &mut App, c: char) {
        let event = Event::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL));
        assert_eq!(handle(app, &event, &UiHitTargets::default()), []);
    }

    fn keys(app: &mut App, text: &str) {
        for c in text.chars() {
            assert_eq!(key(app, KeyCode::Char(c)), []);
        }
    }

    fn mouse_at(app: &mut App, kind: MouseEventKind, (column, row): (u16, u16)) {
        let hits = UiHitTargets {
            team_rows: vec![(Rect::new(10, 5, 4, 1), 0), (Rect::new(10, 6, 4, 1), 1)],
            ..UiHitTargets::default()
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
            &[TYPING, ALWAYS].concat(),
            &[OFFICE, ALWAYS].concat(),
            WITH_CTRL,
            SHORTCUTS,
            // Windows may share a key, as only one is open: `r` closes one, and does more in
            // another.
            &[OVERLAY, DIFF_OVERLAY].concat(),
            &[OVERLAY, OUTPUT_OVERLAY].concat(),
            &[OVERLAY, REQUESTS_OVERLAY].concat(),
            &[OVERLAY, HELP_OVERLAY].concat(),
            &[OVERLAY, REVIEWS_OVERLAY].concat(),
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
    fn one_panel_at_a_time_fills_the_window() {
        let mut app = office();
        let cases = [
            ('l', Some(Zoom::Log)),
            ('z', Some(Zoom::Office)),
            ('l', Some(Zoom::Log)),
            ('l', None),
            ('b', Some(Zoom::Office)),
            ('z', None),
        ];
        for (c, zoom) in cases {
            key(&mut app, KeyCode::Char(c));
            assert_eq!(app.zoom, zoom, "after {c}");
        }
    }

    #[test]
    fn characters_are_shortcuts_until_the_prompt_is_opened() {
        let mut app = office();
        keys(&mut app, "btz");
        assert!(app.zoom.is_none() && app.midnight_mode != office().midnight_mode);
        assert_eq!(key(&mut app, KeyCode::Char('p')), [Effect::NextProtocol]);
        // One that is no shortcut does nothing.
        keys(&mut app, "x");
        assert!(app.input.is_empty() && !app.typing);

        keys(&mut app, "ix/ qp");
        assert_eq!(app.input.text(), "x/ qp");
        assert!(!app.should_quit);
        key(&mut app, KeyCode::Backspace);
        assert_eq!(app.input.text(), "x/ q");
        // Esc keeps the line, and again clears it.
        key(&mut app, KeyCode::Esc);
        assert!(!app.typing);
        assert_eq!(app.input.text(), "x/ q");
        key(&mut app, KeyCode::Esc);
        assert_eq!(app.input.text(), "");
        keys(&mut app, "q");
        assert!(app.should_quit);
    }

    #[test]
    fn each_opening_key_starts_typing_and_goes_on_with_what_was_there() {
        for (code, empty, draft) in [
            (KeyCode::Char('/'), "/", "fix it"),
            (KeyCode::Char('i'), "", "fix it"),
            (KeyCode::Char(':'), "", "fix it"),
            (KeyCode::Enter, "", "fix it"),
            (KeyCode::Up, "sent", "sent"),
        ] {
            for (before, after) in [("", empty), ("fix it", draft)] {
                let mut app = office();
                app.input.set("sent");
                app.submit_command();
                app.input.set(before);
                key(&mut app, code);
                assert!(app.typing, "{code}");
                assert_eq!(app.input.text(), after, "{code} on {before:?}");
            }
        }
    }

    #[test]
    fn up_opens_nothing_before_a_line_was_sent() {
        let mut app = office();
        key(&mut app, KeyCode::Up);
        assert!(!app.typing);
    }

    #[test]
    fn a_request_can_be_answered_in_the_middle_of_a_line() {
        let mut app = office();
        keys(&mut app, "icheck ");
        ask(&mut app);
        keys(&mut app, "y");
        assert!(app.current_approval().is_some(), "typed, not answered");
        key(&mut app, KeyCode::Esc);
        assert_eq!(key(&mut app, KeyCode::Char('y')).len(), 1);
        assert!(app.current_approval().is_none());
        keys(&mut app, "i!");
        assert_eq!(app.input.text(), "check y!");
        key(&mut app, KeyCode::Enter);
        assert!(!app.typing && app.input.is_empty());
    }

    #[test]
    fn v_shows_the_requests_and_answering_goes_to_the_next() {
        let mut app = office();
        keys(&mut app, "v");
        assert!(!app.has_overlay(), "nothing waits");

        for id in ["r1", "r2"] {
            let line = format!(r#"{{"request_id":"{id}","agent":"mina","approval":"{id}"}}"#);
            let event = crate::events::parse_jsonl_line(&line).unwrap().unwrap();
            app.apply_event(event);
        }
        // A key, and the frame drawn after it, of a list that scrolls 4 rows.
        let press = |app: &mut App, code| {
            let effects = key(app, code);
            app.place_list(0, 4);
            effects
        };
        let scroll = |app: &App| match app.overlay {
            Overlay::List { scroll, .. } => scroll.unwrap(),
            _ => panic!("closed"),
        };
        press(&mut app, KeyCode::Char('v'));
        press(&mut app, KeyCode::Down);
        assert_eq!(scroll(&app), 1);
        // Past the end, one step up is one step up.
        press(&mut app, KeyCode::End);
        press(&mut app, KeyCode::Up);
        assert_eq!(scroll(&app), 3);

        assert_eq!(press(&mut app, KeyCode::Char('y')).len(), 1);
        assert_eq!(app.current_approval().unwrap().summary, "r2");
        assert_eq!(scroll(&app), 0, "at the one that Y answers now");
        press(&mut app, KeyCode::Char('n'));
        assert!(app.has_overlay(), "a late key doesn't reach the office");
        press(&mut app, KeyCode::Char('v'));
        assert!(!app.has_overlay());
    }

    #[test]
    fn the_help_names_every_key() {
        let name = |key: &KeyCode| match key {
            KeyCode::Char(c) => c.to_string(),
            KeyCode::Up => "↑".into(),
            KeyCode::Down => "↓".into(),
            KeyCode::Left => "←".into(),
            KeyCode::Right => "→".into(),
            KeyCode::PageUp => "PgUp".into(),
            KeyCode::PageDown => "PgDn".into(),
            KeyCode::BackTab => "Shift+Tab".into(),
            key => format!("{key:?}"),
        };
        let ctrl = |key: &KeyCode| format!("Ctrl+{}", name(key).to_uppercase());
        let names = |tables: &[&[(KeyCode, Act)]]| -> Vec<String> {
            tables.concat().iter().map(|(key, _)| name(key)).collect()
        };
        let mut office = names(&[OFFICE, SHORTCUTS]);
        office.extend(["Y", "N", "A", "S", "p", "Tab", "Shift+Tab"].map(String::from));
        // `↑` is with the other keys of the prompt bar.
        office.retain(|key| !["↑", "[", "]"].contains(&key.as_str()));
        let mut typing = names(&[COMPLETING, TYPING]);
        typing.extend(WITH_CTRL.iter().map(|(key, _)| ctrl(key)));
        let in_order = [
            office,
            ["PgUp", "PgDn", "End", "[", "]"].map(String::from).to_vec(),
            typing,
            names(&[OVERLAY, &DIFF_OVERLAY[1..], &REQUESTS_OVERLAY[1..]]),
        ];
        for ((title, rows), mut keys) in crate::help::SECTIONS.iter().zip(in_order) {
            let listed = rows.iter().flat_map(|(keys, _)| keys.split(' '));
            let mut listed: Vec<String> = listed.map(String::from).collect();
            listed.sort();
            keys.sort();
            keys.dedup();
            assert_eq!(listed, keys, "{title}");
        }
    }

    #[test]
    fn the_help_answers_no_request_it_hides() {
        let mut app = office();
        ask(&mut app);
        keys(&mut app, "?");
        assert!(app.has_overlay());
        for c in "yYnNaAsS".chars() {
            assert_eq!(key(&mut app, KeyCode::Char(c)), []);
        }
        assert!(app.current_approval().is_some());
        keys(&mut app, "?");
        assert!(!app.has_overlay());
        keys(&mut app, "i?");
        assert_eq!(app.input.text(), "?", "typed");
    }

    #[test]
    fn q_asks_again_while_there_is_work() {
        let busy = |status: Vec<(bool, usize)>| {
            let mut app = office();
            app.run_status = status;
            app
        };
        let mut idle = busy(vec![(false, 0)]);
        keys(&mut idle, "q");
        assert!(idle.should_quit);

        for status in [vec![(true, 0)], vec![(false, 0), (false, 2)]] {
            let mut app = busy(status);
            keys(&mut app, "q");
            assert!(app.quit_asked && !app.should_quit);
            // Another key takes it back.
            keys(&mut app, "tq");
            assert!(!app.should_quit);
            ctrl(&mut app, 'q');
            assert!(!app.quit_asked);
            keys(&mut app, "q");
            assert!(!app.should_quit);
            keys(&mut app, "q");
            assert!(app.should_quit);
        }
        // Nothing else that has a `q` counts as the first one.
        let mut app = busy(vec![(true, 0)]);
        keys(&mut app, "iq");
        key(&mut app, KeyCode::Esc);
        keys(&mut app, "oqq");
        assert!(app.quit_asked && !app.should_quit);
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
        assert_eq!(app.input.text(), format!("{} ", list[1].text));
        assert_eq!(app.focus, None);
        // Left with Esc, the list is closed.
        key(&mut app, KeyCode::Esc);
        app.input.set("/");
        key(&mut app, KeyCode::Tab);
        assert_eq!(app.focus, Some(0));
    }

    #[test]
    fn the_prompt_is_edited_in_place() {
        let mut app = office();
        keys(&mut app, "/run fix he bug");
        for _ in 0.." he bug".len() {
            key(&mut app, KeyCode::Left);
        }
        key(&mut app, KeyCode::Right);
        keys(&mut app, "t");
        assert_eq!(app.input.text(), "/run fix the bug");
        ctrl(&mut app, 'w');
        assert_eq!(app.input.text(), "/run fix he bug");
        ctrl(&mut app, 'u');
        assert_eq!(app.input.text(), "he bug");
        assert_eq!(app.input.around_cursor().0, "");
    }

    #[test]
    fn ctrl_with_another_character_neither_types_nor_acts() {
        let mut app = office();
        for typing in [false, true] {
            app.typing = typing;
            for c in ('a'..='z').chain('4'..='7') {
                ctrl(&mut app, c);
            }
            assert!(app.input.is_empty() && !app.should_quit && !app.has_overlay());
            assert_eq!(app.typing, typing);
        }
        // AltGr is Ctrl and Alt on some systems, and types.
        let altgr = KeyModifiers::CONTROL | KeyModifiers::ALT;
        let event = Event::Key(KeyEvent::new(KeyCode::Char('@'), altgr));
        handle(&mut app, &event, &UiHitTargets::default());
        assert_eq!(app.input.text(), "@");
    }

    #[test]
    fn ctrl_does_nothing_on_an_overlay_not_even_answer() {
        for open in ["d", "o"] {
            let mut app = office();
            ask(&mut app);
            app.input.set("half typed");
            app.typing = true;
            app.open_diff_for(None);
            if open == "o" {
                app.open_output_for(0);
            }
            let before = format!("{:?}", app.overlay);
            for c in 'a'..='z' {
                ctrl(&mut app, c);
            }
            assert_eq!(format!("{:?}", app.overlay), before);
            assert!(app.current_approval().is_some());
            assert_eq!(app.input.text(), "half typed", "it is hidden behind");
        }
    }

    #[test]
    fn up_and_down_go_through_the_history_unless_a_list_is_open() {
        let mut app = office();
        for line in ["/coffee", "ihello"] {
            keys(&mut app, line);
            key(&mut app, KeyCode::Enter);
        }
        keys(&mut app, "/");
        assert!(!app.completions().is_empty());
        key(&mut app, KeyCode::Up);
        assert_eq!(app.input.text(), "/", "the list has the keys");
        key(&mut app, KeyCode::Esc);
        key(&mut app, KeyCode::Esc);

        // A recalled command opens no list, so the keys go on through the history.
        for (code, text) in [
            (KeyCode::Up, "hello"),
            (KeyCode::Up, "/coffee"),
            (KeyCode::Up, "/coffee"),
            (KeyCode::Down, "hello"),
            (KeyCode::Down, ""),
        ] {
            key(&mut app, code);
            assert_eq!(app.input.text(), text);
            assert!(app.completions().is_empty());
        }
    }

    #[test]
    fn a_word_is_completed_where_the_cursor_is_when_it_ends_there() {
        let mut app = office();
        keys(&mut app, "/ru @mina go");
        assert!(app.completions().is_empty());
        for _ in 0.." @mina go".len() {
            key(&mut app, KeyCode::Left);
        }
        assert_eq!(app.completions()[0].text, "/run");
        key(&mut app, KeyCode::Left);
        assert!(app.completions().is_empty(), "inside the word");
        key(&mut app, KeyCode::Right);
        key(&mut app, KeyCode::Tab);
        assert_eq!(app.input.text(), "/run @mina go");
        assert_eq!(app.input.around_cursor().0, "/run ");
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
    fn a_click_on_empty_space_stops_inspecting_and_otherwise_does_nothing() {
        let mut app = office();
        let hits = UiHitTargets {
            empty: vec![Rect::new(0, 0, 5, 5)],
            ..UiHitTargets::default()
        };
        app.push_log("one".into());
        app.scroll_log(1);
        assert_eq!(click(&mut app, Position::new(1, 1), &hits), []);
        assert_eq!(app.log_scroll, 1, "the log stays where it is");
        app.set_focus(Some(0));
        click(&mut app, Position::new(5, 5), &hits);
        assert_eq!(app.focus, Some(0));
        click(&mut app, Position::new(4, 4), &hits);
        assert_eq!(app.focus, None);
    }

    #[test]
    fn a_click_on_a_key_does_what_the_key_does() {
        let hits = UiHitTargets {
            keys: "YNASvd"
                .chars()
                .map(|c| (Rect::new(c as u16, 0, 1, 1), c))
                .collect(),
            ..UiHitTargets::default()
        };
        let state = |app: &App| {
            let windows = format!("{:?}", app.overlay);
            (app.approval_count(), app.logs.len(), windows)
        };
        for (_, c) in &hits.keys {
            let (mut by_key, mut by_click) = (office(), office());
            ask(&mut by_key);
            ask(&mut by_click);
            let pressed = key(&mut by_key, KeyCode::Char(*c));
            let clicked = click(&mut by_click, Position::new(*c as u16, 0), &hits);
            assert_eq!(clicked.len(), pressed.len(), "{c}");
            assert_eq!(state(&by_click), state(&by_key), "{c}");
        }

        // A window covers the bar.
        let mut app = office();
        ask(&mut app);
        app.open_requests();
        assert_eq!(click(&mut app, Position::new('Y' as u16, 0), &hits), []);
        assert_eq!(app.approval_count(), 1);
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
        keys(&mut app, "ihello");
        key(&mut app, KeyCode::Enter);
        assert_eq!(app.input.text(), "");
    }
}
