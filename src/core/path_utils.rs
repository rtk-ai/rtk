//! Paths as other programs write them: `/` on Unix, `\`, drive letters and UNC
//! prefixes on Windows. These read text, so they apply on every platform.

/// `path` from the first of `roots` it goes through, with `/` separators:
/// `/home/u/app/src/main.rs` and `C:\app\src\main.rs` both give `src/main.rs`.
pub fn from_root(path: &str, roots: &[&str]) -> Option<String> {
    let path = path.replace('\\', "/");
    roots.iter().find_map(|root| {
        let start = path.rfind(&format!("/{root}/"))? + 1;
        Some(path[start..].to_string())
    })
}

/// [`from_root`], or the file name for a path that goes through none of `roots`.
pub fn from_root_or_file_name(path: &str, roots: &[&str]) -> String {
    from_root(path, roots).unwrap_or_else(|| file_name(path).to_string())
}

fn file_name(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

/// Drop the middle directories of a path longer than `max_len`. `\` separates
/// directories on Windows only: elsewhere it can be part of a file name. A
/// Windows `\\server\share` stays whole, or the path would read as a local one.
pub fn shorten(path: &str, max_len: usize) -> String {
    if path.len() <= max_len {
        return path.to_string();
    }
    let (share, rest) = path.split_at(share_len(path));
    let parts: Vec<&str> = rest.split(std::path::is_separator).collect();
    match parts.as_slice() {
        [first, _, .., parent, name] => format!("{share}{first}/.../{parent}/{name}"),
        _ => path.to_string(),
    }
}

/// Length of the `\\server\share` (or `\\?\C:`) a Windows path starts with.
fn share_len(path: &str) -> usize {
    if !cfg!(windows) || !path.starts_with(r"\\") {
        return 0;
    }
    path.match_indices(std::path::is_separator)
        .nth(3)
        .map_or(path.len(), |(end, _)| end)
}

/// Reduce the program a command starts with to its file name:
/// `/usr/bin/grep -rn foo` → `grep -rn foo` (#485),
/// `"C:\Program Files\Git\bin\git.exe" status` → `git.exe status`.
pub fn strip_absolute_path(cmd: &str) -> String {
    let (program, rest) = split_program(cmd);
    let name = if is_windows_path(program) {
        file_name(program)
    } else {
        program.rsplit('/').next().unwrap_or(program)
    };
    if name.is_empty() || name.len() == program.len() {
        return cmd.to_string();
    }
    format!("{name}{rest}")
}

/// Drop the Windows extension of the program a command starts with:
/// `git.exe status` → `git status`.
pub fn strip_windows_extension(cmd: &str) -> String {
    let (program, rest) = cmd.split_at(cmd.find(' ').unwrap_or(cmd.len()));
    match windows_stem(program) {
        Some(stem) if !stem.is_empty() => format!("{stem}{rest}"),
        _ => cmd.to_string(),
    }
}

/// Whether a command names its program in a way no rewrite rule reads: quoted,
/// with a Windows extension, or by a Windows path.
pub fn has_unusual_program(cmd: &str) -> bool {
    let (program, _) = split_program(cmd);
    cmd.starts_with(['"', '\'']) || is_windows_path(program) || windows_stem(program).is_some()
}

fn windows_stem(program: &str) -> Option<&str> {
    let (stem, extension) = program.rsplit_once('.')?;
    ["exe", "cmd", "bat"]
        .iter()
        .any(|known| extension.eq_ignore_ascii_case(known))
        .then_some(stem)
}

/// Whether `word` starts with a drive letter (`C:\`, `C:/`) or is a UNC path.
fn is_windows_path(word: &str) -> bool {
    word.starts_with(r"\\")
        || matches!(word.as_bytes(), [drive, b':', b'\\' | b'/', ..] if drive.is_ascii_alphabetic())
}

/// The program of a command, without its quotes, and the rest of the command,
/// which keeps its leading space.
fn split_program(cmd: &str) -> (&str, &str) {
    for quote in ['"', '\''] {
        if let Some((program, rest)) = cmd.strip_prefix(quote).and_then(|c| c.split_once(quote))
            && (rest.is_empty() || rest.starts_with(' '))
            && program.contains(['/', '\\'])
        {
            return (program, rest);
        }
    }
    let first_word = cmd.find(' ').unwrap_or(cmd.len());
    if !is_windows_path(&cmd[..first_word]) {
        return cmd.split_at(first_word);
    }
    // `C:\Program Files\Git\bin\git.exe status`, as some logs record it: the
    // path runs up to its extension, unless another argument starts before. Under
    // any other directory a space ends the program: in `C:\tools\jq . src\a.cmd`
    // the extension belongs to an argument.
    let start = cmd[..first_word].to_ascii_lowercase();
    if !start.ends_with(r":\program") && !start.ends_with(":/program") {
        return cmd.split_at(first_word);
    }
    let mut end = 0;
    for word in cmd.split(' ') {
        if end > 0 && (word.starts_with(['-', '"', '\'']) || is_windows_path(word)) {
            break;
        }
        end += word.len();
        if windows_stem(word).is_some() {
            return cmd.split_at(end);
        }
        end += 1;
    }
    cmd.split_at(first_word)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_starts_at_the_first_root_it_goes_through() {
        let roots = ["src", "lib"];
        for (path, expected) in [
            ("/home/user/project/src/main.rs", "src/main.rs"),
            (r"C:\Users\foo\project\src\main.rs", "src/main.rs"),
            (r"C:\Users\foo\project\lib\utils.py", "lib/utils.py"),
            ("/a/lib/src/b/lib/c.py", "src/b/lib/c.py"),
            ("/home/user/other/file.py", "file.py"),
            (r"C:\other\file.py", "file.py"),
            ("file.py", "file.py"),
        ] {
            assert_eq!(from_root_or_file_name(path, &roots), expected, "{path}");
        }
        assert_eq!(from_root("/home/user/other/file.py", &roots), None);
    }

    #[test]
    fn a_long_path_keeps_its_ends() {
        let long = "/Users/someone/dev/project/src/components/forms/Button.tsx";
        assert_eq!(shorten(long, 50), "/.../forms/Button.tsx");
        assert_eq!(shorten("src/main.rs", 50), "src/main.rs");
        let windows = r"C:\Users\someone\dev\project\src\components\forms\Button.tsx";
        let expected = if cfg!(windows) {
            "C:/.../forms/Button.tsx"
        } else {
            windows
        };
        assert_eq!(shorten(windows, 50), expected);
        let share = r"\\server\share\dev\project\src\components\forms\Button.tsx";
        let expected = if cfg!(windows) {
            r"\\server\share/.../forms/Button.tsx"
        } else {
            share
        };
        assert_eq!(shorten(share, 50), expected);
    }

    #[test]
    fn a_program_is_reduced_to_its_file_name() {
        for (cmd, expected) in [
            ("/usr/bin/grep -rn foo", "grep -rn foo"),
            ("/usr/local/bin/git", "git"),
            ("grep -rn /tmp/foo", "grep -rn /tmp/foo"),
            ("/tmp/", "/tmp/"),
            (r"C:\Windows\System32\cmd.exe /c dir", "cmd.exe /c dir"),
            (r"C:\tools\jq . a.json", "jq . a.json"),
            (r"\\server\share\git.exe status", "git.exe status"),
            (
                r#""C:\Program Files\Git\bin\git.exe" status"#,
                "git.exe status",
            ),
            (
                r#""/c/Program Files/Git/bin/git.exe" status"#,
                "git.exe status",
            ),
            (r"C:\Program Files\Git\bin\git.exe status", "git.exe status"),
            // The `.exe` belongs to an argument, not to the program.
            ("/usr/bin/jq . /tmp/a.exe", "jq . /tmp/a.exe"),
            (r"C:\tools\jq . C:\tmp\a.exe", r"jq . C:\tmp\a.exe"),
            (r"C:\tools\jq . src\a.cmd", r"jq . src\a.cmd"),
            (
                r"C:\tools\runner lint src\jq.bat",
                r"runner lint src\jq.bat",
            ),
            // `\grep` is how a shell skips an alias, not a path.
            (r"\grep foo", r"\grep foo"),
            (r#""my tool" run"#, r#""my tool" run"#),
        ] {
            assert_eq!(strip_absolute_path(cmd), expected, "{cmd}");
        }
    }

    #[test]
    fn a_windows_extension_is_dropped_from_the_program_only() {
        for (cmd, expected) in [
            ("git.exe status", "git status"),
            ("GREP.EXE -rn foo", "GREP -rn foo"),
            ("npm.cmd test", "npm test"),
            ("git status a.exe", "git status a.exe"),
            ("python3.12 x.py", "python3.12 x.py"),
            (".exe", ".exe"),
        ] {
            assert_eq!(strip_windows_extension(cmd), expected, "{cmd}");
        }
    }
}
