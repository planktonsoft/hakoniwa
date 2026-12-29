//! The Why of a ticket: what its pull request and its last commit say about the reasons for the
//! work.
//!
//! A `ship` stage with `why = true` asks its agent to end each reply with a section headed
//! `## Why`. [`reason`] turns the ticket's replies into the text to show. The agent wrote it, so
//! [`harmless`] keeps it from closing an issue, notifying anyone or posing as a git trailer.
//! [`add_to_message`] puts it in the message of a commit that is there already.

use crate::pipeline::is_round_marker;

/// A ticket's result, taken apart.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Split {
    /// The newest Why that isn't blank, as its agent wrote it.
    pub why: Option<String>,
    /// The result without any Why.
    pub rest: String,
}

/// Takes every Why out of a ticket's `result`: a section headed `## Why`, up to the next heading
/// as high as its own or the reply of the next round, whichever comes first. A heading in code
/// is code. The newest Why that isn't blank counts, so a round without one keeps the one before.
pub fn split(result: &str) -> Split {
    let mut whys: Vec<String> = Vec::new();
    let mut rest = String::new();
    let mut in_why = false;
    let mut code = None;
    for line in result.split_inclusive('\n') {
        let part = part_of(line, &mut code);
        in_why = part.is_in_why(in_why);
        if part == Part::Why {
            whys.push(String::new());
            continue;
        }
        let open = whys.last_mut().filter(|_| in_why);
        open.unwrap_or(&mut rest).push_str(line);
    }
    let why = whys.into_iter().rfind(|why| !why.trim().is_empty());
    Split { why, rest }
}

/// What a line is to the search for a Why.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Part {
    /// The heading of a Why.
    Why,
    /// Another heading as high, or the line above the next round's reply.
    End,
    Text,
}

impl Part {
    /// Whether this line belongs to a Why, given whether the line before it did.
    fn is_in_why(self, before: bool) -> bool {
        match self {
            Self::Why => true,
            Self::End => false,
            Self::Text => before,
        }
    }
}

/// What `line` is, given the `code` block that is open before it, which it may close or open.
fn part_of(line: &str, code: &mut Option<Fence>) -> Part {
    if is_round_marker(line.trim_end()) {
        // The next reply is a text of its own, even when this one left its code open.
        *code = None;
        return Part::End;
    }
    let was_code = code.is_some();
    *code = after_line(code.take(), line);
    match heading(line).filter(|_| !was_code) {
        Some((2, "Why")) => Part::Why,
        Some(_) => Part::End,
        None => Part::Text,
    }
}

/// The level and title of `line`, when it is a Markdown heading of the first or second level.
fn heading(line: &str) -> Option<(usize, &str)> {
    let text = line.trim_start_matches(' ');
    let title = text.trim_start_matches('#');
    let (indent, level) = (line.len() - text.len(), text.len() - title.len());
    let is_heading =
        indent < 4 && (1..=2).contains(&level) && title.starts_with(char::is_whitespace);
    is_heading.then(|| (level, title.trim().trim_end_matches('#').trim_end()))
}

/// The line that opened a block of code.
struct Fence {
    /// What the line that closes it starts with, to be in the same list or quote.
    indent: String,
    mark: char,
    len: usize,
}

impl Fence {
    /// The code block `line` opens, also right after the mark of a list or quote.
    fn opened_by(line: &str) -> Option<Self> {
        let text = line.trim_start_matches(|c: char| " \t-*+>.)".contains(c) || c.is_ascii_digit());
        let mark = text.chars().next().filter(|c| "`~".contains(*c))?;
        let info = text.trim_start_matches(mark);
        let len = text.len() - info.len();
        // "```x```" is code within a line.
        let is_fence = len >= 3 && !(mark == '`' && info.contains('`'));
        let blank = |c: char| if " \t>".contains(c) { c } else { ' ' };
        is_fence.then(|| Self {
            indent: line[..line.len() - text.len()].chars().map(blank).collect(),
            mark,
            len,
        })
    }

    fn is_closed_by(&self, line: &str) -> bool {
        let marks = line.trim_start_matches([' ', '\t', '>']).trim_end();
        marks.len() >= self.len && marks.chars().all(|c| c == self.mark)
    }

    fn closing_line(&self) -> String {
        self.indent.clone() + &self.mark.to_string().repeat(self.len)
    }
}

/// The code block that is open after `line`, given the one before it.
fn after_line(open: Option<Fence>, line: &str) -> Option<Fence> {
    match open {
        Some(fence) => (!fence.is_closed_by(line)).then_some(fence),
        None => Fence::opened_by(line),
    }
}

/// The most characters (Unicode scalar values) of a Why that are shown.
const MAX_CHARS: usize = 1_500;

/// What the description of a ticket's pull request says about why its work is as it is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reason {
    /// The ticket's stage doesn't ask for a Why, so the replies are shown as they are.
    NotAsked,
    /// No reply gave one.
    Missing,
    /// The newest Why, ready to show.
    Given(String),
}

/// The Why of a ticket's `result` as its pull request shows it: with nothing hidden in it and its
/// paths made short by `shorten`, at most [`MAX_CHARS`] characters of that, made [`harmless`].
pub fn reason(result: &str, shorten: impl Fn(&str) -> String) -> Reason {
    let written = split(result).why.unwrap_or_default();
    // Each step would miss what the next one makes or breaks:
    // - hidden characters go first, as they would keep a path long;
    // - paths are made short before the cut, as no folder is found in the half of a path, and
    //   what is left of it would name your home folder;
    // - references go last, as a cut could bring one back. Before the shortening, a folder such
    //   as `kai@corp.com` or `gh-12` would no longer be found, and `@/home/kai/repo/x` only
    //   becomes `@x` by it.
    let short = shorten(&crate::sanitize::plain(&written));
    let clean = harmless(&cut(short.trim(), MAX_CHARS));
    match clean.trim() {
        "" => Reason::Missing,
        why => Reason::Given(with_code_closed(why)),
    }
}

/// The first `max` characters of `why`, with `…` when there are more.
fn cut(why: &str, max: usize) -> String {
    match why.char_indices().nth(max) {
        Some((end, _)) => format!("{}…", &why[..end]),
        None => why.to_string(),
    }
}

/// `why`, with the code block it leaves open closed: on GitHub that would take in all that
/// comes after it.
fn with_code_closed(why: &str) -> String {
    match why.lines().fold(None, after_line) {
        Some(fence) => format!("{why}\n{}", fence.closing_line()),
        None => why.to_string(),
    }
}

/// `text` with nothing in it that acts on GitHub or in git, in code neither, as a commit
/// message has no code:
///
/// - hidden characters are gone;
/// - references to issues, pull requests and discussions are words (`issue 12`), and a name
///   after an `@` stands apart from it;
/// - a line that looks like a git trailer (see [`is_trailer`]) is a list item.
///
/// Doing it again changes nothing.
pub fn harmless(text: &str) -> String {
    without_trailers(&without_references(&crate::sanitize::plain(text)))
}

/// A form GitHub acts on: what it starts with, in any case, whether it does so given the
/// character that `follows`, and what is written instead of the start.
struct Form {
    start: &'static str,
    follows: fn(Option<char>) -> bool,
    instead: &'static str,
}

const FORMS: &[Form] = &[
    // The codes of characters that a reference can be written with.
    form("&#", is_code, "&"),
    form("&num;", is_anything, "& num;"),
    form("&commat;", is_anything, "& commat;"),
    form("&sol;", is_anything, "& sol;"),
    form("\\#", is_digit, "issue "),
    form("#", is_digit, "issue "),
    form(GH, is_digit, "issue "),
    form("/issues/", is_digit, " issue "),
    form("/pull/", is_digit, " pull request "),
    form("/discussions/", is_digit, " discussion "),
    form("@", is_name, "@ "),
];

const GH: &str = "gh-";

const fn form(
    start: &'static str,
    follows: fn(Option<char>) -> bool,
    instead: &'static str,
) -> Form {
    Form {
        start,
        follows,
        instead,
    }
}

fn is_digit(c: Option<char>) -> bool {
    c.is_some_and(|c| c.is_ascii_digit())
}

fn is_name(c: Option<char>) -> bool {
    c.is_some_and(char::is_alphanumeric)
}

/// Whether `c` goes on with a character code: `&#35;` or `&#x23;`.
fn is_code(c: Option<char>) -> bool {
    is_digit(c) || matches!(c, Some('x' | 'X'))
}

fn is_anything(_: Option<char>) -> bool {
    true
}

impl Form {
    fn starts(&self, text: &str) -> bool {
        let start = text.get(..self.start.len());
        start.is_some_and(|start| start.eq_ignore_ascii_case(self.start))
            && (self.follows)(text[self.start.len()..].chars().next())
    }

    /// Writes to `out` what stands for the start of `text`, which has this form.
    fn replace(&self, text: &str, out: &mut String) {
        let in_word = out.ends_with(char::is_alphanumeric);
        if in_word && self.start == GH {
            // `high-5` is a word, and refers to nothing.
            out.push_str(&text[..GH.len() - 1]);
            out.push(' ');
            return;
        }
        if self.would_join(out) {
            out.push(' ');
        }
        out.push_str(self.instead);
    }

    /// Whether what is written instead would become one word with the end of `out`, or a name:
    /// `@#5` would become `@issue 5`.
    fn would_join(&self, out: &str) -> bool {
        self.instead.starts_with(char::is_alphanumeric)
            && out.ends_with(|c: char| c.is_alphanumeric() || c == '@')
    }
}

fn without_references(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    while let Some(c) = text[at..].chars().next() {
        let rest = &text[at..];
        if let Some(form) = FORMS.iter().find(|form| form.starts(rest)) {
            form.replace(rest, &mut out);
            at += form.start.len();
        } else {
            out.push(c);
            at += c.len_utf8();
        }
    }
    out
}

fn without_trailers(text: &str) -> String {
    let lines = text.split('\n').map(|line| {
        let trailer = line.trim_start();
        let indent = &line[..line.len() - trailer.len()];
        let mark = if is_trailer(trailer) { "- " } else { "" };
        format!("{indent}{mark}{trailer}")
    });
    lines.collect::<Vec<_>>().join("\n")
}

/// A commit's `message` with `why` added to its end, above the trailers it ends with. Those are
/// `trailers`, as git finds them, and the paragraph with the ticket's own `refs` line, which git
/// takes for text. `None` when the message holds the Why already.
pub fn add_to_message(message: &str, trailers: &str, refs: &str, why: &str) -> Option<String> {
    if holds(message, why) {
        return None;
    }
    let (text, end) = message.split_at(end_of_text(message, trailers.trim(), refs));
    let whole = [text.trim_end(), why, end.trim()].join("\n\n");
    Some(whole.trim_end().to_string())
}

/// Whether the lines of `why` are in `message`, one after the other. Blank lines and the spaces
/// at the end of a line don't count, as git tidies those in a message.
fn holds(message: &str, why: &str) -> bool {
    let lines = |text: &str| -> Vec<String> {
        let lines = text.lines().map(|line| line.trim_end().to_string());
        lines.filter(|line| !line.is_empty()).collect()
    };
    let (message, why) = (lines(message), lines(why));
    why.is_empty() || message.windows(why.len()).any(|part| part == why)
}

/// Where the text of `message` ends and what closes it starts (see [`add_to_message`]).
fn end_of_text(message: &str, trailers: &str, refs: &str) -> usize {
    let found = message.rfind(trailers).filter(|_| !trailers.is_empty());
    let end = found.unwrap_or(message.len());
    match message[..end].trim_end().rsplit_once("\n\n") {
        Some((text, last)) if names_ticket(last, refs) => text.len(),
        _ => end,
    }
}

/// Whether `paragraph` is the ticket's `refs` line, alone or among trailers.
fn names_ticket(paragraph: &str, refs: &str) -> bool {
    let mut lines = paragraph.lines();
    lines.clone().any(|line| line == refs) && lines.all(|line| line == refs || is_trailer(line))
}

/// Trailers of one word. git takes any word before a colon for one, but `Goal:` and
/// `Rejected:` are prose, which nothing acts on.
const ONE_WORD_TRAILERS: [&str; 9] = [
    "bug", "cc", "close", "closes", "fixes", "issue", "link", "refs", "resolves",
];

/// Whether `line` looks like a trailer: a word with a hyphen, as in `Co-authored-by: Kai`, or
/// one of [`ONE_WORD_TRAILERS`], and a colon.
fn is_trailer(line: &str) -> bool {
    let Some((key, _)) = line.split_once(':') else {
        return false;
    };
    let key = key.trim_end().to_ascii_lowercase();
    let is_word = key.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
    is_word && (key.contains('-') || ONE_WORD_TRAILERS.contains(&key.as_str()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::{fix_round_result, nit_round_result};
    use crate::short_paths::Folders;
    use std::path::{Path, PathBuf};

    fn found(result: &str) -> (Option<String>, String) {
        let Split { why, rest } = split(result);
        (why.map(|w| w.trim().to_string()), rest)
    }

    #[test]
    fn the_newest_why_is_found_and_none_is_left_in_the_rest() {
        let first = "Done.\n\n## Why\n\nGoal: one.\n\n- A. Rejected: B.";
        let fixed = fix_round_result(1, "Fixed.\n\n## Why\nGoal: two.");
        let nits = nit_round_result("1. Renamed.\n\n## Why\nGoal: three.");
        let bare = fix_round_result(2, "Builds again.");
        for (result, why, rest) in [
            (
                first.to_string(),
                "Goal: one.\n\n- A. Rejected: B.",
                "Done.\n\n".to_string(),
            ),
            (
                format!("{first}{fixed}"),
                "Goal: two.",
                "Done.\n\nAfter fix round 1:\nFixed.\n\n".into(),
            ),
            (
                format!("{first}{fixed}{nits}"),
                "Goal: three.",
                "Done.\n\nAfter fix round 1:\nFixed.\n\nAfter the nit round:\n1. Renamed.\n\n"
                    .into(),
            ),
            // A round without one keeps the one before, which ends where the round starts.
            (
                format!("{first}{bare}"),
                "Goal: one.\n\n- A. Rejected: B.",
                "Done.\n\nAfter fix round 2:\nBuilds again.".into(),
            ),
            // So does a round with an empty one.
            (
                format!("{first}{}", fix_round_result(1, "Fixed.\n\n## Why\n \n")),
                "Goal: one.\n\n- A. Rejected: B.",
                "Done.\n\nAfter fix round 1:\nFixed.\n\n".into(),
            ),
        ] {
            assert_eq!(found(&result), (Some(why.into()), rest), "{result}");
        }
        assert_eq!(found("Done.\n## Why\n\n"), (None, "Done.\n".into()));
    }

    #[test]
    fn a_why_ends_at_a_heading_as_high_as_its_own_but_not_in_code() {
        for (inside, after) in [
            ("Goal.\n", "## Tests\nAll pass.\n"),
            ("Goal.\n", "# Tests\n"),
            ("Goal.\n", "  ##\tTests\n"),
            ("Goal.\n", "##\n"),
            (
                "Goal.\n### Decisions\n- A\n#hash\n    ## indented\n",
                "## Tests\n",
            ),
            ("```sh\n# comment\n## Why\n```\n", "## Tests\n"),
            ("~~~~\n~~~\n```\n# no\n~~~~\n", "# Tests\n"),
            // Code in a list, and what only looks like the end of it.
            ("- ```rust\n  # no\n  ``` x\n  # no\n  ```\n", "# Tests\n"),
            ("1. Look:\n   ```\n# no\n   ```\n", "# Tests\n"),
            // This opens no code: a backtick follows on its line.
            ("```x``` is inline\n", "# Tests\n"),
            // Code that is never closed ends with the reply.
            ("```\n# no\n\n", "After fix round 12:\nFixed.\n"),
        ] {
            let (why, rest) = found(&format!("Done.\n## Why\n{inside}{after}"));
            assert_eq!(why.as_deref(), Some(inside.trim()), "{inside:?}");
            assert_eq!(rest, format!("Done.\n{after}"), "{inside:?}");
        }
    }

    #[test]
    fn a_why_after_a_reply_with_open_code_is_found() {
        let result = format!("```\nopen{}", fix_round_result(1, "## Why\nGoal."));
        let rest = "```\nopen\n\nAfter fix round 1:\n";
        assert_eq!(found(&result), (Some("Goal.".into()), rest.into()));
    }

    #[test]
    fn a_result_without_a_why_comes_back_unchanged() {
        const PARTS: [&str; 12] = [
            "Done.",
            "\n",
            "\r\n",
            "\n\n",
            "# Why\n",
            "### Why\n",
            "## Why not\n",
            "```\n",
            "\n    ## Why\n",
            "~~~\n## Whys\n",
            "\n\nAfter fix round 1:\n",
            "Why\u{3000}",
        ];
        for_random_texts(&PARTS, |text| {
            if text
                .lines()
                .any(|line| line.trim() == "## Why" && !line.starts_with("    "))
            {
                return; // parts that met made one
            }
            let same = Split {
                why: None,
                rest: text.to_string(),
            };
            assert_eq!(split(text), same, "{text:?}");
        });
    }

    #[test]
    fn a_harmless_text_refers_to_nothing_and_notifies_nobody() {
        for (text, clean) in [
            ("fixes #12", "fixes issue 12"),
            ("Closes: #5, #6.", "- Closes: issue 5, issue 6."),
            ("closes owner/repo#12", "closes owner/repo issue 12"),
            ("GH-12 (gh-6), _Gh-7_", "issue 12 (issue 6), _issue 7_"),
            ("a high-5", "a high 5"),
            (
                "[#5](x) `#5` **#5** #5\u{3092}",
                "[issue 5](x) `issue 5` **issue 5** issue 5\u{3092}",
            ),
            ("\\#5", "issue 5"),
            (
                "resolves https://github.com/o/r/issues/5.",
                "resolves https://github.com/o/r issue 5.",
            ),
            (
                "https://github.com/o/r/pull/7#issuecomment-1",
                "https://github.com/o/r pull request 7#issuecomment-1",
            ),
            ("o/r/discussions/9", "o/r discussion 9"),
            // GitHub reads the codes of `#`, `@` and digits as what they stand for.
            ("&#35;5 #&#53; &#x23;5", "&35;5 #&53; &x23;5"),
            (
                "&num;5 &commat;kai issues&sol;5",
                "& num;5 & commat;kai issues& sol;5",
            ),
            ("@kai, @o/team and a@b.c", "@ kai, @ o/team and a@ b.c"),
            // What replaces a reference makes no name after an `@`.
            ("@#5 @GH-5 @\\#5", "@ issue 5 @ issue 5 @ issue 5"),
            (
                "Co-authored-by: Kai <k@x.y>",
                "- Co-authored-by: Kai <k@ x.y>",
            ),
            (
                "Why.\n  Signed-off-by : Kai\nrefs:x",
                "Why.\n  - Signed-off-by : Kai\n- refs:x",
            ),
            // Nothing hidden stays, nor keeps a reference from being seen.
            (
                "\u{1b}[31mred\u{1b}[0m\u{202e} #\u{200b}5\u{7}\r\n\tx",
                "red issue 5\n\tx",
            ),
        ] {
            assert_eq!(harmless(text), clean, "{text:?}");
        }
        for text in [
            "",
            "Goal: sessions ended.\n\n- Use A. Rejected: B, which is slow.\n",
            "Rejected: a longer timeout",
            "# Title, C# and r#\"x\"#",
            "see https://example.com/issues/ and a @ b",
            "- Co-authored-by: in a list",
            "caf\u{e9} \u{1f468}\u{200d}\u{1f469}",
        ] {
            assert_eq!(harmless(text), text);
        }
    }

    const HOSTILE: [&str; 33] = [
        "#",
        "&#",
        "&",
        "1",
        "23",
        "x",
        "gh-",
        "GH-",
        "g",
        "-",
        "/issues/",
        "/Pull/",
        "/",
        "issues",
        "/discussions/",
        "@",
        "a",
        "\u{e9}",
        "\\",
        "&num;",
        "&commat;",
        ";",
        " ",
        "\n",
        ":",
        "Co-authored-by: ",
        "fixes",
        "```",
        "> ",
        "\u{202e}",
        "\u{200b}",
        "\u{1b}",
        "[",
    ];

    fn refers_to_something(text: &str) -> bool {
        let lower = text.to_lowercase();
        let before = |mark: &str, next: fn(char) -> bool| {
            let mut after = lower
                .match_indices(mark)
                .map(|(at, m)| &lower[at + m.len()..]);
            after.any(|rest| rest.starts_with(next))
        };
        ["#", "gh-", "/issues/", "/pull/"]
            .iter()
            .any(|mark| before(mark, |c| c.is_ascii_digit()))
            || before("@", char::is_alphanumeric)
    }

    #[test]
    fn harmless_text_never_refers_to_anything_and_stays_as_it_is() {
        for_random_texts(&HOSTILE, |text| {
            let clean = harmless(text);
            assert!(!refers_to_something(&clean), "{text:?} -> {clean:?}");
            assert_eq!(harmless(&clean), clean, "{text:?}");
        });
    }

    #[test]
    fn no_cut_brings_a_reference_back() {
        for_random_texts(&HOSTILE, |text| {
            for max in 0..=text.chars().count() {
                let clean = harmless(&cut(text, max));
                assert!(!refers_to_something(&clean), "{text:?} at {max}: {clean:?}");
            }
        });
    }

    fn shown(result: &str) -> String {
        match reason(result, str::to_string) {
            Reason::Given(why) => why,
            other => panic!("{other:?} for {result:?}"),
        }
    }

    #[test]
    fn a_long_why_is_cut_between_characters_and_its_code_closed() {
        let long = "\u{e9}".repeat(MAX_CHARS);
        assert_eq!(shown(&format!("## Why\n\n{long}\n")), long);
        assert_eq!(
            shown(&format!("## Why\n{long}x")),
            format!("{long}\u{2026}")
        );

        // The words that stand for a reference don't count.
        let start = "a".repeat(MAX_CHARS - 2);
        assert_eq!(
            shown(&format!("## Why\n{start}#1")),
            format!("{start} issue 1")
        );

        let code = "x".repeat(MAX_CHARS);
        for (open, close) in [
            ("```sh\n", "\n```"),
            ("- ~~~~\n  ", "\n  ~~~~"),
            ("> ```\n> ", "\n> ```"),
        ] {
            let why = shown(&format!("## Why\n{open}{code}{close}"));
            assert!(why.starts_with(open), "{why}");
            assert!(why.ends_with(&format!("x\u{2026}{close}")), "{why}");
        }
        // Code the agent itself left open would take in the rest of the description too.
        assert_eq!(shown("## Why\n```\nx"), "```\nx\n```");
    }

    #[test]
    fn a_why_is_missing_when_there_is_nothing_to_show() {
        for result in ["", "Done.", "## Why\n \n", "## Why\n\u{202e}\u{1b}[31m\n"] {
            assert_eq!(
                reason(result, str::to_string),
                Reason::Missing,
                "{result:?}"
            );
        }
    }

    #[test]
    fn a_path_made_short_makes_no_reference() {
        let shorten = |text: &str| text.replace("/p/", "");
        let why = reason("## Why\nAs @/p/kai did in #/p/5 and /p/a.rs", shorten);
        assert_eq!(
            why,
            Reason::Given("As @ kai did in issue 5 and a.rs".into())
        );
    }

    #[test]
    fn a_folder_named_like_a_reference_is_still_made_short() {
        for (project, home, written, short) in [
            (
                "/home/kai@corp.com/repo",
                "/home/kai@corp.com",
                "/home/kai@corp.com/repo/src/a.rs, /home/kai@corp.com/b",
                "src/a.rs, ~/b",
            ),
            (
                "/Users/x/Code/gh-199",
                "/Users/x",
                "/Users/x/Code/gh-199/src/a.rs",
                "src/a.rs",
            ),
            (
                "/Users/x/issues/12",
                "/Users/x",
                "[a](/Users/x/issues/12/src/a.rs)",
                "a (src/a.rs)",
            ),
            // Nothing hidden keeps a path long.
            (
                "/Users/x/app",
                "/Users/x",
                "/Users/\u{200b}x/\u{1b}[1mapp/a.rs",
                "a.rs",
            ),
        ] {
            let folders = Folders::new([PathBuf::from(project)], Some(Path::new(home)));
            let why = reason(&format!("## Why\nSee {written}"), |t| folders.shorten(t));
            assert_eq!(why, Reason::Given(format!("See {short}")), "{written:?}");
        }
    }

    #[test]
    fn a_cut_leaves_no_part_of_a_folder_of_this_machine() {
        let project = PathBuf::from("/Users/quin/Code/app");
        let folders = Folders::new([project], Some(Path::new("/Users/quin")));
        for (written, short) in [
            ("/Users/quin/notes.md", "~/notes.md"),
            ("/Users/quin/Code/app/src/a.rs", "src/a.rs"),
            ("[notes](/Users/quin/b.md)", "notes (~/b.md)"),
        ] {
            // The limit falls after each character of the path in turn.
            for room in 1..=written.len() {
                let start = "a".repeat(MAX_CHARS - room - 1) + " ";
                let why = reason(&format!("## Why\n{start}{written}"), |t| folders.shorten(t));
                let end = match short.get(..room) {
                    Some(kept) if kept != short => format!("{kept}\u{2026}"),
                    _ => short.to_string(),
                };
                assert_eq!(why, Reason::Given(start + &end), "{written} at {room}");
            }
        }
    }

    #[test]
    fn a_why_is_added_to_any_message_once_and_nothing_else_changes() {
        let why = "Goal: x.\n\n- A. Rejected: B.";
        let parts = [
            "Fix it",
            "\n",
            "\n\n",
            "Refs #5",
            "Goal: x.",
            "Co-authored-by: Kai",
            "\u{e9}",
        ];
        for_random_texts(&parts, |text| {
            let message = format!("Subject\n\n{text}");
            let message = message.trim_end();
            let added = add_to_message(message, "", "Refs #5", why).expect("it has no Why yet");
            assert_eq!(
                add_to_message(&added, "", "Refs #5", why),
                None,
                "{added:?}"
            );
            let words = |text: &str| text.split_whitespace().collect::<String>();
            let (before, after) = added.split_once(&format!("\n\n{why}")).unwrap();
            assert_eq!(words(before) + &words(after), words(message), "{added:?}");
        });
        // The spaces that git took from its lines make it no other Why.
        let tidied = "Subject\n\nGoal: x.\n\n- A.";
        assert_eq!(
            add_to_message(tidied, "", "Refs #5", "Goal: x.  \n\n\n- A."),
            None
        );
    }

    /// `check` on many texts, each made of a few `parts`. Seeded, so a failure comes back.
    fn for_random_texts(parts: &[&str], check: impl Fn(&str)) {
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        let mut below = |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as usize
        };
        for _ in 0..20_000 {
            let text: String = (0..below(9)).map(|_| parts[below(parts.len())]).collect();
            check(&text);
        }
    }
}
