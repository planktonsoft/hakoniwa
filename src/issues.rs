//! Finds the issues a text refers to: the ones a `/pipeline` input names, the ones a
//! ticket's body says it was filed under, and those a text must not refer to on its forge.

use std::collections::BTreeSet;

use crate::forge::Forge;

/// The issues `input` names: `#67`, a link to an issue, `issue 67`, `issues 12, 13 and 14`,
/// or just `67`. Any other number is only a number (`retry 3 times`). A link counts
/// whatever its repository, as the project's own isn't known here.
pub fn named_issues(input: &str) -> BTreeSet<u64> {
    read(input).filter_map(|(_, issue)| issue).collect()
}

/// The issues [`named_issues`] finds in `text`, if it says nothing else: each word is an issue,
/// or joins them (`issue`, `tickets`, `and`, `&`, a comma). None when it names no issue.
pub fn only_issues(text: &str) -> Option<BTreeSet<u64>> {
    let fits = |(word, issue): (&str, Option<u64>)| match issue {
        Some(_) => is_one_issue(word),
        None => is_noun(word) || is_joiner(word),
    };
    let named = named_issues(text);
    (!named.is_empty() && read(text).all(fits)).then_some(named)
}

/// Each word of `input`, with the issue it names, if any.
fn read(input: &str) -> impl Iterator<Item = (&str, Option<u64>)> {
    // Whether a bare number would be an issue's: after `issue`, or when it is all there is.
    let mut numbers_count = input.split_whitespace().count() == 1;
    words(input).map(move |word| {
        let bare = || word.parse().ok().filter(|_| numbers_count);
        let issue = reference(word).or_else(bare);
        if issue.is_none() {
            numbers_count = introduces_numbers(word, numbers_count);
        }
        (word, issue)
    })
}

/// Whether a `word` that names an issue says no more than that. `#67&#68` does, and only #67 is
/// read from it. What follows the number in a link is part of the link.
fn is_one_issue(word: &str) -> bool {
    word.strip_prefix('#')
        .is_none_or(|number| number.chars().all(|c| c.is_ascii_digit()))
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
    is_noun(word) || (before && is_joiner(word))
}

/// Whether `word` says that what follows are issues.
fn is_noun(word: &str) -> bool {
    is_any(word, &["issue", "issues", "ticket", "tickets"])
}

/// Whether `word` joins one issue to the next.
fn is_joiner(word: &str) -> bool {
    is_any(word, &["and", "&"])
}

fn is_any(word: &str, of: &[&str]) -> bool {
    of.iter().any(|known| word.eq_ignore_ascii_case(known))
}

/// The issue `word` refers to, as `#67` or a link.
fn reference(word: &str) -> Option<u64> {
    match word.strip_prefix('#') {
        Some(rest) => leading_number(rest),
        None => linked_issue(word),
    }
}

/// What comes before the number in a link to an issue, on GitHub or GitLab.
const LINK_FOLDERS: [&str; 3] = ["/issues/", "/issues/incident/", "/work_items/"];

/// The issue `word` links to. On GitLab an epic's link may end like an issue's, but epics are
/// numbered per group: its number would be another issue's here.
fn linked_issue(word: &str) -> Option<u64> {
    if is_of_group(word) {
        return None;
    }
    // A group may be called `issues` too, so each place in the link may be the one.
    LINK_FOLDERS.iter().find_map(|folder| {
        let mut places = word.match_indices(folder);
        places.find_map(|(at, _)| leading_number(&word[at + folder.len()..]))
    })
}

/// Whether a link is to something of a GitLab group, `gitlab.com/groups/<group>/-/…`, and not
/// of a project.
fn is_of_group(link: &str) -> bool {
    let place = link.split_once("://").map_or(link, |(_, place)| place);
    let path = place.split_once("/-/").map(|(path, _)| path);
    path.is_some_and(|path| path.split('/').nth(1) == Some("groups"))
}

/// The number `text` starts with, unless a word goes on right after it: `#12ab34` is a colour.
fn leading_number(text: &str) -> Option<u64> {
    let end = text
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(text.len());
    let (number, after) = text.split_at(end);
    if after.starts_with(char::is_alphanumeric) {
        return None;
    }
    number.parse().ok()
}

/// How a forge writes a reference: what comes right before its number.
struct Marks {
    /// What opens a short reference, in any case.
    short: &'static [&'static str],
    /// What opens a reference in brackets, which may name a project before the number, as in
    /// `[issue:group/app/5]`.
    brackets: &'static [&'static str],
    /// The end of a link.
    folders: &'static [&'static str],
    /// The end of a link that is surely the forge's own, given the word up to the number. The
    /// forge reads the number after that whatever follows it.
    is_own: fn(&str) -> bool,
}

const ON_GITHUB: Marks = Marks {
    short: &["#", "gh-"],
    brackets: &[],
    folders: &["/issues/", "/pull/", "/discussions/"],
    is_own: is_on_github,
};

const ON_GITLAB: Marks = Marks {
    short: &["#", "!", "gl-"],
    brackets: &["[issue:", "[work_item:"],
    folders: &[
        "/issues/",
        "/issues/incident/",
        "/work_items/",
        "/merge_requests/",
    ],
    is_own: is_on_gitlab,
};

fn marks(forge: Forge) -> &'static Marks {
    match forge {
        Forge::Github => &ON_GITHUB,
        Forge::Gitlab => &ON_GITLAB,
    }
}

/// A zero-width space: nobody sees it, and no forge reads a reference across it.
const GAP: char = '\u{200b}';

/// `text` with every reference to an issue broken, so that `forge` links none and closes none:
/// `#5`, `owner/repo#5`, and links to issues; `GH-5`, pull requests and discussions on GitHub;
/// `GL-5`, `[issue:5]`, work items and merge requests on GitLab. It reads the same, and one in
/// code is broken too, as a commit message has no code.
pub fn without_references(forge: Forge, text: &str) -> String {
    let marks = marks(forge);
    let gaps: BTreeSet<usize> = numbers(text)
        .flat_map(|at| gaps_for(marks, text, at))
        .collect();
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
fn gaps_for(marks: &Marks, text: &str, at: usize) -> Vec<usize> {
    let (before, number) = text.split_at(at);
    let after = number.trim_start_matches(|c: char| c.is_ascii_digit());
    if is_harmless_code(before, number) {
        return Vec::new();
    }
    let word = last_word(before);
    if is_short(marks, before, after) || is_in_brackets(marks, word, after) {
        return vec![at];
    }
    if !is_link_to_issue(marks, word, after) {
        return Vec::new();
    }
    // Broken before `//` too, or the forge would still make it a link, to nowhere.
    let scheme = word.rfind("://").map(|i| at - word.len() + i + 1);
    scheme.into_iter().chain([at]).collect()
}

/// What `before` ends with, back to the last space.
fn last_word(before: &str) -> &str {
    before.rsplit(char::is_whitespace).next().unwrap_or(before)
}

/// Whether a short reference that `after` follows is another word, such as a colour. Only ASCII
/// makes it one: `#5を` still refers to #5.
fn goes_on(after: &str) -> bool {
    past_marks(after).starts_with(|c: char| c.is_ascii_alphanumeric())
}

/// `after` without the underscores it starts with: they may only end Markdown's emphasis, as in
/// `_Closes #5_`, and then are no part of the word before them.
fn past_marks(after: &str) -> &str {
    after.trim_start_matches('_')
}

/// Whether `number` is that of an HTML character code, such as `&#123;`. One that stands for
/// `#` or a digit isn't harmless: GitHub reads `&#35;5` as `#5`.
fn is_harmless_code(before: &str, number: &str) -> bool {
    let code = number.split_once(';').and_then(|(n, _)| n.parse().ok());
    let is_harmless = |n: u32| n != 35 && !(48..=57).contains(&n);
    before.ends_with("&#") && code.is_some_and(is_harmless)
}

/// Whether the number between `before` and `after` is that of a short reference, such as `#5` or
/// `GH-5`.
fn is_short(marks: &Marks, before: &str, after: &str) -> bool {
    marks.short.iter().any(|mark| ends_with_mark(before, mark)) && !goes_on(after)
}

/// Whether `before` ends with `mark`, in any case. One that starts with a letter must be a word
/// of its own: `high-5` refers to nothing.
fn ends_with_mark(before: &str, mark: &str) -> bool {
    let parts = before
        .len()
        .checked_sub(mark.len())
        .and_then(|i| before.split_at_checked(i));
    parts.is_some_and(|(word, end)| {
        let goes_on =
            mark.starts_with(char::is_alphabetic) && word.ends_with(char::is_alphanumeric);
        end.eq_ignore_ascii_case(mark) && !goes_on
    })
}

/// Whether the number between `word` and `after` ends a reference in brackets, right after what
/// opens it or after a project's path.
fn is_in_brackets(marks: &Marks, word: &str, after: &str) -> bool {
    let is_project = |path: &str| path.is_empty() || (path.ends_with('/') && !path.contains(']'));
    // Any of them, as `word` may hold other references before this one: `[issue:5],[work_item:6]`.
    let is_open = marks.brackets.iter().any(|open| {
        word.rsplit_once(open)
            .is_some_and(|(_, path)| is_project(path))
    });
    after.starts_with(']') && is_open
}

/// Whether the number between `word` and `after` is that of an issue `word` links to.
fn is_link_to_issue(marks: &Marks, word: &str, after: &str) -> bool {
    let is_link = marks.folders.iter().any(|folder| word.ends_with(folder));
    is_link && ((marks.is_own)(word) || !is_name(after))
}

/// Whether a `word` that ends as a link is a repository's own, `github.com/owner/repo/issues/`,
/// and not a folder in it.
fn is_on_github(word: &str) -> bool {
    let path = word.rsplit_once("github.com/").map(|(_, path)| path);
    path.is_some_and(|path| path.matches('/').count() == 3)
}

/// Whether a `word` that ends as a link is a project's own, `group/project/-/issues/`, and not a
/// folder in it. GitLab has the `/-/` on any host. It also reads its old links, which have none:
/// any full link without it may be one, as a GitLab can be on any host.
fn is_on_gitlab(word: &str) -> bool {
    // Only the last link counts, as `word` may hold others before it, joined by a comma.
    let link = word.rsplit_once("://").map(|(_, link)| link);
    let path = link.unwrap_or(word);
    match path.rfind("/-/") {
        Some(i) => ON_GITLAB.folders.contains(&&path[i + 2..]),
        None => link.is_some(),
    }
}

/// Whether a number that `after` follows only starts a file's name, as in `issues/01-parser.md`.
fn is_name(after: &str) -> bool {
    let named = |c: char| c.is_alphanumeric() || c == '-';
    let after = past_marks(after.strip_prefix('.').unwrap_or(after));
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
            // Marks around it are no part of it.
            ("_Closes #5_", "_Closes #|5_"),
            ("__Closes o/r#5__, _GH-5_", "__Closes o/r#|5__, _GH-|5_"),
            (
                "_Closes https://github.com/o/r/issues/5_",
                "_Closes https:|//github.com/o/r/issues/|5_",
            ),
            // GitHub reads a link to an issue up to its number, whatever comes next.
            (
                "Closes https://github.com/o/r/issues/5.See",
                "Closes https:|//github.com/o/r/issues/|5.See",
            ),
            (
                "Closes https://github.com/o/r/issues/5-login",
                "Closes https:|//github.com/o/r/issues/|5-login",
            ),
            // The codes of `#` and `5`.
            ("Closes &#35;5", "Closes &#|35;5"),
            ("Closes #&#53;", "Closes #&#|53;"),
        ] {
            let out = without_references(Forge::Github, text);
            assert_eq!(out, broken.replace('|', "\u{200b}"), "{text}");
            assert_eq!(seen(&out), text);
            assert_eq!(
                without_references(Forge::Github, &out),
                out,
                "nothing left to break"
            );
        }
    }

    #[test]
    fn gitlabs_own_references_are_broken_only_there() {
        for (text, broken) in [
            (
                "Closes #5, group/sub/repo#5",
                "Closes #|5, group/sub/repo#|5",
            ),
            ("closes GL-5, see !7", "closes GL-|5, see !|7"),
            (
                "Closes [issue:5] and [work_item:6]",
                "Closes [issue:|5] and [work_item:|6]",
            ),
            (
                "Closes https://gitlab.example.org/g/r/-/work_items/5",
                "Closes https:|//gitlab.example.org/g/r/-/work_items/|5",
            ),
            (
                "Closes https://gitlab.com/g/sub/r/-/issues/5-login",
                "Closes https:|//gitlab.com/g/sub/r/-/issues/|5-login",
            ),
            ("g/r/-/merge_requests/7", "g/r/-/merge_requests/|7"),
            (
                "Closes [issue:group/app/5], [issue:app/5] and [work_item:g2/7sub/app/6]",
                "Closes [issue:group/app/|5], [issue:app/|5] and [work_item:g2/7sub/app/|6]",
            ),
            // Several in one word, in any order.
            (
                "Closes [issue:5],[work_item:6]",
                "Closes [issue:|5],[work_item:|6]",
            ),
            (
                "[work_item:6]/[issue:5]/[work_item:7]",
                "[work_item:|6]/[issue:|5]/[work_item:|7]",
            ),
            (
                "[issue:g/r/5]/[work_item:g/r/6]",
                "[issue:g/r/|5]/[work_item:g/r/|6]",
            ),
            (
                "Closes https://gitlab.com/g/r/-/issues/incident/5",
                "Closes https:|//gitlab.com/g/r/-/issues/incident/|5",
            ),
            (
                "Closes https://gitlab.com/g/r/-/issues/incident/5-login",
                "Closes https:|//gitlab.com/g/r/-/issues/incident/|5-login",
            ),
            // GitLab still reads its old links, without the `/-/`.
            (
                "Closes https://gitlab.com/g/r/issues/5-login",
                "Closes https:|//gitlab.com/g/r/issues/|5-login",
            ),
            (
                "https://gitlab.com/g/r/-/issues/3,https://gitlab.com/g/r/issues/5-login",
                "https:|//gitlab.com/g/r/-/issues/|3,https:|//gitlab.com/g/r/issues/|5-login",
            ),
            // GitHub's, and no references at all.
            ("GH-5", "GH-5"),
            ("sgl-5, a!b, 5", "sgl-5, a!b, 5"),
            (
                "[issue:src/5-parser], [issue:x](a/5]",
                "[issue:src/5-parser], [issue:x](a/5]",
            ),
            ("issues/01-parser.md", "issues/01-parser.md"),
            (
                "https://gitlab.com/g/r/-/blob/main/issues/01-parser.md",
                "https://gitlab.com/g/r/-/blob/main/issues/01-parser.md",
            ),
        ] {
            let out = without_references(Forge::Gitlab, text);
            assert_eq!(out, broken.replace('|', "\u{200b}"), "{text}");
            assert_eq!(without_references(Forge::Gitlab, &out), out);
        }
        for text in [
            "GL-5, !7",
            "[issue:5], [issue:g/r/5]",
            "https://gitlab.com/g/r/-/work_items/5",
        ] {
            assert_eq!(without_references(Forge::Github, text), text);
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
            "#5__foo",
            "&#123;a&#125; &#8212;",
            "issues/01_parser.md",
            "https://github.com/o/r/blob/main/issues/01-parser.md",
            "a high-5",
            ".scratch/auth/issues/01-parse-timeout.md",
            ".scratch/auth/issues/1.md",
            "https://example.com/a/5",
            "é5 #é5",
        ] {
            assert_eq!(without_references(Forge::Github, text), text);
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

    #[test]
    fn a_gitlab_link_names_its_issue_and_a_link_to_an_epic_none() {
        const NONE: [u64; 0] = [];
        let named = |text: &str| Vec::from_iter(named_issues(text));
        for link in [
            "https://gitlab.com/g/sub/r/-/issues/67",
            "https://gitlab.com/g/sub/r/-/issues/67#note_123",
            "https://gitlab.example.org:8443/g/r/-/work_items/67",
            "https://gitlab.example.org/g/r/-/work_items/67#note_123",
            "https://gitlab.com/g/r/-/issues/incident/67",
            // A group may be called what a link ends with.
            "https://gitlab.com/issues/r/-/issues/67",
            "https://gitlab.com/g/groups/-/work_items/67",
        ] {
            assert_eq!(named(link), [67], "{link}");
            assert_eq!(named(&format!("work on {link}, please")), [67], "{link}");
            assert_eq!(only_issues(link), Some([67].into()), "{link}");
            assert_eq!(parents_in(&format!("## Parent\n\n{link}")), [67], "{link}");
        }
        for epic in [
            "https://gitlab.com/groups/g/-/epics/67",
            "https://gitlab.com/groups/g/sub/-/work_items/67",
            "gitlab.com/groups/g/-/work_items/67#note_123",
            "g&67",
        ] {
            assert_eq!(named(epic), NONE, "{epic}");
            assert_eq!(parents_in(&format!("## Parent\n\n{epic}")), NONE, "{epic}");
            assert_eq!(parents_in(&format!("Part of {epic}")), NONE, "{epic}");
        }
    }

    #[test]
    fn a_text_is_only_issues_when_every_word_is_one_or_joins_them() {
        let cases: &[(&str, &[u64])] = &[
            ("#67", &[67]),
            ("67", &[67]),
            ("issue 67", &[67]),
            ("Ticket #67", &[67]),
            ("#67, #68 and #69", &[67, 68, 69]),
            ("#67,#68", &[67, 68]),
            ("#68 & #67", &[67, 68]),
            ("issues 12, 13 AND 14", &[12, 13, 14]),
            ("https://github.com/o/r/issues/67", &[67]),
            ("https://github.com/o/r/issues/67#issuecomment-1", &[67]),
        ];
        for (text, issues) in cases {
            let found = only_issues(text).map(Vec::from_iter);
            assert_eq!(found.as_deref(), Some(*issues), "{text:?}");
        }
        for text in [
            "",
            "issue",
            "issues and tickets",
            "the parser",
            "#67 but skip the tests",
            "not #67",
            // `named_issues` finds only the first of these.
            "#67 and 68",
            "#67&#68",
            "#67/#68",
            "#67-fix-login",
            "67 and 68",
            "issue 67-68",
            "other/repo#67",
            "https://github.com/o/r/pull/67",
            "#12ab34",
            "#99999999999999999999999",
        ] {
            assert_eq!(only_issues(text), None, "{text:?}");
        }
    }
}
