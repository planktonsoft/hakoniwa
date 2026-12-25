//! Reads which GitHub issues a text refers to: the ones a `/pipeline` input names, and the
//! ones a ticket's body says it was filed under.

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

#[cfg(test)]
mod tests {
    use super::*;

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
