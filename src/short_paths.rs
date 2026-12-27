//! Makes this machine's paths short in text that leaves it.
//!
//! Agents link to files by their full path, which shows your account name and folders to
//! everyone who reads a pull request, in links that work for nobody else.
//! [`Folders::shorten`] turns such a path into the one in the repository, or one from `~`.
//!
//! A path counts where it starts: `src/app/a.rs` holds none in a project at `/app`. The
//! addresses of websites are left alone, whatever is in them.

use std::path::{Path, PathBuf};

use crate::plans::tidy;

/// The most bytes between the brackets of a link, so that a long text full of unclosed ones
/// takes no time.
const MAX_LINK: usize = 2_000;

/// The folders whose paths are made short.
#[derive(Clone, Debug)]
pub struct Folders {
    /// The longest first: a worktree can be inside the project, as both can be at home.
    longest_first: Vec<Folder>,
}

#[derive(Clone, Debug)]
struct Folder {
    path: String,
    is_home: bool,
}

/// The first `len` bytes of a text, to be replaced by `new`.
#[derive(Debug, PartialEq, Eq)]
struct Rewrite {
    len: usize,
    new: String,
}

impl Folders {
    /// The folders that hold the `repository`: the project and its worktrees. A folder without
    /// a full path, or the root folder, is left out: no path could be told to be in it.
    pub fn new(repository: impl IntoIterator<Item = PathBuf>, home: Option<&Path>) -> Self {
        let folder = |path: &Path, is_home| Folder {
            path: tidy(path).to_string_lossy().into_owned(),
            is_home,
        };
        let mut longest_first: Vec<Folder> = repository
            .into_iter()
            .map(|path| folder(&path, false))
            .chain(home.map(|path| folder(path, true)))
            .filter(|f| f.path.starts_with('/') && f.path != "/")
            .collect();
        // Stable, so a project that is the home folder counts as the project.
        longest_first.sort_by_key(|f| std::cmp::Reverse(f.path.len()));
        Self { longest_first }
    }

    /// `text` with each path of this machine made short: one in the repository's folders
    /// becomes the path in the repository, and any other in the home folder starts with `~`.
    /// A link to a file becomes its text and path, as it leads nowhere on another machine.
    /// Doing it again changes nothing.
    pub fn shorten(&self, text: &str) -> String {
        let mut short = self.pass(text);
        // Taking a link apart can bring out another, such as an image inside a link. It ends,
        // as each pass leaves fewer bytes, or as many with fewer full paths.
        loop {
            let again = self.pass(&short);
            if again == short {
                return short;
            }
            short = again;
        }
    }

    fn pass(&self, text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        let mut at = 0;
        while let Some(c) = text[at..].chars().next() {
            let (before, rest) = text.split_at(at);
            if let Some(found) = self.rewrite(before, rest) {
                out.push_str(&found.new);
                at += found.len;
            } else {
                out.push(c);
                at += c.len_utf8();
            }
        }
        out
    }

    /// What `rest` starts with, when that is something to replace, or to keep as a whole.
    fn rewrite(&self, before: &str, rest: &str) -> Option<Rewrite> {
        let found = website(rest)
            .or_else(|| self.link(rest))
            .or_else(|| self.in_angle_brackets(rest))
            .or_else(|| self.file_address(rest))
            .or_else(|| self.path(before, rest))?;
        // `~~~` would open a code block, and take in the rest of the text.
        let is_third_tilde = before.ends_with("~~") && found.new.starts_with('~');
        let escape = if is_third_tilde { "\\" } else { "" };
        Some(Rewrite {
            len: found.len,
            new: format!("{escape}{}", found.new),
        })
    }

    /// `[text](file)`, or an image of a file.
    fn link(&self, rest: &str) -> Option<Rewrite> {
        let link = rest.strip_prefix('!').unwrap_or(rest);
        let label = enclosed(link, '[', ']')?;
        // The link inside goes first, in a pass of its own.
        if label.contains("](") {
            return None;
        }
        let after = &link[label.len() + 2..];
        let destination = enclosed(after, '(', ')')?;
        let target = self.target(without_title(destination))?;
        Some(Rewrite {
            len: rest.len() - after.len() + destination.len() + 2,
            new: named(self.pass(label).trim(), target),
        })
    }

    /// `<file>`: GitHub would take what is left of it for an HTML tag, and hide it.
    fn in_angle_brackets(&self, rest: &str) -> Option<Rewrite> {
        let inner = enclosed(rest, '<', '>').filter(|inner| !is_tag_name(inner))?;
        // `sort </a/file >out` has a shell's redirects, and no address between brackets.
        let path = path_of_address(inner).unwrap_or(inner);
        if self.path_len(path) < path.len() {
            return None;
        }
        Some(Rewrite {
            len: inner.len() + 2,
            new: self.target(inner)?,
        })
    }

    /// `file:///…` in running text.
    fn file_address(&self, rest: &str) -> Option<Rewrite> {
        let path = path_of_address(rest)?;
        let end = self.path_len(path);
        let len = rest.len() - path.len() + end;
        // `file:///` alone is about such links, and isn't one.
        let new = (end > 1).then(|| self.target(&rest[..len]))??;
        Some(Rewrite { len, new })
    }

    /// How far the path goes that `text` starts with: as far as an address does, but a
    /// folder's name may have a space in it.
    fn path_len(&self, text: &str) -> usize {
        let folder = self.folder_in(text).map_or(0, |found| found.len);
        folder + address_len(&text[folder..])
    }

    /// A full path in running text.
    fn path(&self, before: &str, rest: &str) -> Option<Rewrite> {
        // First, as it is quick to see that most text starts with no folder.
        let found = self.folder_in(rest)?;
        let is_closing_tag = before.ends_with('<') && is_tag_name(up_to(rest, '>'));
        if is_closing_tag || !path_can_start(before) {
            return None;
        }
        Some(found)
    }

    /// The short path of the file a link leads to. `None` when it leads to no file, or to a
    /// path in none of the folders, which may well be on a website.
    fn target(&self, destination: &str) -> Option<String> {
        let of_address = path_of_address(destination);
        let path = decoded(of_address.unwrap_or(destination));
        match self.folder_in(&path) {
            Some(found) => Some(found.new + &path[found.len..]),
            None => of_address.map(|_| path),
        }
    }

    /// The folder that `text` starts with, up to the name of what is in it.
    fn folder_in(&self, text: &str) -> Option<Rewrite> {
        self.longest_first.iter().find_map(|folder| {
            let after = &text[spelled_len(&folder.path, text)?..];
            let inner = after.trim_start_matches('/');
            (!name_goes_on(after)).then(|| Rewrite {
                len: text.len() - inner.len(),
                new: folder.short(inner.len() < after.len(), inner).to_string(),
            })
        })
    }
}

impl Folder {
    /// What stands for the folder before `inner`, with a `slash` between them or not. The
    /// repository itself is `./`, as a `.` would be lost at the end of a sentence. So is one
    /// before something that may not be a name, such as the comma after `/Users/me/app/`.
    fn short(&self, slash: bool, inner: &str) -> &'static str {
        match (self.is_home, slash) {
            (true, true) => "~/",
            (true, false) => "~",
            (false, true) if name_goes_on(inner) => "",
            (false, _) => "./",
        }
    }
}

/// A website's address, kept as it is.
fn website(rest: &str) -> Option<Rewrite> {
    let is_website = rest.starts_with("https://") || rest.starts_with("http://");
    is_website.then(|| {
        let len = address_len(rest);
        Rewrite {
            len,
            new: rest[..len].to_string(),
        }
    })
}

/// How far an address goes that `text` starts with.
fn address_len(text: &str) -> usize {
    let ends = |c: char| c.is_whitespace() || "<>()[]{}\"'`|\\".contains(c);
    text.find(ends).unwrap_or(text.len())
}

/// The path in a `file://` address, with one slash before it. The machine it may name is this
/// one.
fn path_of_address(address: &str) -> Option<&str> {
    let after = address.strip_prefix("file://")?;
    let is_machine = |c: char| c.is_ascii_alphanumeric() || c == '.' || c == '-';
    let path = after.trim_start_matches(is_machine);
    let extra = path.len() - path.trim_start_matches('/').len();
    path.get(extra.checked_sub(1)?..)
}

/// What is between `open`, which `text` must start with, and the `close` that belongs to it,
/// in the same paragraph.
fn enclosed(text: &str, open: char, close: char) -> Option<&str> {
    let inner = text.strip_prefix(open)?;
    let mut depth = 1_usize;
    let closes_last = |&(_, c): &(usize, char)| {
        depth += usize::from(c == open);
        depth -= usize::from(c == close);
        depth == 0
    };
    let mut near = inner.char_indices().take_while(|(at, _)| *at <= MAX_LINK);
    let (end, _) = near.find(closes_last)?;
    Some(&inner[..end]).filter(|found| !found.contains("\n\n"))
}

/// A link's destination without the title (`"…"`) and the angle brackets it may have.
fn without_title(destination: &str) -> &str {
    let address = up_to(destination, '"').trim();
    let inner = address.strip_prefix('<').and_then(|a| a.strip_suffix('>'));
    inner.unwrap_or(address)
}

fn up_to(text: &str, end: char) -> &str {
    text.split(end).next().unwrap_or(text)
}

/// Whether `inner` makes `<inner>` a closing tag such as `</app>`, in which no folder is meant.
fn is_tag_name(inner: &str) -> bool {
    let name = inner.strip_prefix('/');
    name.is_some_and(|name| !name.contains(|c: char| !c.is_ascii_alphanumeric() && c != '-'))
}

/// A link's text with the path it led to: only that path when the text names the same file.
fn named(label: &str, target: String) -> String {
    let label_path = label.trim_matches('`');
    let file = |path: &str| up_to(up_to(path, '#'), ':').to_string();
    if label.is_empty() {
        target
    } else if file(label_path) != file(&target) {
        format!("{label} ({target})")
    } else if file(&target) == target {
        // The text may have the line that the link lacks.
        label_path.to_string()
    } else {
        target
    }
}

/// The length of `folder` at the start of `text`, where each character may be
/// percent-encoded, or a space escaped as in a shell.
fn spelled_len(folder: &str, text: &str) -> Option<usize> {
    folder.bytes().try_fold(0, |at, byte| {
        let rest = &text.as_bytes()[at..];
        let len = if rest.first() == Some(&byte) {
            1
        } else if encoded_byte(rest) == Some(byte) {
            3
        } else if byte == b' ' && rest.starts_with(b"\\ ") {
            2
        } else {
            return None;
        };
        Some(at + len)
    })
}

/// Whether the name that ends where `after` starts is only a part of a longer one. The dot at
/// the end of a sentence doesn't make it longer, nor does the `_` or `~~` that closes emphasis.
fn name_goes_on(after: &str) -> bool {
    let more = after.trim_start_matches(['.', '_', '~']);
    let marks = &after[..after.len() - more.len()];
    more.starts_with(|c: char| c.is_alphanumeric() || "-%+@".contains(c))
        // The folder `app_` in `app_/a.rs`.
        || more.starts_with('/') && marks.contains(['_', '~'])
}

/// Whether a full path can start after `before`, where a `/` would otherwise go on with a
/// path. Only ASCII goes on: Japanese has no space before a path.
fn path_can_start(before: &str) -> bool {
    let goes_on = |c: char| c.is_ascii_alphanumeric() || "_-.~/%+$)]}".contains(c);
    let text = before_emphasis(before);
    !text.ends_with(goes_on) || ends_in_diff_mark(text) || ends_in_flag_or_escape(before)
}

/// `before` without the `_` and `~~` at its end, which open emphasis or struck out text. A `~`
/// left over is the home folder, as in `~/app`, so then all of `before` stays.
fn before_emphasis(before: &str) -> &str {
    let text = before.trim_end_matches(['_', '~']);
    let is_emphasis = !before[text.len()..].replace("~~", "").contains('~');
    if is_emphasis { text } else { before }
}

/// Whether `before` ends in the `-` or `+` that starts a line of a diff, which may be indented.
fn ends_in_diff_mark(before: &str) -> bool {
    before.strip_suffix(['-', '+']).is_some_and(|line| {
        let above = line.trim_end_matches([' ', '\t']);
        above.is_empty() || above.ends_with('\n')
    })
}

/// Whether `before` ends in a flag that takes its path without a space (`-I/usr/include`), or
/// in an escaped line break or tab, as in quoted output.
fn ends_in_flag_or_escape(before: &str) -> bool {
    let mut back = before.chars().rev();
    match (back.next(), back.next()) {
        (Some('n' | 'r' | 't'), Some('\\')) => true,
        (Some(flag), Some('-')) => {
            flag.is_ascii_alphabetic() && back.next().is_none_or(char::is_whitespace)
        }
        _ => false,
    }
}

/// `path` with its percent-encoding undone, but for what follows a `#`. It stays as it is when
/// that makes no text of one line.
fn decoded(path: &str) -> String {
    let (file, lines) = path.split_at(up_to(path, '#').len());
    let mut bytes = Vec::with_capacity(file.len());
    let mut rest = file.as_bytes();
    while let Some(&first) = rest.first() {
        let encoded = encoded_byte(rest);
        bytes.push(encoded.unwrap_or(first));
        rest = &rest[if encoded.is_some() { 3 } else { 1 }..];
    }
    match String::from_utf8(bytes) {
        Ok(plain) if !plain.contains(char::is_control) => plain + lines,
        _ => path.to_string(),
    }
}

/// The byte that `text` starts with as `%XX`.
fn encoded_byte(text: &[u8]) -> Option<u8> {
    let [b'%', high, low, ..] = text else {
        return None;
    };
    let digit = |hex: &u8| char::from(*hex).to_digit(16);
    u8::try_from(digit(high)? * 16 + digit(low)?).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The project `/Users/me/app` with a worktree inside it and one next to it, the project
    /// `/Users/me/My App`, and the home folder `/Users/me`.
    fn folders() -> Folders {
        let repository = [
            "/Users/me/app",
            "/Users/me/app/.worktrees/team",
            "/Users/me/app/../trees/issue-9",
            "/Users/me/My App",
        ];
        Folders::new(repository.map(PathBuf::from), Some(Path::new("/Users/me")))
    }

    #[track_caller]
    fn check(cases: &[(&str, &str)]) {
        for (text, want) in cases {
            assert_eq!(folders().shorten(text), *want, "{text}");
        }
    }

    #[test]
    fn a_path_in_the_repository_or_the_home_folder_becomes_short() {
        check(&[
            (
                "[src/plans.rs](file:///Users/me/app/.worktrees/team/src/plans.rs#L10-L12)",
                "src/plans.rs#L10-L12",
            ),
            (
                "[the parser](file:///Users/me/app/src/plans.rs#L10)",
                "the parser (src/plans.rs#L10)",
            ),
            ("/Users/me/app/src/plans.rs:10", "src/plans.rs:10"),
            ("/Users/me/notes.txt", "~/notes.txt"),
            ("/Users/me/trees/issue-9/a.rs:1:2", "a.rs:1:2"),
            ("cd /Users/me/app && ls /Users/me/app/", "cd ./ && ls ./"),
            ("It is in /Users/me/app.", "It is in ./."),
            ("HOME=/Users/me, ls /Users/me/", "HOME=~, ls ~/"),
            ("/Users/me/app//src/a.rs", "src/a.rs"),
        ]);
    }

    #[test]
    fn a_link_to_a_file_becomes_its_text_and_path() {
        check(&[
            (
                "See [`src/a.rs:10`](file:///Users/me/app/src/a.rs#L10), please",
                "See src/a.rs#L10, please",
            ),
            ("[src/a.rs:10](/Users/me/app/src/a.rs)", "src/a.rs:10"),
            (
                "[/Users/me/app/src/a.rs](file:///Users/me/app/src/a.rs#L3)",
                "src/a.rs#L3",
            ),
            (
                "[a.rs](</Users/me/My App/src/a.rs> \"the file\")",
                "a.rs (src/a.rs)",
            ),
            ("[f(x)](/Users/me/app/f(x).rs#L1)", "f(x) (f(x).rs#L1)"),
            ("![shot](file:///Users/me/shot.png)", "shot (~/shot.png)"),
            ("[](file:///Users/me/app/a.rs)", "a.rs"),
            (
                "[![shot](file:///Users/me/app/a.png)](https://example.com)",
                "[shot (a.png)](https://example.com)",
            ),
            ("[env](file:///usr/bin/env)", "env (/usr/bin/env)"),
            ("file://localhost/Users/me/app/a.rs#L1.", "a.rs#L1."),
            ("<file:///Users/me/app/a.rs>", "a.rs"),
            ("</Users/me/app/a.rs>", "a.rs"),
        ]);
    }

    #[test]
    fn encoded_links_and_folders_with_a_space_become_short() {
        check(&[
            (
                "[a](file:///Users/me/My%20App/src/a%20b.rs#L1)",
                "a (src/a b.rs#L1)",
            ),
            ("[a](/Users/me/My App/src/a.rs)", "a (src/a.rs)"),
            ("file:///Users/me/My%20App/%E7%AE%B1.rs:4", "箱.rs:4"),
            ("file:///Users/me/My App/a.rs is", "a.rs is"),
            ("/Users/me/My App/src/a.rs:4", "src/a.rs:4"),
            ("/Users/me/My%20App/src/a.rs", "src/a.rs"),
            (r"cat /Users/me/My\ App/src/a.rs", "cat src/a.rs"),
            // Not UTF-8, and a line break: such an address stays encoded.
            ("file:///Users/me/app/%ff.rs", "%ff.rs"),
            ("file:///Users/me/app/a%0Ab", "a%0Ab"),
            ("file:///Users/me/app/50%.rs", "50%.rs"),
        ]);
    }

    #[test]
    fn a_path_is_found_next_to_other_text() {
        check(&[
            ("**/Users/me/app/a.rs**", "**a.rs**"),
            ("`/Users/me/app/a.rs`は/Users/me/b", "`a.rs`は~/b"),
            ("-I/Users/me/app/include", "-Iinclude"),
            (r"failed:\n/Users/me/app/a.rs", r"failed:\na.rs"),
            ("PATH=/Users/me/app/bin:/usr/bin", "PATH=bin:/usr/bin"),
            ("sort </Users/me/app/a.txt >out", "sort <a.txt >out"),
        ]);
    }

    #[test]
    fn the_repository_itself_stays_visible_before_punctuation() {
        check(&[
            ("In /Users/me/app/, run tests.", "In ./, run tests."),
            ("It is in /Users/me/app/.", "It is in ./."),
            ("Check /Users/me/app/: it fails", "Check ./: it fails"),
            ("Is it /Users/me/app/?", "Is it ./?"),
            ("Check **/Users/me/app/**", "Check **./**"),
            ("Check _/Users/me/app/_", "Check _./_"),
            ("Check ~~/Users/me/app/~~", "Check ~~./~~"),
            ("See file:///Users/me/app/, then", "See ./, then"),
            (
                "/Users/me/app/.github/workflows/ci.yml",
                ".github/workflows/ci.yml",
            ),
            ("/Users/me/app/_a.rs /Users/me/app/__/b", "_a.rs __/b"),
        ]);
    }

    #[test]
    fn a_path_is_found_in_emphasis_and_struck_out_text() {
        check(&[
            ("See _/Users/me/app/a.rs_", "See _a.rs_"),
            ("__/Users/me/app/a.rs__", "__a.rs__"),
            ("(_/Users/me/app_, _/Users/me_)", "(_./_, _~_)"),
            ("**_/Users/me/app/a.rs_**", "**_a.rs_**"),
            ("~~/Users/me/app/a.rs~~", "~~a.rs~~"),
            ("~~_/Users/me/app/a.rs_~~", "~~_a.rs_~~"),
            ("~~/Users/me/b~~ ~~/Users/me~~", r"~~\~/b~~ ~~\~~~"),
            ("/Users/me/app_/x /Users/me/app_2", "~/app_/x ~/app_2"),
        ]);
    }

    #[test]
    fn a_path_is_found_at_the_start_of_a_diff_line() {
        check(&[
            ("-/Users/me/app/a.rs\n+/Users/me/app/b.rs", "-a.rs\n+b.rs"),
            ("  -/Users/me/app/a.rs", "  -a.rs"),
        ]);
    }

    #[test]
    fn other_text_stays_as_it_is() {
        let same = [
            "https://example.com/Users/me/app/a.rs",
            "[docs](https://example.com/?file=/Users/me/app/a.rs)",
            "[a](src/a.rs#L10)",
            "src/a.rs:10 and docs/Users/me/app/a.rs",
            "/usr/bin/env",
            "[env](/usr/bin/env)",
            "/Users/me2/app",
            "a `file://` link, or `file:///`",
            "- [x] done (really) [unclosed [1] ",
        ];
        check(&same.map(|text| (text, text)));
        check(&[
            ("/Users/me/app2/x", "~/app2/x"),
            ("/Users/me/app-old", "~/app-old"),
            ("/Users/me/app.old/x", "~/app.old/x"),
        ]);
    }

    #[test]
    fn a_short_folder_name_is_only_found_where_a_path_starts() {
        // A container's folders, which are ordinary words too.
        let folders = Folders::new([PathBuf::from("/app")], Some(Path::new("/root")));
        for same in [
            "src/app/main.rs",
            "./app/x",
            "$DIR/app ${DIR}/app $(pwd)/app",
            "<root><app></app></root>",
            "http://localhost:3000/app/x",
            "foo_/app src/_/app $_/app",
            "~/app _~/app_ ~~~/app~~ foo~~/app",
            "foo-/app c++/app x -/app",
        ] {
            assert_eq!(folders.shorten(same), same);
        }
        assert_eq!(folders.shorten("/app/a.rs, /root/b"), "a.rs, ~/b");
    }

    #[test]
    fn a_folder_that_names_no_place_of_its_own_changes_nothing() {
        let text = "/usr/bin/env ./a . /";
        for folder in ["", ".", "/", "app"] {
            let folders = Folders::new([PathBuf::from(folder)], Some(Path::new(folder)));
            assert_eq!(folders.shorten(text), text, "{folder:?}");
        }
    }

    /// A small seeded generator (xorshift), so the laws need no new dependency.
    struct Rng(u64);

    impl Rng {
        fn pick<T: Copy>(&mut self, from: &[T]) -> T {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            from[(self.0 % from.len() as u64) as usize]
        }
    }

    /// Pieces of text that stay as they are.
    const PLAIN: [&str; 9] = [
        "Fixed it",
        "箱庭",
        "src/a.rs:10",
        "/usr/bin/env",
        "https://example.com/Users/x/a.rs#L1",
        "[docs](https://example.com/a_(b))",
        "- [ ] `cargo test`",
        "C:\\n",
        "50%",
    ];
    /// Pieces with a path, and what becomes of each.
    const LOCAL: [(&str, &str); 7] = [
        (
            "[src/a.rs](file:///Users/me/app/src/a.rs#L1)",
            "src/a.rs#L1",
        ),
        ("[it](/Users/me/app/.worktrees/team/b.rs)", "it (b.rs)"),
        ("/Users/me/My App/c.rs:1-2", "c.rs:1-2"),
        ("file:///Users/me/My%20App/c%20d.rs", "c d.rs"),
        ("/Users/me/trees/issue-9/e.rs", "e.rs"),
        ("/Users/me/app2/f.rs", "~/app2/f.rs"),
        ("/Users/me", "~"),
    ];
    const BETWEEN: [&str; 6] = [" ", "\n", "\n\n", ", ", " (", ") "];

    #[test]
    fn the_result_holds_no_folder_and_shortening_again_changes_nothing() {
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        let folders = folders();
        let pieces: Vec<_> = PLAIN.map(|p| (p, p)).into_iter().chain(LOCAL).collect();
        for _ in 0..5_000 {
            let (mut text, mut want) = (String::new(), String::new());
            for _ in 0..8 {
                let (piece, between) = (rng.pick(&pieces), rng.pick(&BETWEEN));
                text += &format!("{}{between}", piece.0);
                want += &format!("{}{between}", piece.1);
            }
            let short = folders.shorten(&text);
            assert_eq!(short, want, "{text}");
            assert!(!short.contains("/Users/me"), "{short}");
            assert!(!short.contains("file://"), "{short}");
            assert_eq!(folders.shorten(&short), short, "{text}");
        }
    }

    #[test]
    fn a_text_without_such_paths_comes_back_unchanged() {
        let mut rng = Rng(0x2545_f491_4f6c_dd1d);
        let folders = folders();
        for _ in 0..5_000 {
            let text: String = (0..12)
                .flat_map(|_| [rng.pick(&PLAIN), rng.pick(&BETWEEN)])
                .collect();
            assert_eq!(folders.shorten(&text), text);
        }
    }

    #[test]
    fn shortening_again_changes_nothing_however_the_text_is_mangled() {
        const BITS: [&str; 24] = [
            "_",
            "~",
            "-",
            ".",
            "/Users/me",
            "/app",
            "/",
            "file://",
            "[",
            "](",
            ")",
            "<",
            ">",
            "%2F",
            "%20",
            "%",
            "\\",
            "!",
            "a",
            "é",
            " ",
            "\n",
            "#L1",
            "https://",
        ];
        let mut rng = Rng(0xd1b5_4a32_d192_ed03);
        let folders = folders();
        for _ in 0..50_000 {
            let text: String = (0..12).map(|_| rng.pick(&BITS)).collect();
            let short = folders.shorten(&text);
            assert_eq!(folders.shorten(&short), short, "{text}");
        }
    }
}
