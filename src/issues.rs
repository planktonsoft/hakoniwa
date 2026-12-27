//! Finds the GitHub issues a text refers to: the ones a `/pipeline` input names, the ones a
//! ticket's body says it was filed under, and those a text must not refer to on GitHub.

use std::collections::BTreeSet;

/// The issues `input` names: `#67`, a link to an issue, `issue 67`, `issues 12, 13 and 14`,
/// or just `67`. Any other number is only a number (`retry 3 times`). A link counts
/// whatever its repository, as the project's own isn't known here.
pub fn named_issues(input: &str) -> BTreeSet<u64> {
    // Whether a bare number would be an issue's: after `issue`, or when it is all there is.
    let mut numbers_count = input.split_whitespace().count() == 1;
    let mut named = BTreeSet::new();
    for word in words(input) {
        let bare = || word.parse().ok().filter(|_| numbers_count);
        match reference(word).or_else(bare) {
            Some(n) => {
                named.insert(n);
            }
            None => numbers_count = introduces_numbers(word, numbers_count),
        }
    }
    named
}

/// The issues an issue was filed under: its native `parent`, then the ones its `body` names.
pub fn parents_of(parent: Option<u64>, body: &str) -> Vec<u64> {
    parent.into_iter().chain(parents_in(body)).collect()
}

/// The issues a ticket's `body` says it was filed under: those in its `Parent` section, and
/// the one a line starting with `Part of` names.
pub fn parents_in(body: &str) -> Vec<u64> {
    let part_of = body.lines().filter_map(part_of);
    parent_section(body)
        .flat_map(words)
        .filter_map(reference)
        .chain(part_of)
        .collect()
}

/// The lines under a `Parent` heading, up to the next heading.
fn parent_section(body: &str) -> impl Iterator<Item = &str> {
    body.lines()
        .skip_while(|line| !is_parent_heading(line))
        .skip(1)
        .take_while(|line| !line.starts_with('#') || reference(line).is_some())
}

fn is_parent_heading(line: &str) -> bool {
    let title = line.trim_start_matches('#');
    title.len() < line.len() && title.trim().eq_ignore_ascii_case("parent")
}

/// The issue right after `Part of`: the rest of the line may name others, such as blockers.
fn part_of(line: &str) -> Option<u64> {
    words(line.trim().strip_prefix("Part of ")?)
        .next()
        .and_then(reference)
}

/// The words of `text`, without the punctuation around them.
fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| c.is_whitespace() || c == ',')
        .map(|w| w.trim_matches(|c: char| !c.is_alphanumeric() && !"#&/".contains(c)))
        .filter(|w| !w.is_empty())
}

/// Whether bare numbers after `word` are issue numbers, given whether they were before it.
fn introduces_numbers(word: &str, before: bool) -> bool {
    match word.to_ascii_lowercase().as_str() {
        "issue" | "issues" | "ticket" | "tickets" => true,
        "and" | "&" => before,
        _ => false,
    }
}

/// The issue `word` refers to, as `#67` or a link.
fn reference(word: &str) -> Option<u64> {
    let link = || word.split_once("/issues/").map(|(_, rest)| rest);
    let rest = word.strip_prefix('#').or_else(link)?;
    let end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    let (number, after) = rest.split_at(end);
    // `#12ab34` is a colour.
    if after.starts_with(char::is_alphanumeric) {
        return None;
    }
    number.parse().ok()
}

/// A zero-width space: nobody sees it, and GitHub reads no reference across it.
const GAP: char = '\u{200b}';

/// `text` with every reference to an issue broken, so that GitHub links none and closes none:
/// `#5`, `owner/repo#5`, `GH-5`, and links to issues, pull requests and discussions. It reads
/// the same, and one in code is broken too, as a commit message has no code.
pub fn without_references(text: &str) -> String {
    let gaps: BTreeSet<usize> = numbers(text).flat_map(|at| gaps_for(text, at)).collect();
    let mut out = String::new();
    let mut from = 0;
    for at in gaps {
        out.push_str(&text[from..at]);
        out.push(GAP);
        from = at;
    }
    out + &text[from..]
}

/// Where each run of digits in `text` starts.
fn numbers(text: &str) -> impl Iterator<Item = usize> {
    let is_digit = |at: usize| text.as_bytes()[at].is_ascii_digit();
    (0..text.len()).filter(move |&at| is_digit(at) && (at == 0 || !is_digit(at - 1)))
}

/// Where to break the reference whose number starts at `at`; nowhere when it isn't one.
fn gaps_for(text: &str, at: usize) -> Vec<usize> {
    let (before, number) = text.split_at(at);
    let after = number.trim_start_matches(|c: char| c.is_ascii_digit());
    // Only ASCII makes it another word, such as a colour: `#5を` still refers to #5.
    if is_short(before) && !after.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_') {
        return vec![at];
    }
    if !is_link(before) || is_name(after) {
        return Vec::new();
    }
    // Broken before `//` too, or GitHub would still make it a link, to nowhere.
    let word = before.rsplit(char::is_whitespace).next().unwrap_or(before);
    let scheme = word.rfind("://").map(|i| at - word.len() + i + 1);
    scheme.into_iter().chain([at]).collect()
}

/// Whether `before` ends as `#5` and `GH-5` start.
fn is_short(before: &str) -> bool {
    let gh = before
        .len()
        .checked_sub(3)
        .and_then(|i| before.split_at_checked(i));
    let is_gh = gh.is_some_and(|(word, gh)| {
        gh.eq_ignore_ascii_case("gh-") && !word.ends_with(char::is_alphanumeric)
    });
    is_gh || before.ends_with('#')
}

/// Whether `before` ends as a link to an issue, pull request or discussion does.
fn is_link(before: &str) -> bool {
    ["/issues/", "/pull/", "/discussions/"]
        .iter()
        .any(|folder| before.ends_with(folder))
}

/// Whether a number that `after` follows only starts a file's name, as in `issues/01-parser.md`.
fn is_name(after: &str) -> bool {
    let named = |c: char| c.is_alphanumeric() || c == '-' || c == '_';
    let after = after.strip_prefix('.').unwrap_or(after);
    after.starts_with(named)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a reader sees: a zero-width space takes no room.
    fn seen(text: &str) -> String {
        text.replace('\u{200b}', "")
    }

    #[test]
    fn a_text_without_references_reads_the_same_but_refers_to_nothing() {
        for (text, broken) in [
            ("#5", "#|5"),
            ("Closes #5, fixes #12.", "Closes #|5, fixes #|12."),
            ("Closes owner/repo#5", "Closes owner/repo#|5"),
            ("Closes [#5](x)", "Closes [#|5](x)"),
            ("closes GH-5 (gh-6)", "closes GH-|5 (gh-|6)"),
            ("`#5`", "`#|5`"),
            ("#5を修正", "#|5を修正"),
            (
                "Closes https://github.com/o/r/issues/5",
                "Closes https:|//github.com/o/r/issues/|5",
            ),
            (
                "\u{3000}https://github.com/o/r/pull/7#issuecomment-1.",
                "\u{3000}https:|//github.com/o/r/pull/|7#issuecomment-1.",
            ),
            (
                "See github.com/o/r/discussions/9.",
                "See github.com/o/r/discussions/|9.",
            ),
            ("[it](../issues/5)", "[it](../issues/|5)"),
        ] {
            let out = without_references(text);
            assert_eq!(out, broken.replace('|', "\u{200b}"), "{text}");
            assert_eq!(seen(&out), text);
            assert_eq!(without_references(&out), out, "nothing left to break");
        }
    }

    #[test]
    fn what_only_looks_like_a_reference_is_left_as_it_is() {
        for text in [
            "",
            "# 02: Add retry",
            "Retry 3 times, 5 at most",
            "color #70C6FF",
            "#5_foo",
            "a high-5",
            ".scratch/auth/issues/01-parse-timeout.md",
            ".scratch/auth/issues/1.md",
            "https://example.com/a/5",
            "é5 #é5",
        ] {
            assert_eq!(without_references(text), text);
        }
    }

    #[test]
    fn the_input_names_issues_by_reference_link_or_word() {
        let cases: &[(&str, &[u64])] = &[
            ("start issue 67", &[67]),
            ("#67", &[67]),
            ("67", &[67]),
            ("implement (#67), please.", &[67]),
            ("Issues 12, 13 and 14", &[12, 13, 14]),
            ("tickets #12 & 13", &[12, 13]),
            ("https://github.com/o/r/issues/67#issuecomment-1", &[67]),
            ("issue: 67", &[67]),
            ("fix the login timeout", &[]),
            ("retry 3 times after 500 errors", &[]),
            ("issue a warning after 3 tries", &[]),
            ("use colour #12ab34, as other/repo#5 does", &[]),
            ("", &[]),
        ];
        for (input, named) in cases {
            let found: Vec<u64> = named_issues(input).into_iter().collect();
            assert_eq!(&found, named, "{input:?}");
        }
    }
}
