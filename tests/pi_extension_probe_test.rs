//! The Pi/OMP extension probes `rtk --version` once at load time. OMP's
//! `pi.exec` reports a timeout as `{ code: -1, killed: true }` and throws when
//! the executable is missing, so the status must name the real cause instead
//! of sending the user to check a PATH that is fine (#5537).
mod common;

use std::path::Path;

/// Load `hooks/pi/rtk.ts` under Node with a stubbed `pi.exec` for the version
/// probe and print, per case, the probe timeout and the status it reported.
const HARNESS: &str = r#"
const { pathToFileURL } = await import("node:url")
const ext = (await import(pathToFileURL(process.argv[1]).href)).default
const cases = {
  ok: async () => ({ code: 0, killed: false, stdout: "rtk 1.1.0\n", stderr: "" }),
  timeout: async () => ({ code: -1, killed: true, stdout: "", stderr: "" }),
  exit7: async () => ({ code: 7, killed: false, stdout: "", stderr: "" }),
  missing: async () => { throw new Error('Executable not found in $PATH: "rtk"') },
}
console.warn = () => {}
for (const [name, probe] of Object.entries(cases)) {
  let timeout, status = "none"
  const handlers = {}
  const pi = {
    exec: async (_cmd, _args, opts) => { timeout = opts.timeout; return probe() },
    on: (event, handler) => { handlers[event] = handler },
  }
  await ext(pi)
  handlers.session_start({}, { ui: { setStatus: (_key, text) => { status = text } } })
  console.log(`${name}|${timeout}|${status}|${handlers.tool_call ? "enabled" : "disabled"}`)
}
"#;

#[test]
fn version_probe_reports_the_real_cause() {
    let extension = Path::new(env!("CARGO_MANIFEST_DIR")).join("hooks/pi/rtk.ts");
    let output = match common::native_command("node")
        .args([
            "--experimental-strip-types",
            "--no-warnings",
            "--input-type=module",
            "-e",
            HARNESS,
        ])
        .arg(&extension)
        .output()
    {
        Ok(output) => output,
        Err(err) => {
            eprintln!("skipping: node is not available ({err})");
            return;
        }
    };
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() && stderr.contains("strip-types") {
        eprintln!("skipping: this node cannot load TypeScript: {stderr}");
        return;
    }
    assert!(output.status.success(), "harness failed: {stderr}");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(
        lines,
        [
            "ok|10000|none|enabled",
            "timeout|10000|RTK disabled: rtk --version timed out after 10s|disabled",
            "exit7|10000|RTK disabled: rtk --version exited with code 7|disabled",
            "missing|10000|RTK disabled: rtk binary not found in PATH|disabled",
        ]
    );
}
