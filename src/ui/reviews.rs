//! The REVIEWS window: what a pipeline's reviewers and workers said to each other, round by
//! round. Also the part of it that REQUESTS shows where you decide on it. Agents wrote it, so
//! every piece is made [`Clean`] before it is drawn.

use ratatui::{
    style::Color,
    text::{Line, Span},
};
use unicode_width::UnicodeWidthStr;

use super::{
    CYAN, GREEN, LIGHT_RED, Modal, Page, Palette, asked_for, asker, bold, fg, rows, swatch,
    wrap_words,
};
use crate::{
    app::{App, ApprovalRequest, ReviewThread},
    pipeline::{Exchange, Speaker, Standing, Verdict, verdict},
    sanitize::{display, visible},
};

/// Columns a reply is indented under who said it.
const INDENT: usize = 2;

/// What a thread calls its nit round, so it can't be mistaken for a fix round.
const NIT_ROUND: &str = "Nit round";

pub(super) fn modal<'a>(app: &'a App, scroll: Option<usize>, p: &'a Palette) -> Modal<'a> {
    let threads = app.reviews();
    Modal {
        size: (88, 84),
        title: title(app, threads.len()),
        keys: if app.current_approval().is_some() {
            " ↑↓ scroll · [Y]/[N] answer · [r]/[Esc] close "
        } else {
            " ↑↓/PgUp/PgDn scroll · [r]/[Esc] close "
        },
        page: Box::new(move |space| page(app, &threads, space.width as usize, p)),
        scroll,
    }
}

fn title(app: &App, threads: usize) -> String {
    let count = match threads {
        1 => "1 thread".to_string(),
        n => format!("{n} threads"),
    };
    match app.focus {
        Some(i) => format!(" REVIEWS · {} ({count}) ", app.agents[i].name),
        None => format!(" REVIEWS · {count} "),
    }
}

/// How text from agents is made safe to draw: [`display`] to read it, [`visible`], which hides
/// nothing, to decide from it.
type Clean = fn(&str) -> String;

/// What a request asks you to decide on: the reviews, and the reply they were about. Empty for
/// one that isn't about reviews.
pub(super) fn to_decide(
    app: &App,
    req: &ApprovalRequest,
    width: usize,
    p: &Palette,
) -> Vec<Line<'static>> {
    let view = View {
        app,
        width,
        p,
        clean: visible,
    };
    let threads = app.reviews_to_decide(req);
    let mut lines: Vec<Line> = threads
        .iter()
        .flat_map(|t| {
            let turns = t.thread.review.exchanges.iter();
            let turns = turns.flat_map(|turn| view.turn_lines(t, turn));
            [Line::default()]
                .into_iter()
                .chain(view.subject(t))
                .chain(turns)
                .collect::<Vec<_>>()
        })
        .collect();
    if !lines.is_empty() {
        let hint = Span::styled("[r] full review history", fg(p.dim));
        lines.extend([Line::default(), Line::from(hint)]);
    }
    lines
}

/// Every thread, opened at the latest round of the last one.
fn page(app: &App, threads: &[ReviewThread], width: usize, p: &Palette) -> Page<'static> {
    let mut page = Page {
        pinned: answers(app, width, p),
        ..Page::default()
    };
    let view = View {
        app,
        width,
        p,
        clean: display,
    };
    for thread in threads {
        if !page.lines.is_empty() {
            page.lines.push(Line::default());
        }
        let (lines, latest) = view.thread_lines(thread);
        page.start = page.lines.len() + latest;
        page.lines.extend(lines);
    }
    if threads.is_empty() {
        page.lines = rows(wrap_words(&why_empty(app), width), fg(p.dim)).collect();
    }
    page
}

fn why_empty(app: &App) -> String {
    match app.focus {
        Some(i) => format!(
            "No reviews with {} yet. Esc closes this window, and Esc in the office goes back to \
             everyone's.",
            app.agents[i].name
        ),
        None => "No reviews yet. They show here once a pipeline's stage with reviewers hands in \
                 its work."
            .to_string(),
    }
}

/// The request that `Y` and `N` answer: this window can cover the approval bar.
fn answers(app: &App, width: usize, p: &Palette) -> Option<Line<'static>> {
    let req = app.current_approval()?;
    let mut spans = vec![Span::styled("⚠ [Y]/[N] answers", bold(Color::Yellow))];
    spans.extend(asker(app, req, p));
    let used: usize = spans.iter().map(Span::width).sum();
    let asked = asked_for(req, width.saturating_sub(used));
    spans.push(Span::styled(asked, fg(p.text)));
    Some(Line::from(spans))
}

/// What the pieces of a thread are drawn with.
struct View<'a> {
    app: &'a App,
    width: usize,
    p: &'a Palette,
    clean: Clean,
}

impl View<'_> {
    /// A thread's lines, and which of them its latest review round starts at.
    fn thread_lines(&self, t: &ReviewThread) -> (Vec<Line<'static>>, usize) {
        let mut lines = self.subject(t);
        lines.push(self.standing(t));
        let mut latest = 0;
        for turn in &t.thread.review.exchanges {
            if matches!(turn, Exchange::Review { .. }) {
                latest = lines.len();
            }
            lines.extend(self.turn_lines(t, turn));
        }
        lines.extend(self.under_way(t));
        (lines, latest)
    }

    /// The stage and ticket.
    fn subject(&self, t: &ReviewThread) -> Vec<Line<'static>> {
        let ticket = t.thread.ticket.as_ref();
        let ticket = ticket.map_or(String::new(), |ticket| format!(" · {}", ticket.heading()));
        let what = (self.clean)(&format!("{}{ticket}", t.stage));
        rows(wrap_words(&what, self.width), bold(self.p.accent)).collect()
    }

    /// Who works on it and how it stands.
    fn standing(&self, t: &ReviewThread) -> Line<'static> {
        let worker = t.worker.iter();
        let mut spans: Vec<Span> = worker
            .flat_map(|worker| [self.name(worker), Span::raw("  ")])
            .collect();
        spans.push(badge(t, self.p));
        Line::from(spans)
    }

    fn turn_lines(&self, t: &ReviewThread, turn: &Exchange) -> Vec<Line<'static>> {
        match turn {
            Exchange::Work { by, text } => self.said("Work".into(), by.as_ref(), None, text),
            Exchange::Fix { round, by, text } => {
                let what = format!("Fix {}", fix_round(t, *round));
                self.said(what, by.as_ref(), None, text)
            }
            Exchange::Nits { by, text, .. } => self.said(NIT_ROUND.into(), by.as_ref(), None, text),
            Exchange::Review { round, replies } => replies
                .iter()
                .flat_map(|r| {
                    let call = Some(verdict_badge(&r.text, self.p));
                    self.said(format!("Round {round}"), Some(&r.by), call, &r.text)
                })
                .collect(),
        }
    }

    /// Who said it and what it was, then all of it.
    fn said(
        &self,
        what: String,
        by: Option<&Speaker>,
        verdict: Option<Span<'static>>,
        text: &str,
    ) -> Vec<Line<'static>> {
        let mut head = vec![Span::styled(what, bold(self.p.text))];
        let dot = || Span::styled(" · ", fg(self.p.dim));
        head.extend(by.into_iter().flat_map(|by| [dot(), self.name(by)]));
        head.extend(verdict);
        let mut lines = vec![Line::from(head)];
        lines.extend(self.reply(text));
        lines
    }

    /// All of a reply. Its own indentation stays, as lists and code need it.
    fn reply(&self, text: &str) -> Vec<Line<'static>> {
        let line = |line: &str| {
            let line = (self.clean)(line);
            let own = line.width() - line.trim_start_matches(' ').width();
            let indent = INDENT + own.min(self.width / 3);
            let wrapped = wrap_words(&line, self.width.saturating_sub(indent));
            let indented = wrapped.into_iter().map(|row| " ".repeat(indent) + &row);
            rows(indented.collect(), fg(self.p.text))
        };
        text.trim().lines().flat_map(line).collect()
    }

    /// Who has the work now, while someone reviews it, fixes it or answers its nits.
    fn under_way(&self, t: &ReviewThread) -> Option<Line<'static>> {
        let names: Vec<String> = t.busy.iter().map(|who| (self.clean)(&who.name)).collect();
        let rounds = t.thread.review.rounds;
        let what = match t.standing {
            Standing::Fixing => format!("Fix {}", fix_round(t, rounds)),
            Standing::AnsweringNits => NIT_ROUND.to_string(),
            _ => format!("Round {}", rounds + 1),
        };
        let line = format!("… {what} is with {}", names.join(", "));
        (!names.is_empty()).then(|| Line::from(Span::styled(line, fg(self.p.dim))))
    }

    /// Who said it, in its TEAM colour. By id: two agents can have the same name.
    fn name(&self, who: &Speaker) -> Span<'static> {
        let agent = self.app.agents.iter().find(|a| who.is(&a.id, &a.name));
        let color = agent.map_or(self.p.accent, swatch);
        Span::styled((self.clean)(&who.name), bold(color))
    }
}

/// The word for how a thread stands, in its colour.
fn badge(t: &ReviewThread, p: &Palette) -> Span<'static> {
    // In the order of `Standing`.
    let words = [
        ("REVIEWING", CYAN),
        ("FIX", p.accent),
        ("ANSWERING NITS", CYAN),
        ("HELD", p.accent),
        ("PASSED", GREEN),
        ("ACCEPTED", p.accent),
        ("FAILED", LIGHT_RED),
        ("STOPPED", p.dim),
    ];
    let (word, color) = words[t.standing as usize];
    let word = if t.standing == Standing::Fixing {
        format!("{word} {}", fix_round(t, t.thread.review.rounds))
    } else {
        word.to_string()
    };
    Span::styled(word, bold(color))
}

/// `1/2`: fix round 1 of at most 2.
fn fix_round(t: &ReviewThread, round: u32) -> String {
    let max = t.max_rounds.map_or(String::new(), |max| format!("/{max}"));
    format!("{round}{max}")
}

fn verdict_badge(reply: &str, p: &Palette) -> Span<'static> {
    let (word, color) = match verdict(reply) {
        Some(Verdict::Block) => ("  BLOCK", LIGHT_RED),
        Some(Verdict::Pass | Verdict::PassWithNits) => ("  PASS", GREEN),
        None => ("  NO VERDICT", p.accent),
    };
    Span::styled(word, bold(color))
}

#[cfg(test)]
mod tests {
    use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind};
    use ratatui::{
        Terminal,
        backend::TestBackend,
        buffer::Buffer,
        layout::{Margin, Rect},
    };

    use super::*;
    use crate::{
        app::{AgentAction, List, Overlay, RunAction},
        config::StudioConfig,
        dispatch::{RunRecord, RunUpdate},
        keys,
        studio_renderer::IsometricStudioRenderer,
        ui::{UiHitTargets, centered_modal, draw_with_hits},
    };

    /// Mina builds, Kai and another agent called Kai can review, Ren tests.
    fn office(reviewers: &str) -> App {
        office_with(reviewers, "")
    }

    /// [`office`], with these `settings` on the reviewed stage too.
    fn office_with(reviewers: &str, settings: &str) -> App {
        let agent = |id: &str, name: &str| {
            format!("[[agents]]\nid = \"{id}\"\nname = \"{name}\"\nharness = \"claude\"\n")
        };
        let cfg = [
            agent("dev", "Mina"),
            agent("sec", "Kai"),
            agent("sec2", "Kai"),
            agent("qa", "Ren"),
            format!("[[pipeline]]\nname = \"build\"\nrole = \"dev\"\nreviewers = {reviewers}\n"),
            format!("{settings}\n"),
            "[[pipeline]]\nname = \"test\"\nrole = \"qa\"\n".to_string(),
        ];
        App::from_config(&StudioConfig::parse_toml(&cfg.concat()).unwrap())
    }

    fn command(app: &mut App, text: &str) {
        app.input.set(text);
        app.submit_command();
    }

    /// Ends `action`, if it is a run asked for, with `text`. Returns whose it was.
    fn finish(app: &mut App, action: RunAction, text: &str) -> Option<String> {
        let RunAction::Agent(AgentAction::Run { agent, tag, .. }) = action else {
            return None;
        };
        app.apply_run_update(&RunUpdate::Finished(Box::new(RunRecord {
            v: 1,
            agent: agent.clone(),
            run_id: None,
            prompt: String::new(),
            ok: true,
            cancelled: false,
            session_id: None,
            exit_code: Some(0),
            is_error: None,
            subtype: None,
            result: Some(text.to_string()),
            cost_usd: None,
            cost_estimated: false,
            session_tokens: None,
            started_at_ms: None,
            duration_ms: None,
            queued_ms: None,
            error: None,
            tag,
        })));
        Some(agent)
    }

    /// Ends every run asked for since the last time with `text`. Returns whose they were.
    fn answer(app: &mut App, text: &str) -> Vec<String> {
        let asked = app.take_run_actions().into_iter();
        asked.filter_map(|a| finish(app, a, text)).collect()
    }

    /// A pipeline whose work was blocked, defended by its worker, and passed.
    fn reviewed() -> App {
        let mut app = office(r#"["sec"]"#);
        command(&mut app, "/pipeline add login");
        for text in [
            "Login added.",
            "Passwords are logged.\nVerdict: block",
            "That line is redacted already.",
            "Right, fine.\nVerdict: pass",
        ] {
            assert_eq!(answer(&mut app, text).len(), 1);
        }
        app
    }

    /// Draws a frame as the office does, with half-blocks whatever terminal the tests run in,
    /// and gives its rows.
    fn frame(app: &mut App, w: u16, h: u16) -> Buffer {
        let mut renderer = IsometricStudioRenderer::from_config(&StudioConfig::default());
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        let mut hits = UiHitTargets::default();
        term.draw(|f| hits = draw_with_hits(f, app, &mut renderer))
            .unwrap();
        app.place_list(hits.list_start, hits.list_end);
        term.backend().buffer().clone()
    }

    fn text_of(buf: &Buffer) -> Vec<String> {
        let cells = buf.content().chunks(buf.area.width as usize);
        cells
            .map(|row| row.iter().map(|c| c.symbol()).collect())
            .collect()
    }

    /// The rows inside the window, without its border.
    fn window(app: &mut App, w: u16, h: u16) -> Vec<String> {
        let buf = frame(app, w, h);
        let inside = centered_modal(buf.area, 88, 84).inner(Margin::new(1, 1));
        let row = |row: Rect| {
            row.positions()
                .map(|at| buf[at].symbol())
                .collect::<String>()
        };
        inside
            .rows()
            .map(|r| row(r).trim_end().to_string())
            .collect()
    }

    fn press(app: &mut App, code: KeyCode) -> usize {
        let event = Event::Key(KeyEvent::from(code));
        keys::handle(app, &event, &UiHitTargets::default()).len()
    }

    fn row(app: &App) -> usize {
        match app.overlay {
            Overlay::List {
                list: List::Reviews,
                scroll,
            } => scroll.unwrap(),
            _ => panic!("closed"),
        }
    }

    /// Fails unless the window shows these, one below the other.
    fn shows(app: &mut App, wanted: &[&str]) {
        let rows = window(app, 120, 50);
        let mut left = rows.iter();
        for text in wanted {
            let found = left.any(|row| row.contains(text));
            assert!(found, "no {text:?} there: {}", rows.join("\n"));
        }
    }

    const WHOLE_THREAD: [&str; 11] = [
        "build",
        "Mina  PASSED",
        "Work · Mina",
        "  Login added.",
        "Round 1 · Kai  BLOCK",
        "  Passwords are logged.",
        "Fix 1/2 · Mina",
        "  That line is redacted already.",
        "Round 2 · Kai  PASS",
        "  Right, fine.",
        "  Verdict: pass",
    ];

    #[test]
    fn r_shows_every_round_and_the_pushback_in_order() {
        let mut app = reviewed();
        press(&mut app, KeyCode::Char('r'));
        shows(&mut app, &WHOLE_THREAD);
        // On to the next stage, whose work no one reviews, and after the end.
        assert_eq!(answer(&mut app, "Tested."), ["qa"]);
        assert!(app.chain.is_none());
        shows(&mut app, &WHOLE_THREAD);
        for close in ['r', 'q'] {
            press(&mut app, KeyCode::Char(close));
            assert!(!app.has_overlay());
            command(&mut app, "/hk:reviews");
            row_after_drawing(&mut app);
        }
    }

    fn row_after_drawing(app: &mut App) -> usize {
        frame(app, 100, 24);
        row(app)
    }

    #[test]
    fn agents_wear_their_team_colours_by_id() {
        let mut app = office(r#"["sec", "sec2"]"#);
        command(&mut app, "/pipeline add login");
        answer(&mut app, "Login added.");
        assert_eq!(answer(&mut app, "Fine.\nVerdict: pass"), ["sec", "sec2"]);
        press(&mut app, KeyCode::Char('r'));
        let buf = frame(&mut app, 120, 50);
        let colours: Vec<Color> = text_of(&buf)
            .iter()
            .zip(buf.content().chunks(120))
            .filter(|(text, _)| text.contains("Round 1 · Kai"))
            .map(|(_, cells)| cells.iter().find(|c| c.symbol() == "K").unwrap().fg)
            .collect();
        assert_eq!(colours, [swatch(&app.agents[1]), swatch(&app.agents[2])]);
        assert_ne!(colours[0], colours[1]);
    }

    #[test]
    fn a_restart_in_the_middle_of_a_round_shows_what_was_in_and_who_is_busy() {
        let mut app = office(r#"["sec", "qa"]"#);
        command(&mut app, "/pipeline add login");
        answer(&mut app, "Login added.");
        press(&mut app, KeyCode::Char('r'));
        shows(&mut app, &["REVIEWING", "… Round 1 is with Kai, Ren"]);
        answer(&mut app, "Leaks.\nVerdict: block");
        shows(&mut app, &["FIX 1/2", "Leaks.", "… Fix 1/2 is with Mina"]);

        let saved = app.take_chain_change().unwrap().unwrap();
        let mut app = office(r#"["sec", "qa"]"#);
        app.resume_pipeline(loaded(&serde_json::to_string(&saved).unwrap()));
        press(&mut app, KeyCode::Char('r'));
        shows(&mut app, &["FIX 1/2", "Leaks.", "… Fix 1/2 is with Mina"]);
        command(&mut app, "/pipeline stop");
        shows(&mut app, &["Mina  STOPPED", "Leaks."]);
    }

    #[test]
    fn a_nit_round_shows_as_one_while_it_runs_after_a_restart_and_after_the_end() {
        let new_app = || office_with(r#"["sec"]"#, "nit_round = true");
        let mut app = new_app();
        command(&mut app, "/pipeline add login");
        answer(&mut app, "Login added.");
        answer(&mut app, "Name it `parse`.\nVerdict: pass with nits");
        press(&mut app, KeyCode::Char('r'));
        let answering = [
            "Mina  ANSWERING NITS",
            "Work · Mina",
            "Round 1 · Kai  PASS",
            "  Name it `parse`.",
            "… Nit round is with Mina",
        ];
        shows(&mut app, &answering);
        let rows = window(&mut app, 120, 50).join("\n");
        assert!(!rows.contains("BLOCK") && !rows.contains("FIX"), "{rows}");

        let saved = app.take_chain_change().unwrap().unwrap();
        let mut app = new_app();
        app.resume_pipeline(loaded(&serde_json::to_string(&saved).unwrap()));
        press(&mut app, KeyCode::Char('r'));
        shows(&mut app, &answering);

        // The answer is an agent's text: made safe to draw.
        answer(&mut app, "Kept\u{202e}: \u{1b}[2Jpublic.");
        shows(&mut app, &["Mina  REVIEWING", "… Round 1 is with Kai"]);
        answer(&mut app, "Fair.\nVerdict: pass");
        let answered = [
            "Mina  PASSED",
            "Round 1 · Kai  PASS",
            "  Name it `parse`.",
            "Nit round · Mina",
            "  Kept⟨U+202E⟩: public.",
            "Round 1 · Kai  PASS",
            "  Fair.",
        ];
        shows(&mut app, &answered);
        let screen = text_of(&frame(&mut app, 120, 50)).concat();
        assert!(!screen.contains(['\u{1b}', '\u{202e}']), "{screen}");

        assert_eq!(answer(&mut app, "Tested."), ["qa"]);
        assert!(app.chain.is_none());
        shows(&mut app, &answered);
    }

    #[test]
    fn a_fix_round_after_the_nit_round_shows_as_a_fix_round() {
        let mut app = office_with(r#"["sec"]"#, "nit_round = true");
        command(&mut app, "/pipeline add login");
        for text in [
            "Login added.",
            "Name it.\nVerdict: pass with nits",
            "Renamed it.",
            "Broken.\nVerdict: block",
        ] {
            answer(&mut app, text);
        }
        press(&mut app, KeyCode::Char('r'));
        shows(&mut app, &["Mina  FIX 1/2", "… Fix 1/2 is with Mina"]);
    }

    /// The state in this JSON, read as it is at a restart.
    fn loaded(json: &str) -> crate::pipeline::PipelineState {
        static FILES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = FILES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let file = format!("hakoniwa-reviews-{}-{n}.json", std::process::id());
        let path = std::env::temp_dir().join(file);
        std::fs::write(&path, json).unwrap();
        let state = crate::pipeline::load(&path).unwrap().unwrap();
        std::fs::remove_file(path).unwrap();
        state
    }

    const OLD_HOLD: &str = r#"{"v":2,"input":"x","stage":0,"phase":"hold","outputs":[],
        "serial":4,"result":"Done.\n\nAfter fix round 1:\nFixed.",
        "findings":[["Kai","Still logged.\nVerdict: block"]],
        "rounds":1,"held":"still blocked by Kai after 1 fix round"}"#;

    #[test]
    fn a_state_from_before_the_history_shows_its_findings_as_the_next_round() {
        let mut app = office(r#"["sec"]"#);
        app.resume_pipeline(loaded(OLD_HOLD));
        press(&mut app, KeyCode::Char('r'));
        shows(
            &mut app,
            &[
                "Mina  HELD",
                "Work",
                "After fix round 1:",
                "Round 2 · Kai  BLOCK",
            ],
        );
    }

    #[test]
    fn a_hold_is_answered_from_the_window_which_names_it() {
        for (key, standing) in [('y', "ACCEPTED"), ('n', "STOPPED")] {
            let mut app = office(r#"["sec"]"#);
            app.resume_pipeline(loaded(OLD_HOLD));
            press(&mut app, KeyCode::Char('r'));
            // Also when scrolled to the end.
            for _ in 0..2 {
                let rows = window(&mut app, 80, 24);
                let named = "[Y]/[N] answers █ Mina";
                assert!(
                    rows[0].contains(named) && rows[0].contains("the build review needs you"),
                    "{rows:?}"
                );
                press(&mut app, KeyCode::End);
            }
            press(&mut app, KeyCode::Char(key));
            assert_eq!(app.approval_count(), 0);
            shows(&mut app, &[standing, "Still logged."]);
            assert!(!window(&mut app, 80, 24)[0].contains("answers"));
        }
    }

    #[test]
    fn the_window_follows_the_inspected_agent_by_id() {
        let mut app = reviewed();
        let threads = |app: &mut App, command_: &str| {
            command(app, command_);
            frame(app, 100, 30);
            let shown = app.reviews().len();
            app.close_overlay();
            shown
        };
        assert_eq!(threads(&mut app, "/reviews @dev"), 1);
        assert_eq!(app.focus, Some(0), "as Tab would");
        assert_eq!(threads(&mut app, "/reviews sec"), 1);
        assert_eq!(threads(&mut app, "/reviews @sec2"), 0, "another Kai");
        assert_eq!(threads(&mut app, "/reviews"), 0, "still sec2's");

        press(&mut app, KeyCode::Char('r'));
        shows(&mut app, &["No reviews with Kai yet."]);
        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Esc);
        assert_eq!(threads(&mut app, "/reviews"), 1, "everyone's again");

        command(&mut app, "/reviews @nobody");
        assert_eq!(app.last_log(), "[warn] Unknown agent '@nobody'");
        assert!(!app.has_overlay());

        let mut app = office("[]");
        press(&mut app, KeyCode::Char('r'));
        shows(&mut app, &["No reviews yet."]);
    }

    /// Work reviewed twice, each reply longer than the screen.
    fn long() -> App {
        let mut app = office(r#"["sec"]"#);
        let lines = |what: &str| -> String { (1..60).map(|n| format!("{what} {n}\n")).collect() };
        command(&mut app, "/pipeline add login");
        answer(&mut app, &lines("work"));
        answer(&mut app, &(lines("first") + "Verdict: block"));
        answer(&mut app, &lines("fix"));
        answer(&mut app, &(lines("second") + "Verdict: block"));
        app
    }

    #[test]
    fn it_opens_at_the_latest_round_and_stays_there() {
        let mut app = long();
        press(&mut app, KeyCode::Char('r'));
        let first = window(&mut app, 80, 24);
        assert!(first[0].contains("Round 2 · Kai  BLOCK"), "{first:?}");
        let at = row(&app);
        // A round comes in before any key is pressed.
        answer(&mut app, "Defended.");
        answer(&mut app, "Fine.\nVerdict: pass");
        assert_eq!(window(&mut app, 80, 24), first);
        press(&mut app, KeyCode::Char('k'));
        assert!(window(&mut app, 80, 24)[1].contains("Round 2 · Kai  BLOCK"));
        assert_eq!(row(&app), at - 1);
        // A last round that is short is at the bottom of a full window.
        press(&mut app, KeyCode::Char('r'));
        press(&mut app, KeyCode::Char('r'));
        let rows = window(&mut app, 80, 24);
        assert!(rows.last().unwrap().contains("Verdict: pass"), "{rows:?}");
    }

    #[test]
    fn every_scroll_key_and_the_wheel_move_it() {
        let mut app = long();
        press(&mut app, KeyCode::Char('r'));
        let start = row_after_drawing(&mut app);
        for (up, down, by) in [
            (KeyCode::Up, KeyCode::Down, 1),
            (KeyCode::Char('k'), KeyCode::Char('j'), 1),
            (KeyCode::PageUp, KeyCode::PageDown, 10),
            (KeyCode::Char('['), KeyCode::Char(']'), 10),
        ] {
            press(&mut app, up);
            assert_eq!(row_after_drawing(&mut app), start - by, "{up}");
            press(&mut app, down);
            assert_eq!(row_after_drawing(&mut app), start, "{down}");
        }
        for (kind, at) in [
            (MouseEventKind::ScrollUp, start - 3),
            (MouseEventKind::ScrollDown, start),
        ] {
            let wheel = MouseEvent {
                kind,
                column: 5,
                row: 5,
                modifiers: KeyModifiers::NONE,
            };
            keys::handle(&mut app, &Event::Mouse(wheel), &UiHitTargets::default());
            assert_eq!(row_after_drawing(&mut app), at);
        }
        for end in [KeyCode::End, KeyCode::Char('G')] {
            press(&mut app, end);
            let bottom = row_after_drawing(&mut app);
            assert!(bottom > start);
            press(&mut app, KeyCode::Up);
            assert_eq!(row_after_drawing(&mut app), bottom - 1);
        }
    }

    /// The rows of the Requests window, opened with `v`.
    fn requests(app: &mut App) -> Vec<String> {
        press(app, KeyCode::Char('v'));
        let buf = frame(app, 120, 60);
        let inside = centered_modal(buf.area, 86, 80).inner(Margin::new(1, 1));
        let row = |row: Rect| {
            row.positions()
                .map(|at| buf[at].symbol())
                .collect::<String>()
        };
        let rows = inside.rows().map(|r| row(r).trim_end().to_string());
        rows.filter(|r| !r.is_empty()).collect()
    }

    /// The rows under the request's question.
    fn digest(app: &mut App) -> Vec<String> {
        let rows = requests(app);
        let from = rows.iter().position(|r| r.starts_with("Branch:")).unwrap();
        rows[from + 1..].to_vec()
    }

    const HINT: &str = "[r] full review history";

    #[test]
    fn a_held_request_shows_what_blocks_and_the_pushback() {
        for (last, badge) in [
            ("Still leaks.\nVerdict: block", "BLOCK"),
            ("Hm.", "NO VERDICT"),
        ] {
            let mut app = office(r#"["sec", "qa"]"#);
            command(&mut app, "/pipeline add login");
            answer(&mut app, "Login added.");
            for fix in ["Fixed one.", "The other is redacted."] {
                answer(&mut app, "An old point.\nVerdict: block");
                answer(&mut app, fix);
            }
            // Kai's third review doesn't pass it; Ren's does.
            let runs = app.take_run_actions();
            for (run, text) in runs.into_iter().zip([last, "Fine.\nVerdict: pass"]) {
                finish(&mut app, run, text);
            }
            let kai = format!("Round 3 · Kai  {badge}");
            let mut wanted = vec!["build", "Fix 2/2 · Mina", "  The other is redacted.", &kai];
            let last: Vec<String> = last.lines().map(|l| format!("  {l}")).collect();
            wanted.extend(last.iter().map(String::as_str));
            wanted.push(HINT);
            assert_eq!(digest(&mut app), wanted);

            press(&mut app, KeyCode::Char('r'));
            shows(
                &mut app,
                &["Fix 1/2 · Mina", "  Fixed one.", "Round 3 · Ren  PASS"],
            );
            press(&mut app, KeyCode::Esc);
            requests(&mut app);
            press(&mut app, KeyCode::Char('n'));
            assert!(app.chain.is_none(), "answered from REQUESTS");
        }
    }

    /// Ticket `n` with one review by Kai, held for `held`.
    fn held_ticket(n: u64, review: &str, held: &str) -> String {
        format!(
            r#"{{"number":{n},"title":"T{n}","result":"Did it.",
                "findings":[["Kai","{review}"]],"rounds":0,{held}}}"#
        )
    }

    fn with_tickets(phase: &str, tickets: &[String]) -> App {
        let mut app = office(r#"["sec"]"#);
        app.resume_pipeline(loaded(&format!(
            r#"{{"v":2,"input":"x","stage":0,"phase":"{phase}","outputs":[],"serial":4,
                "tickets":[{}]}}"#,
            tickets.join(",")
        )));
        app
    }

    #[test]
    fn each_held_ticket_has_its_own_reviews_in_the_request() {
        let tickets = [
            held_ticket(4, r"Leaks.\nVerdict: block", r#""held":"blocked""#),
            held_ticket(5, r"Fine.\nVerdict: pass", r#""passed":true"#),
            held_ticket(6, r"Odd\u202e.\u001b[2J", r#""held":"no verdict""#),
        ];
        let wanted = [
            "build · #4 T4",
            "Round 1 · Kai  BLOCK",
            "  Leaks.",
            "  Verdict: block",
            "build · #6 T6",
            "Round 1 · Kai  NO VERDICT",
            "  Odd⟨U+202E⟩.␛[2J",
            HINT,
        ];
        assert_eq!(digest(&mut with_tickets("hold", &tickets)), wanted);
    }

    #[test]
    fn a_gate_shows_the_latest_reviews_with_their_nits() {
        let passed = held_ticket(5, r"A nit.\nVerdict: pass", r#""passed":true"#);
        let wanted = [
            "build · #5 T5",
            "Round 1 · Kai  PASS",
            "  A nit.",
            "  Verdict: pass",
            HINT,
        ];
        assert_eq!(digest(&mut with_tickets("gate", &[passed])), wanted);
        assert!(
            digest(&mut with_tickets("gate", &[])).is_empty(),
            "no reviews"
        );
    }

    #[test]
    fn a_request_that_is_not_about_reviews_shows_none() {
        // The ticket list of the stage after the reviewed one failed.
        let saved = reviewed().take_chain_change().unwrap().unwrap();
        let mut saved = serde_json::to_value(saved).unwrap();
        saved["phase"] = "unlisted".into();
        let mut app = office(r#"["sec"]"#);
        app.resume_pipeline(loaded(&saved.to_string()));
        assert_eq!(app.reviews().len(), 1);
        assert!(digest(&mut app).is_empty());

        // A tool asks while a stage is held: only the pipeline's own request shows reviews.
        let mut app = office(r#"["sec"]"#);
        let line = r#"{"request_id":"r1","agent":"dev","approval":"Edit main.rs"}"#;
        app.apply_event(crate::events::parse_jsonl_line(line).unwrap().unwrap());
        app.resume_pipeline(loaded(OLD_HOLD));
        let rows = requests(&mut app);
        let second = rows.iter().position(|r| r.starts_with("2/2")).unwrap();
        assert!(!rows[..second].concat().contains("Round"), "{rows:?}");
        assert!(rows[second..].concat().contains("Round 2 · Kai  BLOCK"));
    }

    #[test]
    fn hidden_characters_never_reach_the_screen() {
        let mut app = office(r#"["sec"]"#);
        app.resume_pipeline(loaded(
            r#"{"v":2,"input":"x","stage":0,"phase":"gate","outputs":[],"serial":4,
                "tickets":[{"number":4,"title":"Fix \u001b[2J\u202eit",
                  "result":"Done\u001b]52;c;x\u0007.\n    let x;\u202e",
                  "findings":[["Kai","\u001b[31mBad\u202e.\nVerdict: pass"]],"passed":true}]}"#,
        ));
        press(&mut app, KeyCode::Char('r'));
        let screen = text_of(&frame(&mut app, 120, 50)).concat();
        assert!(
            !screen.contains(['\u{1b}', '\u{7}', '\u{202e}']),
            "{screen}"
        );
        shows(
            &mut app,
            &[
                "build · #4 Fix ⟨U+202E⟩it",
                "  Done.",
                "      let x;⟨U+202E⟩",
                "  Bad⟨U+202E⟩.",
            ],
        );
    }

    #[test]
    fn it_fits_any_window() {
        for app in [&mut reviewed(), &mut long(), &mut office("[]")] {
            for (w, h) in [(1, 1), (13, 7), (24, 8), (40, 14), (300, 90)] {
                app.open_list(List::Reviews);
                frame(app, w, h);
            }
        }
    }
}
