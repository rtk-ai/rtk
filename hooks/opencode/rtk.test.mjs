import test, { after, before } from "node:test"
import assert from "node:assert/strict"
import { execSync } from "node:child_process"
import { copyFileSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, symlinkSync, writeFileSync } from "node:fs"
import { tmpdir } from "node:os"
import { delimiter, dirname, join } from "node:path"
import RtkOpenCodePlugin, {
  candidateRtkDirs,
  durationMsOf,
  hookTimeoutMs,
  parseAfterEnvelope,
  probeRtkHookOpencode,
  probeRtkHookOpencodeAfter,
  resolveRtkPath,
  runHookOpencode,
  runHookOpencodeAfter,
  tryCompressOutput,
  tryRewriteCommand,
  _resetCachedRtkPath,
} from "./rtk.ts"

// The plugin resolves rtk off PATH or candidate directories and runs it, so
// the tests need a real rtk to find. Node is symlinked/copied in under the name
// `rtk`, and because the plugin spawns `[<rtk>, "hook", "opencode", …]` — node
// reading argv[2] as the script to run — the mock script is named `hook` and the
// tests chdir into the mock directory so it is found there instead of over
// whatever sits in the repo.
// Everything below then exercises the shipped code path: PATH discovery, the
// `hook opencode --help` probe, argv construction, and the registered hooks.
const BIN = process.platform === "win32" ? "rtk.EXE" : "rtk"
let mockDir = ""
let emptyDir = ""
let savedPath = ""
let savedHome = ""
let savedUserProfile = ""
let savedCwd = ""

function installMockBin(dest) {
  try {
    symlinkSync(process.execPath, dest)
  } catch {
    copyFileSync(process.execPath, dest)
  }
}

const MOCK = `
const fs = require("fs")
const [sub, ...rest] = process.argv.slice(2)

if (rest[0] === "--help") {
  // marks a run from a shell command, so a test can count which rtk ran
  console.log("rtk-mock")
  if (process.env.MOCK_PROBE_LOG) fs.appendFileSync(process.env.MOCK_PROBE_LOG, "probe\\n")
  // pre-#4349 rtk has no such subcommand and answers like clap does: exit 2
  if (process.env.MOCK_NO_SUB) process.exit(2)
  // A binary can carry the before subcommand and predate the after one.
  if (sub === "opencode-after" && process.env.MOCK_NO_AFTER) process.exit(2)
  process.exit(0)
}

// The registration probe: answers whether the resolved pipeline has an
// after-tool rule. Older binaries do not know the flag (exit 2).
if (sub === "opencode-after" && rest[0] === "--probe") {
  // A binary that predates the subcommand answers like clap: exit 2.
  if (process.env.MOCK_NO_AFTER) process.exit(2)
  if (process.env.MOCK_PROBE_UNSUPPORTED) process.exit(2)
  if (process.env.MOCK_PROBE_GARBAGE) {
    process.stdout.write("not an envelope")
    process.exit(0)
  }
  process.stdout.write(JSON.stringify({ v: 1, active: process.env.MOCK_PROBE_STATE !== "inactive" }))
  process.exit(0)
}

if (sub === "opencode-after") {
  let data = ""
  process.stdin.setEncoding("utf8")
  process.stdin.on("data", (chunk) => (data += chunk))
  process.stdin.on("end", () => {
    if (process.env.MOCK_AFTER_FAIL) process.exit(2)
    let payload = null
    try { payload = JSON.parse(data) } catch {}
    if (!payload || typeof payload.output !== "string") return
    if (payload.output === "unchanged") return
    if (payload.output === "sleep-after") { setTimeout(() => process.exit(0), 5000); return }
    // The stdout envelope a current binary prints — only when the request
    // asked for it, exactly like the real binary.
    const wantsEnvelope = payload.expect && payload.expect.envelope === 1
    if (process.env.MOCK_AFTER_ENVELOPE && wantsEnvelope) {
      process.stdout.write(JSON.stringify({
        v: 1,
        output: "compressed:" + payload.tool,
        append: "NOTE: reread before editing",
      }))
      return
    }
    // An envelope from a version this plugin does not know.
    if (process.env.MOCK_AFTER_UNKNOWN_V) {
      process.stdout.write(JSON.stringify({ v: 2, output: "compressed:" + payload.tool }))
      return
    }
    // Echo the metadata the plugin forwarded, so a test can see exactly what
    // reached the binary in either API shape.
    if (process.env.MOCK_ECHO_PAYLOAD) {
      process.stdout.write(JSON.stringify({
        tool: payload.tool,
        command: payload.args && payload.args.command,
        status: payload.status,
        exit: payload.metadata && payload.metadata.exit,
        description: payload.description,
        duration_ms: payload.duration_ms,
        expect: payload.expect,
      }))
      return
    }
    process.stdout.write("compressed:" + payload.tool)
  })
} else if (sub === "opencode") {
  const agent = rest[0] === "--agent" ? rest[1] : undefined
  const command = agent ? rest[2] : rest[0]

  if (process.env.MOCK_ECHO) {
    console.log(JSON.stringify({ command: JSON.stringify(process.argv.slice(2)) }))
  } else if (command === "ls -la") {
    console.log(JSON.stringify({ command: "rtk ls -la" }))
  } else if (command === "cd sub && ls -la") {
    console.log(JSON.stringify({ command: "cd sub && rtk ls -la" }))
  } else if (command === "ls -la && git status") {
    console.log(JSON.stringify({ command: "rtk ls -la && rtk git status" }))
  } else if (command === "unchanged") {
    // what the Rust side answers when the rewrite would change the verdict
    console.log("{}")
  } else if (command === "garbage") {
    console.log("not json at all")
  } else if (command === "empty") {
    process.exit(0)
  } else if (command === "fail") {
    process.exit(2)
  } else if (command === "sleep") {
    setTimeout(() => process.exit(0), 5000)
  }
} else {
  process.exit(3)
}
`

const mockBin = () => join(mockDir, BIN)

// The event shapes OpenCode actually sends, per KuSh's run against 2.0.22 and
// 1.18.34. A plugin that reads the wrong property rewrites nothing, and an
// event object that carries the wrong shape hides that.
const v2Event = (command) => ({
  tool: "shell",
  sessionID: "ses_1",
  agent: "build",
  messageID: "msg_1",
  id: "call_1",
  input: { command },
})
const v1Input = { tool: "bash", sessionID: "ses_1", callID: "call_1", args: { command: "make" } }
const v1Output = (command) => ({ args: { command, description: "list files" } })

async function captureSetup() {
  const names = []
  const hooks = {}
  const shellHooks = []
  let shellHook = null
  await RtkOpenCodePlugin.setup({
    tool: {
      async hook(name, callback) {
        names.push(name)
        hooks[name] = callback
      },
    },
    shell: {
      hook(name, callback) {
        shellHooks.push(name)
        if (name === "create.before") shellHook = callback
      },
    },
  })
  return { names, hooks, hook: hooks["execute.before"], shellHooks, shellHook }
}

async function captureServer() {
  const hooks = await RtkOpenCodePlugin.server()
  return { names: Object.keys(hooks), hooks }
}

before(() => {
  savedCwd = process.cwd()
  savedPath = process.env.PATH ?? ""
  savedHome = process.env.HOME ?? ""
  savedUserProfile = process.env.USERPROFILE ?? ""
  mockDir = mkdtempSync(join(tmpdir(), "rtk-opencode-mock-"))
  emptyDir = mkdtempSync(join(tmpdir(), "rtk-opencode-empty-"))
  writeFileSync(join(mockDir, "package.json"), '{"type":"commonjs"}')
  writeFileSync(join(mockDir, "hook"), MOCK)
  installMockBin(mockBin())
  process.chdir(mockDir)
  process.env.PATH = `${mockDir}${delimiter}${savedPath}`
  process.env.HOME = emptyDir
  process.env.USERPROFILE = emptyDir
  delete process.env.RTK_BIN
  _resetCachedRtkPath()
})

after(() => {
  process.chdir(savedCwd)
  process.env.PATH = savedPath
  process.env.HOME = savedHome
  process.env.USERPROFILE = savedUserProfile
  delete process.env.MOCK_ECHO
  delete process.env.MOCK_NO_SUB
  delete process.env.MOCK_NO_AFTER
  delete process.env.MOCK_AFTER_FAIL
  delete process.env.MOCK_PROBE_STATE
  delete process.env.MOCK_PROBE_UNSUPPORTED
  delete process.env.MOCK_PROBE_GARBAGE
  delete process.env.MOCK_AFTER_ENVELOPE
  delete process.env.MOCK_AFTER_UNKNOWN_V
  delete process.env.MOCK_ECHO_PAYLOAD
  delete process.env.MOCK_PROBE_LOG
  delete process.env.RTK_DISABLED
  delete process.env.RTK_BIN
  delete process.env.RTK_OPENCODE_HOOK_TIMEOUT_MS
  _resetCachedRtkPath()
  rmSync(mockDir, { recursive: true, force: true })
  rmSync(emptyDir, { recursive: true, force: true })
})

test("2.0.22: execute.before mutates event.input.command and create.before appends rtk dir to PATH", async () => {
  assert.equal(RtkOpenCodePlugin.id, "rtk")
  const { names, hook, shellHooks, shellHook } = await captureSetup()
  assert.deepEqual(names, ["execute.before", "execute.after"])
  assert.equal(typeof hook, "function")
  assert.deepEqual(shellHooks, ["create.before"])
  assert.equal(typeof shellHook, "function")

  const shellEvent = { env: { PATH: "/usr/bin" } }
  shellHook(shellEvent)
  assert.equal(shellEvent.env.PATH, `/usr/bin${delimiter}${mockDir}`)

  const rewritten = v2Event("ls -la")
  await hook(rewritten)
  assert.equal(rewritten.input.command, "rtk ls -la")

  // `{}` means "run it as typed". Assigning anyway would blank the command.
  const kept = v2Event("unchanged")
  await hook(kept)
  assert.equal(kept.input.command, "unchanged")
})

test("2.0.22: execute.after replaces the completed tool result content", async () => {
  const { hooks } = await captureSetup()
  const event = {
    ...v2Event("make"),
    status: "completed",
    result: { content: "raw build output that is long", metadata: { exit: 0 } },
  }
  await hooks["execute.after"](event)
  assert.equal(event.result.content, "compressed:shell")
  assert.deepEqual(event.result.metadata, { exit: 0 })

  // Error results carry no model-visible content to replace.
  const failed = { ...v2Event("make"), status: "error", error: { message: "boom" } }
  await hooks["execute.after"](failed)
  assert.equal(failed.result, undefined)

  // A mixed content array cannot be rebuilt confidently.
  const mixed = {
    ...v2Event("make"),
    status: "completed",
    result: { content: [{ type: "text", text: "a" }, { type: "file", uri: "file:///a" }] },
  }
  await hooks["execute.after"](mixed)
  assert.deepEqual(mixed.result.content, [
    { type: "text", text: "a" },
    { type: "file", uri: "file:///a" },
  ])

  // An all-text array is joined for filtering and rebuilt as one text block.
  const allText = {
    ...v2Event("make"),
    status: "completed",
    result: {
      content: [
        { type: "text", text: "raw build " },
        { type: "text", text: "output" },
      ],
      metadata: { exit: 0 },
    },
  }
  await hooks["execute.after"](allText)
  assert.deepEqual(allText.result.content, [{ type: "text", text: "compressed:shell" }])
})

test("1.18.34: tool.execute.before mutates output.args.command and shell.env appends rtk dir to PATH", async () => {
  const { names, hooks } = await captureServer()
  assert.deepEqual(names, ["shell.env", "tool.execute.before", "tool.execute.after"])
  assert.equal(typeof hooks["tool.execute.before"], "function")
  assert.equal(typeof hooks["shell.env"], "function")

  const shellOut = { env: { PATH: "/usr/bin" } }
  hooks["shell.env"]({}, shellOut)
  assert.equal(shellOut.env.PATH, `/usr/bin${delimiter}${mockDir}`)

  const rewritten = v1Output("ls -la")
  await hooks["tool.execute.before"](v1Input, rewritten)
  assert.equal(rewritten.args.command, "rtk ls -la")
  assert.equal(rewritten.args.description, "list files")

  const kept = v1Output("unchanged")
  await hooks["tool.execute.before"](v1Input, kept)
  assert.equal(kept.args.command, "unchanged")
})

test("1.18.34: tool.execute.after replaces output.output", async () => {
  const { hooks } = await captureServer()
  const output = { title: "make", output: "raw build output", metadata: { exit: 0 } }
  await hooks["tool.execute.after"](v1Input, output)
  assert.equal(output.output, "compressed:bash")
  assert.deepEqual(output.metadata, { exit: 0 })
})

test("the after transport fails open on anything unusable", async () => {
  const { hooks } = await captureServer()

  // No rule matched / output unchanged: the mock emits nothing.
  const unchanged = { title: "make", output: "unchanged", metadata: {} }
  await hooks["tool.execute.after"](v1Input, unchanged)
  assert.equal(unchanged.output, "unchanged")

  // Malformed input shapes never reach the binary.
  const badTool = { title: "x", output: "raw build output", metadata: {} }
  await hooks["tool.execute.after"](undefined, badTool)
  assert.equal(badTool.output, "raw build output")

  const badOutput = { title: "x", output: 42, metadata: {} }
  await hooks["tool.execute.after"](v1Input, badOutput)
  assert.equal(badOutput.output, 42)

  try {
    process.env.MOCK_AFTER_FAIL = "1"
    _resetCachedRtkPath()
    const failed = { title: "make", output: "raw build output", metadata: {} }
    await (await captureServer())["hooks"]["tool.execute.after"](v1Input, failed)
    assert.equal(failed.output, "raw build output")
  } finally {
    delete process.env.MOCK_AFTER_FAIL
    _resetCachedRtkPath()
  }
})

test("the forwarded payload carries the tool metadata for both API shapes", async () => {
  const raw = "raw build output ".repeat(60)
  process.env.MOCK_ECHO_PAYLOAD = "1"
  try {
    // 2.x: `execute.after` carries `status`, `result.metadata.exit`, the call
    // description from `input`, and any timing the tool reported.
    const { hooks } = await captureSetup()
    const v2 = {
      ...v2Event("make"),
      input: { command: "make", description: "build the crate" },
      status: "completed",
      result: {
        content: raw,
        metadata: { exit: 2, durationMs: 1234 },
      },
    }
    await hooks["execute.after"](v2)
    const forwarded2 = JSON.parse(v2.result.content)
    assert.deepEqual(forwarded2, {
      tool: "shell",
      command: "make",
      status: "completed",
      exit: 2,
      description: "build the crate",
      duration_ms: 1234,
      // The stdout envelope is opt-in from this side.
      expect: { envelope: 1 },
    })

    // 1.x: no status field; exit code and description live on the output.
    const { hooks: v1Hooks } = await captureServer()
    const v1 = {
      title: "make",
      output: raw,
      metadata: { exit: 1, time: { start: 10, end: 45 } },
      args: { command: "make", description: "build the crate" },
    }
    await v1Hooks["tool.execute.after"](v1Input, v1)
    const forwarded1 = JSON.parse(v1.output)
    assert.deepEqual(forwarded1, {
      tool: "bash",
      command: "make",
      exit: 1,
      description: "build the crate",
      duration_ms: 35,
      expect: { envelope: 1 },
    })
    // 1.x reports no status, and the plugin must not invent one.
    assert.equal("status" in forwarded1, false)
  } finally {
    delete process.env.MOCK_ECHO_PAYLOAD
  }
})

test("durationMsOf reads the shapes a tool may report timing in", () => {
  assert.equal(durationMsOf({ durationMs: 12 }), 12)
  assert.equal(durationMsOf({ duration_ms: 7 }), 7)
  assert.equal(durationMsOf({ time: { start: 100, end: 160 } }), 60)
  assert.equal(durationMsOf({ time: { end: 5 } }), undefined)
  assert.equal(durationMsOf({ exit: 0 }), undefined)
  assert.equal(durationMsOf(null), undefined)
  assert.equal(durationMsOf("nope"), undefined)
})

test("the stdout envelope is parsed, its note appended, and unknown versions fall back to text", async () => {
  const raw = "raw build output ".repeat(40)

  // 1. Current binary: `{"v":1,"output":…,"append":…}`. The note is appended
  // to the content the model sees, never substituted for it.
  try {
    process.env.MOCK_AFTER_ENVELOPE = "1"
    const { hooks } = await captureServer()
    const output = { title: "make", output: raw, metadata: {} }
    await hooks["tool.execute.after"](v1Input, output)
    assert.equal(output.output, "compressed:bash\nNOTE: reread before editing")
  } finally {
    delete process.env.MOCK_AFTER_ENVELOPE
  }

  // 2. A binary from before the envelope prints the replacement text alone.
  // It still replaces the output.
  const legacy = { title: "make", output: raw, metadata: {} }
  await (await captureServer())["hooks"]["tool.execute.after"](v1Input, legacy)
  assert.equal(legacy.output, "compressed:bash")

  // 3. An envelope version this plugin does not know is read as raw text, not
  // parsed. Here that text is larger than the tool's output, so the result is
  // left exactly as it was; `parseAfterEnvelope` below covers the returned
  // bytes.
  try {
    process.env.MOCK_AFTER_UNKNOWN_V = "1"
    const unknown = { title: "make", output: "tiny", metadata: {} }
    await (await captureServer())["hooks"]["tool.execute.after"](v1Input, unknown)
    assert.equal(unknown.output, "tiny")
  } finally {
    delete process.env.MOCK_AFTER_UNKNOWN_V
  }
})

test("parseAfterEnvelope keeps the three stdout shapes apart", () => {
  assert.deepEqual(parseAfterEnvelope('{"v":1,"output":"a","append":"note"}'), {
    output: "a",
    append: "note",
  })
  // `append` absent or empty: nothing to add, no note.
  assert.deepEqual(parseAfterEnvelope('{"v":1,"output":"a"}'), { output: "a", append: "" })
  assert.deepEqual(parseAfterEnvelope('{"v":1,"output":"a","append":""}'), {
    output: "a",
    append: "",
  })
  // Version skew and plain text both keep the bytes as the replacement text.
  const future = '{"v":2,"output":"a"}'
  assert.deepEqual(parseAfterEnvelope(future), { output: future, append: "" })
  assert.deepEqual(parseAfterEnvelope("plain replacement"), {
    output: "plain replacement",
    append: "",
  })
  // A v1 object with no usable output is not an envelope either.
  assert.deepEqual(parseAfterEnvelope('{"v":1}'), { output: '{"v":1}', append: "" })
})

test("tryCompressOutput accepts only a strictly smaller result", async () => {
  assert.equal(await tryCompressOutput("bash", { command: "make" }, ""), null)
  assert.equal(await tryCompressOutput("", {}, "raw build output"), null)
  assert.equal(await tryCompressOutput("bash", { command: "make" }, 42), null)
  // Mock answer `compressed:bash` is longer than `short`, so it is refused.
  assert.equal(await tryCompressOutput("bash", { command: "make" }, "short"), null)
  assert.equal(
    await tryCompressOutput("bash", { command: "make" }, "raw build output"),
    "compressed:bash"
  )
})

test("argv is exact and shell-free, and the agent is forwarded", async () => {
  process.env.MOCK_ECHO = "1"
  try {
    const { hook } = await captureSetup()
    const withAgent = v2Event("ls -la && rm -rf /")
    await hook(withAgent)
    // `agent` is OpenCode 2.x's event.agent, which rtk applies as
    // agent.<name>.permission — without it an agent-scoped ask on `ls *` gets
    // silenced and an agent deny on `ls -la` never sees the command.
    assert.equal(withAgent.input.command, '["opencode","--agent","build","ls -la && rm -rf /"]')

    const { hooks } = await captureServer()
    const noAgent = v1Output("ls -la && rm -rf /")
    // 1.x sends no agent field, so that path stays root-only.
    await hooks["tool.execute.before"](v1Input, noAgent)
    assert.equal(noAgent.args.command, '["opencode","ls -la && rm -rf /"]')
  } finally {
    delete process.env.MOCK_ECHO
  }
})

test("an rtk without `hook opencode` registers nothing", async (t) => {
  const warnings = []
  const realWarn = console.warn
  console.warn = (message) => warnings.push(String(message))
  try {
    // (a) nothing named rtk on PATH, RTK_BIN, or candidate directories.
    // Isolated HOME ensures developer's ~/.cargo/bin is not picked up.
    process.env.PATH = emptyDir
    process.env.HOME = emptyDir
    process.env.USERPROFILE = emptyDir
    delete process.env.RTK_BIN
    _resetCachedRtkPath()
    // The system-wide candidates (Homebrew, /usr/local/bin, …) cannot be
    // redirected; a machine with rtk installed there has nothing to assert here.
    const systemRtk = candidateRtkDirs().map((d) => join(d, BIN)).find((p) => existsSync(p))
    if (systemRtk) {
      t.diagnostic(`(a) skipped: ${systemRtk} exists`)
    } else {
      assert.equal(resolveRtkPath(), null)
      assert.deepEqual(await captureSetup().then((c) => c.names), [])
      assert.deepEqual(await captureSetup().then((c) => c.shellHooks), [])
      assert.deepEqual((await captureServer()).names, [])
    }

    // (b) an rtk too old for the subcommand: `hook opencode --help` exits 2.
    process.env.PATH = `${mockDir}${delimiter}${savedPath}`
    process.env.MOCK_NO_SUB = "1"
    _resetCachedRtkPath()
    assert.equal(resolveRtkPath(), mockBin())
    assert.equal(await probeRtkHookOpencode(mockBin()), false)
    assert.deepEqual(await captureSetup().then((c) => c.names), [])
    assert.deepEqual(await captureSetup().then((c) => c.shellHooks), [])
    assert.deepEqual((await captureServer()).names, [])
    assert.match(warnings.join("\n"), /no .*hook opencode. *subcommand/)
  } finally {
    delete process.env.MOCK_NO_SUB
    process.env.PATH = `${mockDir}${delimiter}${savedPath}`
    console.warn = realWarn
    _resetCachedRtkPath()
  }
})

test("the `hook opencode --help` probe is asked once per binary", async () => {
  const log = join(mockDir, "probes")
  writeFileSync(log, "")
  process.env.MOCK_PROBE_LOG = log
  _resetCachedRtkPath()
  try {
    assert.equal(await probeRtkHookOpencode(mockBin()), true)
    assert.equal(await probeRtkHookOpencode(mockBin()), true)
    assert.equal(readFileSync(log, "utf8").trim().split("\n").length, 1)
  } finally {
    delete process.env.MOCK_PROBE_LOG
    _resetCachedRtkPath()
  }
})

test("a pipeline with no after-tool rule registers no after hook", async () => {
  // The probe answers `active: false`, so no process is spawned per tool call
  // for a rule set that cannot match.
  process.env.MOCK_PROBE_STATE = "inactive"
  _resetCachedRtkPath()
  try {
    assert.deepEqual(await probeRtkHookOpencodeAfter(mockBin()), {
      capable: true,
      active: false,
    })
    assert.deepEqual((await captureSetup()).names, ["execute.before"])
    assert.deepEqual((await captureServer()).names, ["shell.env", "tool.execute.before"])

    // An active pipeline still registers both paths.
    process.env.MOCK_PROBE_STATE = "active"
    _resetCachedRtkPath()
    assert.deepEqual((await captureSetup()).names, ["execute.before", "execute.after"])
    assert.deepEqual((await captureServer()).names, [
      "shell.env",
      "tool.execute.before",
      "tool.execute.after",
    ])
  } finally {
    delete process.env.MOCK_PROBE_STATE
    _resetCachedRtkPath()
  }
})

test("an rtk that does not know --probe still registers the after hook", async () => {
  // `--probe` exits 2 on a binary from before this flag. Registration is what
  // every earlier release did, so the plugin falls back to it rather than
  // turning compression off.
  for (const unusable of ["MOCK_PROBE_UNSUPPORTED", "MOCK_PROBE_GARBAGE"]) {
    process.env[unusable] = "1"
    _resetCachedRtkPath()
    try {
      assert.equal(
        (await probeRtkHookOpencodeAfter(mockBin())).active,
        true,
        `${unusable}: registration is the fallback`
      )
      assert.deepEqual((await captureSetup()).names, ["execute.before", "execute.after"])
    } finally {
      delete process.env[unusable]
      _resetCachedRtkPath()
    }
  }
})

test("an rtk without `hook opencode-after` keeps rewriting and skips compression", async () => {
  process.env.MOCK_NO_AFTER = "1"
  _resetCachedRtkPath()
  try {
    assert.equal(await probeRtkHookOpencode(mockBin()), true)
    assert.deepEqual(await probeRtkHookOpencodeAfter(mockBin()), { capable: false, active: false })

    // The before path still registers; only the after hook is absent.
    const { names } = await captureSetup()
    assert.deepEqual(names, ["execute.before"])
    assert.deepEqual((await captureServer()).names, ["shell.env", "tool.execute.before"])
  } finally {
    delete process.env.MOCK_NO_AFTER
    _resetCachedRtkPath()
  }
})

test("RTK_DISABLED=1 passes commands through with a live rtk behind it", async () => {
  delete process.env.RTK_DISABLED
  const { hooks } = await captureServer()
  const live = v1Output("ls -la")
  await hooks["tool.execute.before"](v1Input, live)
  assert.equal(live.args.command, "rtk ls -la")

  try {
    // Only the exact value "1" disables it. "0" and "true" are not the
    // documented form, and honouring them would silently kill the plugin for
    // anyone who exports RTK_DISABLED=true in .envrc.
    for (const value of ["0", "true"]) {
      process.env.RTK_DISABLED = value
      const probed = v1Output("ls -la")
      await hooks["tool.execute.before"](v1Input, probed)
      assert.equal(probed.args.command, "rtk ls -la")
    }

    process.env.RTK_DISABLED = "1"
    const off = v1Output("ls -la")
    await hooks["tool.execute.before"](v1Input, off)
    assert.equal(off.args.command, "ls -la")
  } finally {
    delete process.env.RTK_DISABLED
  }
})

test("resolveRtkPath skips a directory named rtk", () => {
  const decoy = mkdtempSync(join(tmpdir(), "rtk-opencode-decoy-"))
  mkdirSync(join(decoy, BIN))
  process.env.PATH = `${decoy}${delimiter}${mockDir}${delimiter}${savedPath}`
  _resetCachedRtkPath()
  try {
    // execFile on a directory fails, which would disable the plugin for the
    // whole session.
    assert.equal(resolveRtkPath(), mockBin())
  } finally {
    process.env.PATH = `${mockDir}${delimiter}${savedPath}`
    _resetCachedRtkPath()
    rmSync(decoy, { recursive: true, force: true })
  }
})

test("a non-string command never reaches the binary", async () => {
  let touched = false
  const sneaky = {
    toString() {
      touched = true
      return "ls -la"
    },
  }
  // The guard has to reject on type, before anything stringifies the value.
  assert.equal(await tryRewriteCommand("shell", sneaky), null)
  assert.equal(touched, false)
})

test("tryRewriteCommand guards the tool name and the command shape", async () => {
  assert.equal(await tryRewriteCommand("read", "ls -la"), null)
  assert.equal(await tryRewriteCommand("BASH", 42), null)
  assert.equal(await tryRewriteCommand("shell", "   "), null)
  // lowercased, so the real tool names match
  assert.equal(await tryRewriteCommand("SHELL", "ls -la"), "rtk ls -la")
})

test("hookTimeoutMs covers a classifier by default and honours the env var", () => {
  const saved = process.env.RTK_OPENCODE_HOOK_TIMEOUT_MS
  try {
    delete process.env.RTK_OPENCODE_HOOK_TIMEOUT_MS
    // A classifier defaults to 8 s; the budget must not kill it at 3 s as the
    // old hard-coded value did.
    assert.equal(hookTimeoutMs(), 15000)
    assert.ok(hookTimeoutMs() > 8000)

    process.env.RTK_OPENCODE_HOOK_TIMEOUT_MS = "25000"
    assert.equal(hookTimeoutMs(), 25000)

    // Unusable values fall back to the default instead of disabling the
    // timeout: an unbounded spawn would hang the tool call.
    for (const bad of ["", "0", "-5", "abc", "NaN", "Infinity"]) {
      process.env.RTK_OPENCODE_HOOK_TIMEOUT_MS = bad
      assert.equal(hookTimeoutMs(), 15000, bad)
    }

    // Past 2^31-1 a setTimeout fires after ~1 ms instead of after the delay, so
    // an over-large value has to clamp — not fall back, and never reach the
    // timer as-is.
    process.env.RTK_OPENCODE_HOOK_TIMEOUT_MS = "9999999999"
    assert.equal(hookTimeoutMs(), 2 ** 31 - 1)
    assert.ok(hookTimeoutMs() <= 2 ** 31 - 1)
  } finally {
    if (saved === undefined) delete process.env.RTK_OPENCODE_HOOK_TIMEOUT_MS
    else process.env.RTK_OPENCODE_HOOK_TIMEOUT_MS = saved
  }
})

test("a timed-out hook warns once, never per call", async () => {
  const warnings = []
  const realWarn = console.warn
  console.warn = (message) => warnings.push(String(message))
  const saved = process.env.RTK_OPENCODE_HOOK_TIMEOUT_MS
  try {
    // The variable is only the default; a caller passing its own budget must
    // see the timeout that actually fired, not the environment's value.
    process.env.RTK_OPENCODE_HOOK_TIMEOUT_MS = "15000"
    _resetCachedRtkPath()

    // Both transports, several times: the warning is about the configuration,
    // not about the particular call.
    assert.equal(await runHookOpencode(mockBin(), "sleep", undefined, 100), null)
    assert.equal(await runHookOpencode(mockBin(), "sleep", undefined, 100), null)
    assert.equal(
      await runHookOpencodeAfter(
        mockBin(),
        JSON.stringify({ tool: "bash", args: {}, output: "sleep-after" }),
        100
      ),
      null
    )

    const timeouts = warnings.filter((w) => /timed out/.test(w))
    assert.equal(timeouts.length, 1, warnings.join("\n"))
    assert.match(timeouts[0], /RTK_OPENCODE_HOOK_TIMEOUT_MS/)
    assert.match(timeouts[0], /100 ms/)
  } finally {
    console.warn = realWarn
    if (saved === undefined) delete process.env.RTK_OPENCODE_HOOK_TIMEOUT_MS
    else process.env.RTK_OPENCODE_HOOK_TIMEOUT_MS = saved
    _resetCachedRtkPath()
  }
})

test("runHookOpencode fails open on anything unusable", async () => {
  assert.equal(await runHookOpencode(mockBin(), "garbage"), null)
  assert.equal(await runHookOpencode(mockBin(), "empty"), null)
  assert.equal(await runHookOpencode(mockBin(), "fail"), null)
  assert.equal(await runHookOpencode(mockBin(), "sleep", undefined, 100), null)
})

test("candidate probing and shell PATH injection for rtk outside PATH (#4462)", async () => {
  const customHome = mkdtempSync(join(tmpdir(), "rtk-opencode-home-"))
  const cargoBinDir = join(customHome, ".cargo", "bin")
  mkdirSync(cargoBinDir, { recursive: true })
  writeFileSync(join(cargoBinDir, "package.json"), '{"type":"commonjs"}')
  writeFileSync(join(cargoBinDir, "hook"), MOCK)
  const cargoRtk = join(cargoBinDir, BIN)
  installMockBin(cargoRtk)

  const customDir = mkdtempSync(join(tmpdir(), "rtk-opencode-custom-"))
  writeFileSync(join(customDir, "package.json"), '{"type":"commonjs"}')
  writeFileSync(join(customDir, "hook"), MOCK)
  const envRtk = join(customDir, BIN)
  installMockBin(envRtk)

  try {
    // 1. rtk only in $HOME/.cargo/bin (PATH empty):
    // Bare command, chained command, and directory cd all come back as rtk output
    process.env.PATH = emptyDir
    process.env.HOME = customHome
    process.env.USERPROFILE = customHome
    delete process.env.RTK_BIN
    _resetCachedRtkPath()

    assert.equal(resolveRtkPath(), cargoRtk)
    assert.equal(await tryRewriteCommand("shell", "ls -la"), "rtk ls -la")
    assert.equal(await tryRewriteCommand("shell", "ls -la && git status"), "rtk ls -la && rtk git status")
    assert.equal(await tryRewriteCommand("shell", "cd sub && ls -la"), "cd sub && rtk ls -la")

    // The shell hooks append the resolved directory to the shell's PATH
    const v2Shell = { env: { PATH: "/bin" } }
    const { shellHook } = await captureSetup()
    shellHook(v2Shell)
    assert.equal(v2Shell.env.PATH, `/bin${delimiter}${cargoBinDir}`)

    const v1Shell = { env: { PATH: "/bin" } }
    const { hooks } = await captureServer()
    hooks["shell.env"]({}, v1Shell)
    assert.equal(v1Shell.env.PATH, `/bin${delimiter}${cargoBinDir}`)

    // 2. rtk only at RTK_BIN:
    process.env.PATH = emptyDir
    process.env.HOME = emptyDir
    process.env.USERPROFILE = emptyDir
    process.env.RTK_BIN = envRtk
    _resetCachedRtkPath()

    assert.equal(resolveRtkPath(), envRtk)
    assert.equal(await tryRewriteCommand("shell", "ls -la"), "rtk ls -la")
    assert.equal(await tryRewriteCommand("shell", "ls -la && git status"), "rtk ls -la && rtk git status")

    const envShell = { env: { PATH: "/usr/bin" } }
    const { shellHook: envShellHook } = await captureSetup()
    envShellHook(envShell)
    assert.equal(envShell.env.PATH, `/usr/bin${delimiter}${customDir}`)

    // RTK_BIN is the explicit choice: it comes before ~/.cargo/bin
    process.env.HOME = customHome
    process.env.USERPROFILE = customHome
    _resetCachedRtkPath()
    assert.equal(resolveRtkPath(), envRtk)
    process.env.HOME = emptyDir
    process.env.USERPROFILE = emptyDir

    // 3. An rtk on PATH comes before RTK_BIN and before ~/.cargo/bin: the shell
    // hooks only append, so the PATH one is the rtk every rewrite runs, and it
    // has to be the one that probes and judges the command.
    process.env.PATH = mockDir
    _resetCachedRtkPath()
    assert.equal(resolveRtkPath(), mockBin())
    delete process.env.RTK_BIN
    process.env.HOME = customHome
    process.env.USERPROFILE = customHome
    _resetCachedRtkPath()
    assert.equal(resolveRtkPath(), mockBin())
    process.env.HOME = emptyDir
    process.env.USERPROFILE = emptyDir

    // RTK_BIN is skipped where the shell cannot reach it as a bare `rtk` once
    // its directory is appended: a file with another name, a relative path
    // (this test runs in mockDir, where `rtk` exists). Asserted as "not
    // RTK_BIN" rather than null, since a system-wide rtk (/usr/bin,
    // /opt/homebrew/bin) would be the next candidate.
    const renamed = join(customDir, process.platform === "win32" ? "rtk-nightly.EXE" : "rtk-nightly")
    installMockBin(renamed)
    process.env.PATH = emptyDir
    for (const bin of [renamed, BIN]) {
      process.env.RTK_BIN = bin
      _resetCachedRtkPath()
      assert.notEqual(resolveRtkPath(), bin, bin)
    }

    // 4. rtk on PATH:
    delete process.env.RTK_BIN
    process.env.PATH = mockDir
    _resetCachedRtkPath()
    assert.equal(resolveRtkPath(), mockBin())
    assert.equal(await tryRewriteCommand("shell", "ls -la"), "rtk ls -la")

    // If directory already in PATH, appendRtkDirToPath does not duplicate it
    const alreadyOnPath = { env: { PATH: `/bin${delimiter}${mockDir}` } }
    const { shellHook: pathShellHook } = await captureSetup()
    pathShellHook(alreadyOnPath)
    assert.equal(alreadyOnPath.env.PATH, `/bin${delimiter}${mockDir}`)

    // 5. A directory at RTK_BIN is skipped, even one named rtk
    const decoyParent = mkdtempSync(join(tmpdir(), "rtk-opencode-dir-"))
    const decoyDir = join(decoyParent, BIN)
    mkdirSync(decoyDir)
    process.env.PATH = emptyDir
    process.env.RTK_BIN = decoyDir
    _resetCachedRtkPath()
    assert.notEqual(resolveRtkPath(), decoyDir)
    rmSync(decoyParent, { recursive: true, force: true })
  } finally {
    process.env.PATH = `${mockDir}${delimiter}${savedPath}`
    process.env.HOME = emptyDir
    process.env.USERPROFILE = emptyDir
    delete process.env.RTK_BIN
    _resetCachedRtkPath()
    rmSync(customHome, { recursive: true, force: true })
    rmSync(customDir, { recursive: true, force: true })
  }
})

// A mock rtk that `cd`, `&&` and `;` can reach: the binary plus the `hook`
// script it runs, as in `before()`.
function installRtk(dir) {
  mkdirSync(dir, { recursive: true })
  writeFileSync(join(dir, "package.json"), '{"type":"commonjs"}')
  writeFileSync(join(dir, "hook"), MOCK)
  installMockBin(join(dir, BIN))
  return join(dir, BIN)
}

// The PATH a launcher that lacks rtk's directory hands OpenCode: the system
// dirs on POSIX (for `env`), nothing rtk-related on Windows, where cmd's
// builtins need no PATH.
const launcherPath = () => (process.platform === "win32" ? emptyDir : "/usr/bin:/bin")
// Windows hands a GUI-launched process `Path`, not `PATH`.
const PATH_KEY = process.platform === "win32" ? "Path" : "PATH"
function setLauncherPath() {
  delete process.env.PATH
  process.env[PATH_KEY] = launcherPath()
}

// Where `rtk hook opencode` puts rtk in a rewrite: not only at the start
// (the rows in the #4507 review). `env` stands for wrappers like `timeout`
// that exec rtk off the PATH they inherit. Each run of the mock prints one
// `rtk-mock`.
const H = "rtk hook opencode --help"
const SHAPES =
  process.platform === "win32"
    ? [[H, 1], [`cd . && ${H}`, 1], [`${H} && ${H}`, 2], [`${H} & ${H}`, 2]]
    : [[H, 1], [`cd . && ${H}`, 1], [`FOO=1 ${H}`, 1], [`${H} && ${H}`, 2], [`${H}; ${H}`, 2], [`env ${H}`, 1]]

// What OpenCode 1.x does with the `shell.env` output: spread it over its own
// environment and spawn the command through a shell. `cwd` holds the mock's
// `hook` script but no rtk, because cmd.exe looks in the current directory
// before PATH.
function runInShell(command, shellEnv, cwd) {
  try {
    return execSync(command, {
      cwd,
      env: { ...process.env, ...shellEnv },
      encoding: "utf8",
      stdio: ["ignore", "pipe", "pipe"],
      windowsHide: true,
    })
  } catch (error) {
    return String(error.stdout ?? "")
  }
}

test("rtk outside PATH: every rtk of a rewrite runs in the shell the hooks set up (#4462)", async (t) => {
  // The launcher PATH keeps /usr/bin for `env`; a machine with rtk installed
  // there resolves that one instead, and has nothing to assert here.
  const launcherRtk = launcherPath().split(delimiter).map((d) => join(d, BIN)).find((p) => existsSync(p))
  if (launcherRtk) return t.skip(`${launcherRtk} exists`)
  const home = mkdtempSync(join(tmpdir(), "rtk-opencode-home-"))
  const elsewhere = mkdtempSync(join(tmpdir(), "rtk-opencode-custom-"))
  const shellCwd = mkdtempSync(join(tmpdir(), "rtk-opencode-cwd-"))
  writeFileSync(join(shellCwd, "package.json"), '{"type":"commonjs"}')
  writeFileSync(join(shellCwd, "hook"), MOCK)
  const installs = [
    ["~/.cargo/bin", () => installRtk(join(home, ".cargo", "bin"))],
    ["~/.local/bin", () => installRtk(join(home, ".local", "bin"))],
    ["RTK_BIN", () => (process.env.RTK_BIN = installRtk(elsewhere))],
  ]
  try {
    process.env.HOME = home
    process.env.USERPROFILE = home
    for (const [where, install] of installs) {
      rmSync(join(home, ".cargo"), { recursive: true, force: true })
      rmSync(join(home, ".local"), { recursive: true, force: true })
      delete process.env.RTK_BIN
      const bin = install()
      setLauncherPath()
      _resetCachedRtkPath()
      assert.equal(resolveRtkPath(), bin, where)

      // OpenCode 1.x hands `shell.env` an empty env (2.x passes its whole
      // environment, PATH included, which the test above covers): the hook has
      // to carry OpenCode's own PATH over, not replace it with rtk's directory alone,
      // and under the key OpenCode's environment already uses, so spreading
      // one over the other leaves a single PATH.
      const { shellHook } = await captureSetup()
      const v2 = { env: {} }
      shellHook(v2)
      const { hooks } = await captureServer()
      const v1 = { env: {} }
      hooks["shell.env"]({ cwd: mockDir }, v1)
      assert.deepEqual(v1.env, v2.env, where)
      assert.deepEqual(v2.env, { [PATH_KEY]: `${launcherPath()}${delimiter}${dirname(bin)}` }, where)

      for (const [command, runs] of SHAPES) {
        const out = runInShell(command, v2.env, shellCwd)
        assert.equal(out.split("rtk-mock").length - 1, runs, `${where}: ${command}\n${out}`)
      }
    }
  } finally {
    process.env.PATH = `${mockDir}${delimiter}${savedPath}`
    process.env.HOME = emptyDir
    process.env.USERPROFILE = emptyDir
    delete process.env.RTK_BIN
    _resetCachedRtkPath()
    rmSync(home, { recursive: true, force: true })
    rmSync(elsewhere, { recursive: true, force: true })
    rmSync(shellCwd, { recursive: true, force: true })
  }
})

test("OpenCode judges rtk's answer as rtk judged it, wherever rtk lives (#4195, #4462)", async () => {
  // `rtk hook opencode` only answers a rewrite whose verdict under OpenCode's
  // rules (`rtk *` included) matches the typed command's. OpenCode then
  // evaluates whatever string the hook leaves, so that string has to be rtk's
  // answer byte for byte, the same one an rtk on PATH gets, and never an
  // absolute path that a rule naming `rtk` no longer matches.
  const home = mkdtempSync(join(tmpdir(), "rtk-opencode-home-"))
  const elsewhere = mkdtempSync(join(tmpdir(), "rtk-opencode-custom-"))
  const commands = ["ls -la", "cd sub && ls -la", "ls -la && git status", "unchanged"]
  const expected = ["rtk ls -la", "cd sub && rtk ls -la", "rtk ls -la && rtk git status", "unchanged"]
  const installs = [
    ["PATH", () => (process.env.PATH = mockDir)],
    ["~/.cargo/bin", () => installRtk(join(home, ".cargo", "bin"))],
    ["RTK_BIN", () => (process.env.RTK_BIN = installRtk(elsewhere))],
  ]
  try {
    process.env.HOME = home
    process.env.USERPROFILE = home
    for (const [where, install] of installs) {
      rmSync(join(home, ".cargo"), { recursive: true, force: true })
      delete process.env.RTK_BIN
      process.env.PATH = emptyDir
      install()
      _resetCachedRtkPath()

      const { hook } = await captureSetup()
      const { hooks } = await captureServer()
      for (const [i, command] of commands.entries()) {
        const v2 = v2Event(command)
        await hook(v2)
        assert.equal(v2.input.command, expected[i], `${where}, 2.x: ${command}`)
        const v1 = v1Output(command)
        await hooks["tool.execute.before"](v1Input, v1)
        assert.equal(v1.args.command, expected[i], `${where}, 1.x: ${command}`)
      }
    }
  } finally {
    process.env.PATH = `${mockDir}${delimiter}${savedPath}`
    process.env.HOME = emptyDir
    process.env.USERPROFILE = emptyDir
    delete process.env.RTK_BIN
    _resetCachedRtkPath()
    rmSync(home, { recursive: true, force: true })
    rmSync(elsewhere, { recursive: true, force: true })
  }
})
