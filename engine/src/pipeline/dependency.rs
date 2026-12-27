use std::collections::BTreeMap;

pub const DEPENDENCY_KEYS: &[&str] = &[
    "about",
    "needs",
    "npm",
    "integrity",
    "node",
    "npm_lock",
    "scripts",
    "files",
    "env",
    "run",
    "listen",
];

#[derive(Debug, Clone, Default, PartialEq)]
pub struct DependencyDef {
    pub about: Option<String>,
    pub needs: Option<String>,
    pub npm: Option<NpmDef>,
    pub files: BTreeMap<String, String>,
    pub env: BTreeMap<String, String>,
    pub run: Vec<String>,
    pub listen: Option<String>,
    pub unknown: Vec<String>,
    pub line: Option<usize>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct NpmDef {
    pub package: String,
    pub integrity: String,
    pub node: Option<u32>,
    pub lock: String,
    pub scripts: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockedPackage {
    pub name: String,
    pub version: String,
    pub install_script: bool,
}

pub fn parse_dependency(name: &str, table: &toml::Table) -> (DependencyDef, Vec<String>) {
    let mut dep = DependencyDef::default();
    let mut problems: Vec<String> = Vec::new();
    if !valid_dependency_name(name) {
        problems.push(format!(
            "name `{name}` must be lowercase letters, digits, `-` or `_` (at most 64)"
        ));
    }
    dep.unknown = table
        .keys()
        .filter(|k| !DEPENDENCY_KEYS.contains(&k.as_str()))
        .cloned()
        .collect();
    dep.about = string_key(table, "about", &mut problems);
    dep.needs = string_key(table, "needs", &mut problems);
    dep.listen = string_key(table, "listen", &mut problems);
    match &dep.listen {
        Some(listen) if !local_listen(listen) => problems.push(format!(
            "`listen` must be a local address with a port (127.0.0.1:<port>, localhost:<port> or [::1]:<port>), not `{listen}`"
        )),
        Some(_) => {}
        None => problems.push(
            "`listen` is required: the local address the service answers on, like \"127.0.0.1:41800\""
                .to_string(),
        ),
    }
    match table.get("run").and_then(toml::Value::as_array) {
        Some(items) => {
            let run: Vec<String> = items
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect();
            if run.len() != items.len() || run.first().is_none_or(|p| p.is_empty()) {
                problems.push("`run` must be a list of strings, the program first".to_string());
            } else {
                dep.run = run;
            }
        }
        None if table.contains_key("run") => {
            problems.push("`run` must be a list of strings, the program first".to_string())
        }
        None => problems.push(
            "`run` is required: the command that starts the service, like [\"node\", \"server.mjs\"]"
                .to_string(),
        ),
    }
    dep.files = string_table(table, "files", &mut problems);
    for file in dep.files.keys() {
        if !valid_file_name(file) {
            problems.push(format!(
                "file name `{file}` must be a plain name (letters, digits, `.`, `-`, `_`), with no directory"
            ));
        } else if INSTALLER_FILES
            .iter()
            .any(|own| own.eq_ignore_ascii_case(file))
        {
            problems.push(format!(
                "file `{file}` belongs to the installer, so a recipe cannot ship it"
            ));
        }
    }
    dep.env = string_table(table, "env", &mut problems);
    for key in dep.env.keys() {
        if key.eq_ignore_ascii_case("PATH") {
            problems.push("`env` cannot set PATH: rtk builds it for the service".to_string());
        } else if !valid_env_name(key) {
            problems.push(format!("`env` key `{key}` is not a valid variable name"));
        }
    }
    if table.contains_key("npm") {
        dep.npm = parse_npm(table, &mut problems);
    } else if dep.unknown.is_empty() {
        problems.push("needs an installer: `npm`".to_string());
    }
    for key in ["integrity", "node", "npm_lock", "scripts"] {
        if table.contains_key(key) && !table.contains_key("npm") {
            problems.push(format!("`{key}` belongs to the `npm` installer"));
        }
    }
    (dep, problems)
}

pub const INSTALLER_FILES: &[&str] = &["package.json", "package-lock.json", "npm-shrinkwrap.json"];

fn parse_npm(table: &toml::Table, problems: &mut Vec<String>) -> Option<NpmDef> {
    let package = string_key(table, "npm", problems)?;
    if !exact_npm_spec(&package) {
        problems.push(format!(
            "`npm` must name one exact version, like \"@scope/name@1.2.3\", not `{package}`"
        ));
        return None;
    }
    let Some(integrity) = table.get("integrity").and_then(|v| v.as_str()) else {
        problems.push(format!(
            "`integrity` is required with `npm`: the package's sha512 hash, from `npm view {package} dist.integrity`"
        ));
        return None;
    };
    if !npm_integrity(integrity) {
        problems.push(format!(
            "`integrity` must be the sha512 hash npm publishes (sha512-…), from `npm view {package} dist.integrity`"
        ));
        return None;
    }
    let node = match table.get("node") {
        None => None,
        Some(value) => match value.as_integer().and_then(|n| u32::try_from(n).ok()) {
            Some(major) if major > 0 => Some(major),
            _ => {
                problems
                    .push("`node` must be the lowest Node.js major version, like 20".to_string());
                return None;
            }
        },
    };
    let Some(lock) = table.get("npm_lock").and_then(|v| v.as_str()) else {
        problems.push(format!(
            "`npm_lock` is required with `npm`: the package-lock.json from `npm install {package} --save-exact --package-lock-only`, so every package is pinned by its hash"
        ));
        return None;
    };
    let locked = match npm_lock_packages(lock, &package, integrity) {
        Ok(locked) => locked,
        Err(problem) => {
            problems.push(problem);
            return None;
        }
    };
    let scripts = match table.get("scripts") {
        None => Vec::new(),
        Some(value) => {
            let names: Option<Vec<String>> = value.as_array().and_then(|items| {
                items
                    .iter()
                    .map(|v| v.as_str().map(str::to_string))
                    .collect()
            });
            let Some(names) = names else {
                problems.push(
                    "`scripts` must be a list of package names whose install script runs"
                        .to_string(),
                );
                return None;
            };
            if let Some(missing) = names
                .iter()
                .find(|n| !locked.iter().any(|p| &p.name == *n && p.install_script))
            {
                problems.push(format!(
                    "`scripts` names {missing}, which is not a package with an install script in `npm_lock`"
                ));
                return None;
            }
            names
        }
    };
    Some(NpmDef {
        package,
        integrity: integrity.to_string(),
        node,
        lock: lock.to_string(),
        scripts,
    })
}

pub fn npm_lock_packages(
    lock: &str,
    package: &str,
    integrity: &str,
) -> Result<Vec<LockedPackage>, String> {
    let (name, version) = package
        .rsplit_once('@')
        .ok_or_else(|| format!("`{package}` names no version"))?;
    let root: serde_json::Value = serde_json::from_str(lock)
        .map_err(|e| format!("`npm_lock` is not a package-lock.json: {e}"))?;
    if root
        .get("lockfileVersion")
        .and_then(serde_json::Value::as_u64)
        .is_none_or(|v| v < 2)
    {
        return Err(
            "`npm_lock` must be a package-lock.json of lockfileVersion 2 or 3 (npm 7 or newer)"
                .to_string(),
        );
    }
    let packages = root
        .get("packages")
        .and_then(serde_json::Value::as_object)
        .ok_or("`npm_lock` has no `packages` table")?;
    let only_this = packages
        .get("")
        .and_then(|top| top.get("dependencies"))
        .and_then(serde_json::Value::as_object)
        .is_some_and(|deps| {
            deps.len() == 1 && deps.get(name).and_then(serde_json::Value::as_str) == Some(version)
        });
    if !only_this {
        return Err(format!(
            "`npm_lock` must depend on exactly {package}: run `npm install {package} --save-exact --package-lock-only` in an empty folder"
        ));
    }
    let mut out = Vec::new();
    for (key, entry) in packages {
        if key.is_empty() {
            continue;
        }
        let Some((_, package_name)) = key.rsplit_once("node_modules/") else {
            return Err(format!(
                "`npm_lock` entry `{key}` is not an npm package under node_modules"
            ));
        };
        let text = |field: &str| entry.get(field).and_then(serde_json::Value::as_str);
        if entry.get("link").and_then(serde_json::Value::as_bool) == Some(true) {
            return Err(format!(
                "`npm_lock` entry `{key}` links a local folder; every package must come from a registry"
            ));
        }
        let pinned = text("resolved").is_some_and(|url| url.starts_with("https://"))
            && text("integrity").is_some_and(|hash| hash.starts_with("sha512-"));
        if !pinned {
            return Err(format!(
                "`npm_lock` entry `{key}` needs an https `resolved` URL and a sha512 `integrity`"
            ));
        }
        out.push(LockedPackage {
            name: package_name.to_string(),
            version: text("version").unwrap_or_default().to_string(),
            install_script: entry
                .get("hasInstallScript")
                .and_then(serde_json::Value::as_bool)
                == Some(true),
        });
    }
    let top = packages
        .get(&format!("node_modules/{name}"))
        .ok_or_else(|| format!("`npm_lock` does not contain {name}"))?;
    if top.get("version").and_then(serde_json::Value::as_str) != Some(version)
        || top.get("integrity").and_then(serde_json::Value::as_str) != Some(integrity)
    {
        return Err(format!(
            "`npm_lock` pins {name} to another version or hash than `npm` and `integrity`"
        ));
    }
    Ok(out)
}

fn string_key(table: &toml::Table, key: &str, problems: &mut Vec<String>) -> Option<String> {
    let value = table.get(key)?;
    match value.as_str() {
        Some(text) => Some(text.to_string()),
        None => {
            problems.push(format!("`{key}` must be a string"));
            None
        }
    }
}

fn string_table(
    table: &toml::Table,
    key: &str,
    problems: &mut Vec<String>,
) -> BTreeMap<String, String> {
    let Some(value) = table.get(key) else {
        return BTreeMap::new();
    };
    let Some(entries) = value.as_table() else {
        problems.push(format!("`{key}` must be a table of strings"));
        return BTreeMap::new();
    };
    let mut out = BTreeMap::new();
    for (name, value) in entries {
        match value.as_str() {
            Some(text) => {
                out.insert(name.clone(), text.to_string());
            }
            None => problems.push(format!("`{key}.{name}` must be a string")),
        }
    }
    out
}

fn valid_dependency_name(name: &str) -> bool {
    name.len() <= 64
        && name
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

pub fn valid_file_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !name.starts_with('.')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
}

fn valid_env_name(name: &str) -> bool {
    name.chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

pub fn local_listen(listen: &str) -> bool {
    let port = ["127.0.0.1:", "localhost:", "[::1]:"]
        .iter()
        .find_map(|host| listen.strip_prefix(host));
    port.is_some_and(|p| {
        !p.is_empty()
            && p.chars().all(|c| c.is_ascii_digit())
            && p.parse::<u16>().is_ok_and(|n| n > 0)
    })
}

fn exact_npm_spec(spec: &str) -> bool {
    let Some((name, version)) = spec.rsplit_once('@') else {
        return false;
    };
    npm_package_name(name) && exact_semver(version)
}

fn npm_package_name(name: &str) -> bool {
    let part = |p: &str| {
        !p.is_empty()
            && !p.starts_with(['.', '_'])
            && p.chars().all(|c| {
                c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '.' | '_' | '~')
            })
    };
    name.len() <= 214
        && match name.strip_prefix('@') {
            Some(scoped) => scoped
                .split_once('/')
                .is_some_and(|(scope, package)| part(scope) && part(package)),
            None => part(name),
        }
}

fn exact_semver(version: &str) -> bool {
    let core = version.split(['-', '+']).next().unwrap_or_default();
    let parts: Vec<&str> = core.split('.').collect();
    let core_ok = parts.len() == 3
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()));
    core_ok
        && version[core.len()..]
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+'))
}

fn npm_integrity(integrity: &str) -> bool {
    integrity.strip_prefix("sha512-").is_some_and(|b64| {
        b64.len() == 88
            && b64.ends_with("==")
            && b64[..86]
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '+' || c == '/')
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    pub const INTEGRITY: &str = "sha512-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA==";

    fn lock(extra: &str) -> String {
        format!(
            r#"{{"lockfileVersion":3,"packages":{{"":{{"dependencies":{{"left-pad":"1.3.0"}}}},
            "node_modules/left-pad":{{"version":"1.3.0","resolved":"https://registry.npmjs.org/left-pad/-/left-pad-1.3.0.tgz","integrity":"{INTEGRITY}"}}{extra}}}}}"#
        )
    }

    fn table(body: &str) -> toml::Table {
        toml::from_str(body).expect("test recipe parses as TOML")
    }

    fn recipe(extra: &str) -> String {
        format!(
            "npm = \"left-pad@1.3.0\"\nintegrity = \"{INTEGRITY}\"\nnpm_lock = '''{}'''\nrun = [\"node\", \"server.mjs\"]\nlisten = \"127.0.0.1:41800\"\n{extra}",
            lock("")
        )
    }

    #[test]
    fn a_pinned_npm_recipe_parses_clean() {
        let (dep, problems) = parse_dependency("pad", &table(&recipe("")));
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(
            dep.npm.as_ref().map(|n| n.package.as_str()),
            Some("left-pad@1.3.0")
        );
        assert_eq!(dep.run, ["node", "server.mjs"]);
    }

    #[test]
    fn a_remote_listen_or_a_range_version_is_refused() {
        let remote = recipe("").replace("127.0.0.1:41800", "0.0.0.0:41800");
        let (_, problems) = parse_dependency("pad", &table(&remote));
        assert!(
            problems.iter().any(|p| p.contains("`listen`")),
            "{problems:?}"
        );
        let ranged = recipe("").replace("left-pad@1.3.0", "left-pad@^1.3.0");
        let (_, problems) = parse_dependency("pad", &table(&ranged));
        assert!(
            problems.iter().any(|p| p.contains("exact version")),
            "{problems:?}"
        );
    }

    #[test]
    fn a_lock_with_an_unpinned_package_is_refused() {
        let loose = r#","node_modules/x":{"version":"1.0.0","resolved":"http://example.com/x.tgz","integrity":"sha512-x"}"#;
        assert!(npm_lock_packages(&lock(loose), "left-pad@1.3.0", INTEGRITY).is_err());
        assert_eq!(
            npm_lock_packages(&lock(""), "left-pad@1.3.0", INTEGRITY).map(|p| p.len()),
            Ok(1)
        );
    }

    #[test]
    fn a_recipe_cannot_ship_installer_files_or_set_path() {
        let files = recipe("[files]\n\"package.json\" = \"{}\"\n\"../x\" = \"\"\n");
        let (_, problems) = parse_dependency("pad", &table(&files));
        assert!(
            problems
                .iter()
                .any(|p| p.contains("belongs to the installer")),
            "{problems:?}"
        );
        assert!(
            problems.iter().any(|p| p.contains("plain name")),
            "{problems:?}"
        );
        let env = recipe("[env]\nPATH = \"/tmp\"\n");
        let (_, problems) = parse_dependency("pad", &table(&env));
        assert!(problems.iter().any(|p| p.contains("PATH")), "{problems:?}");
    }

    #[test]
    fn scripts_must_name_a_locked_package_with_an_install_script() {
        let (_, problems) = parse_dependency("pad", &table(&recipe("scripts = [\"left-pad\"]\n")));
        assert!(
            problems
                .iter()
                .any(|p| p.contains("`scripts` names left-pad")),
            "{problems:?}"
        );
    }

    #[test]
    fn an_unknown_key_is_reported_not_a_problem() {
        let (dep, problems) = parse_dependency("pad", &table(&recipe("pip = [\"x\"]\n")));
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(dep.unknown, ["pip"]);
    }
}
