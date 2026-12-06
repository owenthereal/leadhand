//! A shell command's words, read without running a shell (spec 1.4: "It needs only quoting,
//! separators and substitutions, not the shell's grammar; text it can't tokenize is refused").
//!
//! The reader knows a small part of what `sh`, `bash` and `zsh` read, and refuses the rest:
//!
//! - **Words.** Spaces and tabs part them. A word is made of bare characters, of `'…'`
//!   (everything in it stands for itself), of `"…"` (a backslash quotes `$`, a backquote, `"`
//!   and itself, and stays before anything else), and of a backslash before any character
//!   but a line break.
//! - **Commands.** `;`, `&`, `&&`, `||`, `|`, `|&` and a line break end a simple command.
//!   Each but `;`, `&` and the line break needs a command after it, and each but the line
//!   break one before it.
//! - **Subshells and substitutions.** `( … )` where a command starts; `$( … )`, `` `…` ``,
//!   `<( … )` and `>( … )` in a word, the first two inside double quotes as well. What they
//!   hold is read as commands in the same way.
//! - **Redirections.** `<`, `>`, `>>`, `>|`, `<>`, `<&`, `>&`, `&>` and `&>>`, each with the
//!   word after it, and a number right before one.
//! - **Assignments.** `NAME=…`, `NAME+=…` and `NAME[…]=…` before the command word.
//! - **Parameters.** `$` before a name, a digit or a sign, and `${NAME}`.
//!
//! A word's value is certain when a shell would hand it on as it is read here: its quoted
//! parts hold no `$`, backquote or `!` that a shell would act on, and each bare character is
//! a letter, a digit, one of `_-./:,+@%`, or an `=` that neither starts the word's value nor
//! follows an `=` or a `:`. Anything else bare (`*`, `?`, `[`, `{`, `~`, `^`, `!`, `#`, text
//! that isn't ASCII) leaves the word a word, with a value only a shell can tell.

use super::{Refusal, rule};

/// What [`split`] makes of a command's text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Words {
    /// Every simple command the text holds, each as its words, in the order they stand: a
    /// command first, then the commands inside its substitutions.
    pub commands: Vec<Vec<String>>,
    /// True only for exactly one simple command with no assignment, redirection,
    /// substitution, subshell or separator, every word's value certain without a shell.
    pub plain: bool,
}

/// How deep subshells and substitutions may nest.
const DEPTH: usize = 32;

/// The bare characters, beside letters and digits, that stand for themselves in every shell.
const LITERAL: &str = "_-./:,+@%";

/// What a shell reads as its own grammar where a command word stands. The reader follows no
/// control flow, so it refuses a command that starts with one of these, bare.
const RESERVED: [&str; 25] = [
    "!", "[[", "]]", "{", "}", "case", "coproc", "do", "done", "elif", "else", "end", "esac", "fi",
    "for", "foreach", "function", "if", "in", "repeat", "select", "then", "time", "until", "while",
];

fn refuse(why: &str) -> Refusal {
    Refusal {
        rule: rule::WORKER_BASH_SPLIT,
        reason: format!("the guard can't read this command: {why}"),
    }
}

/// The words of `command`, or a refusal under `worker.bash.split` for text the reader
/// doesn't know: it never guesses at a word.
pub fn split(command: &str) -> Result<Words, Refusal> {
    if command.contains('\0') {
        return Err(refuse("it holds a NUL byte"));
    }
    let mut reader = Reader::new(command, 0);
    reader.list(false)?;
    Ok(Words {
        plain: reader.plain && reader.commands.len() == 1,
        commands: reader.commands,
    })
}

/// One word, as it is read.
struct Word {
    /// Its value: what its quotes hold, and its bare text as written, a substitution's too.
    text: String,
    /// No shell is needed to know the value.
    certain: bool,
    /// Nothing in it is quoted.
    bare: bool,
    /// It starts with a bare `NAME=`, `NAME+=` or `NAME[…]=`.
    assigns: bool,
}

/// One simple command or one subshell, as it is read.
struct Item {
    /// Where its words go among the commands: before those of its substitutions.
    at: usize,
    words: Vec<String>,
    /// An assignment, a redirection or a subshell stands in it.
    more: bool,
    /// It is a subshell, closed: only redirections may follow.
    subshell: bool,
}

impl Item {
    fn new(at: usize) -> Item {
        Item {
            at,
            words: Vec::new(),
            more: false,
            subshell: false,
        }
    }

    fn is_empty(&self) -> bool {
        self.words.is_empty() && !self.more
    }
}

/// `text` is what stands before the `=` of an assignment: a name, then nothing, a `+` or a
/// subscript.
fn assigned(text: &str) -> bool {
    let rest = text.trim_start_matches(|c: char| c.is_ascii_alphanumeric() || c == '_');
    let named = rest.len() < text.len() && !text.starts_with(|c: char| c.is_ascii_digit());
    named && (rest.is_empty() || rest == "+" || rest.starts_with('['))
}

struct Reader {
    chars: Vec<char>,
    at: usize,
    commands: Vec<Vec<String>>,
    plain: bool,
    depth: usize,
}

impl Reader {
    fn new(text: &str, depth: usize) -> Reader {
        Reader {
            chars: text.chars().collect(),
            at: 0,
            commands: Vec::new(),
            plain: true,
            depth,
        }
    }

    fn peek(&self) -> Option<char> {
        self.ahead(0)
    }

    fn ahead(&self, by: usize) -> Option<char> {
        self.chars.get(self.at + by).copied()
    }

    /// The commands up to the end of the text, or for `inner` up to the `)` that closes a
    /// subshell or a substitution, which must come.
    fn list(&mut self, inner: bool) -> Result<(), Refusal> {
        if self.depth == DEPTH {
            return Err(refuse("it nests too deep"));
        }
        self.depth += 1;
        let nothing_after = "a `|`, `&&` or `||` with no command after it";
        let mut item = Item::new(self.commands.len());
        // A `|`, `&&` or `||` stands before this command, so there must be one.
        let mut owed = false;
        loop {
            while matches!(self.peek(), Some(' ' | '\t')) {
                self.at += 1;
            }
            let Some(c) = self.peek() else {
                if inner {
                    return Err(refuse("a `(` is never closed"));
                }
                break;
            };
            match c {
                '\n' => {
                    self.at += 1;
                    self.plain = false;
                    if !item.is_empty() {
                        self.end(&mut item);
                        owed = false;
                    }
                }
                ';' => {
                    if matches!(self.ahead(1), Some(';' | '&' | '|')) {
                        return Err(refuse("`;;`, `;&` and `;|` belong to `case`"));
                    }
                    self.separate(&mut item, 1)?;
                    owed = false;
                }
                '&' => match self.ahead(1) {
                    Some('&') => {
                        self.separate(&mut item, 2)?;
                        owed = true;
                    }
                    Some('>') => {
                        self.at += 1;
                        self.redirect(&mut item)?;
                    }
                    Some('|' | '!') => return Err(refuse("`&|` and `&!`")),
                    Some(_) | None => {
                        self.separate(&mut item, 1)?;
                        owed = false;
                    }
                },
                '|' => {
                    let both = matches!(self.ahead(1), Some('|' | '&'));
                    self.separate(&mut item, if both { 2 } else { 1 })?;
                    owed = true;
                }
                '(' => {
                    if !item.is_empty() {
                        return Err(refuse(
                            "a `(` that opens no subshell (a function, an array or a pattern)",
                        ));
                    }
                    if self.ahead(1) == Some('(') {
                        return Err(refuse("arithmetic (`((`)"));
                    }
                    self.at += 1;
                    self.plain = false;
                    self.list(true)?;
                    item.more = true;
                    item.subshell = true;
                }
                ')' => {
                    if !inner {
                        return Err(refuse("a `)` that closes nothing"));
                    }
                    if owed && item.is_empty() {
                        return Err(refuse(nothing_after));
                    }
                    self.at += 1;
                    self.end(&mut item);
                    self.depth -= 1;
                    return Ok(());
                }
                '<' | '>' if self.ahead(1) != Some('(') => self.redirect(&mut item)?,
                '#' => return Err(refuse("a comment (`#`)")),
                // Anything else starts a word, and `word` says which characters it knows.
                _ => self.word_of(&mut item)?,
            }
        }
        if owed && item.is_empty() {
            return Err(refuse(nothing_after));
        }
        self.end(&mut item);
        self.depth -= 1;
        Ok(())
    }

    /// A separator `len` characters long ends the command before it, which must be there.
    fn separate(&mut self, item: &mut Item, len: usize) -> Result<(), Refusal> {
        if item.is_empty() {
            return Err(refuse("a separator with no command before it"));
        }
        self.at += len;
        self.plain = false;
        self.end(item);
        Ok(())
    }

    /// The command `item` is over: its words go among the commands, and `item` is new.
    fn end(&mut self, item: &mut Item) {
        let done = std::mem::replace(item, Item::new(0));
        if !done.words.is_empty() {
            self.commands.insert(done.at, done.words);
        }
        item.at = self.commands.len();
    }

    /// A redirection, from its `<` or `>` to the end of the word it names.
    fn redirect(&mut self, item: &mut Item) -> Result<(), Refusal> {
        let no_target = "a redirection with no word after it";
        let sign = self.peek();
        self.at += 1;
        match (sign, self.peek()) {
            (Some('<'), Some('<')) => {
                return Err(refuse("a here-document or a here-string (`<<`)"));
            }
            (Some('<'), Some('>' | '&')) | (Some('>'), Some('>' | '|' | '&')) => self.at += 1,
            (Some('<' | '>'), _) => {}
            (_, _) => return Err(refuse("a redirection it doesn't know")),
        }
        if matches!(self.peek(), Some('<' | '>' | '|' | '&' | '!' | '(')) {
            return Err(refuse("a redirection it doesn't know"));
        }
        while matches!(self.peek(), Some(' ' | '\t')) {
            self.at += 1;
        }
        match self.peek() {
            None | Some('\n' | ';' | '&' | '|' | '(' | ')' | '#') => return Err(refuse(no_target)),
            Some('<' | '>') if self.ahead(1) != Some('(') => return Err(refuse(no_target)),
            Some(_) => {}
        }
        self.word()?;
        item.more = true;
        self.plain = false;
        Ok(())
    }

    /// The word that starts here, into `item`. An assignment before the command word and a
    /// number right before a redirection are read, and are no words of the command.
    fn word_of(&mut self, item: &mut Item) -> Result<(), Refusal> {
        let word = self.word()?;
        if word.bare && matches!(self.peek(), Some('<' | '>')) {
            if !word.text.is_empty() && word.text.chars().all(|c| c.is_ascii_digit()) {
                return Ok(());
            }
            if word.text.starts_with('{') && word.text.ends_with('}') {
                return Err(refuse("a `{name}` right before a redirection"));
            }
        }
        if item.subshell {
            return Err(refuse("a word right after a `)`"));
        }
        if item.words.is_empty() {
            if word.assigns {
                item.more = true;
                self.plain = false;
                return Ok(());
            }
            if word.bare && RESERVED.contains(&word.text.as_str()) {
                return Err(refuse(&format!(
                    "`{}` where a command starts (it reads commands, not shell control flow)",
                    word.text
                )));
            }
        }
        if !word.certain {
            self.plain = false;
        }
        item.words.push(word.text);
        Ok(())
    }

    /// The word that starts here, to its end.
    fn word(&mut self) -> Result<Word, Refusal> {
        let mut word = Word {
            text: String::new(),
            certain: true,
            bare: true,
            assigns: false,
        };
        while let Some(c) = self.peek() {
            match c {
                ' ' | '\t' | '\n' | ';' | '&' | '|' | '(' | ')' => break,
                '<' | '>' => {
                    if self.ahead(1) != Some('(') {
                        break;
                    }
                    // A process substitution.
                    let from = self.at;
                    self.at += 2;
                    self.list(true)?;
                    self.uncertain(&mut word, from);
                }
                '\'' => {
                    let rest = &self.chars[self.at + 1..];
                    let Some(len) = rest.iter().position(|c| *c == '\'') else {
                        return Err(refuse("a `'` is never closed"));
                    };
                    word.text.extend(&rest[..len]);
                    self.at += len + 2;
                    word.bare = false;
                    // zsh's RC_QUOTES reads `''` between two quoted parts as one quote.
                    if self.peek() == Some('\'') {
                        word.certain = false;
                    }
                }
                '"' => {
                    self.at += 1;
                    word.bare = false;
                    self.double(&mut word)?;
                }
                '\\' => match self.ahead(1) {
                    None => return Err(refuse("a backslash with nothing after it")),
                    Some('\n') => return Err(refuse("a backslash before a line break")),
                    Some(quoted) => {
                        word.text.push(quoted);
                        self.at += 2;
                        word.bare = false;
                    }
                },
                '$' => self.dollar(&mut word, false)?,
                '`' => self.backquotes(&mut word)?,
                '=' => {
                    if word.text.is_empty() || word.text.ends_with(['=', ':']) {
                        // zsh reads `=name` as the path of the command `name`, and still
                        // does after an empty quoted part (`""=name`). With its
                        // MAGIC_EQUAL_SUBST option it does so after an `=` or a `:` too.
                        word.certain = false;
                    }
                    if word.bare && assigned(&word.text) {
                        word.assigns = true;
                    }
                    word.text.push(c);
                    self.at += 1;
                }
                c if c.is_ascii_alphanumeric() || LITERAL.contains(c) => {
                    word.text.push(c);
                    self.at += 1;
                }
                c if c.is_ascii_control() => {
                    return Err(refuse("a control character outside quotes"));
                }
                // `*`, `?`, `[`, `{`, `~`, `^`, `!`, `#` and the like, and every character
                // that isn't ASCII: a shell may read more into it than the character.
                c => {
                    word.certain = false;
                    word.text.push(c);
                    self.at += 1;
                }
            }
        }
        Ok(word)
    }

    /// What `word` holds from `from` to here is kept as it is written, for a shell to work
    /// out.
    fn uncertain(&mut self, word: &mut Word, from: usize) {
        word.text.extend(&self.chars[from..self.at]);
        word.certain = false;
        self.plain = false;
    }

    /// What stands between double quotes, from after the first to after the second.
    fn double(&mut self, word: &mut Word) -> Result<(), Refusal> {
        let open = "a `\"` is never closed";
        loop {
            let Some(c) = self.peek() else {
                return Err(refuse(open));
            };
            match c {
                '"' => {
                    self.at += 1;
                    return Ok(());
                }
                '\\' => match self.ahead(1) {
                    None => return Err(refuse(open)),
                    Some('\n') => return Err(refuse("a backslash before a line break")),
                    Some(quoted @ ('$' | '`' | '"' | '\\')) => {
                        word.text.push(quoted);
                        self.at += 2;
                    }
                    Some(kept) => {
                        word.text.push('\\');
                        word.text.push(kept);
                        self.at += 2;
                    }
                },
                '$' => self.dollar(word, true)?,
                '`' => self.backquotes(word)?,
                '!' => {
                    // An interactive shell reads history into this.
                    word.certain = false;
                    word.text.push(c);
                    self.at += 1;
                }
                kept => {
                    word.text.push(kept);
                    self.at += 1;
                }
            }
        }
    }

    /// A `$` and what belongs to it: a substitution with its commands, `${NAME}`, or the
    /// sign alone, with the name after it left to the word.
    fn dollar(&mut self, word: &mut Word, quoted: bool) -> Result<(), Refusal> {
        let from = self.at;
        match self.ahead(1) {
            Some('(') => {
                if self.ahead(2) == Some('(') {
                    return Err(refuse("arithmetic (`$((`)"));
                }
                self.at += 2;
                self.list(true)?;
            }
            Some('{') => {
                let name = self.chars[from + 2..]
                    .iter()
                    .take_while(|c| c.is_ascii_alphanumeric() || **c == '_')
                    .count();
                if name == 0 || self.chars.get(from + 2 + name) != Some(&'}') {
                    return Err(refuse("a `${…}` that isn't `${NAME}`"));
                }
                self.at += name + 3;
            }
            Some('\'' | '"') if !quoted => {
                return Err(refuse("`$'…'` or `$\"…\"`"));
            }
            Some('[') => return Err(refuse("arithmetic (`$[`)")),
            Some(_) | None => self.at += 1,
        }
        self.uncertain(word, from);
        Ok(())
    }

    /// A backquoted substitution, with its commands.
    fn backquotes(&mut self, word: &mut Word) -> Result<(), Refusal> {
        let from = self.at;
        let rest = &self.chars[from + 1..];
        let Some(len) = rest.iter().position(|c| *c == '`') else {
            return Err(refuse("a backquote is never closed"));
        };
        let inner: String = rest[..len].iter().collect();
        if inner.contains('\\') {
            return Err(refuse("a backslash inside backquotes"));
        }
        let mut reader = Reader::new(&inner, self.depth);
        reader.list(false)?;
        self.commands.append(&mut reader.commands);
        self.at += len + 2;
        self.uncertain(word, from);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use super::*;
    use crate::cli::human::command_line;

    fn lists(commands: &[&[&str]]) -> Vec<Vec<String>> {
        commands
            .iter()
            .map(|words| words.iter().map(|w| w.to_string()).collect())
            .collect()
    }

    /// `command` reads as `commands`, and is plain or not.
    #[track_caller]
    fn reads(command: &str, commands: &[&[&str]], plain: bool) {
        let want = Words {
            commands: lists(commands),
            plain,
        };
        assert_eq!(split(command), Ok(want), "{command:?}");
    }

    /// `command` is refused, under the rule for text the guard can't split.
    #[track_caller]
    fn refused(command: &str) {
        let got = split(command);
        let reason = match &got {
            Err(Refusal {
                rule: "worker.bash.split",
                reason,
            }) => reason,
            _ => panic!("{command:?}: {got:?}"),
        };
        assert!(
            reason.starts_with("the guard can't read this command: "),
            "{command:?}: {reason}"
        );
    }

    #[test]
    fn one_command_of_plain_words_is_plain() {
        reads("git status", &[&["git", "status"]], true);
        reads("  git \t status  ", &[&["git", "status"]], true);
        reads("ls", &[&["ls"]], true);
        reads(
            "/x/bin/leadhand next /r/2026-11-10-run --dispatch c1-a1-implement-1",
            &[&[
                "/x/bin/leadhand",
                "next",
                "/r/2026-11-10-run",
                "--dispatch",
                "c1-a1-implement-1",
            ]],
            true,
        );
        // Every character that needs no quoting, and `=` inside a word after the first.
        reads(
            "a_b-c.d/e:f,g+h@i%j0 --k=l m=n",
            &[&["a_b-c.d/e:f,g+h@i%j0", "--k=l", "m=n"]],
            true,
        );
        reads("git -C /x push", &[&["git", "-C", "/x", "push"]], true);
    }

    #[test]
    fn quotes_and_backslashes_keep_what_they_hold() {
        reads(r#"'a b' "c d" e\ f"#, &[&["a b", "c d", "e f"]], true);
        reads(r#"a'b'"c"\d"#, &[&["abcd"]], true);
        reads(r#"cmd '' """#, &[&["cmd", "", ""]], true);
        reads(
            r#"cmd 'say "hi"' "it's""#,
            &[&["cmd", "say \"hi\"", "it's"]],
            true,
        );
        reads(
            r"cmd a\'b 'a\' \\ \$x \*",
            &[&["cmd", "a'b", "a\\", "\\", "$x", "*"]],
            true,
        );
        // Inside double quotes a backslash quotes only `$`, a backquote, `"` and itself.
        reads(
            r#"cmd "a\"b\\c\$d\`e" "a\nb\'c""#,
            &[&["cmd", "a\"b\\c$d`e", "a\\nb\\'c"]],
            true,
        );
        // What a shell would expand is text inside single quotes.
        reads(
            r#"cmd '$x `y` $(z) * ~ ! #' "* ~ # ; | & ( ) < >""#,
            &[&["cmd", "$x `y` $(z) * ~ ! #", "* ~ # ; | & ( ) < >"]],
            true,
        );
        reads("cmd 'a\nb' \"c\nd\"", &[&["cmd", "a\nb", "c\nd"]], true);
        reads(
            "cmd 'caf\u{e9}' \"\u{1f600}\"",
            &[&["cmd", "caf\u{e9}", "\u{1f600}"]],
            true,
        );
    }

    /// The line the engine writes for the Codex proxy, each word quoted as `shell_quote`
    /// quotes it, reads back as the words it was made from.
    #[test]
    fn a_line_of_quoted_words_reads_back_as_its_words() {
        let argv = [
            "/x/bin/leadhand",
            "dispatch",
            "--run",
            "/tmp/my docs/runs/2026-11-10-it's",
            "--model",
            "",
            "--note",
            "a=b; $(rm x) `y` | z > f",
            "--card",
            "-3",
            "--text",
            "caf\u{e9} \"quoted\" \\ back\\slash\nline",
            "name@host:/p,q+r%s=t",
        ];
        let os: Vec<OsString> = argv.iter().map(OsString::from).collect();
        let line = command_line(&os).into_string().unwrap();
        reads(&line, &[&argv], true);
    }

    #[test]
    fn separators_end_commands() {
        let four: &[&[&str]] = &[&["a"], &["b"], &["c"], &["d"]];
        reads("a; b && c | d", four, false);
        reads("a\nb || c |& d", four, false);
        reads("a & b &\n\n c;d;", four, false);
        reads("a |\n b &&\n c ||\n\n d\n", four, false);
        reads("a x;b y", &[&["a", "x"], &["b", "y"]], false);
        // One command, and still not plain: something ends it.
        reads("a;", &[&["a"]], false);
        reads("a &", &[&["a"]], false);
        reads("a\n", &[&["a"]], false);
        reads("\na", &[&["a"]], false);
    }

    #[test]
    fn what_a_shell_would_work_out_is_not_plain() {
        reads("x=1 cmd", &[&["cmd"]], false);
        reads("cmd > f", &[&["cmd"]], false);
        reads("$(cmd)", &[&["$(cmd)"], &["cmd"]], false);
        reads("`cmd`", &[&["`cmd`"], &["cmd"]], false);
        reads("(cmd)", &[&["cmd"]], false);
        reads("cmd *", &[&["cmd", "*"]], false);
        // Each character a shell expands in a bare word, and `~` and `=` where a word starts.
        for word in [
            "$x",
            "$1",
            "$?",
            "${x}",
            "a$x",
            "?",
            "a?",
            "[a]",
            "a[1]",
            "{a,b}",
            "a{1..3}",
            "~",
            "~/x",
            "~user",
            "a~b",
            "=ls",
            "^a",
            "a^",
            "!a",
            "a!",
            "a#b",
            "caf\u{e9}",
            "\u{a0}",
        ] {
            reads(&format!("cmd {word}"), &[&["cmd", word]], false);
        }
        // A `$`, a backquote or a `!` inside double quotes, and `''` between quoted spans.
        reads(r#"cmd "$x""#, &[&["cmd", "$x"]], false);
        reads(r#"cmd "a${x}b""#, &[&["cmd", "a${x}b"]], false);
        reads(r#"cmd "a!b""#, &[&["cmd", "a!b"]], false);
        reads("cmd 'a''b'", &[&["cmd", "ab"]], false);
        // zsh reads a word that starts with `=` as a command's path, an empty quoted part
        // before it or not, and with one of its options an `=` after an `=` or a `:` too.
        reads("cmd \"\"=ls ''=ls", &[&["cmd", "=ls", "=ls"]], false);
        reads("cmd a==ls", &[&["cmd", "a==ls"]], false);
        reads("cmd a=b:=ls", &[&["cmd", "a=b:=ls"]], false);
        reads("cmd a=b=c 'a'=b", &[&["cmd", "a=b=c", "a=b"]], true);
        // The command word too.
        reads("$x a", &[&["$x", "a"]], false);
        reads("~/bin/x a", &[&["~/bin/x", "a"]], false);
    }

    #[test]
    fn an_assignment_before_the_command_word_is_no_word() {
        reads("x=1 y=2 cmd a=b", &[&["cmd", "a=b"]], false);
        reads("x+=1 _y9='a b' cmd", &[&["cmd"]], false);
        reads("x=1", &[], false);
        reads("x=$(cmd a)", &[&["cmd", "a"]], false);
        reads("x=1; cmd", &[&["cmd"]], false);
        // No name stands before the `=`, so these are command words.
        reads("1x=2 a", &[&["1x=2", "a"]], true);
        reads("a.b=c", &[&["a.b=c"]], true);
        reads("'x'=1 a", &[&["x=1", "a"]], true);
        reads("=x a", &[&["=x", "a"]], false);
    }

    #[test]
    fn a_redirection_is_no_word() {
        reads("cmd > f", &[&["cmd"]], false);
        reads("cmd >f 2>g <h", &[&["cmd"]], false);
        reads("cmd a >> f b", &[&["cmd", "a", "b"]], false);
        reads("cmd 2>&1", &[&["cmd"]], false);
        reads("cmd >&2 <&-", &[&["cmd"]], false);
        reads("cmd &> f", &[&["cmd"]], false);
        reads("cmd &>> f; b", &[&["cmd"], &["b"]], false);
        reads("cmd >| f <> g", &[&["cmd"]], false);
        reads("> f cmd a", &[&["cmd", "a"]], false);
        reads("> f", &[], false);
        reads("cmd > 'a b' \"$x\"", &[&["cmd", "$x"]], false);
        // A number is the descriptor only when it stands right before the sign.
        reads("cmd 2 > f", &[&["cmd", "2"]], false);
        reads("cmd a2>f", &[&["cmd", "a2"]], false);
        reads("cmd '2'>f", &[&["cmd", "2"]], false);
        reads("(a; b) > f", &[&["a"], &["b"]], false);
        reads("(a) 2>&1 | b", &[&["a"], &["b"]], false);
    }

    #[test]
    fn a_substitutions_commands_are_among_the_commands() {
        reads(
            "echo $(gh pr create)",
            &[&["echo", "$(gh pr create)"], &["gh", "pr", "create"]],
            false,
        );
        reads(
            "echo `gh pr create`",
            &[&["echo", "`gh pr create`"], &["gh", "pr", "create"]],
            false,
        );
        reads(
            r#"echo "a $(gh pr create) b" "`git push`""#,
            &[
                &["echo", "a $(gh pr create) b", "`git push`"],
                &["gh", "pr", "create"],
                &["git", "push"],
            ],
            false,
        );
        reads(
            "a $(b $(c d) `e f`) g",
            &[
                &["a", "$(b $(c d) `e f`)", "g"],
                &["b", "$(c d)", "`e f`"],
                &["c", "d"],
                &["e", "f"],
            ],
            false,
        );
        reads(
            "a $(b; c | d)",
            &[&["a", "$(b; c | d)"], &["b"], &["c"], &["d"]],
            false,
        );
        reads(
            "x=$(gh a) cmd > $(gh b)",
            &[&["cmd"], &["gh", "a"], &["gh", "b"]],
            false,
        );
        reads("(gh pr create)", &[&["gh", "pr", "create"]], false);
        reads("(a; (b && c))", &[&["a"], &["b"], &["c"]], false);
        reads("a $(\n b\n)", &[&["a", "$(\n b\n)"], &["b"]], false);
        reads("a $()", &[&["a", "$()"]], false);
        // A quote inside a substitution is the substitution's own.
        reads(
            r#"a "$(b ")" 'c d')""#,
            &[&["a", r#"$(b ")" 'c d')"#], &["b", ")", "c d"]],
            false,
        );
        // A process substitution, at a word's start and inside one.
        reads(
            "diff <(git log) a>(gh x)",
            &[
                &["diff", "<(git log)", "a>(gh x)"],
                &["git", "log"],
                &["gh", "x"],
            ],
            false,
        );
        reads("cmd < <(gh x)", &[&["cmd"], &["gh", "x"]], false);
    }

    #[test]
    fn an_empty_text_holds_no_command() {
        reads("", &[], false);
        reads(" \t ", &[], false);
        reads("\n\n", &[], false);
    }

    /// Review Focus 2. A lone surrogate is the one case that can't be written here, since no
    /// `&str` holds one: `input::tests::a_command_with_a_lone_surrogate_is_refused_whole`
    /// pins that such a command is refused before it is split.
    #[test]
    fn text_the_reader_has_not_met_is_refused() {
        // A quote that never ends.
        refused("echo 'a");
        refused("echo \"a");
        refused("echo \"a'");
        refused("echo 'a' 'b");
        refused(r#"echo "a\""#);
        // The forms of quoting it doesn't read.
        refused("echo $'a'");
        refused("echo a$'\\n'");
        refused("echo $\"a\"");
        // A here-document and a here-string.
        refused("cat <<EOF");
        refused("cat <<EOF\na\nEOF");
        refused("cat <<-EOF");
        refused("cat << 'EOF'");
        refused("cat <<<a");
        refused("cat 0<<EOF");
        // A backslash before a line break, and one with nothing after it.
        refused("a \\\nb");
        refused("a\\\nb");
        refused("echo \"a\\\nb\"");
        refused("a \\");
        refused("echo \"a\\");
        // A NUL byte, anywhere.
        refused("a\0b");
        refused("echo 'a\0b'");
        refused("\0");
        // Another control character outside quotes.
        refused("a\rb");
        refused("a\r\n");
        refused("a \u{1b}[0m");
        refused("a\u{7f}");
        refused("a\u{b}b");
        // A comment.
        refused("# a");
        refused("a # b");
        refused("a\n# b\nc");
        refused("a;#b");
        refused("a $(b # c\n)");
        // A substitution or a subshell that never ends, and a `)` that closes nothing.
        refused("echo $(a");
        refused("echo `a");
        refused("(a");
        refused("(a; (b)");
        refused("a)");
        refused("a $(b))");
        refused("echo \"$(a\"");
        // A backslash inside backquotes.
        refused("echo `a \\` b`");
        refused("echo `echo \\$x`");
        // Parameter forms beyond `${NAME}`, and arithmetic.
        refused("echo ${x:-1}");
        refused("echo ${x");
        refused("echo ${}");
        refused("echo ${x[1]}");
        refused("echo \"${x:-$(a)}\"");
        refused("echo $((1+1))");
        refused("echo $[1+1]");
        refused("((x=1))");
        refused("a && ((b))");
        // A `(` that opens no subshell: a function, an array, a zsh form.
        refused("f() { a; }");
        refused("f () a");
        refused("x=(a b)");
        refused("echo =(a)");
        refused("ls *(.)");
        refused("a (b)");
        refused("() { a; }");
        // A word right after a subshell.
        refused("(a) b");
        // Shell control flow and the other reserved words, where a command word stands.
        for word in [
            "if", "then", "elif", "else", "fi", "for", "while", "until", "do", "done", "case",
            "esac", "select", "function", "time", "coproc", "repeat", "foreach", "end", "in", "{",
            "}", "!", "[[", "]]",
        ] {
            refused(&format!("{word} a"));
            refused(&format!("a; {word} b"));
            refused(&format!("a | {word}"));
            refused(&format!("x=1 {word} a"));
            refused(&format!("echo $({word} a)"));
        }
        refused("if a; then b; fi");
        refused("for x in a b; do c; done");
        refused("while a; do b; done");
        refused("{ a; b; }");
        refused("[[ -f a ]] && b");
        refused("case a in b) c;; esac");
        // A separator with nothing on one side of it.
        refused("; a");
        refused("a;; b");
        refused("a; ; b");
        refused("a ;& b");
        refused("&& a");
        refused("a &&");
        refused("a && ; b");
        refused("a ||");
        refused("a |");
        refused("| a");
        refused("a | | b");
        refused("a & & b");
        refused("a &\n& b");
        refused("a\n| b");
        refused("(a &&)");
        refused("a $(b |)");
        refused("a &| b");
        refused("a &! b");
        // A redirection it doesn't know, or one with no target.
        refused("a >");
        refused("a > ;");
        refused("a >\nf");
        refused("a > > f");
        refused("a >! f");
        refused("a >>| f");
        refused("a >>> f");
        refused("a <<< f");
        refused("a 2>& ");
        refused("a > #f");
        refused("a {fd}>f");
        // Nesting deeper than anyone writes.
        let deep = format!("a {}b{}", "$(".repeat(40), ")".repeat(40));
        refused(&deep);
        let deep = format!("{}b{}", "( ".repeat(40), " )".repeat(40));
        refused(&deep);
        let deep = format!("a {}", "$(b `c ".repeat(20));
        refused(&deep);
    }

    #[test]
    fn nesting_a_few_deep_is_read() {
        let nested = format!("a {}b{}", "$(".repeat(8), ")".repeat(8));
        let got = split(&nested).unwrap();
        assert_eq!(got.commands.len(), 9, "{got:?}");
        assert_eq!(got.commands.last(), Some(&vec!["b".to_string()]));
        assert!(!got.plain);
    }

    /// A reserved word is one only bare and where a command word stands.
    #[test]
    fn a_reserved_word_elsewhere_is_a_word() {
        reads("echo if then fi", &[&["echo", "if", "then", "fi"]], true);
        reads("'if' a", &[&["if", "a"]], true);
        reads(r"\time a", &[&["time", "a"]], true);
        reads("test ! -f a", &[&["test", "!", "-f", "a"]], false);
        reads("[ -f a ] && b", &[&["[", "-f", "a", "]"], &["b"]], false);
        reads("ifconfig", &[&["ifconfig"]], true);
    }
}
