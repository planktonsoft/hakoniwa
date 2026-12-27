//! The plain phrases the prompt bar understands, and the `/` command each stands for.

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
    PHRASES.iter().find_map(|phrase| phrase.read(line))
}

impl Phrase {
    /// The command with its arguments, if `line` is this phrase.
    fn read(&self, line: &str) -> Option<String> {
        let typed: Vec<&str> = line.split_whitespace().collect();
        let ending = |c: char| c.is_whitespace() || ['.', '!'].contains(&c);
        // The same words as `typed`, except that some may be missing at the end.
        let said: Vec<&str> = line.trim_end_matches(ending).split_whitespace().collect();
        let start = (self.command.to_string(), &said[..]);
        let (command, rest) = self.words.iter().try_fold(start, |(command, said), part| {
            let (word, rest) = next_word(said)?;
            Some((command + &part.argument(word)?, rest))
        })?;
        match self.end {
            Line => next_word(rest).is_none().then_some(command),
            Prompt => {
                let prompt = typed[said.len() - rest.len()..].join(" ");
                is_prompt(rest).then(|| format!("{command} {prompt}"))
            }
        }
    }
}

impl Part {
    /// What `word` adds to the command, if it is this part.
    fn argument(&self, word: &str) -> Option<String> {
        let name = match self {
            Word(expected) => return is(word, expected).then(String::new),
            Mention => word.strip_prefix('@')?,
            Agent => owner(word.strip_prefix('@').unwrap_or(word)),
        };
        (!name.is_empty()).then(|| format!(" @{name}"))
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

/// Whether these words are something to do for an agent.
fn is_prompt(words: &[&str]) -> bool {
    next_word(words).is_some_and(|(word, rest)| {
        let stops = STOPS.iter().any(|stop| is(word, stop));
        !stops || next_word(rest).is_some()
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Lines of random words, most of them words that phrases are made of. A small seeded
    /// generator (xorshift) picks them, so the laws need no new dependency.
    pub(crate) fn random_lines(count: usize) -> Vec<String> {
        const WORDS: [&str; 32] = [
            "show", "Show", "diff", "output", "logs", "reviews", "of", "pipeline", "status", "ask",
            "to", "resume", "continue", "@mina", "@Ren", "@nobody", "@", "mina", "mina's",
            "@mina's", "'s", "the", "please", "stop", "cancel", "stop!", "diff.", "!", "fix",
            "/diff", "/", "--from",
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
}
