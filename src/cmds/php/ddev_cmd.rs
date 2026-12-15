//! Compact the default Drush extension table through DDEV.

use crate::core::arg_tokenizer::{Dialect, Flag, Grammar, TokenKind, ValueSpec, tokenize_grammar};
use crate::core::guard::never_worse;
use crate::core::tracking::TimedExecution;
use crate::core::utils::{ChildArgExt, exit_code_from_output, resolved_command};
use anyhow::{Context, Result};
use std::borrow::Cow;
use std::io::{self, IsTerminal, Write};
use std::ops::Range;
use std::process::Stdio;

const VALUE: ValueSpec = ValueSpec::value();
// Drush pm:list row-selection options. Format, field and global options fall
// through so that explicit requests for different output reach Drush unchanged.
const ROW_FLAGS: &[Flag] = &[
    Flag::long("type").takes(VALUE),
    Flag::long("status").takes(VALUE),
    Flag::long("package").takes(VALUE),
    Flag::long("filter").takes(VALUE),
    Flag::long("core"),
    Flag::long("no-core"),
];
const GRAMMAR: Grammar = Grammar::new(Dialect::Posix, &[ROW_FLAGS]);

pub fn should_filter(argv: &[String]) -> bool {
    let [ddev, drush, command, options @ ..] = argv else {
        return false;
    };
    if ddev != "ddev"
        || drush != "drush"
        || !matches!(command.as_str(), "pml" | "pm:list" | "pm-list")
    {
        return false;
    }

    // DDEV allocates a container TTY when both of these handles are terminals.
    // Piping stdout would turn that mode off.
    if io::stdin().is_terminal() && io::stdout().is_terminal() {
        return false;
    }

    let tokens = tokenize_grammar(options, &GRAMMAR);
    tokens.iter().all(|token| match token.kind {
        TokenKind::Long => {
            token.flag().is_some()
                && (token.value_spec().is_none() || token.value(&tokens).is_some())
        }
        TokenKind::Positional => token.linked.is_some(),
        TokenKind::Short | TokenKind::DashDash => false,
    })
}

pub fn run(args: &[String], label: &str, timer: TimedExecution) -> Result<i32> {
    let result = resolved_command("ddev")
        .child_args(args)
        .stdin(Stdio::inherit())
        .stderr(Stdio::inherit())
        .output();
    let output = match result {
        Ok(output) => output,
        Err(error) => {
            eprintln!("[rtk: {error}]");
            return Ok(127);
        }
    };
    let code = exit_code_from_output(&output, label);
    let raw = String::from_utf8_lossy(&output.stdout);
    let compact = match &raw {
        Cow::Borrowed(raw) if output.status.success() => compact_table(raw),
        _ => None,
    };
    let shown = match compact.as_deref() {
        Some(compact) => never_worse(&raw, compact).as_bytes(),
        None => &output.stdout,
    };
    io::stdout()
        .write_all(shown)
        .context("Failed to write ddev stdout")?;
    let shown = String::from_utf8_lossy(shown);
    timer.track(label, &format!("rtk {label}"), &raw, &shown);
    Ok(code)
}

fn compact_table(raw: &str) -> Option<String> {
    let mut lines = raw.lines();
    let rule = lines.next()?.trim_end_matches(' ');
    let columns = table_columns(rule)?;
    let header = table_row(lines.next()?, &columns)?;
    if header != ["Package", "Name", "Status", "Version"]
        || lines.next()?.trim_end_matches(' ') != rule
        || lines.next_back()?.trim_end_matches(' ') != rule
    {
        return None;
    }

    let mut output = String::new();
    write_row(&mut output, &columns, header);
    for line in lines {
        let row = table_row(line, &columns)?;
        // A wrapped row may have an empty status or only part of the name.
        if !matches!(row[2], "Enabled" | "Disabled")
            || !row[1].ends_with(')')
            || !row[1].contains(" (")
        {
            return None;
        }
        write_row(&mut output, &columns, row);
    }
    Some(output)
}

fn table_columns(rule: &str) -> Option<[Range<usize>; 4]> {
    let groups = rule.trim_start_matches(' ');
    let mut start = rule.len() - groups.len();
    let groups: [&str; 4] = groups.split(' ').collect::<Vec<_>>().try_into().ok()?;
    if groups
        .iter()
        .any(|group| group.is_empty() || !group.bytes().all(|b| b == b'-'))
    {
        return None;
    }
    Some(groups.map(|group| {
        let end = start + group.len();
        let column = start..end;
        start = end + 1;
        column
    }))
}

fn table_row<'a>(line: &'a str, columns: &[Range<usize>; 4]) -> Option<[&'a str; 4]> {
    let line = line.trim_end_matches(' ');
    // Symfony draws its rulers in display columns. These are byte offsets only
    // for printable ASCII, so decline rows we cannot slice reliably.
    if line.len() > columns[3].end
        || !line.bytes().all(|b| (b' '..=b'~').contains(&b))
        || !line[..columns[0].start.min(line.len())]
            .bytes()
            .all(|b| b == b' ')
        || columns[..3]
            .iter()
            .any(|col| line.as_bytes().get(col.end).is_some_and(|&b| b != b' '))
    {
        return None;
    }
    Some(std::array::from_fn(|index| {
        let col = &columns[index];
        line[col.start.min(line.len())..col.end.min(line.len())].trim_matches(' ')
    }))
}

fn write_row(output: &mut String, columns: &[Range<usize>; 4], cells: [&str; 4]) {
    let mut cursor = 0;
    for (column, cell) in columns.iter().zip(cells) {
        if cell.is_empty() {
            continue;
        }
        let start = column.start + 1;
        // Use standard 8-column tab stops for inter-cell padding. Never touch
        // spaces inside a cell, and keep the columns at their original offsets.
        while cursor + 1 < start {
            let next_stop = (cursor / 8 + 1) * 8;
            if next_stop > start {
                break;
            }
            output.push('\t');
            cursor = next_stop;
        }
        output.extend(std::iter::repeat_n(' ', start - cursor));
        output.push_str(cell);
        cursor = start + cell.len();
    }
    output.push('\n');
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::arg_tokenizer::assert_takes_value_table;

    #[test]
    fn row_selection_flag_grammar() {
        assert_takes_value_table(
            &GRAMMAR,
            &[
                (
                    TokenKind::Long,
                    &["type", "status", "package", "filter"],
                    Some(ValueSpec::value()),
                ),
                (TokenKind::Long, &["core", "no-core"], None),
            ],
        );
    }
}
