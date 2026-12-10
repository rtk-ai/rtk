//! Command-line encoding for an explicitly requested cmd.exe child (#4333).
//!
//! cmd reads everything after /C or /K as shell source, not MSVCRT argv.
//! Preserve the source's quotes instead of escaping them with backslashes.
//! This is not an escaping API for untrusted data: the caller chose a shell,
//! so operators and expansions retain their meaning. Batch shims stay on
//! std's separate, batch-aware encoder.

const QUOTE: u16 = b'"' as u16;
const SPACE: u16 = b' ' as u16;
const BACKSLASH: u16 = b'\\' as u16;

fn starts_switch(arg: &[u16], letter: u8) -> bool {
    arg.len() >= 2
        && arg[0] == u16::from(b'/')
        && (arg[1] == u16::from(letter) || arg[1] == u16::from(letter.to_ascii_lowercase()))
}

/// Keep caller-written quotes. For quotes we add to a split command fragment,
/// double only the terminal backslash run so the native program cmd launches
/// sees a closing quote rather than consuming the next argument.
fn push_argument(out: &mut Vec<u16>, arg: &[u16], split_fragment: bool) {
    let whitespace = arg.iter().any(|&unit| {
        unit == SPACE
            || unit == u16::from(b'\t')
            || unit == u16::from(b'\r')
            || unit == u16::from(b'\n')
    });
    let wrap = !arg.contains(&QUOTE) && (arg.is_empty() || whitespace);
    if wrap {
        out.push(QUOTE);
    }
    out.extend_from_slice(arg);
    if wrap {
        if split_fragment {
            let trailing = arg.iter().rev().take_while(|&&u| u == BACKSLASH).count();
            out.extend(std::iter::repeat_n(BACKSLASH, trailing));
        }
        out.push(QUOTE);
    }
}

fn push_word(out: &mut Vec<u16>, arg: &[u16]) {
    if !out.is_empty() {
        out.push(SPACE);
    }
    push_argument(out, arg, false);
}

/// Pure UTF-16 formatting. This mirrors cmd rather than getopt: /C and /K
/// (also /Cscript) consume the rest, even tokens resembling more switches.
pub(super) fn command_line(args: &[Vec<u16>]) -> Option<Vec<u16>> {
    let index = args
        .iter()
        .position(|arg| starts_switch(arg, b'C') || starts_switch(arg, b'K'))?;
    let mut out = Vec::new();

    for arg in &args[..index] {
        push_word(&mut out, arg);
    }
    let attached = &args[index][2..];
    let tail = &args[index + 1..];
    let has_s = args[..index]
        .iter()
        .any(|arg| arg.len() == 2 && starts_switch(arg, b'S'));

    // Preserve cmd's legacy executable-name heuristic when a single payload
    // has no embedded quotes. For example, /C "C:\Program Files\tool.exe"
    // must not become /S /C "C:\Program Files\tool.exe": /S would strip the
    // only quotes protecting the executable. No CRT escaping is needed here.
    if !has_s && attached.is_empty() && tail.len() == 1 && !tail[0].contains(&QUOTE) {
        push_word(&mut out, &args[index][..2]);
        push_word(&mut out, &tail[0]);
        return Some(out);
    }

    if !has_s {
        push_word(&mut out, &[u16::from(b'/'), u16::from(b'S')]);
    }
    push_word(&mut out, &args[index][..2]);
    out.push(SPACE);
    let mut script = Vec::new();

    // /S strips exactly this outer pair. A whole script is verbatim; when
    // provided as words, preserve spaces in each word without CRT escaping.
    if attached.is_empty() && tail.len() == 1 {
        script.extend_from_slice(&tail[0]);
    } else {
        script.extend_from_slice(attached);
        let mut needs_space = !attached.is_empty();
        for fragment in tail {
            if needs_space {
                script.push(SPACE);
            }
            push_argument(&mut script, fragment, true);
            needs_space = true;
        }
    }
    out.extend(wrap_script(script));
    Some(out)
}

/// Enclose source for cmd's /S mode. Both direct commands and shell mode
/// use this writer; /S strips exactly this outer pair.
fn wrap_script(script: impl IntoIterator<Item = u16>) -> Vec<u16> {
    std::iter::once(QUOTE)
        .chain(script)
        .chain(std::iter::once(QUOTE))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encoded(args: &[&str]) -> String {
        let args: Vec<Vec<u16>> = args
            .iter()
            .map(|arg| arg.encode_utf16().collect())
            .collect();
        String::from_utf16(&command_line(&args).expect("script switch"))
            .expect("valid UTF-16 fixture")
    }

    #[test]
    fn quoted_echo_is_shell_source_not_a_crt_argument() {
        assert_eq!(encoded(&["/c", r#"echo "a b""#]), r#"/S /c "echo "a b"""#);
    }

    #[test]
    fn preserves_if_exist_and_a_quoted_executable_path() {
        let script = concat!(
            r#"if exist "C:\Program Files\Git\bin\git.exe" "#,
            "(echo FOUND) else (echo MISSING)"
        );
        assert_eq!(encoded(&["/C", script]), format!("/S /C \"{script}\""));
        let program = r#""C:\path with spaces\rtk.exe" --version"#;
        assert_eq!(encoded(&["/C", program]), format!("/S /C \"{program}\""));
    }

    #[test]
    fn joins_words_once_without_reparsing_payload_switches() {
        assert_eq!(
            encoded(&["/D", "/C", "echo", r#""a b""#, "&", "echo", "/K", "/S"]),
            r#"/D /S /C "echo "a b" & echo /K /S""#
        );
    }

    #[test]
    fn split_arguments_keep_spaces_empty_values_and_trailing_backslashes() {
        assert_eq!(
            encoded(&[
                "/C",
                r"C:\Program Files\tool.exe",
                "a b",
                "",
                r"C:\dir space\"
            ]),
            r#"/S /C ""C:\Program Files\tool.exe" "a b" "" "C:\dir space\\"""#
        );
    }

    #[test]
    fn unquoted_single_payload_keeps_cmds_executable_heuristic() {
        assert_eq!(encoded(&["/C", "echo a b"]), r#"/C "echo a b""#);
        assert_eq!(
            encoded(&["/C", r"C:\Program Files\tool.exe"]),
            r#"/C "C:\Program Files\tool.exe""#
        );
    }

    #[test]
    fn keeps_options_existing_s_and_k_mode() {
        assert_eq!(
            encoded(&["/d", "/s", "/v:on", "/k", r#"echo "!value!" & exit 7"#]),
            r#"/d /s /v:on /k "echo "!value!" & exit 7""#
        );
    }

    #[test]
    fn accepts_an_attached_command_string() {
        assert_eq!(encoded(&[r#"/cecho "a b""#]), r#"/S /c "echo "a b"""#);
        assert_eq!(
            encoded(&["/Kecho", "one", "&", "exit", "7"]),
            r#"/S /K "echo one & exit 7""#
        );
    }

    #[test]
    fn keeps_shell_metacharacters_and_backslashes_verbatim() {
        let script = r#"echo "x > stray" & echo C:\temp\ & echo %PATH% ^& !value!"#;
        assert_eq!(encoded(&["/C", script]), format!("/S /C \"{script}\""));
    }

    #[test]
    fn no_script_switch_leaves_arguments_to_std() {
        assert_eq!(command_line(&[]), None);
        assert_eq!(command_line(&["/?".encode_utf16().collect()]), None);
    }

    #[test]
    fn empty_scripts_are_preserved() {
        assert_eq!(encoded(&["/C"]), r#"/S /C """#);
        assert_eq!(encoded(&["/C", ""]), r#"/C """#);
    }

    #[test]
    fn preserves_unpaired_utf16_surrogates() {
        let args = vec![
            vec![u16::from(b'/'), u16::from(b'C')],
            vec![QUOTE, 0xD800, QUOTE],
        ];
        let mut expected: Vec<u16> = "/S /C \"".encode_utf16().collect();
        expected.extend_from_slice(&[QUOTE, 0xD800, QUOTE, QUOTE]);
        assert_eq!(command_line(&args), Some(expected));
    }

    #[test]
    fn attached_command_keeps_its_verb_with_one_split_word() {
        assert_eq!(encoded(&["/D", "/cecho", "hi"]), r#"/D /S /c "echo hi""#);
    }

    #[test]
    fn each_non_space_separator_groups_a_split_fragment() {
        for word in ["a\tb", "a\rb", "a\nb"] {
            assert_eq!(
                encoded(&["/C", "echo", word]),
                format!("/S /C \"echo \"{word}\"\"")
            );
        }
    }

    #[test]
    fn doubling_only_applies_to_wrapped_split_fragments() {
        assert_eq!(
            encoded(&["/C", "tool", r"C:\dst\", "next"]),
            r#"/S /C "tool C:\dst\ next""#
        );
        assert_eq!(encoded(&["/C", r"echo a b\"]), r#"/C "echo a b\""#);
    }
}
