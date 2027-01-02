//! Summarizes project dependencies from lock files and manifests.

use crate::core::guard::never_worse;
use crate::core::tracking;
use crate::core::truncate::{CAP_WARNINGS, reduced};
use anyhow::{Context, Result};
use regex::Regex;
use std::fs;
use std::path::Path;
use toml_edit::Value;

const MAX_DEPS: usize = CAP_WARNINGS;
// dev deps are secondary to prod — show fewer.
const MAX_DEV_DEPS: usize = reduced(CAP_WARNINGS, 5);

/// Summarize project dependencies
pub fn run(path: &Path, verbose: u8) -> Result<()> {
    let timer = tracking::TimedExecution::start();

    let dir = if path.is_file() {
        path.parent().unwrap_or(Path::new("."))
    } else {
        path
    };

    if verbose > 0 {
        eprintln!("Scanning dependencies in: {}", dir.display());
    }

    let mut found = false;
    let mut rtk = String::new();
    let mut raw = String::new();

    let cargo_path = dir.join("Cargo.toml");
    if cargo_path.exists() {
        found = true;
        raw.push_str(&fs::read_to_string(&cargo_path).unwrap_or_default());
        rtk.push_str("Rust (Cargo.toml):\n");
        rtk.push_str(&summarize_cargo_str(&cargo_path)?);
    }

    let package_path = dir.join("package.json");
    if package_path.exists() {
        found = true;
        raw.push_str(&fs::read_to_string(&package_path).unwrap_or_default());
        rtk.push_str("Node.js (package.json):\n");
        rtk.push_str(&summarize_package_json_str(&package_path)?);
    }

    let requirements_path = dir.join("requirements.txt");
    if requirements_path.exists() {
        found = true;
        raw.push_str(&fs::read_to_string(&requirements_path).unwrap_or_default());
        rtk.push_str("Python (requirements.txt):\n");
        rtk.push_str(&summarize_requirements_str(&requirements_path)?);
    }

    let pyproject_path = dir.join("pyproject.toml");
    if pyproject_path.exists() {
        found = true;
        raw.push_str(&fs::read_to_string(&pyproject_path).unwrap_or_default());
        rtk.push_str("Python (pyproject.toml):\n");
        rtk.push_str(&summarize_pyproject_str(&pyproject_path)?);
    }

    let gomod_path = dir.join("go.mod");
    if gomod_path.exists() {
        found = true;
        raw.push_str(&fs::read_to_string(&gomod_path).unwrap_or_default());
        rtk.push_str("Go (go.mod):\n");
        rtk.push_str(&summarize_gomod_str(&gomod_path)?);
    }

    if !found {
        rtk.push_str(&format!("No dependency files found in {}", dir.display()));
    }

    let shown = never_worse(&raw, &rtk);
    print!("{}", shown);
    timer.track("cat */deps", "rtk deps", &raw, shown);
    Ok(())
}

fn summarize_cargo_str(path: &Path) -> Result<String> {
    let content =
        fs::read_to_string(path).with_context(|| format!("Failed to read {}", path.display()))?;
    let dep_re =
        Regex::new(r#"^([a-zA-Z0-9_-]+)\s*=\s*(?:"([^"]+)"|.*version\s*=\s*"([^"]+)")"#).unwrap();
    let section_re = Regex::new(r"^\[([^\]]+)\]").unwrap();
    let mut current_section = String::new();
    let mut deps = Vec::new();
    let mut dev_deps = Vec::new();
    let mut out = String::new();

    for line in content.lines() {
        if let Some(caps) = section_re.captures(line) {
            current_section = caps
                .get(1)
                .map(|m| m.as_str().to_string())
                .unwrap_or_default();
        } else if let Some(caps) = dep_re.captures(line) {
            let name = caps.get(1).map(|m| m.as_str()).unwrap_or("");
            let version = caps
                .get(2)
                .or(caps.get(3))
                .map(|m| m.as_str())
                .unwrap_or("*");
            let dep = format!("{} ({})", name, version);
            match current_section.as_str() {
                "dependencies" => deps.push(dep),
                "dev-dependencies" => dev_deps.push(dep),
                _ => {}
            }
        }
    }

    if !deps.is_empty() {
        out.push_str(&format!("  Dependencies ({}):\n", deps.len()));
        for d in deps.iter().take(MAX_DEPS) {
            out.push_str(&format!("    {}\n", d));
        }
        if deps.len() > MAX_DEPS {
            out.push_str(&format!("    ... +{} more\n", deps.len() - MAX_DEPS));
        }
    }
    if !dev_deps.is_empty() {
        out.push_str(&format!("  Dev ({}):\n", dev_deps.len()));
        for d in dev_deps.iter().take(MAX_DEV_DEPS) {
            out.push_str(&format!("    {}\n", d));
        }
        if dev_deps.len() > MAX_DEV_DEPS {
            out.push_str(&format!(
                "    ... +{} more\n",
                dev_deps.len() - MAX_DEV_DEPS
            ));
        }
    }
    Ok(out)
}

fn summarize_package_json_str(path: &Path) -> Result<String> {
    let content =
        fs::read_to_string(path).with_context(|| format!("Failed to read {}", path.display()))?;
    let json: serde_json::Value = crate::core::utils::from_json_str(&content)
        .with_context(|| format!("Failed to parse {}", path.display()))?;
    let mut out = String::new();

    if let Some(name) = json.get("name").and_then(|v| v.as_str()) {
        let version = json.get("version").and_then(|v| v.as_str()).unwrap_or("?");
        out.push_str(&format!("  {} @ {}\n", name, version));
    }
    if let Some(deps) = json.get("dependencies").and_then(|v| v.as_object()) {
        out.push_str(&format!("  Dependencies ({}):\n", deps.len()));
        for (i, (name, version)) in deps.iter().enumerate() {
            if i >= MAX_DEPS {
                out.push_str(&format!("    ... +{} more\n", deps.len() - MAX_DEPS));
                break;
            }
            out.push_str(&format!(
                "    {} ({})\n",
                name,
                version.as_str().unwrap_or("*")
            ));
        }
    }
    if let Some(dev_deps) = json.get("devDependencies").and_then(|v| v.as_object()) {
        out.push_str(&format!("  Dev Dependencies ({}):\n", dev_deps.len()));
        for (i, (name, _)) in dev_deps.iter().enumerate() {
            if i >= MAX_DEV_DEPS {
                out.push_str(&format!(
                    "    ... +{} more\n",
                    dev_deps.len() - MAX_DEV_DEPS
                ));
                break;
            }
            out.push_str(&format!("    {}\n", name));
        }
    }
    Ok(out)
}

fn summarize_requirements_str(path: &Path) -> Result<String> {
    let content =
        fs::read_to_string(path).with_context(|| format!("Failed to read {}", path.display()))?;
    let dep_re = Regex::new(r"^([a-zA-Z0-9_-]+)([=<>!~]+.*)?$").unwrap();
    let mut deps = Vec::new();
    let mut out = String::new();

    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(caps) = dep_re.captures(line) {
            let name = caps.get(1).map(|m| m.as_str()).unwrap_or("");
            let version = caps.get(2).map(|m| m.as_str()).unwrap_or("");
            deps.push(format!("{}{}", name, version));
        }
    }

    out.push_str(&format!("  Packages ({}):\n", deps.len()));
    for d in deps.iter().take(MAX_DEPS) {
        out.push_str(&format!("    {}\n", d));
    }
    if deps.len() > MAX_DEPS {
        out.push_str(&format!("    ... +{} more\n", deps.len() - MAX_DEPS));
    }
    Ok(out)
}

fn summarize_pyproject_str(path: &Path) -> Result<String> {
    let mut content =
        fs::read_to_string(path).with_context(|| format!("Failed to read {}", path.display()))?;
    let Some(deps) = pyproject_dependencies(&content) else {
        // A manifest being edited must not discard this scan's other manifest sections.
        if !content.ends_with('\n') {
            content.push('\n');
        }
        return Ok(crate::core::utils::strip_leading_bom(&content).to_owned());
    };

    let mut out = String::new();
    if !deps.is_empty() {
        out.push_str(&format!("  Dependencies ({}):\n", deps.len()));
        for d in deps.iter().take(MAX_DEPS) {
            out.push_str(&format!("    {}\n", d));
        }
        if deps.len() > MAX_DEPS {
            out.push_str(&format!("    ... +{} more\n", deps.len() - MAX_DEPS));
        }
    }
    Ok(out)
}

fn pyproject_dependencies(content: &str) -> Option<Vec<String>> {
    let manifest = crate::core::utils::strip_leading_bom(content)
        .parse::<toml_edit::DocumentMut>()
        .ok()?;
    if let Some(deps) = manifest.get("project").and_then(|p| p.get("dependencies")) {
        return deps
            .as_array()?
            .iter()
            .map(|v| v.as_str().map(str::to_owned))
            .collect();
    }

    // Older Poetry projects list base requirements, extras and the Python constraint together.
    let Some(deps) = manifest
        .get("tool")
        .and_then(|t| t.get("poetry"))
        .and_then(|p| p.get("dependencies"))
    else {
        return Some(Vec::new());
    };
    let mut requirements = Vec::new();
    for (name, item) in deps.as_table_like()?.iter() {
        if name.eq_ignore_ascii_case("python") {
            continue;
        }
        let mut constraint = item.clone().into_value().ok()?;
        if poetry_constraint_is_optional(&constraint) {
            continue;
        }
        if let Some(alternatives) = constraint.as_array_mut() {
            alternatives.retain(|alternative| !poetry_constraint_is_optional(alternative));
            if alternatives.is_empty() {
                continue;
            }
        }
        compact_poetry_constraint(&mut constraint);
        requirements.push(format!("{name} = {constraint}"));
    }
    Some(requirements)
}

fn poetry_constraint_is_optional(constraint: &Value) -> bool {
    constraint
        .as_inline_table()
        .and_then(|table| table.get("optional"))
        .and_then(Value::as_bool)
        == Some(true)
}

fn compact_poetry_constraint(constraint: &mut Value) {
    constraint.decor_mut().clear();
    match constraint {
        Value::Array(array) => {
            for item in array.iter_mut() {
                compact_poetry_constraint(item);
            }
            array.fmt();
        }
        Value::InlineTable(table) => {
            for (_, value) in table.iter_mut() {
                compact_poetry_constraint(value);
            }
            table.fmt();
            table.set_trailing_comma(false);
            table.set_trailing("");
        }
        Value::String(string) if string.display_repr().contains('\n') => string.fmt(),
        _ => {}
    }
}

fn summarize_gomod_str(path: &Path) -> Result<String> {
    let content =
        fs::read_to_string(path).with_context(|| format!("Failed to read {}", path.display()))?;
    let mut module_name = String::new();
    let mut go_version = String::new();
    let mut deps = Vec::new();
    let mut in_require = false;
    let mut out = String::new();

    for line in content.lines() {
        let line = line.trim();
        if line.starts_with("module ") {
            module_name = line.trim_start_matches("module ").to_string();
        } else if line.starts_with("go ") {
            go_version = line.trim_start_matches("go ").to_string();
        } else if line == "require (" {
            in_require = true;
        } else if line == ")" {
            in_require = false;
        } else if in_require && !line.starts_with("//") {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() >= 2 {
                deps.push(format!("{} {}", parts[0], parts[1]));
            }
        } else if line.starts_with("require ") && !line.contains("(") {
            deps.push(line.trim_start_matches("require ").to_string());
        }
    }

    if !module_name.is_empty() {
        out.push_str(&format!("  {} (go {})\n", module_name, go_version));
    }
    if !deps.is_empty() {
        out.push_str(&format!("  Dependencies ({}):\n", deps.len()));
        for d in deps.iter().take(MAX_DEPS) {
            out.push_str(&format!("    {}\n", d));
        }
        if deps.len() > MAX_DEPS {
            out.push_str(&format!("    ... +{} more\n", deps.len() - MAX_DEPS));
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PACKAGE_JSON: &str =
        r#"{"name": "demo", "version": "1.0.0", "dependencies": {"left-pad": "^1.3.0"}}"#;

    fn summarize(content: &str) -> Result<String> {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("package.json");
        fs::write(&path, content).expect("write package.json");
        summarize_package_json_str(&path)
    }

    #[test]
    fn pyproject_dependencies_are_independent_of_toml_layout() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("pyproject.toml");
        for array in [
            r#"["httpx[http2]>=0.27,<1", "rich>=13; python_version >= '3.10'"]"#,
            "[\n  \"httpx[http2]>=0.27,<1\", # HTTP client\n  \"rich>=13; python_version >= '3.10'\",\n] # end",
        ] {
            let manifest = format!(
                "[project]\nname = 'demo'\nrequires-python = '>=3.10'\ndependencies = {array}\n\n\
                 [project.optional-dependencies]\ndev = ['pytest']\n\n\
                 [tool.poetry.dependencies]\nlegacy = '*'\n\n[tool.ruff]\nline-length = 100\n"
            );
            fs::write(&path, manifest).expect("write pyproject");
            let summary = summarize_pyproject_str(&path).expect("summarize");
            assert_eq!(
                summary,
                "  Dependencies (2):\n    httpx[http2]>=0.27,<1\n    rich>=13; python_version >= '3.10'\n"
            );
        }
    }

    #[test]
    fn pyproject_without_base_dependencies_has_no_summary() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("pyproject.toml");
        for manifest in [
            "[project]\ndependencies = []\n[tool.poetry.dependencies]\nlegacy = '*'\n",
            "[tool.ruff]\nline-length = 100\n",
            "[tool.poetry.dependencies]\npython = '^3.10'\nrich = {version = '^13', optional = true}\n",
        ] {
            fs::write(&path, manifest).expect("write pyproject");
            assert_eq!(summarize_pyproject_str(&path).expect("summarize"), "");
        }
    }

    #[test]
    fn pyproject_legacy_poetry_dependencies_stop_at_their_table() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("pyproject.toml");
        let manifest = "[tool.poetry.dependencies]\npython = '^3.10'\nzebra = '^1' # keep first\n\
                        rich = {version = '^13', optional = true}\nhttpx = {version = '^0.27', optional = false}\n\
                        [tool.poetry.dependencies.pillow]\nversion = '^10'\noptional = true\n\
                        [tool.poetry.extras]\npretty = ['rich', 'pillow']\n\
                        [tool.poetry.group.dev.dependencies]\npytest = '^8'\n[tool.ruff]\nline-length = 100\n";
        fs::write(&path, manifest).expect("write Poetry project");
        assert_eq!(
            summarize_pyproject_str(&path).expect("summarize"),
            "  Dependencies (2):\n    zebra = '^1'\n    httpx = { version = '^0.27', optional = false }\n"
        );
    }

    #[test]
    fn pyproject_legacy_poetry_multiline_constraints_use_one_line_per_dependency() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("pyproject.toml");
        let manifest = r#"[tool.poetry.dependencies]
torch = [
    # First Python range
    { version = '^2.1', python = '<3.12' },
    { version = '^2.2', python = '>=3.12' },
]
httpx = {
    version = """^0.27\
        """,
    extras = ['http2'], # trailing inline-table comment
}

[tool.poetry.dependencies.requests]
version = '^2.32' # version comment
extras = [
    'socks', # array element comment
    # trailing array comment
]
"#;
        fs::write(&path, manifest).expect("write Poetry project");
        assert_eq!(
            summarize_pyproject_str(&path).expect("summarize"),
            concat!(
                "  Dependencies (3):\n",
                "    torch = [{ version = '^2.1', python = '<3.12' }, { version = '^2.2', python = '>=3.12' }]\n",
                "    httpx = { version = \"^0.27\", extras = ['http2'] }\n",
                "    requests = { version = '^2.32', extras = ['socks'] }\n",
            )
        );
    }

    #[test]
    fn pyproject_legacy_poetry_skips_optional_constraint_alternatives() {
        let manifest = r#"[tool.poetry]
dependencies = {
    rich = [{ version = '^13', optional = true }],
    torch = [
        { version = '^2.1', markers = "extra == 'gpu'", optional = true },
        { version = '^2.2', markers = "platform_release == 'build#1'" },
    ],
}
"#;
        assert_eq!(
            pyproject_dependencies(manifest).expect("parse Poetry dependencies"),
            [r#"torch = [{ version = '^2.2', markers = "platform_release == 'build#1'" }]"#]
        );
    }

    #[test]
    fn pyproject_unreadable_declarations_fall_back_to_manifest_text() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("pyproject.toml");
        for manifest in [
            "[project]\ndependencies = [",
            "[project]\ndependencies = [42]\n",
            "[project]\ndependencies = 'httpx'\n",
            "[tool.poetry]\ndependencies = ['httpx']\n",
        ] {
            fs::write(&path, manifest).expect("write invalid declaration");
            assert_eq!(
                summarize_pyproject_str(&path).expect("summarize"),
                format!("{}\n", manifest.trim_end_matches('\n'))
            );
        }
        fs::write(&path, "\u{feff}[project]\ndependencies = [").expect("write BOM manifest");
        assert_eq!(
            summarize_pyproject_str(&path).expect("summarize"),
            "[project]\ndependencies = [\n"
        );
    }

    #[test]
    fn test_package_json_plain_parses() {
        let out = summarize(PACKAGE_JSON).expect("plain package.json must parse");
        assert!(out.contains("demo @ 1.0.0"));
        assert!(out.contains("left-pad"));
    }

    #[test]
    fn test_package_json_bom_parses() {
        let bom = format!("\u{feff}{}", PACKAGE_JSON);
        let out = summarize(&bom).expect("BOM-prefixed package.json must parse");
        assert_eq!(out, summarize(PACKAGE_JSON).unwrap());
    }

    #[test]
    fn test_package_json_invalid_has_path_context() {
        let err = summarize("not json").unwrap_err();
        assert!(err.to_string().contains("package.json"));
    }
}
