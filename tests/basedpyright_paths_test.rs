//! Run the real fallback with deterministic basedpyright output.
#![cfg(unix)]

mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt;

#[test]
fn basedpyright_shortens_only_diagnostic_paths_in_the_working_directory() {
    let scratch = common::tempdir();
    let root = scratch.path().canonicalize().expect("resolve scratch path");
    let parent = root.join("workspace with spaces");
    let project = parent.join("application");
    fs::create_dir_all(&project).expect("create working directory");

    let first = project.join("first/sample.py");
    let second = project.join("second dir/sample.py");
    let notebook = project.join("first/sample.ipynb");
    let sibling = parent.join("application-sibling/sample.py");
    let outside = root.join("unrelated/sample.py");
    let first = first.display();
    let second = second.display();
    let notebook = notebook.display();
    let sibling = sibling.display();
    let outside = outside.display();

    let raw = format!(
        "Searching for source files\n\n\
         {first}\n  {first}:4:7 - error: Type mismatch (reportAssignmentType)\n\
         \x20 \u{a0}\u{a0}See {first} for context\n\
         \x20 {first}:10:2 - warning: Unused value\n\
         {second}\n  {second}: information: File note\n\
         {notebook} - cell 2\n  {notebook}:2:9:3 - error: Notebook mismatch\n\
         {sibling}\n  {sibling}:5:8 - error: Another mismatch\n\
         {outside}\n  {outside}:6:9 - error: Outside mismatch\n\
         4 errors, 1 warning, 1 note\n"
    );
    let expected = format!(
        "./first/sample.py\n  ./first/sample.py:4:7 - error: Type mismatch (reportAssignmentType)\n\
         \x20 \u{a0}\u{a0}See {first} for context\n\
         \x20 ./first/sample.py:10:2 - warning: Unused value\n\
         ./second dir/sample.py\n  ./second dir/sample.py: information: File note\n\
         ./first/sample.ipynb - cell 2\n  ./first/sample.ipynb:2:9:3 - error: Notebook mismatch\n\
         {sibling}\n  {sibling}:5:8 - error: Another mismatch\n\
         {outside}\n  {outside}:6:9 - error: Outside mismatch\n\
         4 errors, 1 warning, 1 note\n"
    );
    fs::write(project.join("diagnostics.txt"), &raw).expect("write diagnostics fixture");
    let program = root.join("basedpyright");
    fs::write(
        &program,
        "#!/bin/sh\nwhile IFS= read -r line; do printf '%s\\n' \"$line\"; done < diagnostics.txt\nexit 7\n",
    )
    .expect("write basedpyright stub");
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).expect("make stub executable");

    let run = || {
        let mut command = common::rtk_command();
        command
            .current_dir(&project)
            .env("PATH", &root)
            .env("RTK_TEE", "0")
            .arg("basedpyright");
        command
    };
    let output = run().output().expect("run rtk basedpyright");
    assert_eq!(output.status.code(), Some(7), "{output:?}");
    assert_eq!(String::from_utf8_lossy(&output.stdout), expected);

    let ambiguous = format!(
        "{first}\n  {first}:20:4 - warning: Legacy callable\n\
         \x20 {first}:2:4 - warning: Literal diagnostics example\n\
         \x20 end of literal message (reportDeprecated)\n\
         0 errors, 1 warning, 0 notes\n"
    );
    let split_path = project.join("newline\nfilename.py");
    let split_path = split_path.display();
    let ambiguous_with_split_path = format!(
        "{first}\n  {first}:20:4 - warning: Legacy callable\n\
         \x20 {first}:2:4 - warning: Literal diagnostics example\n\
         \x20 end of literal message (reportDeprecated)\n\
         {split_path}\n  {split_path}:5:1 - warning: Old call\n\
         0 errors, 2 warnings, 0 notes\n"
    );
    for diagnostic in [&ambiguous, &ambiguous_with_split_path] {
        fs::write(project.join("diagnostics.txt"), diagnostic)
            .expect("write ambiguous diagnostics");
        let output = run().output().expect("run with an ambiguous diagnostic");
        assert_eq!(output.status.code(), Some(7), "{output:?}");
        assert_eq!(String::from_utf8_lossy(&output.stdout), *diagnostic);
    }

    fs::write(project.join("diagnostics.txt"), &raw).expect("restore diagnostics fixture");
    let config = project.join(".rtk");
    fs::create_dir(&config).expect("create project RTK config directory");
    fs::write(
        config.join("filters.toml"),
        "schema_version = 1\n[filters.basedpyright]\nmatch_command = '^basedpyright$'\n",
    )
    .expect("write a same-named project filter");

    let custom = run()
        .env("CI", "1")
        .env("RTK_TRUST_PROJECT_FILTERS", "1")
        .output()
        .expect("run rtk basedpyright with the project filter");
    assert_eq!(custom.status.code(), Some(7), "{custom:?}");
    assert_eq!(String::from_utf8_lossy(&custom.stdout), raw);
}
