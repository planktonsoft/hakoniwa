//! `hakoniwa --demo`: the built-in team acts out a short story, over and over, so you can see
//! what Hakoniwa shows without connecting an agent. The story is ordinary v1 events
//! (see `docs/events.md`), played in-process: nothing is read from or written to disk.

use std::time::{Duration, Instant};

use crate::events::{StudioEvent, parse_jsonl_line};

/// `(seconds after the previous step, event)`. The approval waits for `Y`/`N` for a while,
/// then the story answers it itself.
const SCRIPT: &[(f32, &str)] = &[
    (0.5, r#"{"stage":"/to-spec","status":"active"}"#),
    (0.0, r#"{"stage":"/tdd","status":"pending"}"#),
    (0.0, r#"{"stage":"/review","status":"pending"}"#),
    (0.0, r#"{"stage":"/qa","status":"pending"}"#),
    (
        1.0,
        r#"{"agent":"sora","station":"Whiteboard","log":"Reading issue #12: login times out"}"#,
    ),
    (
        3.0,
        r#"{"agent":"sora","log":"Wrote docs/specs/login-timeout.md"}"#,
    ),
    (
        2.0,
        r#"{"agent":"sora","approval":"Spec for the login timeout is ready","branch":"spec/login-timeout","request_id":"demo-spec"}"#,
    ),
    (10.0, r#"{"resolve":true}"#),
    (1.0, r#"{"stage":"/to-spec","status":"done"}"#),
    (
        0.0,
        r#"{"agent":"sora","station":"Whiteboard","alert":false}"#,
    ),
    (
        0.0,
        r#"{"agent":"mina","stage":"/tdd","status":"active","station":"DevDesk","log":"Writing a failing test: login_times_out_after_30s"}"#,
    ),
    (
        3.5,
        r#"{"agent":"mina","log":"Red: the test fails as expected"}"#,
    ),
    (
        3.0,
        r#"{"agent":"mina","log":"Green: added a 30 s timeout to the session check"}"#,
    ),
    (2.5, r#"{"stage":"/tdd","status":"done"}"#),
    (
        0.0,
        r#"{"agent":"sora","stage":"/review","status":"active","station":"DevDesk","log":"Reviewing the diff: 2 files"}"#,
    ),
    (
        4.0,
        r#"{"agent":"sora","log":"Looks good; one note on naming"}"#,
    ),
    (
        1.5,
        r#"{"agent":"mina","station":"Lounge","log":"Taking a break"}"#,
    ),
    (1.0, r#"{"stage":"/review","status":"done"}"#),
    (
        0.0,
        r#"{"agent":"ren","stage":"/qa","status":"active","station":"ServerRack","log":"Running the full test suite"}"#,
    ),
    (0.0, r#"{"agent":"sora","station":"Whiteboard"}"#),
    (4.0, r#"{"agent":"ren","log":"142 passed, 0 failed"}"#),
    (1.5, r#"{"stage":"/qa","status":"done"}"#),
    (
        0.0,
        r#"{"agent":"ren","station":"Lounge","log":"Shipped. Coffee time."}"#,
    ),
    (0.5, r#"{"agent":"sora","station":"Lounge"}"#),
    // Back to work, and round again.
    (8.0, r#"{"agent":"mina","station":"DevDesk"}"#),
    (0.0, r#"{"agent":"ren","station":"ServerRack"}"#),
    (
        0.0,
        r#"{"agent":"sora","station":"Whiteboard","log":"Next issue"}"#,
    ),
];

/// Plays [`SCRIPT`] in a loop.
pub struct Demo {
    events: Vec<(Duration, StudioEvent)>,
    step: usize,
    next_at: Instant,
}

impl Demo {
    pub fn new(now: Instant) -> Self {
        let events: Vec<(Duration, StudioEvent)> = SCRIPT
            .iter()
            .map(|(secs, line)| {
                let ev = parse_jsonl_line(line)
                    .expect("the demo script is valid")
                    .expect("the demo script has no blank lines");
                (Duration::from_secs_f32(*secs), ev)
            })
            .collect();
        let next_at = now + events[0].0;
        Self {
            events,
            step: 0,
            next_at,
        }
    }

    /// The events due by `now`.
    pub fn poll(&mut self, now: Instant) -> Vec<StudioEvent> {
        let mut due = Vec::new();
        while now >= self.next_at {
            due.push(self.events[self.step].1.clone());
            self.step = (self.step + 1) % self.events.len();
            self.next_at += self.events[self.step].0;
        }
        due
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::App;
    use crate::config::{StageStatus, Station, StudioConfig};

    #[test]
    fn the_story_plays_in_order_and_loops() {
        let t0 = Instant::now();
        let mut demo = Demo::new(t0);
        assert!(
            demo.poll(t0).is_empty(),
            "nothing before the first step is due"
        );
        let total: f32 = SCRIPT.iter().map(|(s, _)| s).sum();
        // A little slack either side: the steps add up as `Duration`s, the total as `f32`.
        let first_round = demo.poll(t0 + Duration::from_secs_f32(total + 0.05));
        assert_eq!(first_round.len(), SCRIPT.len());
        // The story has started again from the top.
        let again = demo.poll(t0 + Duration::from_secs_f32(total + SCRIPT[0].0 + 0.05));
        // The opening steps all fall at the same moment.
        let opening = SCRIPT[1..].iter().take_while(|(s, _)| *s == 0.0).count() + 1;
        assert_eq!(again, first_round[..opening]);
    }

    #[test]
    fn the_story_drives_the_built_in_team_through_every_stage() {
        let mut app = App::from_config(&StudioConfig::default());
        let t0 = Instant::now();
        let mut demo = Demo::new(t0);
        let mut saw_gate = false;
        let mut decisions = 0;
        let mut t = t0;
        let total: f32 = SCRIPT.iter().map(|(s, _)| s).sum();
        while t < t0 + Duration::from_secs_f32(total - 7.5) {
            for ev in demo.poll(t) {
                decisions += usize::from(app.apply_event(ev).is_some());
            }
            saw_gate |= app.current_approval().is_some();
            app.on_tick_at(t);
            t += Duration::from_millis(100);
        }
        assert!(saw_gate, "the story asks for an approval");
        assert_eq!(decisions, 1, "and answers it itself when nobody does");
        let statuses: Vec<_> = app.pipeline.iter().map(|s| s.status).collect();
        assert_eq!(statuses, [StageStatus::Done; 4]);
        assert!(app.agents.iter().all(|a| a.station == Station::Lounge));
        assert!(
            !app.logs.iter().any(|l| l.text.contains("[warn]")),
            "every step names a known agent"
        );
    }
}
