use super::registry::split_command_chain;
use regex::Regex;
use std::sync::LazyLock;

static HEADER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"^[ \t]*[\w./:-]+(?:[ \t]+[\w./:-]+)*[ \t]*(?:\d+)?<<(-?)[ \t]*(?:'(\w+)'|"(\w+)"|(\w+))[ \t]*$"#).unwrap()
});

fn heredoc(cmd: &str) -> Option<(&str, &str)> {
    let (header, body) = cmd.split_once('\n')?;
    let captures = HEADER.captures(header.trim_end_matches('\r'))?;
    let delimiter = captures.iter().skip(2).flatten().next()?.as_str();
    let strip_tabs = &captures[1] == "-";
    let mut rest = body;
    for line in body.split_inclusive('\n') {
        rest = &rest[line.len()..];
        let text = line.trim_end_matches(['\r', '\n']);
        let text = if strip_tabs {
            text.trim_start_matches('\t')
        } else {
            text
        };
        if text == delimiter {
            return Some((header.trim(), rest));
        }
    }
    None
}

pub(super) fn history_parts(mut cmd: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    while let Some((header, rest)) = heredoc(cmd) {
        parts.push(header);
        cmd = rest;
    }
    parts.extend(split_command_chain(cmd));
    parts
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn count_commands_after_heredoc_but_never_its_contents() {
        let line = "cat <<'END'\nnot_a_command && git diff\nEND\ngit status && cargo test";
        assert_eq!(
            history_parts(line),
            ["cat <<'END'", "git status", "cargo test"]
        );
    }

    #[test]
    fn handle_tabs_and_file_descriptors() {
        assert_eq!(
            history_parts("cat 3<<-EOF\n\tgit diff\n\tEOF\nls"),
            ["cat 3<<-EOF", "ls"]
        );
    }

    #[test]
    fn repeated_documents_and_crlf() {
        let input = "cat <<A\r\n A\r\nA\r\ncat <<\"B\"\r\nB\r\ngit status";
        assert_eq!(
            history_parts(input),
            ["cat <<A", "cat <<\"B\"", "git status"]
        );
        assert_eq!(history_parts("cat <<A\nA"), ["cat <<A"]);
    }

    #[test]
    fn keep_ambiguous_input_intact() {
        for cmd in [
            "cat <<X\n X\ngit diff",
            "cat <<X\n\tX\nls",
            "cat <<A <<B\nA\nls\nB",
            "cat <<-X\n X\nls",
        ] {
            assert_eq!(history_parts(cmd), [cmd]);
        }
        assert_eq!(
            history_parts("git status && git diff"),
            ["git status", "git diff"]
        );
    }
}
