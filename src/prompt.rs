//! The prompt bar's line: its text, the cursor in it, and the lines sent before.

/// How many sent lines are kept, for this session only.
const HISTORY: usize = 100;

/// A line being typed. The cursor is always between two characters or at an end.
#[derive(Clone, Debug, Default)]
pub struct Prompt {
    text: String,
    /// Where typing goes, as a byte index into `text`.
    cursor: usize,
    /// Sent lines, oldest first.
    history: Vec<String>,
    recall: Option<Recall>,
}

/// Looking through the history. Changing the text ends it.
#[derive(Clone, Debug)]
struct Recall {
    /// The line shown, as an index into the history.
    at: usize,
    /// What was being typed, to come back to.
    draft: String,
}

impl Prompt {
    #[cfg(test)]
    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    /// The text on either side of the cursor.
    pub fn around_cursor(&self) -> (&str, &str) {
        self.text.split_at(self.cursor)
    }

    /// Whether a line from the history is shown, unchanged.
    pub fn is_recalled(&self) -> bool {
        self.recall.is_some()
    }

    /// Replaces the text, with the cursor at its end.
    pub fn set(&mut self, text: impl Into<String>) {
        self.recall = None;
        self.show(text.into());
    }

    pub fn clear(&mut self) {
        self.set("");
    }

    pub fn insert(&mut self, c: char) {
        self.recall = None;
        self.text.insert(self.cursor, c);
        self.cursor += c.len_utf8();
    }

    pub fn left(&mut self) {
        self.cursor = self.before_cursor();
    }

    pub fn right(&mut self) {
        let next = self.around_cursor().1.chars().next();
        self.cursor += next.map_or(0, char::len_utf8);
    }

    pub fn backspace(&mut self) {
        self.delete_from(self.before_cursor());
    }

    /// Deletes the word before the cursor, with the spaces after it.
    pub fn delete_word(&mut self) {
        let before = self.around_cursor().0.trim_end();
        let word = before.rfind(char::is_whitespace).map_or(0, |space| {
            space + before[space..].chars().next().map_or(0, char::len_utf8)
        });
        self.delete_from(word);
    }

    /// Deletes everything before the cursor.
    pub fn delete_to_start(&mut self) {
        self.delete_from(0);
    }

    /// Replaces the word that ends at the cursor, and goes on to the next one.
    pub fn complete_word(&mut self, word: &str) {
        let (before, after) = self.around_cursor();
        let start = before.trim_end_matches(|c: char| !c.is_whitespace()).len();
        let spaced = after.starts_with(char::is_whitespace);
        self.delete_from(start);
        word.chars().for_each(|c| self.insert(c));
        if spaced {
            self.right();
        } else {
            self.insert(' ');
        }
    }

    /// Empties the line and returns what was in it, trimmed. It goes into the history,
    /// unless it is empty or the same as the last one.
    pub fn send(&mut self) -> String {
        let line = self.text.trim().to_string();
        self.clear();
        if !line.is_empty() && self.history.last() != Some(&line) {
            self.history.push(line.clone());
            let extra = self.history.len().saturating_sub(HISTORY);
            self.history.drain(..extra);
        }
        line
    }

    /// Shows the line sent before the one shown.
    pub fn older(&mut self) {
        let shown = self.recall.as_ref().map_or(self.history.len(), |r| r.at);
        let Some(at) = shown.checked_sub(1) else {
            return;
        };
        let draft = match self.recall.take() {
            Some(recall) => recall.draft,
            None => std::mem::take(&mut self.text),
        };
        self.recall = Some(Recall { at, draft });
        self.show(self.history[at].clone());
    }

    /// Shows the line sent after the one shown, and after the last what was being typed.
    pub fn newer(&mut self) {
        let Some(Recall { at, draft }) = self.recall.take() else {
            return;
        };
        match self.history.get(at + 1).cloned() {
            Some(line) => {
                self.recall = Some(Recall { at: at + 1, draft });
                self.show(line);
            }
            None => self.show(draft),
        }
    }

    fn show(&mut self, text: String) {
        self.cursor = text.len();
        self.text = text;
    }

    /// Where the character before the cursor starts.
    fn before_cursor(&self) -> usize {
        let last = self.around_cursor().0.chars().next_back();
        self.cursor - last.map_or(0, char::len_utf8)
    }

    /// Deletes from `start` to the cursor.
    fn delete_from(&mut self, start: usize) {
        if start < self.cursor {
            self.recall = None;
            self.text.drain(start..self.cursor);
            self.cursor = start;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A prompt with the cursor at `|`.
    fn at(text: &str) -> Prompt {
        let (before, after) = text.split_once('|').unwrap();
        let mut prompt = Prompt::default();
        prompt.set(before.to_string() + after);
        after.chars().for_each(|_| prompt.left());
        prompt
    }

    fn shown(prompt: &Prompt) -> String {
        let (before, after) = prompt.around_cursor();
        format!("{before}|{after}")
    }

    #[test]
    fn keys_edit_at_the_cursor() {
        type Key = fn(&mut Prompt);
        let table: &[(&str, Key, &str)] = &[
            ("ab|", Prompt::left, "a|b"),
            ("|ab", Prompt::left, "|ab"),
            ("日|本", Prompt::right, "日本|"),
            ("ab|", Prompt::right, "ab|"),
            ("日本|x", Prompt::backspace, "日|x"),
            ("|x", Prompt::backspace, "|x"),
            ("a|c", |p| p.insert('é'), "aé|c"),
            ("fix the bug|", Prompt::delete_word, "fix the |"),
            ("fix the  | bug", Prompt::delete_word, "fix | bug"),
            ("a\u{3000}語|", Prompt::delete_word, "a\u{3000}|"),
            ("fix|", Prompt::delete_word, "|"),
            ("  |x", Prompt::delete_word, "|x"),
            ("fix the| bug", Prompt::delete_to_start, "| bug"),
            ("say /re|", |p| p.complete_word("/review"), "say /review |"),
            ("/ru| go", |p| p.complete_word("/run"), "/run |go"),
            (
                "/ru|\u{3000}go",
                |p| p.complete_word("/run"),
                "/run\u{3000}|go",
            ),
            ("語 |", |p| p.complete_word("@mina"), "語 @mina |"),
        ];
        for (before, key, after) in table {
            let mut prompt = at(before);
            key(&mut prompt);
            assert_eq!(shown(&prompt), *after, "from {before}");
        }
    }

    #[test]
    fn older_and_newer_go_through_what_was_sent_and_back_to_the_draft() {
        let mut p = Prompt::default();
        p.older();
        assert_eq!(shown(&p), "|", "nothing sent yet");
        for line in ["one", " two ", "two", "  "] {
            p.set(line);
            assert_eq!(p.send(), line.trim());
            assert!(p.is_empty());
        }
        p.set("draft");
        p.newer();
        assert_eq!(shown(&p), "draft|");
        for line in ["two|", "one|", "one|"] {
            p.older();
            assert_eq!(shown(&p), line);
        }
        for line in ["two|", "draft|", "draft|"] {
            p.newer();
            assert_eq!(shown(&p), line);
        }
        assert!(!p.is_recalled());

        // A changed line is a new draft; the history keeps the old one.
        p.older();
        p.left();
        assert!(p.is_recalled(), "moving changes nothing");
        p.insert('!');
        assert!(!p.is_recalled());
        p.older();
        assert_eq!(shown(&p), "two|");
        p.newer();
        assert_eq!(shown(&p), "tw!o|");
    }

    #[test]
    fn the_oldest_lines_are_forgotten() {
        let mut p = Prompt::default();
        for n in 0..HISTORY + 5 {
            p.set(n.to_string());
            p.send();
        }
        (0..2 * HISTORY).for_each(|_| p.older());
        assert_eq!(p.text(), "5");
    }

    /// Any keys in any order do what they do on a list of characters, and never split one.
    #[test]
    fn random_edits_match_a_list_of_characters() {
        let mut seed = 11_u32;
        let mut next = |n: u32| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (seed >> 16) % n
        };
        let (mut p, mut before, mut after) = (Prompt::default(), vec![], vec![]);
        for _ in 0..20_000 {
            match next(10) {
                0 => {
                    p.left();
                    after.extend(before.pop());
                }
                1 => {
                    p.right();
                    before.extend(after.pop());
                }
                2 => {
                    p.backspace();
                    before.pop();
                }
                3 if next(8) == 0 => {
                    p.delete_to_start();
                    before.clear();
                }
                4 if next(4) == 0 => {
                    p.delete_word();
                    while before.last() == Some(&' ') {
                        before.pop();
                    }
                    while before.last().is_some_and(|c| *c != ' ') {
                        before.pop();
                    }
                }
                _ => {
                    let c = ['a', ' ', 'é', '語', '👍'][next(5) as usize];
                    p.insert(c);
                    before.push(c);
                }
            }
            let text = |chars: &mut dyn Iterator<Item = &char>| chars.collect::<String>();
            let wanted = (text(&mut before.iter()), text(&mut after.iter().rev()));
            let (b, a) = p.around_cursor();
            assert_eq!((b, a), (&wanted.0[..], &wanted.1[..]));
        }
    }
}
