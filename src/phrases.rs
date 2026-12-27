//! The plain phrases the prompt bar understands, the `/` command each stands for, and what a
//! line close to one was probably meant to say.

use End::{Line, Prompt};
use Part::{Agent, Mention, Word};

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
}

struct Phrase {
    words: &'static [Part],
    end: End,
    command: &'static str,
}

const fn phrase(words: &'static [Part], end: End, command: &'static str) -> Phrase {
    Phrase {
        words,
        end,
        command,
    }
}

const PHRASES: [Phrase; 18] = [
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
];

/// Words that make no difference to what a line means.
const FILLERS: [&str; 2] = ["the", "please"];

/// Orders to stop an agent. Alone they are no prompt: the agent would start a run to read them.
const STOPS: [&str; 2] = ["stop", "cancel"];

/// The `/` command a plain line stands for, or none.
///
/// The whole line must be one of [`PHRASES`]. Case, spaces, [`FILLERS`], and full stops or `!`
/// at the end make no difference, except in a prompt, which is passed on as typed. A prompt
/// needs a word that isn't a filler, and must be more than one of [`STOPS`]. The agent is
/// written as `@name`, whether or not there is one: the command says so if there isn't.
pub fn command_for(line: &str) -> Option<String> {
    let readings = PHRASES.iter().filter_map(|phrase| phrase.read(line));
    let mut exact = readings.filter(|reading| reading.typos == 0);
    exact.find_map(|reading| match reading.meaning {
        Meaning::Command(command) => Some(command),
        Meaning::NoText | Meaning::Stop => None,
    })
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
pub fn hint_for(line: &str, is_agent: impl Fn(&str) -> bool) -> Hint {
    closest(&PHRASES, line, is_agent)
}

/// [`hint_for`], over these phrases.
fn closest(phrases: &[Phrase], line: &str, is_agent: impl Fn(&str) -> bool) -> Hint {
    let mut readings: Vec<Reading> = phrases.iter().filter_map(|p| p.read(line)).collect();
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
    /// How many of the phrase's words have a typo.
    typos: usize,
    /// The agent it names, without the `@`.
    agent: Option<&'a str>,
    meaning: Meaning,
}

enum Meaning {
    /// This command, with its arguments.
    Command(String),
    /// Work for an agent, without saying what.
    NoText,
    /// Work for an agent, but the text is only one of [`STOPS`].
    Stop,
}

impl<'a> Reading<'a> {
    /// The agent, if the line doesn't say what it should do.
    fn lacks_text(&self) -> Option<&'a str> {
        self.agent
            .filter(|_| matches!(self.meaning, Meaning::NoText))
    }

    /// The command to suggest.
    fn suggestion(&self) -> Option<String> {
        match &self.meaning {
            Meaning::Command(command) => Some(command.clone()),
            Meaning::Stop => self.agent.map(|agent| format!("/cancel @{agent}")),
            Meaning::NoText => None,
        }
    }
}

impl Phrase {
    /// `line` as this phrase, if each word is the phrase's or one typo away from it.
    fn read<'a>(&self, line: &'a str) -> Option<Reading<'a>> {
        let typed: Vec<&str> = line.split_whitespace().collect();
        let ending = |c: char| c.is_whitespace() || ['.', '!'].contains(&c);
        // The same words as `typed`, except that some may be missing at the end.
        let said: Vec<&str> = line.trim_end_matches(ending).split_whitespace().collect();
        let start = (0, None, &said[..]);
        let (typos, agent, rest) =
            self.words
                .iter()
                .try_fold(start, |(typos, agent, said), part| {
                    let (word, rest) = next_word(said)?;
                    let (more, named) = part.read(word)?;
                    Some((typos + more, named.or(agent), rest))
                })?;
        let argument = agent.map(|name| format!(" @{name}")).unwrap_or_default();
        let command = format!("{}{argument}", self.command);
        let meaning = match self.end {
            Line if next_word(rest).is_some() => return None,
            Line => Meaning::Command(command),
            Prompt => work(&command, rest, &typed[said.len() - rest.len()..]),
        };
        Some(Reading {
            typos,
            agent,
            meaning,
        })
    }
}

/// What a phrase that gives an agent work means with these words after it. `typed` are the
/// same words, with the punctuation at the end.
fn work(command: &str, words: &[&str], typed: &[&str]) -> Meaning {
    match next_word(words) {
        None => Meaning::NoText,
        Some((word, rest)) if is_stop(word) && next_word(rest).is_none() => Meaning::Stop,
        Some(_) => Meaning::Command(format!("{command} {}", typed.join(" "))),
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

/// Splits off the first word that isn't a filler.
fn next_word<'a, 'b>(words: &'b [&'a str]) -> Option<(&'a str, &'b [&'a str])> {
    let at = words.iter().position(|w| !is_filler(w))?;
    Some((words[at], &words[at + 1..]))
}

fn is_stop(word: &str) -> bool {
    STOPS.iter().any(|stop| is(word, stop))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Lines of random words, most of them words that phrases are made of. A small seeded
    /// generator (xorshift) picks them, so the laws need no new dependency.
    pub(crate) fn random_lines(count: usize) -> Vec<String> {
        const WORDS: [&str; 36] = [
            "show", "Show", "diff", "output", "logs", "reviews", "of", "pipeline", "status", "ask",
            "to", "resume", "continue", "@mina", "@Ren", "@nobody", "@", "mina", "mina's",
            "@mina's", "'s", "the", "please", "stop", "cancel", "stop!", "diff.", "!", "fix",
            "/diff", "/", "--from", "shwo", "dif", "outptu", "@kai",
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
        ] {
            assert_eq!(command_for(line).as_deref(), Some(command), "{line}");
        }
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
        ] {
            assert_eq!(command_for(line).as_deref(), Some(command), "{line}");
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
        ] {
            assert_eq!(command_for(line).as_deref(), Some(command), "{line}");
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
            "@mina stop",
            "@mina cancel",
            "@mina please STOP!",
            "ask @mina to stop",
            "resume @mina cancel",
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
            assert_eq!(command_for(line), None, "{line}");
        }
    }

    /// Fillers aside, the words that say who works: `@agent` comes first, or after these.
    fn starts_work(line: &str) -> bool {
        let mut words = line
            .split_whitespace()
            .filter(|w| !["the", "please"].contains(w));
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
            assert_eq!(command_for(&format!("/{line}")), None, "/{line}");
            let Some(command) = command_for(&line) else {
                continue;
            };
            matched += 1;
            assert!(!line.starts_with('/'), "{line}");
            let works = ["/run ", "/resume "].iter().any(|c| command.starts_with(c));
            assert_eq!(works, starts_work(&line), "{line} → {command}");
        }
        assert!(matched > 500, "the lines must reach the phrases: {matched}");
    }

    fn hint(line: &str) -> Hint {
        hint_for(line, |name| {
            ["mina", "ren"].contains(&&*name.to_ascii_lowercase())
        })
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
        ] {
            assert_eq!(command_for(line), None, "{line}");
            assert_eq!(hint(line), did_you_mean(&[command]), "{line}");
        }
    }

    #[test]
    fn law_two_swapped_letters_in_any_word_of_a_phrase_hint_at_its_command() {
        let mut swapped = 0;
        let rows = crate::help::PHRASES.1.iter();
        let phrases = rows.flat_map(|(_, phrases)| phrases.split(" · "));
        for phrase in phrases {
            let command = command_for(phrase).unwrap();
            let letters: Vec<char> = phrase.chars().collect();
            let prompt = phrase.find('<').unwrap_or(phrase.len());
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
                assert_eq!(command_for(&line), None, "{line}");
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
        let closest = |line| closest(&phrases, line, |_| true);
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
            "@mina stop",
            "@mina cancel!",
            "ask @mina to stop",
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
