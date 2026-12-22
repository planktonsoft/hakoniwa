//! The flags of a `hakoniwa` subcommand, listed in a table instead of parsed by hand.

use crate::config::ConfigError;

/// Puts a value into the options, or says what is wrong with it.
pub type Setter<T> = fn(&mut T, String) -> Result<(), ConfigError>;

/// What a flag does to the options `T` it is parsed into.
pub enum Set<T> {
    /// `--gate`: takes nothing.
    On(fn(&mut T)),
    /// `--agent <id>`: takes the next argument, whatever it looks like.
    Value(Setter<T>),
    /// `--`: takes every argument left.
    Rest(fn(&mut T, Vec<String>)),
}

pub struct Flag<T: 'static> {
    pub names: &'static [&'static str],
    pub set: Set<T>,
}

impl<T> Flag<T> {
    pub const fn on(names: &'static [&'static str], set: fn(&mut T)) -> Self {
        Self {
            names,
            set: Set::On(set),
        }
    }

    pub const fn value(names: &'static [&'static str], set: Setter<T>) -> Self {
        Self {
            names,
            set: Set::Value(set),
        }
    }

    pub const fn rest(names: &'static [&'static str], set: fn(&mut T, Vec<String>)) -> Self {
        Self {
            names,
            set: Set::Rest(set),
        }
    }
}

/// A subcommand's flags, and what it does with other words.
pub struct Table<T: 'static> {
    /// What an unknown argument is called in the error, such as `gate flag`.
    pub kind: &'static str,
    pub flags: &'static [Flag<T>],
    /// Takes an argument that isn't a flag. Without it, such an argument is an error.
    pub word: Option<Setter<T>>,
}

impl<T> Table<T> {
    /// Parses `args` into `opts`, stopping at the first problem.
    pub fn parse(&self, args: &[String], opts: &mut T) -> Result<(), ConfigError> {
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            self.take(arg, &mut args, opts)?;
        }
        Ok(())
    }

    /// Parses `args` into `opts`, going on past what is wrong, and returns the problems.
    pub fn parse_all(&self, args: &[String], opts: &mut T) -> Vec<ConfigError> {
        let mut args = args.iter();
        let mut problems = Vec::new();
        while let Some(arg) = args.next() {
            problems.extend(self.take(arg, &mut args, opts).err());
        }
        problems
    }

    /// Handles `arg`, and the arguments after it that belong to it.
    fn take(
        &self,
        arg: &str,
        rest: &mut std::slice::Iter<'_, String>,
        opts: &mut T,
    ) -> Result<(), ConfigError> {
        let Some(flag) = self.flags.iter().find(|f| f.names.contains(&arg)) else {
            return self.take_word(arg, opts);
        };
        match flag.set {
            Set::On(set) => set(opts),
            Set::Rest(set) => set(opts, rest.by_ref().cloned().collect()),
            Set::Value(set) => {
                let missing = || ConfigError::new(format!("missing value after {arg}"));
                return set(opts, rest.next().cloned().ok_or_else(missing)?);
            }
        }
        Ok(())
    }

    fn take_word(&self, arg: &str, opts: &mut T) -> Result<(), ConfigError> {
        // `-` alone is a word: it often stands for standard input.
        let looks_like_flag = arg.len() > 1 && arg.starts_with('-');
        match self.word {
            Some(word) if !looks_like_flag => word(opts, arg.to_string()),
            _ => Err(ConfigError::new(format!(
                "unknown {} '{arg}' (run 'hakoniwa --help' for usage)",
                self.kind
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default, Debug, PartialEq)]
    struct Opts {
        loud: bool,
        name: String,
        words: Vec<String>,
    }

    const FLAGS: &[Flag<Opts>] = &[
        Flag::on(&["--loud", "-l"], |o| o.loud = true),
        Flag::value(&["--name", "-n"], |o, v| {
            if v == "bad" {
                return Err(ConfigError::new("bad name"));
            }
            o.name = v;
            Ok(())
        }),
        Flag::rest(&["--"], |o, rest| o.words.extend(rest)),
    ];
    const WORDS: Table<Opts> = Table {
        kind: "test flag",
        flags: FLAGS,
        word: Some(|o, w| {
            o.words.push(w);
            Ok(())
        }),
    };
    const NO_WORDS: Table<Opts> = Table {
        kind: "argument",
        flags: FLAGS,
        word: None,
    };

    fn args(line: &str) -> Vec<String> {
        line.split_whitespace().map(String::from).collect()
    }

    fn parse(table: &Table<Opts>, line: &str) -> Result<Opts, String> {
        let mut opts = Opts::default();
        match table.parse(&args(line), &mut opts) {
            Ok(()) => Ok(opts),
            Err(e) => Err(e.to_string()),
        }
    }

    #[test]
    fn flags_and_words_mix_and_a_value_may_look_like_a_flag() {
        let o = parse(&WORDS, "a -l --name --loud - b -- --name -x").unwrap();
        assert!(o.loud);
        assert_eq!(o.name, "--loud");
        assert_eq!(o.words, ["a", "-", "b", "--name", "-x"]);
    }

    #[test]
    fn a_problem_names_the_argument() {
        let err = |t: &Table<Opts>, line: &str| parse(t, line).unwrap_err();
        let help = "(run 'hakoniwa --help' for usage)";
        assert_eq!(err(&WORDS, "a -n"), "missing value after -n");
        assert_eq!(err(&WORDS, "-n bad"), "bad name");
        assert_eq!(err(&WORDS, "-x"), format!("unknown test flag '-x' {help}"));
        assert_eq!(err(&NO_WORDS, "a"), format!("unknown argument 'a' {help}"));
    }

    #[test]
    fn parse_all_goes_on_past_every_problem() {
        let mut opts = Opts::default();
        let problems = NO_WORDS.parse_all(&args("-x -n bad --loud y -n"), &mut opts);
        assert_eq!(problems.len(), 4, "{problems:?}");
        assert!(opts.loud, "the flag between the problems still counts");
    }
}
