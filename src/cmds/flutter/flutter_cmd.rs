//! Router for Flutter SDK commands (`flutter test`, `analyze`, `pub get|upgrade|add|remove`,
//! `pub run build_runner build`, `build`).

use crate::cmds::flutter::{
    analyze_filter, build_filter, build_runner_filter, pub_filter, test_filter,
};
use crate::core::arg_tokenizer::{self, Dialect, Flag, Grammar, TokenKind, ValueSpec};
use crate::core::runner;
use anyhow::Result;
use std::ffi::{OsStr, OsString};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlutterCommand {
    Test,
    Analyze,
    Pub,
    BuildRunner,
    Build,
}

impl FlutterCommand {
    /// Inspect only Flutter's global prefix options to locate a supported subcommand
    /// and the index of its final subcommand token (`test`, `analyze`, `get`, `build`).
    ///
    /// Returns `None` for root help/version/verbose flags, `--`, unknown prefix options,
    /// or unsupported subcommands so the caller falls back to `run_passthrough`.
    pub fn parse<T: AsRef<OsStr>>(args: &[T]) -> Option<(Self, usize)> {
        let words: Vec<_> = args
            .iter()
            .map(|arg| arg.as_ref().to_string_lossy())
            .collect();
        let tokens = arg_tokenizer::tokenize_grammar(&words, &FLUTTER_PREFIX_GRAMMAR);

        for (idx, token) in tokens.iter().enumerate() {
            if token.kind == TokenKind::Positional {
                if !token.is_free_positional() {
                    continue;
                }
                return match token.text {
                    "test" => Some((Self::Test, token.source_index)),
                    "analyze" => Some((Self::Analyze, token.source_index)),
                    "build" => Some((Self::Build, token.source_index)),
                    "pub" => {
                        // Match `pub get|upgrade|add|remove` and `pub run build_runner build`;
                        // leave `pub -h`, `pub outdated`, `pub run <other>`, etc. as passthrough.
                        let next = tokens.get(idx + 1)?;
                        if next.kind != TokenKind::Positional || !next.is_free_positional() {
                            return None;
                        }
                        if matches!(next.text, "get" | "upgrade" | "add" | "remove") {
                            Some((Self::Pub, next.source_index))
                        } else if next.text == "run" {
                            let pkg = tokens.get(idx + 2)?;
                            let action = tokens.get(idx + 3)?;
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
                        } else {
                            None
                        }
                    }
                    _ => None,
                };
            }

            match token.flag() {
                Some(
                    &DEVICE_ID
                    | &LOCAL_ENGINE
                    | &LOCAL_ENGINE_SRC_PATH
                    | &LOCAL_ENGINE_HOST
                    | &LOCAL_WEB_SDK
                    | &PACKAGES,
                ) => {
                    let value = token.value(&tokens)?;
                    if token.linked.is_some() && value.starts_with('-') && value != "-" {
                        return None;
                    }
                }
                Some(
                    &COLOR | &NO_COLOR | &ENABLE_ANALYTICS | &DISABLE_ANALYTICS
                    | &SUPPRESS_ANALYTICS | &VERSION_CHECK | &NO_VERSION_CHECK | &MACHINE,
                ) => {}
                // Root actions (`-h`, `--help`, `--version`, `-v`, `--verbose`), `--`,
                // and unknown options fall back to passthrough without guessing arity.
                _ => return None,
            }
        }
        None
    }
}

const DEVICE_ID: Flag = Flag::pair("d", "device-id").takes(ValueSpec::value());
const LOCAL_ENGINE: Flag = Flag::long("local-engine").takes(ValueSpec::value());
const LOCAL_ENGINE_SRC_PATH: Flag = Flag::long("local-engine-src-path").takes(ValueSpec::value());
const LOCAL_ENGINE_HOST: Flag = Flag::long("local-engine-host").takes(ValueSpec::value());
const LOCAL_WEB_SDK: Flag = Flag::long("local-web-sdk").takes(ValueSpec::value());
const PACKAGES: Flag = Flag::long("packages").takes(ValueSpec::value());

const COLOR: Flag = Flag::long("color");
const NO_COLOR: Flag = Flag::long("no-color");
const ENABLE_ANALYTICS: Flag = Flag::long("enable-analytics");
const DISABLE_ANALYTICS: Flag = Flag::long("disable-analytics");
const SUPPRESS_ANALYTICS: Flag = Flag::long("suppress-analytics");
const VERSION_CHECK: Flag = Flag::long("version-check");
const NO_VERSION_CHECK: Flag = Flag::long("no-version-check");
const MACHINE: Flag = Flag::long("machine");

/// Global Flutter flags that may appear before the subcommand.
const FLUTTER_PREFIX_GRAMMAR: Grammar = Grammar::new(
    Dialect::Posix,
    &[&[
        DEVICE_ID,
        LOCAL_ENGINE,
        LOCAL_ENGINE_SRC_PATH,
        LOCAL_ENGINE_HOST,
        LOCAL_WEB_SDK,
        PACKAGES,
        COLOR,
        NO_COLOR,
        ENABLE_ANALYTICS,
        DISABLE_ANALYTICS,
        SUPPRESS_ANALYTICS,
        VERSION_CHECK,
        NO_VERSION_CHECK,
        MACHINE,
    ]],
);

pub fn run(args: &[OsString], verbose: u8) -> Result<i32> {
    let Some((command, index)) = FlutterCommand::parse(args) else {
        return runner::run_passthrough("flutter", args, verbose);
    };
    let subcmd_args: Vec<String> = args[index + 1..]
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();

    match command {
        FlutterCommand::Test => test_filter::run_test(args, &subcmd_args, verbose),
        FlutterCommand::Analyze => analyze_filter::run_analyze(args, &subcmd_args, verbose),
        FlutterCommand::Pub => pub_filter::run_pub("flutter", args, &subcmd_args, verbose),
        FlutterCommand::BuildRunner => {
            build_runner_filter::run_build_runner("flutter", args, &subcmd_args, verbose)
        }
        FlutterCommand::Build => build_filter::run_build(args, &subcmd_args, verbose),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::arg_tokenizer::assert_takes_value_table;

    #[test]
    fn test_prefix_grammar_matches_its_table() {
        assert_takes_value_table(
            &FLUTTER_PREFIX_GRAMMAR,
            &[
                (
                    TokenKind::Long,
                    &[
                        "device-id",
                        "local-engine",
                        "local-engine-src-path",
                        "local-engine-host",
                        "local-web-sdk",
                        "packages",
                    ],
                    Some(ValueSpec::value()),
                ),
                (
                    TokenKind::Long,
                    &[
                        "color",
                        "no-color",
                        "enable-analytics",
                        "disable-analytics",
                        "suppress-analytics",
                        "version-check",
                        "no-version-check",
                        "machine",
                    ],
                    None,
                ),
                (TokenKind::Short, &["d"], Some(ValueSpec::value())),
            ],
        );
    }

    #[test]
    fn test_parse_reads_subcommand_past_global_options() {
        for (args, expected) in [
            (&["test"][..], Some((FlutterCommand::Test, 0))),
            (
                &["test", "test/widget_test.dart"],
                Some((FlutterCommand::Test, 0)),
            ),
            (&["analyze"], Some((FlutterCommand::Analyze, 0))),
            (&["pub", "get"], Some((FlutterCommand::Pub, 1))),
            (&["pub", "upgrade"], Some((FlutterCommand::Pub, 1))),
            (&["pub", "add", "http"], Some((FlutterCommand::Pub, 1))),
            (&["pub", "remove", "http"], Some((FlutterCommand::Pub, 1))),
            (
                &["pub", "run", "build_runner", "build"],
                Some((FlutterCommand::BuildRunner, 3)),
            ),
            (
                &["build", "apk", "--release"],
                Some((FlutterCommand::Build, 0)),
            ),
            (&["-d", "chrome", "test"], Some((FlutterCommand::Test, 2))),
            (
                &["--device-id=linux", "test"],
                Some((FlutterCommand::Test, 1)),
            ),
            (
                &["--suppress-analytics", "--no-version-check", "analyze"],
                Some((FlutterCommand::Analyze, 2)),
            ),
            (
                &["--local-engine", "host_debug", "pub", "get", "--offline"],
                Some((FlutterCommand::Pub, 3)),
            ),
            (
                &["--packages=.dart_tool/package_config.json", "build", "apk"],
                Some((FlutterCommand::Build, 1)),
            ),
        ] {
            assert_eq!(
                FlutterCommand::parse(args),
                expected,
                "unexpected parse result for {:?}",
                args
            );
        }
    }

    #[test]
    fn test_parse_falls_back_on_passthrough_flags_and_unknown_subcommands() {
        for args in [
            &[][..],
            &["-h"],
            &["--help"],
            &["--version"],
            &["-v", "test"],
            &["--verbose", "analyze"],
            &["--", "test"],
            &["--unknown-flag", "test"],
            &["-d", "-v", "test"],
            &["doctor"],
            &["run"],
            &["clean"],
            &["create", "my_app"],
            &["pub"],
            &["pub", "outdated"],
            &["pub", "run", "build_runner", "watch"],
            &["pub", "--help"],
        ] {
            assert_eq!(
                FlutterCommand::parse(args),
                None,
                "expected passthrough (None) for {:?}",
                args
            );
        }
    }
}
