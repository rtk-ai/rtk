# Codex hooks

> Part of [`hooks/`](../README.md)

## Specifics

- Native Rust `PreToolUse` processor: `rtk hook codex`
- Transparently rewrites `tool_input.command` with Codex's `updatedInput` response
- Registers a `Bash` matcher in `.codex/hooks.json` (project) or `$CODEX_HOME/hooks.json` (global)
- Writes the shared awareness document selected by `awareness.level` to `RTK.md`, referenced from `AGENTS.md`
- Installed by `rtk init --codex` (project) or `rtk init -g --codex` (global)
- Uninstalled by adding `--uninstall` to the corresponding project or global command

Codex requires `permissionDecision: "allow"` in the hook response for `updatedInput` to take effect. Codex applies the replacement before its normal command approval and sandbox checks, so those native checks still run on the rewritten command. Codex's command safety classifier does not currently unwrap the `rtk` binary, so classification is based on the rewritten command. This can add prompts for known-safe commands or obscure signals for wrapped mutating commands such as `git push`.

RTK rewrites the documented Codex permission modes. Missing or unknown permission modes, no match, malformed JSON, unsupported commands, heredocs, substitutions, and file redirections fail open: the hook exits successfully without stdout and Codex executes the original command.

RTK does not parse Codex execution rules or reuse another agent's permission
files: Codex's native execution layer remains responsible for those rules.

## Use RTK in the VS Code Codex extension

1. Install the Codex IDE extension and sign in with your ChatGPT account or an
   OpenAI API key. RTK runs locally without credentials. Install RTK in the same
   environment as Codex, including inside WSL if Codex runs there. Run
   `rtk --version` to verify the install. See the
   [Codex extension setup](https://developers.openai.com/codex/ide) and the
   [RTK installation guide](../../docs/guide/getting-started/installation.md).
2. In the Codex sidebar, select the gear icon, then **Codex Settings** and
   **Open config.toml**. The extension and CLI share Codex configuration in the
   same environment. Use the directory containing the user `config.toml` to
   identify the Codex home. See [Codex IDE settings](https://developers.openai.com/codex/ide/settings).
3. Run `rtk init -g --codex` to register the hook in `$CODEX_HOME/hooks.json`
   (default `~/.codex/hooks.json`). If you set `CODEX_HOME`, use the same value
   for the installer and the extension. For a single project, run
   `rtk init --codex` from its root to register the hook in `.codex/hooks.json`.
   Codex loads the generated JSON directly. Restart VS Code, open a local Codex
   session in your project, and review and trust the RTK hook when prompted.
   Project-scoped hooks also require a trusted project. See [Codex hooks](https://developers.openai.com/codex/hooks).
4. In a Git repository, ask Codex to **Run `git status`**. The hook rewrites
   the command to `rtk git status`. Run `rtk gain --history` in the same
   environment to look for the command under **Recent Commands**.

If the hook cannot find `rtk`, add the RTK binary's directory to the `PATH`
available to VS Code at launch, then quit and reopen VS Code. VS Code can
inherit exported variables from the shell that launches it. Aliases and changes
made only in an integrated terminal stay in that terminal and its child
processes. See [VS Code environment inheritance](https://code.visualstudio.com/docs/terminal/advanced#environment-inheritance).

If hooks are disabled in `config.toml`, set `hooks = true` under `[features]`.

## History in workspace-write sandboxes

Command rewriting can work even when the sandbox prevents RTK from writing its
SQLite history database. If recording reports `SQLITE_CANTOPEN`, run
`rtk init --codex` outside the sandbox to see an optional Codex configuration
snippet using the actual database parent directory. The path follows
`RTK_DB_PATH`, then `tracking.database_path`, then the platform default.

To opt in, merge the printed `sandbox_workspace_write.writable_roots` entry into
your Codex `config.toml`, preserving existing entries. SQLite needs directory
access for journal/WAL files as well as the database itself. RTK only prints the
snippet; it does not change sandbox settings. Review custom paths before granting
access, and prefer a dedicated RTK data directory.

See the [Codex configuration reference](https://developers.openai.com/codex/config-reference/).
