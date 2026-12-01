//! Path display for basedpyright's grouped text diagnostics.

use regex::Regex;
use std::path::{Component, MAIN_SEPARATOR, Path};
use std::sync::LazyLock;

static LOCATION_SUFFIX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^:(?:[0-9]+:[0-9]+ -)? (?:error|warning|information): ")
        .expect("valid basedpyright diagnostic pattern")
});
static SUMMARY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^([0-9]+) errors?, ([0-9]+) warnings?, ([0-9]+) (?:notes?|informations?)$")
        .expect("valid basedpyright summary pattern")
});

pub(crate) fn relativize_diagnostic_paths(lines: &mut [String], cwd: &Path) {
    if cwd.parent().is_none() {
        return;
    }

    for report in lines.split_inclusive_mut(|line| SUMMARY.is_match(line)) {
        let [diagnostics @ .., summary] = report else {
            continue;
        };
        let Some(expected) = diagnostic_total(summary).filter(|&total| total > 0) else {
            continue;
        };

        // A message continuation can look exactly like a diagnostic location.
        // Check the summary before changing lines in a complete report.
        let found = diagnostics
            .chunk_by(|_, next| next.starts_with("  "))
            .try_fold(0, |total, group| {
                count_locations(group).map(|count| total + count)
            });
        if found == Some(expected) {
            shorten_report_paths(diagnostics, cwd);
        }
    }
}

fn diagnostic_total(summary: &str) -> Option<usize> {
    SUMMARY
        .captures(summary)?
        .iter()
        .skip(1)
        .try_fold(0usize, |total, count| {
            total.checked_add(count?.as_str().parse().ok()?)
        })
}

fn count_locations(group: &[String]) -> Option<usize> {
    let (heading, lines) = group.split_first()?;
    if !Path::new(heading).is_absolute() {
        return Some(0);
    }

    // An apparent file heading with no matching location can be the first
    // line of a path containing a newline. Treat the whole report as ambiguous.
    let (first, rest) = lines.split_first()?;
    let (file, cell) = diagnostic_file(heading, first)?;
    Some(
        1 + rest
            .iter()
            .filter(|line| location_suffix(line, file, cell).is_some())
            .count(),
    )
}

fn shorten_report_paths(lines: &mut [String], cwd: &Path) {
    for group in lines.chunk_by_mut(|_, next| next.starts_with("  ")) {
        let [heading, first, rest @ ..] = group else {
            continue;
        };
        let Some((file, cell)) = diagnostic_file(heading, first) else {
            continue;
        };
        let path = Path::new(file);
        let Ok(relative) = path.strip_prefix(cwd) else {
            continue;
        };
        if relative.as_os_str().is_empty()
            || relative
                .components()
                .any(|part| part == Component::ParentDir)
        {
            continue;
        }

        let relative = format!(".{MAIN_SEPARATOR}{}", relative.display());
        for line in std::iter::once(first).chain(rest) {
            if let Some(suffix) = location_suffix(line, file, cell) {
                *line = format!("  {relative}{suffix}");
            }
        }
        *heading = if let Some(cell) = cell {
            format!("{relative} - cell {cell}")
        } else {
            relative
        };
    }
}

fn diagnostic_file<'a>(heading: &'a str, first: &str) -> Option<(&'a str, Option<&'a str>)> {
    if location_suffix(first, heading, None).is_some() {
        return Some((heading, None));
    }

    let (path, cell) = heading.rsplit_once(" - cell ")?;
    if cell.is_empty() || !cell.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    location_suffix(first, path, Some(cell)).map(|_| (path, Some(cell)))
}

fn location_suffix<'a>(line: &'a str, file: &str, cell: Option<&str>) -> Option<&'a str> {
    let suffix = line.strip_prefix("  ")?.strip_prefix(file)?;
    let location = if let Some(cell) = cell {
        suffix.strip_prefix(':')?.strip_prefix(cell)?
    } else {
        suffix
    };
    LOCATION_SUFFIX.is_match(location).then_some(suffix)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::toml_filter::{
        Lossiness, apply_filter_with_line_transform, find_matching_filter,
    };

    #[test]
    fn basedpyright_heading_and_recovered_location_agree_across_the_line_cap() {
        let cwd = Path::new(if cfg!(windows) {
            r"C:\project"
        } else {
            "/project"
        });
        let file = cwd.join("sample.py");
        let file = file.display();
        let prefix = "ordinary output\n".repeat(49);
        let raw = format!(
            "{prefix}{file}\n  {file}:1:14 - warning: Type mismatch\n0 errors, 1 warning, 0 notes\n"
        );
        let filter = find_matching_filter("basedpyright").expect("find built-in filter");

        let (shown, loss) = apply_filter_with_line_transform(filter, &raw, |lines| {
            relativize_diagnostic_paths(lines, cwd);
        });

        let relative = format!(".{MAIN_SEPARATOR}sample.py");
        assert_eq!(
            shown,
            format!("{prefix}{relative}\n... (2 lines truncated)")
        );
        assert_eq!(
            loss,
            Lossiness::Tail {
                tee_payload: format!(
                    "{prefix}{relative}\n  {relative}:1:14 - warning: Type mismatch\n0 errors, 1 warning, 0 notes"
                ),
                tail_offset: 51,
            }
        );
    }
}
