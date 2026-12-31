//! Router for Dart SDK commands (`dart test`, `analyze`, `pub get|upgrade|add|remove`,
//! `run build_runner build`).

use crate::cmds::flutter::{analyze_filter, build_runner_filter, pub_filter, test_filter};
use crate::core::arg_tokenizer::{self, Dialect, Flag, Grammar, TokenKind, ValueSpec};
use crate::core::runner;
use anyhow::Result;
use std::ffi::{OsStr, OsString};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DartCommand {
    Test,
    Analyze,
    Pub,
    BuildRunner,
}

impl DartCommand {
    /// Inspect only Dart's global prefix options to locate a supported subcommand
    /// and the index of its final subcommand token (`test`, `analyze`, `get`/`upgrade`/`add`/`remove`,
    /// or `build` after `run build_runner`).
    ///
    /// Returns `None` for root help/version/verbose flags, `--`, unknown prefix options,
    /// or unsupported subcommands so the caller falls back to `run_passthrough`.
    pub fn parse<T: AsRef<OsStr>>(args: &[T]) -> Option<(Self, usize)> {
        let words: Vec<_> = args
            .iter()
            .map(|arg| arg.as_ref().to_string_lossy())
            .collect();
        let tokens = arg_tokenizer::tokenize_grammar(&words, &DART_PREFIX_GRAMMAR);

        for (idx, token) in tokens.iter().enumerate() {
            if token.kind == TokenKind::Positional {
                if !token.is_free_positional() {
                    continue;
                }
                return match token.text {
                    "test" => Some((Self::Test, token.source_index)),
                    "analyze" => Some((Self::Analyze, token.source_index)),
                    "pub" => {
                        let next = tokens.get(idx + 1)?;
                        if next.kind == TokenKind::Positional
                            && next.is_free_positional()
                            && matches!(next.text, "get" | "upgrade" | "add" | "remove")
                        {
                            Some((Self::Pub, next.source_index))
                        } else {
                            None
                        }
                    }
                    "run" => {
                        let pkg = tokens.get(idx + 1)?;
                        let action = tokens.get(idx + 2)?;
                        if pkg.kind == TokenKind::Positional
                            && pkg.is_free_positional()
                            && pkg.text == "build_runner"
                            && action.kind == TokenKind::Positional
                            && action.is_free_positional()
                            && action.text == "build"
                        {
                            Some((Self::BuildRunner, action.source_index))
                        } else {
                            None
                        }
                    }
                    _ => None,
                };
            }

            match token.flag() {
                Some(&PACKAGES | &DEFINE) => {
                    let value = token.value(&tokens)?;
                    if token.linked.is_some() && value.starts_with('-') && value != "-" {
                        return None;
                    }
                }
                Some(&ENABLE_ANALYTICS | &DISABLE_ANALYTICS | &SUPPRESS_ANALYTICS) => {}
                // Root actions (`-h`, `--help`, `--version`, `-v`, `--verbose`), `--`,
                // and unknown options fall back to passthrough without guessing arity.
                _ => return None,
            }
        }
        None
    }
}

const PACKAGES: Flag = Flag::long("packages").takes(ValueSpec::value());
const DEFINE: Flag = Flag::pair("D", "define").takes(ValueSpec::value());
const ENABLE_ANALYTICS: Flag = Flag::long("enable-analytics");
const DISABLE_ANALYTICS: Flag = Flag::long("disable-analytics");
const SUPPRESS_ANALYTICS: Flag = Flag::long("suppress-analytics");

const DART_PREFIX_GRAMMAR: Grammar = Grammar::new(
    Dialect::Posix,
    &[&[
        PACKAGES,
        DEFINE,
        ENABLE_ANALYTICS,
        DISABLE_ANALYTICS,
        SUPPRESS_ANALYTICS,
    ]],
);

pub fn run(args: &[OsString], verbose: u8) -> Result<i32> {
    let Some((command, index)) = DartCommand::parse(args) else {
        return runner::run_passthrough("dart", args, verbose);
    };
    let subcmd_args: Vec<String> = args[index + 1..]
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();

    match command {
        DartCommand::Test => test_filter::run_test_for("dart", args, &subcmd_args, verbose),
        DartCommand::Analyze => {
            analyze_filter::run_analyze_for("dart", args, &subcmd_args, verbose)
        }
        DartCommand::Pub => pub_filter::run_pub("dart", args, &subcmd_args, verbose),
        DartCommand::BuildRunner => {
            build_runner_filter::run_build_runner("dart", args, &subcmd_args, verbose)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::arg_tokenizer::assert_takes_value_table;

    #[test]
    fn test_dart_prefix_grammar_matches_its_table() {
        assert_takes_value_table(
            &DART_PREFIX_GRAMMAR,
            &[
                (TokenKind::Short, &["D"], Some(ValueSpec::value())),
                (
                    TokenKind::Long,
                    &["packages", "define"],
                    Some(ValueSpec::value()),
                ),
                (
                    TokenKind::Long,
                    &[
                        "enable-analytics",
                        "disable-analytics",
                        "suppress-analytics",
                    ],
                    None,
                ),
            ],
        );
    }

    #[test]
    fn test_dart_parse_supported_subcommands() {
        for (args, expected) in [
            (&["test"][..], Some((DartCommand::Test, 0))),
            (
                &["test", "test/unit_test.dart"],
                Some((DartCommand::Test, 0)),
            ),
            (&["analyze"], Some((DartCommand::Analyze, 0))),
            (
                &["--suppress-analytics", "analyze"],
                Some((DartCommand::Analyze, 1)),
            ),
            (&["pub", "get"], Some((DartCommand::Pub, 1))),
            (
                &["pub", "upgrade", "--major-versions"],
                Some((DartCommand::Pub, 1)),
            ),
            (&["pub", "add", "http"], Some((DartCommand::Pub, 1))),
            (&["pub", "remove", "http"], Some((DartCommand::Pub, 1))),
            (
                &["run", "build_runner", "build"],
                Some((DartCommand::BuildRunner, 2)),
            ),
            (
                &[
                    "run",
                    "build_runner",
                    "build",
                    "--delete-conflicting-outputs",
                ],
                Some((DartCommand::BuildRunner, 2)),
            ),
        ] {
            assert_eq!(
                DartCommand::parse(args),
                expected,
                "unexpected parse result for {:?}",
                args
            );
        }
    }

    #[test]
    fn test_dart_parse_falls_back_on_unsupported_and_passthrough() {
        for args in [
            &[][..],
            &["-h"],
            &["--help"],
            &["--version"],
            &["-v", "test"],
            &["--", "test"],
            &["--unknown-flag", "test"],
            &["format", "."],
            &["fix", "--apply"],
            &["compile", "exe", "bin/main.dart"],
            &["pub", "outdated"],
            &["pub", "--help"],
            &["run", "bin/server.dart"],
            &["run", "build_runner", "watch"],
        ] {
            assert_eq!(
                DartCommand::parse(args),
                None,
                "expected passthrough (None) for {:?}",
                args
            );
        }
    }
}
