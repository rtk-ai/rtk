import { execFile } from "node:child_process"
import { existsSync, statSync } from "node:fs"
import { homedir } from "node:os"
import { basename, delimiter, dirname, isAbsolute, join } from "node:path"

// RTK OpenCode plugin — rewrites commands to use rtk for token savings.
//
// This is a thin compat shim: all rewrite and permission logic lives in
// `rtk hook opencode`, which is the single source of truth
// (src/discover/registry.rs). It judges the command against OpenCode's own
// permission rules and answers `{}` whenever the rewrite would change what
// those rules decide — OpenCode evaluates the final command itself, so a
// rewrite RTK does return never lifts a deny, silences an ask, or blocks an
// allow (#4195). To add or change rewrite rules, edit the Rust registry — not
// this file.
//
// This file only carries the transport: it must run wherever OpenCode runs, so
// it uses `node:child_process.execFile` and PATH discovery rather than Bun's
// `$` shell helper (`TypeError: $ is not a function` under OpenCode Desktop /
// Electron) and `which` (absent on Windows).

type Answer = { command?: string }

let cachedRtkPath: string | null = null
let probedBin: { bin: string; capable: boolean } | null = null

export function _resetCachedRtkPath(): void {
  cachedRtkPath = null
  probedBin = null
}

function probeDirsForRtk(dirs: string[], exts: string[]): string | null {
  for (const dir of dirs) {
    for (const ext of exts) {
      const fullPath = join(dir, `rtk${ext}`)
      try {
        if (existsSync(fullPath) && !statSync(fullPath).isDirectory()) {
          return fullPath
        }
      } catch {
        continue
      }
    }
  }
  return null
}

/**
 * Whether the shell reaches `bin` as a bare `rtk` once `dirname(bin)` is
 * appended to its PATH: an absolute path (a relative one would be resolved
 * against the shell's working directory) to a file named `rtk`.
 */
function reachableAsRtk(bin: string, exts: string[]): boolean {
  const fold = (s: string) => (process.platform === "win32" ? s.toLowerCase() : s)
  const name = fold(basename(bin))
  if (!isAbsolute(bin) || !exts.some((ext) => name === fold(`rtk${ext}`))) return false
  try {
    return existsSync(bin) && !statSync(bin).isDirectory()
  } catch {
    return false
  }
}

/**
 * Resolves the rtk binary that OpenCode's shell will run.

/**
 * Reads an environment variable by name. An exact match always wins. Only on
 * Windows does a differently-cased key count, which is how Windows itself
 * resolves `Path` vs `PATH`; POSIX environments are case-sensitive, so there
 * the exact name is the only name. `platform` is a parameter so the fallback
 * can be tested on either kind of host.
 */
export function envVar(
  env: Record<string, string | undefined>,
  name: string,
  platform: string = process.platform,
): string | undefined {
  if (env[name] !== undefined) return env[name]
  if (platform !== "win32") return undefined
  const upper = name.toUpperCase()
  for (const key of Object.keys(env)) {
    if (key.toUpperCase() === upper) return env[key]
  }
  return undefined
}

/**
 * Resolves the rtk binary from the system PATH.
 *
 * The rewrite stays a bare `rtk …` and the shell hooks only append rtk's
 * directory to the shell's PATH, so an rtk already on PATH is the one every
 * rewritten command runs. It is therefore checked first (PATHEXT on Windows,
 * #1993): probing and judging the command with any other rtk would let the
 * binary that judged it and the one that runs it disagree. Without one,
 * RTK_BIN is used when the shell can reach it as `rtk`, then the standard
 * install directories: ~/.cargo/bin, ~/.local/bin, /opt/homebrew/bin,
 * /usr/local/bin, /usr/bin, and Windows local app data / program files. Those
 * are where an rtk sits when OpenCode is launched from a desktop GUI (macOS
 * Dock, a Linux desktop entry) that does not source the shell profile (#4462).
 *
 * A directory named `rtk` is skipped rather than returned.
 *
 * Windows still probes PATHEXT, which is the #1993 fix: `which` does not exist
 * there.
 *
 * On Windows, PATH, PATHEXT and RTK_BIN are read case-insensitively (#4625):
 * Windows stores them with its own casing (`Path`, `PathExt`), and OpenCode's
 * Bun runtime exposes `process.env` with that native casing, so
 * `process.env.PATH` is undefined there even though the variable is set. Node
 * and PowerShell paper over the difference; Bun does not. Off Windows the
 * lookup stays case-sensitive.
 */
export function resolveRtkPath(): string | null {
  if (cachedRtkPath && existsSync(cachedRtkPath)) return cachedRtkPath

  const exts = process.platform === "win32"
    ? (envVar(process.env, "PATHEXT") ?? ".EXE;.CMD;.BAT;.COM").split(";")
    : [""]
  const rtkBinEnv = envVar(process.env, "RTK_BIN")

  // 1. System PATH
  const pathDirs = (envVar(process.env, "PATH") ?? "").split(delimiter).filter(Boolean)
  const pathMatch = probeDirsForRtk(pathDirs, exts)
  if (pathMatch) {
    if (rtkBinEnv && rtkBinEnv !== pathMatch) {
      console.warn(`[rtk] RTK_BIN=${rtkBinEnv} ignored: ${pathMatch} is on PATH, so it is the rtk OpenCode's shell runs`)
    }
    return (cachedRtkPath = pathMatch)
  }

  // 2. RTK_BIN
  if (rtkBinEnv) {
    if (reachableAsRtk(rtkBinEnv, exts)) return (cachedRtkPath = rtkBinEnv)
    console.warn(`[rtk] RTK_BIN=${rtkBinEnv} ignored: it must be an absolute path to a file named rtk`)
  }

  // 3. Candidate directories outside system PATH (#4462)
  const candidateMatch = probeDirsForRtk(candidateRtkDirs(), exts)
  if (candidateMatch) return (cachedRtkPath = candidateMatch)

  return (cachedRtkPath = null)
}

/** Install directories probed when rtk is on neither `PATH` nor `RTK_BIN`. */
export function candidateRtkDirs(): string[] {
  const home = homedir()
  const dirs: string[] = [
    join(home, ".cargo", "bin"),
    join(home, ".local", "bin"), // install.sh's default INSTALL_DIR
    "/opt/homebrew/bin",
    "/usr/local/bin",
    "/usr/bin",
  ]

  if (process.platform === "win32") {
    if (process.env.LOCALAPPDATA) dirs.push(join(process.env.LOCALAPPDATA, "cargo", "bin"))
    if (process.env.ProgramFiles) dirs.push(join(process.env.ProgramFiles, "rtk"))
    if (process.env["ProgramFiles(x86)"]) dirs.push(join(process.env["ProgramFiles(x86)"], "rtk"))
  }
  return dirs
}

/**
 * Appends the rtk directory to the spawned shell's PATH if not already present.
 *
 * Appending rather than prepending keeps every command that already resolves
 * on PATH resolving to the same binary.
 */
export function appendRtkDirToPath(env: Record<string, any>, rtkDir: string): void {
  // Windows names it `Path` and matches it case-insensitively. Reuse the key the
  // environment already has, so `{ ...process.env, ...env }` carries one PATH
  // rather than two that differ only in case.
  const isPathKey = (k: string) => (process.platform === "win32" ? k.toUpperCase() === "PATH" : k === "PATH")
  const pathKey = Object.keys(env).find(isPathKey) ?? Object.keys(process.env).find(isPathKey) ?? "PATH"
  const currentPath = env[pathKey] ?? process.env[pathKey] ?? ""
  if (currentPath) {
    const parts = currentPath.split(delimiter)
    if (!parts.includes(rtkDir)) {
      env[pathKey] = `${currentPath}${delimiter}${rtkDir}`
    }
  } else {
    env[pathKey] = rtkDir
  }
}

/**
 * Probes for the `rtk hook opencode` subcommand, and nothing else.
 *
 * Not a version number: a develop build reports `rtk 0.49.0` (release-please
 * only bumps Cargo.toml on master) and so does the pre-#4349 release that
 * lacks the subcommand entirely — the two are indistinguishable by banner, and
 * a version floor also disabled the plugin on the very binary that installed
 * it. `hook opencode --help` separates them: exit 0 with the subcommand, exit 2
 * without it, and a broken or wrong-arch binary fails to spawn at all. One
 * call, and it subsumes the "does this binary even run" check.
 *
 * Cached per binary — this runs once per OpenCode session, not per tool call.
 */
export function probeRtkHookOpencode(rtkBin: string): Promise<boolean> {
  if (probedBin?.bin === rtkBin) return Promise.resolve(probedBin.capable)
  return new Promise((resolve) => {
    execFile(
      rtkBin,
      ["hook", "opencode", "--help"],
      { encoding: "utf8", timeout: 3000, windowsHide: true },
      (error) => {
        if (error) return resolve(false)
        probedBin = { bin: rtkBin, capable: true }
        resolve(true)
      }
    )
  })
}

/**
 * Invokes `rtk hook opencode [--agent <name>] <command>` and returns the
 * answered rewrite.
 *
 * `agent` is OpenCode 2.x's `event.agent`; rtk reads `agent.<name>.permission`
 * on top of the root rules, which is what OpenCode itself applies. Without it
 * an agent-scoped ask on `ls *` would be silenced by the rewrite and an
 * agent-scoped deny on `ls -la` would never see the command. OpenCode 1.x sends
 * no agent field, so the V1 path stays root-only.
 *
 * The answer is `{}` whenever the rewrite would change the verdict OpenCode's
 * own permission rules give, and that empty answer means the command runs as
 * typed. Anything unusable — non-zero exit, timeout, non-JSON stdout — also
 * resolves to null, so a broken rtk passes the command through instead of
 * blocking the tool call.
 */
export function runHookOpencode(
  rtkBin: string,
  command: string,
  agent?: string,
  timeoutMs = 3000
): Promise<string | null> {
  const argv = ["hook", "opencode"]
  if (agent) argv.push("--agent", agent)
  argv.push(command)

  return new Promise((resolve) => {
    execFile(rtkBin, argv, { encoding: "utf8", timeout: timeoutMs, windowsHide: true }, (error, stdout) => {
      if (error) return resolve(null)

      let answer: Answer
      try {
        answer = JSON.parse(String(stdout ?? "").trim() || "{}")
      } catch {
        return resolve(null)
      }

      const rewritten = typeof answer?.command === "string" ? answer.command.trim() : ""
      resolve(rewritten && rewritten !== command ? rewritten : null)
    })
  })
}

export async function tryRewriteCommand(
  toolName: string,
  command: unknown,
  agent?: string
): Promise<string | null> {
  const tool = String(toolName ?? "").toLowerCase()
  if ((tool !== "bash" && tool !== "shell") || typeof command !== "string" || !command.trim()) {
    return null
  }

  // RTK_DISABLED is two different things and only one of them is checked here.
  // The per-command form (`RTK_DISABLED=1 git status`) is an env prefix inside
  // the command string, and the Rust rewrite engine handles it — this plugin
  // passes the string through untouched, so that one already works. What is
  // checked here is the OpenCode process environment, which switches rewriting
  // off for the whole session. hooks/pi/rtk.ts:124 checks the same var.
  //
  // Per call rather than at setup: the variable is inherited from whatever
  // launched OpenCode, so it is not known until a hook fires.
  if (process.env.RTK_DISABLED === "1") return null

  const rtkBin = resolveRtkPath()
  if (!rtkBin) return null

  try {
    return await runHookOpencode(rtkBin, command, agent)
  } catch {
    return null
  }
}

async function handleToolHook(tool: unknown, container: any, agent?: string) {
  if (!container || typeof container !== "object") return
  const rewritten = await tryRewriteCommand(String(tool ?? ""), container.command, agent)
  if (rewritten) container.command = rewritten
}

/**
 * Registers hooks only against an rtk that carries `rtk hook opencode`.
 */
async function ensureRtkUsable(): Promise<string | null> {
  const rtkBin = resolveRtkPath()
  if (!rtkBin) {
    console.warn("[rtk] rtk binary not found (checked PATH, RTK_BIN and the standard install directories) — plugin disabled")
    return null
  }
  if (!(await probeRtkHookOpencode(rtkBin))) {
    console.warn(`[rtk] ${rtkBin} has no \`rtk hook opencode\` subcommand — plugin disabled`)
    return null
  }
  return rtkBin
}

/**
 * OpenCode 2.x and 1.x (>= 1.18.29) plugin for RTK.
 *
 * A plain object, because the 2.x loader schema-validates `default` against
 * `typeof === "object"` — a callable with `id`/`setup` bolted on fails
 * validation, so the V2 branch would never activate.
 * The `server()` method is the documented 1.x dual-shape entrypoint.
 *
 * 1.18.29 is the floor OpenCode's own V2 plugin docs put on the object form:
 * https://opencode.ai/v2/docs/build/plugins#support-v1. Below it
 * `rtk init -g --opencode` installs nothing when it can read
 * `opencode --version`, and names the version it found.
 */
const RtkOpenCodePlugin = {
  id: "rtk",

  // OpenCode 2.x entrypoint: `{tool, sessionID, agent, messageID, id, input}`.
  async setup(ctx: any) {
    const rtkBin = await ensureRtkUsable()
    if (!rtkBin) return
    const rtkDir = dirname(rtkBin)

    await ctx?.shell?.hook?.("create.before", (e: any) => {
      if (!e) return
      if (!e.env) e.env = {}
      appendRtkDirToPath(e.env, rtkDir)
    })

    await ctx?.tool?.hook?.("execute.before", (e: any) =>
      handleToolHook(e?.tool, e?.input, typeof e?.agent === "string" ? e.agent : undefined)
    )
  },

  // OpenCode 1.x entrypoint: `{tool, sessionID, callID}` — no agent field, so
  // an agent-scoped ask stays silenced here.
  async server() {
    const rtkBin = await ensureRtkUsable()
    if (!rtkBin) return {}
    const rtkDir = dirname(rtkBin)

    return {
      "shell.env": (input: any, output: any) => {
        if (!output) return
        if (!output.env) output.env = {}
        appendRtkDirToPath(output.env, rtkDir)
      },
      "tool.execute.before": (input: any, output: any) =>
        handleToolHook(input?.tool, output?.args),
    }
  },
}

export default RtkOpenCodePlugin
export { RtkOpenCodePlugin }
