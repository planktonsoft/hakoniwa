//! The plain phrases the prompt bar understands, the `/` command each stands for, and what a
//! line close to one was probably meant to say.

use End::{Issues, Line, Prompt};
use Part::{Agent, Mention, Word};

use crate::issues::only_issues;

/// What one word of a phrase must be.
enum Part {
    /// This word, in any case.
    Word(&'static str),
    /// An agent named with `@`. A phrase that starts work takes only this, so that
    /// `continue the review` starts nothing, not even with an agent whose role is `review`.
    Mention,
    /// An agent named with or without `@`, as itself or as an owner: `mina`, `@mina`, `mina's`.
    Agent,
}

/// What follows the words of a phrase.
enum End {
    /// Nothing: the whole line is the phrase.
    Line,
    /// What the agent should do, passed on as typed.
    Prompt,
    /// Issues to work, and nothing else. They follow the command as `#67 #68`, after the stage
    /// to start at.
    Issues,
}

struct Phrase {
    words: &'static [Part],
    end: End,
    command: &'static str,
    /// Whether you are asked before the command runs, because it stops or deletes something, or
    /// starts a pipeline.
    asks: bool,
}

const fn phrase(words: &'static [Part], end: End, command: &'static str) -> Phrase {
    Phrase {
        words,
        end,
        command,
        asks: false,
    }
}

/// A phrase that is the whole line, and asks before its command runs.
const fn asking(words: &'static [Part], command: &'static str) -> Phrase {
    Phrase {
        words,
        end: Line,
        command,
        asks: true,
    }
}

/// A phrase that starts a pipeline on the issues after it, and asks first.
const fn starting(words: &'static [Part]) -> Phrase {
    Phrase {
        words,
        end: Issues,
        command: "/pipeline",
        asks: true,
    }
}

const PHRASES: [Phrase; 29] = [
    phrase(&[Mention], Prompt, "/run"),
    phrase(&[Word("ask"), Mention, Word("to")], Prompt, "/run"),
    phrase(&[Word("resume"), Mention], Prompt, "/resume"),
    phrase(&[Word("continue"), Mention], Prompt, "/resume"),
    phrase(&[Word("show"), Word("diff")], Line, "/diff"),
    phrase(&[Word("show"), Agent, Word("diff")], Line, "/diff"),
    phrase(&[Word("diff"), Word("of"), Agent], Line, "/diff"),
    phrase(&[Word("show"), Word("output")], Line, "/output"),
    phrase(&[Word("show"), Agent, Word("output")], Line, "/output"),
    phrase(&[Word("output"), Word("of"), Agent], Line, "/output"),
    phrase(&[Word("show"), Word("logs")], Line, "/output"),
    phrase(&[Word("show"), Agent, Word("logs")], Line, "/output"),
    phrase(&[Word("logs"), Word("of"), Agent], Line, "/output"),
    phrase(&[Word("show"), Word("reviews")], Line, "/reviews"),
    phrase(&[Word("show"), Agent, Word("reviews")], Line, "/reviews"),
    phrase(&[Word("reviews"), Word("of"), Agent], Line, "/reviews"),
    phrase(&[Word("pipeline"), Word("status")], Line, "/pipeline"),
    phrase(&[Word("show"), Word("pipeline")], Line, "/pipeline"),
    // Before the ones that name an agent: `stop pipeline` is never about an agent.
    asking(&[Word("stop"), Word("pipeline")], "/pipeline stop"),
    asking(&[Word("cancel"), Word("pipeline")], "/pipeline stop"),
    asking(&[Word("clean"), Word("worktrees")], "/pipeline clean"),
    asking(
        &[Word("clean"), Word("up"), Word("worktrees")],
        "/pipeline clean",
    ),
    asking(&[Word("stop"), Agent], "/cancel"),
    asking(&[Word("cancel"), Agent], "/cancel"),
    asking(&[Mention, Word("stop")], "/cancel"),
    asking(&[Mention, Word("cancel")], "/cancel"),
    starting(&[Word("work"), Word("on")]),
    starting(&[Word("implement")]),
    starting(&[Word("build")]),
];

/// Words that make no difference to what a line means.
const FILLERS: [&str; 2] = ["the", "please"];

/// Punctuation that makes no difference after a word, or on its own.
const PUNCTUATION: [char; 3] = [',', '.', '!'];

/// Orders to stop an agent. Alone they are no prompt: the agent would start a run to read them.
const STOPS: [&str; 2] = ["stop", "cancel"];

/// The `/` command that a phrase stands for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Command {
    /// As you would type it, with its arguments.
    pub line: String,
    /// Whether you are asked before it runs.
    pub asks: bool,
    /// The phrase that gave it: its words, with `@agent` for any agent, such as
    /// `show @agent diff`. It has nothing in it that was typed.
    pub phrase: String,
    /// The agent the line names, without the `@`. There may be no such agent.
    pub agent: Option<String>,
}

/// The `/` command a plain line stands for, or none.
///
/// The whole line must be one of [`PHRASES`]. Case, spaces, [`FILLERS`] and [`PUNCTUATION`]
/// after a word make no difference, except in a prompt, which is passed on as typed. A prompt
/// needs a word that isn't a filler, and must be more than one of [`STOPS`]. The agent is
/// written as `@name`, also when `is_agent` doesn't know it: the command says so then. But if
/// the line is also a typo away from a phrase that names no such stranger, it stands for
/// nothing: `stop pipelin` isn't about an agent called `pipelin`.
///
/// A phrase that starts a pipeline takes only issues after it (see [`only_issues`]), and starts
/// at `ticket_stage`, the stage that works tickets, or at the first stage when there is none.
pub fn command_for(
    line: &str,
    ticket_stage: Option<&str>,
    is_agent: impl Fn(&str) -> bool,
) -> Option<Command> {
    let readings = PHRASES.iter().filter_map(|p| p.read(line, ticket_stage));
    let mut exact = readings.filter(|reading| reading.typos == 0);
    let command = exact.find_map(Reading::command)?;
    let stranger = command.agent.as_deref().is_some_and(|name| !is_agent(name));
    let typo = stranger && matches!(hint_for(line, ticket_stage, is_agent), Hint::DidYouMean(_));
    (!typo).then_some(command)
}

/// What to say about a line that is no phrase.
#[derive(Debug, PartialEq, Eq)]
pub enum Hint {
    /// It names this agent (without the `@`), but not what to do.
    NoText(String),
    /// These commands are equally close to it; there is at least one.
    DidYouMean(Vec<String>),
    /// It is close to no phrase.
    NotUnderstood,
}

/// What a line that is no phrase was probably meant to say.
///
/// The closest phrase is the one with the fewest typos, at most one in each of its words: a
/// letter missing, added or changed, or two neighbours swapped. When several are equally
/// close, the hint names the command of each. One about an agent that `is_agent` doesn't know
/// is no hint: `diff on parser` is about something else.
///
/// A command that starts a pipeline names `ticket_stage`, as in [`command_for`].
pub fn hint_for(line: &str, ticket_stage: Option<&str>, is_agent: impl Fn(&str) -> bool) -> Hint {
    closest(&PHRASES, line, ticket_stage, is_agent)
}

/// [`hint_for`], over these phrases.
fn closest(
    phrases: &[Phrase],
    line: &str,
    ticket_stage: Option<&str>,
    is_agent: impl Fn(&str) -> bool,
) -> Hint {
    let readings = phrases.iter().filter_map(|p| p.read(line, ticket_stage));
    let mut readings: Vec<Reading> = readings.collect();
    // Before unknown agents are dropped, so that `@mnia` alone can be told there is no such one.
    if let Some(agent) = readings.iter().find_map(Reading::lacks_text) {
        return Hint::NoText(agent.to_string());
    }
    readings.retain(|reading| reading.agent.is_none_or(&is_agent));
    let fewest = readings.iter().map(|reading| reading.typos).min();
    readings.retain(|reading| Some(reading.typos) == fewest);
    let mut commands: Vec<String> = readings.iter().filter_map(Reading::suggestion).collect();
    // Two phrases can stand for the same command.
    commands.sort();
    commands.dedup();
    if commands.is_empty() {
        Hint::NotUnderstood
    } else {
        Hint::DidYouMean(commands)
    }
}

/// A line read as one of the phrases.
struct Reading<'a> {
    phrase: &'a Phrase,
    /// How many of the phrase's words have a typo.
    typos: usize,
    /// The agent it names, without the `@`.
    agent: Option<&'a str>,
    meaning: Meaning,
}

enum Meaning {
    /// The command with this line.
    Command(String),
    /// Work for an agent, without saying what.
    NoText,
    /// Work for an agent, but the text is only one of [`STOPS`].
    Stop,
}

impl<'a> Reading<'a> {
    /// The command it stands for, if it is one.
    fn command(self) -> Option<Command> {
        let Meaning::Command(line) = self.meaning else {
            return None;
        };
        Some(Command {
            line,
            asks: self.phrase.asks,
            phrase: self.phrase.name(),
            agent: self.agent.map(str::to_string),
        })
    }

    /// The agent, if the line doesn't say what it should do.
    fn lacks_text(&self) -> Option<&'a str> {
        self.agent
            .filter(|_| matches!(self.meaning, Meaning::NoText))
    }

    /// The command to suggest.
    fn suggestion(&self) -> Option<String> {
        match &self.meaning {
            Meaning::Command(line) => Some(line.clone()),
            Meaning::Stop => self.agent.map(|agent| format!("/cancel @{agent}")),
            Meaning::NoText => None,
        }
    }
}

impl Phrase {
    /// Its words, with `@agent` for any agent. No two phrases have the same.
    fn name(&self) -> String {
        let word = |part: &Part| match part {
            Word(word) => *word,
            Mention | Agent => "@agent",
        };
        let words: Vec<&str> = self.words.iter().map(word).collect();
        words.join(" ")
    }

    /// `line` as this phrase, if each word is the phrase's or one typo away from it.
    fn read<'a>(&'a self, line: &'a str, ticket_stage: Option<&str>) -> Option<Reading<'a>> {
        let words: Vec<&str> = line.split_whitespace().collect();
        let start = (0, None, &words[..]);
        let (typos, agent, rest) =
            self.words
                .iter()
                .try_fold(start, |(typos, agent, words), part| {
                    let (word, rest) = next_word(words)?;
                    let (more, named) = part.read(word)?;
                    Some((typos + more, named.or(agent), rest))
                })?;
        let argument = agent.map(|name| format!(" @{name}")).unwrap_or_default();
        let command = format!("{}{argument}", self.command);
        let meaning = self.meaning(command, rest, ticket_stage)?;
        Some(Reading {
            phrase: self,
            typos,
            agent,
            meaning,
        })
    }

    /// What the phrase means with the words after it; none if they don't fit its end.
    /// `command` has the agent already.
    fn meaning(&self, command: String, rest: &[&str], stage: Option<&str>) -> Option<Meaning> {
        let input = match self.end {
            Prompt => return Some(work(&command, rest)),
            Line => next_word(rest).is_none().then(String::new),
            Issues => pipeline_input(rest, stage),
        };
        Some(Meaning::Command(command + &input?))
    }
}

/// The end of a command that starts a pipeline at `stage`, on the issues that `words` name; none
/// if they say anything else.
fn pipeline_input(words: &[&str], stage: Option<&str>) -> Option<String> {
    let issues = only_issues(&without_fillers(words))?;
    let from = stage.map(|name| format!(" --from {name}"));
    let issues = issues.iter().map(|n| format!(" #{n}"));
    Some(from.into_iter().chain(issues).collect())
}

/// What a phrase that gives an agent work means with these words after it.
fn work(command: &str, words: &[&str]) -> Meaning {
    match next_word(words) {
        None => Meaning::NoText,
        Some((word, rest)) if is_stop(word) && next_word(rest).is_none() => Meaning::Stop,
        Some(_) => Meaning::Command(format!("{command} {}", words.join(" "))),
    }
}

impl Part {
    /// How many typos `word` has as this part, and the agent it names; none if it isn't this
    /// part at all.
    fn read<'a>(&self, word: &'a str) -> Option<(usize, Option<&'a str>)> {
        let name = match self {
            Word(expected) => return typos(word, expected).map(|typos| (typos, None)),
            Mention => word.strip_prefix('@'),
            Agent => Some(owner(word.strip_prefix('@').unwrap_or(word))),
        };
        name.filter(|n| !n.is_empty()).map(|n| (0, Some(n)))
    }
}

/// 0 if `word` is the expected one in any case, 1 if one typo makes the difference (a letter
/// missing, added or changed, or two neighbours swapped), and none if it takes more.
fn typos(word: &str, expected: &str) -> Option<usize> {
    let letters = |s: &str| s.to_ascii_lowercase().chars().collect::<Vec<char>>();
    let (word, expected) = (letters(word), letters(expected));
    let same = |(a, b): &(&char, &char)| a == b;
    let start = word.iter().zip(&expected).take_while(same).count();
    let (word, expected) = (&word[start..], &expected[start..]);
    let backwards = word.iter().rev().zip(expected.iter().rev());
    let end = backwards.take_while(same).count();
    // What is left between the start and the end that both have.
    match (&word[..word.len() - end], &expected[..expected.len() - end]) {
        ([], []) => Some(0),
        ([_], []) | ([], [_]) | ([_], [_]) => Some(1),
        ([a, b], [c, d]) if (a, b) == (d, c) => Some(1),
        _ => None,
    }
}

/// `mina` in `mina's`, also with the curly apostrophe of pasted text.
fn owner(word: &str) -> &str {
    let suffix = ["'s", "’s", "'S", "’S"];
    suffix
        .iter()
        .find_map(|s| word.strip_suffix(s))
        .unwrap_or(word)
}

fn is(word: &str, expected: &str) -> bool {
    word.eq_ignore_ascii_case(expected)
}

fn is_filler(word: &str) -> bool {
    FILLERS.iter().any(|filler| is(word, filler))
}

/// Splits off the first word that isn't a filler, without the punctuation after it.
fn next_word<'a, 'b>(words: &'b [&'a str]) -> Option<(&'a str, &'b [&'a str])> {
    let bare = |word: &'a str| word.trim_end_matches(PUNCTUATION);
    let says_something = |word: &&'a str| !bare(word).is_empty() && !is_filler(bare(word));
    let at = words.iter().position(says_something)?;
    Some((bare(words[at]), &words[at + 1..]))
}

/// The words that [`next_word`] finds, with a space between them.
fn without_fillers(mut words: &[&str]) -> String {
    let next = std::iter::from_fn(|| {
        let (word, rest) = next_word(words)?;
        words = rest;
        Some(word)
    });
    next.collect::<Vec<&str>>().join(" ")
}

fn is_stop(word: &str) -> bool {
    STOPS.iter().any(|stop| is(word, stop))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// The stage that works tickets.
    const TDD: Option<&str> = Some("tdd");

    /// Lines of random words, most of them words that phrases are made of. A small seeded
    /// generator (xorshift) picks them, so the laws need no new dependency.
    pub(crate) fn random_lines(count: usize) -> Vec<String> {
        const WORDS: [&str; 51] = [
            "show",
            "Show",
            "diff",
            "output",
            "logs",
            "reviews",
            "of",
            "pipeline",
            "status",
            "ask",
            "to",
            "resume",
            "continue",
            "@mina",
            "@Ren",
            "@nobody",
            "@",
            "mina",
            "mina's",
            "@mina's",
            "'s",
            "the",
            "please",
            "stop",
            "cancel",
            "stop!",
            "diff.",
            "!",
            "fix",
            "/diff",
            "/",
            "--from",
            "shwo",
            "dif",
            "outptu",
            "@kai",
            "clean",
            "up",
            "worktrees",
            ",",
            "stop,",
            "please,",
            "pipelin",
            "work",
            "on",
            "implement",
            "build",
            "#67",
            "#68,",
            "issue",
            "and",
        ];
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        let mut below = |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as usize
        };
        (0..count)
            .map(|_| {
                let words: Vec<&str> = (0..below(6)).map(|_| WORDS[below(WORDS.len())]).collect();
                words.join(" ")
            })
            .collect()
    }

    /// The command of a line, whoever it names.
    fn command_line(line: &str) -> Option<String> {
        command_for(line, TDD, |_| true).map(|command| command.line)
    }

    #[test]
    fn each_phrase_stands_for_its_command() {
        for (line, command) in [
            ("@mina fix the flaky test", "/run @mina fix the flaky test"),
            ("ask @mina to fix the test", "/run @mina fix the test"),
            ("resume @mina add a test", "/resume @mina add a test"),
            ("continue @mina add a test", "/resume @mina add a test"),
            ("show diff", "/diff"),
            ("show mina's diff", "/diff @mina"),
            ("show mina’s diff", "/diff @mina"),
            ("show @mina's diff", "/diff @mina"),
            ("show @mina diff", "/diff @mina"),
            ("show mina diff", "/diff @mina"),
            ("diff of mina", "/diff @mina"),
            ("diff of @mina", "/diff @mina"),
            ("show output", "/output"),
            ("show mina's output", "/output @mina"),
            ("output of mina", "/output @mina"),
            ("show logs", "/output"),
            ("show @mina logs", "/output @mina"),
            ("logs of mina", "/output @mina"),
            ("show reviews", "/reviews"),
            ("show mina's reviews", "/reviews @mina"),
            ("reviews of mina", "/reviews @mina"),
            ("pipeline status", "/pipeline"),
            ("show pipeline", "/pipeline"),
            ("stop mina", "/cancel @mina"),
            ("stop @mina", "/cancel @mina"),
            ("cancel mina", "/cancel @mina"),
            ("cancel @mina", "/cancel @mina"),
            ("@mina stop", "/cancel @mina"),
            ("@mina cancel", "/cancel @mina"),
            ("stop pipeline", "/pipeline stop"),
            ("cancel pipeline", "/pipeline stop"),
            ("clean worktrees", "/pipeline clean"),
            ("clean up worktrees", "/pipeline clean"),
            ("work on #67", "/pipeline --from tdd #67"),
            ("implement #67 and #68", "/pipeline --from tdd #67 #68"),
            ("build issue 67", "/pipeline --from tdd #67"),
        ] {
            assert_eq!(command_line(line).as_deref(), Some(command), "{line}");
        }
    }

    #[test]
    fn a_command_says_which_phrase_gave_it_and_whom_it_names() {
        for (line, phrase, agent) in [
            ("@mina fix the test", "@agent", Some("mina")),
            ("Ask @mina to fix it", "ask @agent to", Some("mina")),
            ("show diff", "show diff", None),
            ("please show Mina's diff.", "show @agent diff", Some("Mina")),
            ("show me the diff", "show @agent diff", Some("me")),
            ("stop the pipeline", "stop pipeline", None),
            ("@mina stop", "@agent stop", Some("mina")),
            ("work on #67", "work on", None),
        ] {
            let command = command_for(line, TDD, is_agent).unwrap();
            assert_eq!(command.phrase, phrase, "{line}");
            assert_eq!(command.agent.as_deref(), agent, "{line}");
        }
    }

    #[test]
    fn no_two_phrases_have_the_same_name() {
        let names: std::collections::HashSet<String> = PHRASES.iter().map(Phrase::name).collect();
        assert_eq!(names.len(), PHRASES.len(), "{names:?}");
    }

    #[test]
    fn only_issues_may_follow_a_phrase_that_starts_a_pipeline() {
        for verb in ["work on", "implement", "build"] {
            for (issues, command) in [
                ("#67", "/pipeline --from tdd #67"),
                ("67", "/pipeline --from tdd #67"),
                ("issue 67", "/pipeline --from tdd #67"),
                ("the ticket #67, please!", "/pipeline --from tdd #67"),
                ("#67, #68 and #69", "/pipeline --from tdd #67 #68 #69"),
                ("#67 , #68", "/pipeline --from tdd #67 #68"),
                ("#67 & #68", "/pipeline --from tdd #67 #68"),
                (
                    "https://github.com/o/r/issues/67",
                    "/pipeline --from tdd #67",
                ),
            ] {
                let line = format!("{verb} {issues}");
                assert_eq!(command_line(&line).as_deref(), Some(command), "{line}");
            }
            for rest in ["", "the parser", "issue", "#67 but skip the tests"] {
                let line = format!("{verb} {rest}");
                assert_eq!(command_line(&line), None, "{line}");
                assert_eq!(hint(&line), Hint::NotUnderstood, "{line}");
            }
        }
        assert_eq!(command_line("don't work on #67"), None);
    }

    #[test]
    fn a_pipeline_without_a_stage_that_works_tickets_starts_at_its_first() {
        let command = command_for("work on #67", None, is_agent).unwrap();
        assert_eq!(command.line, "/pipeline #67");
        assert!(command.asks);
        let meant = did_you_mean(&["/pipeline #67"]);
        assert_eq!(hint_for("wokr on #67", None, is_agent), meant);
    }

    #[test]
    fn case_spaces_politeness_and_the_end_of_the_line_make_no_difference() {
        for (line, command) in [
            ("  SHOW   the Diff ", "/diff"),
            ("please show mina's diff.", "/diff @mina"),
            ("show the pipeline please!", "/pipeline"),
            ("show MINA'S diff", "/diff @MINA"),
            ("Pipeline status !", "/pipeline"),
            ("Please ask @mina to add a test", "/run @mina add a test"),
            ("show diff, please", "/diff"),
            (
                "@mina, fix the test, please",
                "/run @mina fix the test, please",
            ),
            ("Please STOP the pipeline!", "/pipeline stop"),
            ("clean up the worktrees, please.", "/pipeline clean"),
            ("please, stop @mina", "/cancel @mina"),
            ("@mina please STOP!", "/cancel @mina"),
            ("@mina stop please", "/cancel @mina"),
            ("@mina stop, please", "/cancel @mina"),
            ("@mina stop , please !", "/cancel @mina"),
            ("@mina, cancel. Please.", "/cancel @mina"),
        ] {
            assert_eq!(command_line(line).as_deref(), Some(command), "{line}");
        }
    }

    #[test]
    fn a_prompt_keeps_the_words_and_the_punctuation_it_was_typed_with() {
        for (line, command) in [
            ("@mina The tests fail!", "/run @mina The tests fail!"),
            ("@mina please run ls .", "/run @mina please run ls ."),
            (
                "@mina stop logging tokens",
                "/run @mina stop logging tokens",
            ),
            ("resume @mina the review.", "/resume @mina the review."),
            ("@mina stop, then rebase", "/run @mina stop, then rebase"),
        ] {
            assert_eq!(command_line(line).as_deref(), Some(command), "{line}");
        }
    }

    #[test]
    fn other_lines_stand_for_nothing() {
        for line in [
            "",
            "!",
            "please",
            "why did @ren block this?",
            "mina fix the test",
            "ask mina to fix the test",
            "ask @mina to",
            "continue the review",
            "resume mina",
            "resume mina add a test",
            "resume @mina",
            "continue @mina please.",
            "@mina",
            "@mina!",
            "@ fix the test",
            "ask @mina to stop",
            "resume @mina cancel",
            "don't stop mina",
            "stop mina and ren",
            "stop, please!",
            "cancel",
            "stop @",
            "clean",
            "clean up",
            "clean worktrees --force",
            "clean up the parser",
            "show diff of the parser",
            "show",
            "show me",
            "show 's diff",
            "show @ diff",
            "diff",
            "diff of",
            "what is mina doing",
            "don't show diff",
            "pipeline",
            "stop",
            "/diff",
            "/show diff",
        ] {
            assert_eq!(command_line(line), None, "{line}");
        }
    }

    /// Fillers aside, the words that say who works: `@agent` comes first, or after these.
    fn starts_work(line: &str) -> bool {
        let mut words = line
            .split_whitespace()
            .map(|w| w.trim_end_matches([',', '.', '!']))
            .filter(|w| !["", "the", "please"].contains(w));
        let first = words.next().unwrap_or_default();
        let named = if ["ask", "resume", "continue"].contains(&first) {
            words.next().unwrap_or_default()
        } else {
            first
        };
        named.starts_with('@')
    }

    #[test]
    fn laws_a_slash_line_never_matches_and_only_a_mention_in_its_place_starts_work() {
        let mut matched = 0;
        for line in random_lines(20_000) {
            assert_eq!(command_line(&format!("/{line}")), None, "/{line}");
            let Some(command) = command_line(&line) else {
                continue;
            };
            matched += 1;
            assert!(!line.starts_with('/'), "{line}");
            let works = ["/run ", "/resume "].iter().any(|c| command.starts_with(c));
            let expected = starts_work(&line) && !stops_or_cleans(&line);
            assert_eq!(works, expected, "{line} → {command}");
        }
        assert!(matched > 500, "the lines must reach the phrases: {matched}");
    }

    /// Whether the line is one of the ticket's phrases (#197) that stop or delete something.
    fn stops_or_cleans(line: &str) -> bool {
        let line = line.to_lowercase();
        let words = line.split_whitespace();
        let words = words.map(|w| w.trim_end_matches([',', '.', '!']));
        let words: Vec<&str> = words
            .filter(|w| !["", "the", "please"].contains(w))
            .collect();
        match words[..] {
            ["clean", "worktrees"] | ["clean", "up", "worktrees"] => true,
            ["stop" | "cancel", agent] => !["@", "'s", "@'s"].contains(&agent),
            [agent, "stop" | "cancel"] => agent.len() > 1 && agent.starts_with('@'),
            _ => false,
        }
    }

    /// Whether the line is one of the ticket's phrases (#233) that start a pipeline, for the
    /// words of [`random_lines`].
    fn starts_pipeline(line: &str) -> bool {
        let line = line.to_lowercase();
        let words = line.split_whitespace();
        let words = words.map(|w| w.trim_end_matches([',', '.', '!']));
        let words: Vec<&str> = words
            .filter(|w| !["", "the", "please"].contains(w))
            .collect();
        let issues = match &words[..] {
            ["work", "on", issues @ ..] | ["implement" | "build", issues @ ..] => issues,
            _ => return false,
        };
        let named = issues.iter().any(|w| w.starts_with('#'));
        named
            && issues
                .iter()
                .all(|w| ["#67", "#68", "issue", "and"].contains(w))
    }

    #[test]
    fn law_only_the_phrases_about_issues_start_a_pipeline_and_they_always_ask() {
        let mut asked = 0;
        for line in random_lines(200_000) {
            let command = command_for(&line, TDD, |_| true);
            let starts = command.filter(|c| c.line.starts_with("/pipeline --from tdd #"));
            assert_eq!(starts.is_some(), starts_pipeline(&line), "{line}");
            assert!(starts.is_none_or(|c| c.asks), "{line}");
            asked += usize::from(starts_pipeline(&line));
        }
        assert!(asked > 50, "the lines must reach the phrases: {asked}");
    }

    #[test]
    fn law_only_the_risky_phrases_stop_clean_or_start_and_only_they_ask() {
        let mut asked = 0;
        for line in random_lines(50_000) {
            let command = command_for(&line, TDD, |_| true);
            let asks = command.as_ref().is_some_and(|c| c.asks);
            let risky = command
                .is_some_and(|c| c.line.starts_with("/cancel") || c.line.starts_with("/pipeline "));
            let expected = stops_or_cleans(&line) || starts_pipeline(&line);
            assert_eq!(risky, expected, "{line}");
            assert_eq!(asks, risky, "{line}");
            asked += usize::from(asks);
        }
        assert!(asked > 200, "the lines must reach the phrases: {asked}");
    }

    #[test]
    fn a_stranger_whose_name_is_a_typo_of_a_phrase_is_no_agent() {
        for (line, meant) in [
            ("stop pipelin", "/pipeline stop"),
            ("cancel the pipleine", "/pipeline stop"),
        ] {
            assert_eq!(command_for(line, TDD, is_agent), None, "{line}");
            assert_eq!(hint(line), did_you_mean(&[meant]), "{line}");
            // Unless there is one.
            assert!(command_line(line).unwrap().starts_with("/cancel @pip"));
        }
        let nobody = command_for("stop nobody", TDD, is_agent).unwrap();
        assert_eq!(nobody.line, "/cancel @nobody", "the command warns");
    }

    fn is_agent(name: &str) -> bool {
        ["mina", "ren"].contains(&&*name.to_ascii_lowercase())
    }

    fn hint(line: &str) -> Hint {
        hint_for(line, TDD, is_agent)
    }

    fn did_you_mean(commands: &[&str]) -> Hint {
        Hint::DidYouMean(commands.iter().map(|c| c.to_string()).collect())
    }

    #[test]
    fn a_small_typo_hints_at_the_command() {
        for (line, command) in [
            ("shwo diff", "/diff"),
            ("show dif", "/diff"),
            ("show difff", "/diff"),
            ("show diff?", "/diff"),
            ("Shwo the DFIF please!", "/diff"),
            ("shwo mina's diff", "/diff @mina"),
            ("diff fo @mina", "/diff @mina"),
            ("sow log", "/output"),
            ("show reveiws", "/reviews"),
            ("pipelin sttaus", "/pipeline"),
            ("aks @mina to fix the test.", "/run @mina fix the test."),
            ("ask @mina ot fix the test", "/run @mina fix the test"),
            ("reusme @mina add a test", "/resume @mina add a test"),
            ("sotp mina", "/cancel @mina"),
            ("cancle @mina", "/cancel @mina"),
            ("stpo the pipeline", "/pipeline stop"),
            ("claen up worktres", "/pipeline clean"),
            ("wrok on #67", "/pipeline --from tdd #67"),
            ("implment #67 and #68", "/pipeline --from tdd #67 #68"),
        ] {
            assert_eq!(command_for(line, TDD, is_agent), None, "{line}");
            assert_eq!(hint(line), did_you_mean(&[command]), "{line}");
        }
    }

    #[test]
    fn law_two_swapped_letters_in_any_word_of_a_phrase_hint_at_its_command() {
        let mut swapped = 0;
        let sections = [crate::help::PHRASES, crate::help::ASKING];
        let rows = sections.iter().flat_map(|section| section.1);
        let phrases = rows.flat_map(|(_, phrases)| phrases.split(" · "));
        for phrase in phrases {
            let command = command_line(phrase).unwrap();
            let letters: Vec<char> = phrase.chars().collect();
            // Any word after a leading `@mina` is a prompt, so `@mina sotp` gives it as work.
            let end = if phrase.starts_with('@') {
                0
            } else {
                phrase.len()
            };
            // And what follows `work on` isn't one of the phrase's words.
            let after = phrase.find(['<', '#']).or(phrase.find("issue"));
            let prompt = after.unwrap_or(end);
            let agent = phrase.find("@mina").or(phrase.find("mina"));
            for at in 1..prompt {
                let (a, b) = (letters[at - 1], letters[at]);
                let in_agent = agent.is_some_and(|start| (start..start + 7).contains(&at));
                if in_agent || a == b || a == ' ' || b == ' ' {
                    continue;
                }
                let mut line = letters.clone();
                line.swap(at - 1, at);
                let line: String = line.iter().collect();
                assert_eq!(command_for(&line, TDD, is_agent), None, "{line}");
                assert_eq!(hint(&line), did_you_mean(&[&command]), "{line}");
                swapped += 1;
            }
        }
        assert!(swapped > 80, "{swapped}");
    }

    #[test]
    fn equally_close_phrases_are_all_named_and_a_closer_one_wins() {
        let phrases = [
            phrase(&[Word("show"), Word("cat")], Line, "/cat"),
            phrase(&[Word("show"), Word("car")], Line, "/car"),
            phrase(&[Word("show"), Word("kitty")], Line, "/cat"),
            phrase(&[Word("view"), Word("cat")], Line, "/cat"),
        ];
        let closest = |line| closest(&phrases, line, TDD, |_| true);
        assert_eq!(closest("show caz"), did_you_mean(&["/car", "/cat"]));
        assert_eq!(closest("shwo cat"), did_you_mean(&["/cat"]));
        assert_eq!(closest("shwo caz"), did_you_mean(&["/car", "/cat"]));
        assert_eq!(closest("show kity"), did_you_mean(&["/cat"]));
    }

    #[test]
    fn an_agent_without_anything_to_do_gets_a_hint_that_asks() {
        for line in [
            "@mina",
            "@mina!",
            "please @mina",
            "resume @mina",
            "resum @mina",
            "ask @mina to",
        ] {
            assert_eq!(hint(line), Hint::NoText("mina".into()), "{line}");
        }
        // Whether there is such an agent is for the one who asks to say.
        assert_eq!(hint("@mnia"), Hint::NoText("mnia".into()));
    }

    #[test]
    fn stopping_an_agent_hints_at_cancel() {
        for line in [
            "ask @mina to stop",
            "ask @mina to cancel!",
            "resume @mina please stop",
        ] {
            assert_eq!(hint(line), did_you_mean(&["/cancel @mina"]), "{line}");
        }
    }

    #[test]
    fn a_line_with_nothing_close_gets_no_suggestion() {
        for line in [
            "",
            "!",
            "the login page is slow",
            "just words",
            "why did @ren block this?",
            "mina fix the test",
            "continue the review",
            "resume mina",
            "show diff of the parser",
            "what is mina doing",
            // Two typos in one word.
            "hswo diff",
            "show pplne",
            // No agent has these names.
            "diff on parser",
            "how big diff",
            "@nobody stop",
        ] {
            assert_eq!(hint(line), Hint::NotUnderstood, "{line}");
        }
    }
}
