//! Translates PowerShell cmdlets into the rtk command that covers them.
//!
//! The rule table swaps a command name and keeps the arguments, which only works
//! when both sides share a syntax. Cmdlets do not: parameters are named, come in
//! any order and ignore case. So the whole command is translated here, and
//! `classify_command` and the rewriter share the result so they cannot disagree.
//!
//! A parameter or operand this module does not know leaves the command alone.
//! Losing a rewrite is recoverable; changing what a command does is not.

use super::rules::RULES;
use std::sync::LazyLock;

#[derive(Debug, PartialEq)]
pub(crate) struct Translation {
    /// The rtk command alone, as `RULES` spells it: `rtk ls`.
    pub rtk_cmd: &'static str,
    /// The full command to run instead.
    pub rewritten: String,
    /// Spellings `exclude_commands` may name this command by.
    pub aliases: [String; 2],
}

impl Translation {
    fn new(cmdlet: &str, posix: &str, rtk_cmd: &'static str, args: &[&str]) -> Self {
        let join = |head: &str| {
            std::iter::once(head)
                .chain(args.iter().copied())
                .collect::<Vec<_>>()
                .join(" ")
        };
        Self {
            rtk_cmd,
            rewritten: join(rtk_cmd),
            aliases: [join(cmdlet), join(posix)],
        }
    }

    pub fn category(&self) -> &'static str {
        self.rule().map_or("System", |rule| rule.category)
    }

    pub fn savings_pct(&self) -> f64 {
        // `rtk env` has no rule of its own to take the figure from.
        self.rule().map_or(60.0, |rule| rule.savings_pct)
    }

    fn rule(&self) -> Option<&'static super::rules::RtkRule> {
        RULES.iter().find(|rule| rule.rtk_cmd == self.rtk_cmd)
    }

    /// Whether the program behind the rtk command can run here.
    ///
    /// A cmdlet always works, but `rtk ls`, `rtk tree` and `rtk grep` run a
    /// program that a stock Windows PATH lacks. Unit tests assert the translation
    /// itself, so they skip this; `tests/powershell_rewrite_test.rs` covers it.
    fn is_runnable(&self) -> bool {
        static LS: LazyLock<bool> = LazyLock::new(|| has_program("ls"));
        static TREE: LazyLock<bool> = LazyLock::new(|| has_program("tree"));
        static GREP: LazyLock<bool> = LazyLock::new(|| has_program("grep"));
        cfg!(test)
            || match self.rtk_cmd {
                "rtk ls" => *LS,
                "rtk tree" => *TREE,
                "rtk grep" => *GREP,
                _ => true,
            }
    }
}

/// Windows ships its own `tree.com`, which takes none of the flags `rtk tree` passes.
fn has_program(name: &str) -> bool {
    crate::core::utils::resolve_binary(name).is_ok_and(|path| {
        !path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("com"))
    })
}

/// Translate `cmd`, one command without its redirects, or `None` to leave it alone.
pub(crate) fn translate(cmd: &str) -> Option<Translation> {
    let name = cmd.split_whitespace().next()?;
    let is = |names: &[&str]| names.iter().any(|n| name.eq_ignore_ascii_case(n));

    let translate_args = if is(&["Get-ChildItem", "gci", "dir"]) {
        get_child_item
    } else if is(&["Get-Content", "gc"]) {
        get_content
    } else if is(&["Select-String", "sls"]) {
        select_string
    } else {
        return None;
    };

    let words = split_words(cmd)?;
    // `sls` is also the Serverless Framework CLI.
    if name.eq_ignore_ascii_case("sls")
        && words
            .get(1)
            .is_some_and(|word| SERVERLESS_COMMANDS.contains(&word.text))
    {
        return None;
    }
    translate_args(&words[1..]).filter(Translation::is_runnable)
}

const SERVERLESS_COMMANDS: &[&str] = &[
    "config",
    "create",
    "dashboard",
    "deploy",
    "dev",
    "doctor",
    "generate-event",
    "help",
    "info",
    "install",
    "invoke",
    "login",
    "logout",
    "logs",
    "metrics",
    "offline",
    "output",
    "package",
    "param",
    "plugin",
    "print",
    "remove",
    "rollback",
    "test",
    "uninstall",
    "upgrade",
];

struct Word<'a> {
    /// As typed, quotes included. This is what a rewrite emits.
    raw: &'a str,
    /// Without the quotes.
    text: &'a str,
}

impl Word<'_> {
    fn is_quoted(&self) -> bool {
        self.raw.len() != self.text.len()
    }

    /// The lowercased parameter name, for a word that is one.
    fn parameter(&self) -> Option<String> {
        (!self.is_quoted())
            .then(|| self.raw.strip_prefix('-'))
            .flatten()
            .map(str::to_ascii_lowercase)
    }

    /// A path that names one file or directory and reads the same to a native
    /// program. Wildcards, variables, lists and `~` are expanded by the cmdlet,
    /// not by PowerShell, so a native program would receive them literally.
    fn path(&self) -> Option<&str> {
        let bytes = self.text.as_bytes();
        // `C:` is a drive. Any other colon names a provider: `Env:`, `HKLM:`.
        let after_drive = match bytes {
            [drive, b':', ..] if drive.is_ascii_alphabetic() => &self.text[2..],
            _ => self.text,
        };
        let plain = after_drive.chars().all(|c| {
            c.is_alphanumeric()
                || matches!(c, '.' | '_' | '/' | '\\' | '-' | '+' | '=' | '@')
                || (c == ' ' && self.is_quoted())
        });
        // `"C:\dir\"`: Windows PowerShell passes the closing quote as escaped.
        let escapes_quote = self.is_quoted() && self.text.ends_with('\\');
        let is_path = !self.text.is_empty()
            && plain
            && !escapes_quote
            // `@name` splats a variable; a leading `-` would read as an option.
            && !self.text.starts_with(['-', '@']);
        is_path.then_some(self.raw)
    }

    /// A pattern that means the same as a .NET regex and as a POSIX extended one.
    fn regex(&self) -> Option<&str> {
        let text = self.text;
        if text.is_empty() || text.starts_with('-') {
            return None;
        }
        // Brackets nest and escape differently in the two dialects.
        if text.contains('[') && (text.contains('\\') || text.matches('[').count() > 1) {
            return None;
        }
        let mut chars = text.chars().peekable();
        while let Some(c) = chars.next() {
            let same = match c {
                'a'..='z' | 'A'..='Z' | '0'..='9' => true,
                '_' | '-' | '.' | '/' | ':' | '=' | '^' => true,
                ' ' | ',' | '<' | '>' | '@' | '|' | '(' | ')' | '[' | ']' => self.is_quoted(),
                // A second quantifier makes the first lazy or possessive.
                '*' | '+' => self.is_quoted() && !matches!(chars.peek(), Some('*' | '+')),
                // Anywhere else `$` can start a variable.
                '$' => chars.peek().is_none(),
                '\\' => matches!(
                    chars.next(),
                    Some('.' | '(' | ')' | '[' | ']' | '{' | '}' | '*' | '+' | '?' | '|')
                ),
                _ => false,
            };
            if !same {
                return None;
            }
        }
        Some(self.raw)
    }

    /// A pattern with no regex syntax in it, for `-SimpleMatch`.
    fn literal(&self) -> Option<&str> {
        self.regex().filter(|_| {
            !self
                .text
                .contains(['.', '^', '$', '*', '+', '|', '(', ')', '[', ']', '\\'])
        })
    }
}

/// Split on whitespace. `None` when a quote opens or closes inside a word.
fn split_words(cmd: &str) -> Option<Vec<Word<'_>>> {
    let mut words = Vec::new();
    let mut rest = cmd.trim_start();
    while let Some(first) = rest.chars().next() {
        let quoted = matches!(first, '"' | '\'');
        let end = if quoted {
            1 + rest[1..].find(first)? + 1
        } else {
            rest.find(char::is_whitespace).unwrap_or(rest.len())
        };
        let (raw, tail) = rest.split_at(end);
        let text = if quoted { &raw[1..end - 1] } else { raw };
        if text.contains(['"', '\'', '`', '\n'])
            || !(tail.is_empty() || tail.starts_with(char::is_whitespace))
        {
            return None;
        }
        words.push(Word { raw, text });
        rest = tail.trim_start();
    }
    Some(words)
}

/// Store a parameter's value, or fail when the parameter was already given.
fn set<T>(slot: &mut Option<T>, value: Option<T>) -> Option<()> {
    if slot.is_some() {
        return None;
    }
    *slot = Some(value?);
    Some(())
}

fn get_child_item(args: &[Word<'_>]) -> Option<Translation> {
    const CMDLET: &str = "Get-ChildItem";
    if let [drive] = args
        && drive.text.eq_ignore_ascii_case("Env:")
    {
        return Some(Translation::new(CMDLET, "env", "rtk env", &[]));
    }

    let mut path = None;
    let mut recurse = false;
    // Windows marks hidden files with an attribute, so a leading dot hides nothing.
    let mut show_dotfiles = cfg!(windows);
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.parameter().as_deref() {
            Some("path" | "literalpath") => set(&mut path, args.next()?.path())?,
            Some("recurse" | "r" | "s") => recurse = true,
            Some("force") => show_dotfiles = true,
            Some(_) => return None,
            // `dir /b` is cmd syntax.
            None if cfg!(windows) && arg.text.starts_with('/') => return None,
            None => set(&mut path, arg.path())?,
        }
    }

    let (posix, rtk_cmd) = if recurse {
        ("tree", "rtk tree")
    } else {
        ("ls", "rtk ls")
    };
    let flags = show_dotfiles.then_some("-a");
    let args: Vec<&str> = flags.into_iter().chain(path).collect();
    Some(Translation::new(CMDLET, posix, rtk_cmd, &args))
}

fn get_content(args: &[Word<'_>]) -> Option<Translation> {
    let mut path = None;
    let mut window = None;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let flag = match arg.parameter().as_deref() {
            Some("path" | "literalpath") => {
                set(&mut path, args.next()?.path())?;
                continue;
            }
            // One string instead of a line per object: the same text either way.
            Some("raw") => continue,
            Some("totalcount" | "head" | "first") => "--head-lines",
            Some("tail" | "last") => "--tail-lines",
            Some(_) => return None,
            None => {
                set(&mut path, arg.path())?;
                continue;
            }
        };
        let count = args.next()?.raw;
        let is_count = count.bytes().all(|b| b.is_ascii_digit());
        set(&mut window, is_count.then_some([flag, count]))?;
    }

    let args: Vec<&str> = std::iter::once(path?)
        .chain(window.into_iter().flatten())
        .collect();
    Some(Translation::new("Get-Content", "cat", "rtk read", &args))
}

fn select_string(args: &[Word<'_>]) -> Option<Translation> {
    let mut pattern = None;
    let mut path = None;
    let mut positional = Vec::new();
    let mut literal = false;
    let mut case_sensitive = false;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.parameter().as_deref() {
            Some("pattern") => set(&mut pattern, Some(args.next()?))?,
            Some("path" | "literalpath") => set(&mut path, Some(args.next()?))?,
            Some("simplematch") => literal = true,
            Some("casesensitive") => case_sensitive = true,
            Some(_) => return None,
            None => positional.push(arg),
        }
    }
    // Positional values fill whichever of the two was not named, pattern first.
    for arg in positional {
        if pattern.is_none() {
            pattern = Some(arg);
        } else {
            set(&mut path, Some(arg))?;
        }
    }

    let pattern = pattern?;
    let pattern = if literal {
        pattern.literal()
    } else {
        pattern.regex()
    }?;
    // The cmdlet ignores case and prints `file:line:text` even for one file.
    let flags = if case_sensitive { "-HnE" } else { "-HniE" };
    let args = [flags, pattern, path?.path()?];
    Some(Translation::new("Select-String", "grep", "rtk grep", &args))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `-a` as this platform needs it to match what the cmdlet lists.
    const ALL: &str = if cfg!(windows) { " -a" } else { "" };

    fn rewritten(cmd: &str) -> Option<String> {
        translate(cmd).map(|t| t.rewritten)
    }

    fn assert_rewrites(cases: &[(&str, &str)]) {
        for (cmd, expected) in cases {
            assert_eq!(rewritten(cmd).as_deref(), Some(*expected), "{cmd}");
        }
    }

    fn assert_untouched(cases: &[&str]) {
        for cmd in cases {
            assert_eq!(rewritten(cmd), None, "{cmd}");
        }
    }

    #[test]
    fn get_child_item_lists_a_directory() {
        for name in ["Get-ChildItem", "get-childitem", "gci", "GCI", "dir"] {
            assert_eq!(rewritten(name), Some(format!("rtk ls{ALL}")));
            for args in ["src", "-Path src", "-LiteralPath src"] {
                assert_eq!(
                    rewritten(&format!("{name} {args}")),
                    Some(format!("rtk ls{ALL} src"))
                );
            }
        }
        assert_rewrites(&[
            ("Get-ChildItem -Force src", "rtk ls -a src"),
            ("gci -Force 'my dir'", "rtk ls -a 'my dir'"),
            (r"gci -Force C:\repo\src", r"rtk ls -a C:\repo\src"),
        ]);
    }

    #[test]
    fn get_child_item_recurses_wherever_the_switch_is() {
        for cmd in [
            "Get-ChildItem -Recurse src",
            "Get-ChildItem src -Recurse",
            "gci -Path src -r",
            "dir src -RECURSE",
        ] {
            assert_eq!(rewritten(cmd), Some(format!("rtk tree{ALL} src")), "{cmd}");
        }
        assert_rewrites(&[("gci -Recurse -Force", "rtk tree -a")]);
    }

    #[test]
    fn get_child_item_reads_only_the_env_drive_as_a_provider() {
        assert_rewrites(&[("Get-ChildItem Env:", "rtk env"), ("dir env:", "rtk env")]);
        assert_untouched(&["gci Env:PATH", r"gci HKLM:\Software", "gci Cert:"]);
    }

    #[test]
    fn get_child_item_leaves_what_it_cannot_express() {
        assert_untouched(&[
            "gci *.rs",
            "gci src *.rs",
            "gci src -Filter *.rs",
            "gci src -Name",
            "gci src,tests",
            "gci $dir",
            "gci ~/src",
            "gci -Path",
            r#"gci "C:\my dir\""#,
            "gci @params",
            "dir -la",
        ]);
        #[cfg(windows)]
        assert_untouched(&["dir /b", "dir /s src"]);
    }

    #[test]
    fn get_content_reads_a_file() {
        assert_rewrites(&[
            ("Get-Content notes.txt", "rtk read notes.txt"),
            ("get-content -Path notes.txt", "rtk read notes.txt"),
            ("gc -Raw 'my notes.txt'", "rtk read 'my notes.txt'"),
            ("gc -Head 5 f.txt", "rtk read f.txt --head-lines 5"),
            ("gc f.txt -TotalCount 5", "rtk read f.txt --head-lines 5"),
            ("gc f.txt -Tail 5", "rtk read f.txt --tail-lines 5"),
        ]);
        assert_untouched(&[
            "gc",
            "gc *.txt",
            "gc a.txt b.txt",
            "gc f.txt -Wait",
            "gc f.txt -Tail",
            "gc f.txt -Tail -1",
            "gc f.txt -Head 1 -Tail 1",
            r"gc $env:TEMP\f.txt",
            "gc -m message",
        ]);
    }

    #[test]
    fn select_string_searches_in_either_order() {
        for cmd in [
            "Select-String foo src",
            "sls foo src",
            "select-string -Pattern foo src",
            "Select-String -Pattern foo -Path src",
            "Select-String -Path src -Pattern foo",
            "Select-String -Path src foo",
            "sls -SimpleMatch foo src",
        ] {
            assert_eq!(
                rewritten(cmd).as_deref(),
                Some("rtk grep -HniE foo src"),
                "{cmd}"
            );
        }
        assert_rewrites(&[
            ("sls foo src -CaseSensitive", "rtk grep -HnE foo src"),
            (r"sls 'a|b\(' f.rs", r"rtk grep -HniE 'a|b\(' f.rs"),
            ("sls 'end$' f.rs", "rtk grep -HniE 'end$' f.rs"),
        ]);
    }

    #[test]
    fn select_string_leaves_patterns_the_dialects_read_differently() {
        assert_untouched(&[
            r"sls '\d+' f.rs",
            r"sls 'a+?' f.rs",
            r"sls '(?i)foo' f.rs",
            r"sls '[a-z-[aeiou]]' f.rs",
            r"sls '[^\]]' f.rs",
            r#"sls "$name" f.rs"#,
            "sls -SimpleMatch 'a.b' f.rs",
            "sls -Pattern '-x' f.rs",
        ]);
    }

    #[test]
    fn select_string_needs_a_path_and_known_parameters() {
        assert_untouched(&[
            "Select-String foo",
            "sls foo *.rs",
            "sls foo a.rs b.rs",
            "sls foo src -Context 2",
            "sls foo src -Quiet",
        ]);
    }

    #[test]
    fn serverless_cli_is_not_select_string() {
        assert_untouched(&["sls deploy", "sls deploy function", "sls plugin list"]);
        assert_rewrites(&[(
            "Select-String deploy ci.yml",
            "rtk grep -HniE deploy ci.yml",
        )]);
    }

    #[test]
    fn other_commands_are_not_cmdlets() {
        assert_untouched(&["", "ls src", "git gc", "Get-ChildItems src", "Get-Location"]);
    }
}
