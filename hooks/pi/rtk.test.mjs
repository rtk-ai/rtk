import test from "node:test"
import assert from "node:assert/strict"
import registerRtk from "./rtk.ts"

// Loads the extension with a stubbed `pi.exec` and returns what the user sees.
async function load(probe) {
  const handlers = new Map()
  const calls = []
  const statuses = []
  const warnings = []
  const pi = {
    on: (event, handler) => handlers.set(event, handler),
    exec: async (cmd, args, options) => {
      calls.push({ cmd, args, options })
      return args[0] === "--version"
        ? probe()
        : { code: 0, stdout: "rtk git status\n", stderr: "", killed: false }
    },
  }

  const originalWarn = console.warn
  console.warn = (message) => warnings.push(message)
  try {
    await registerRtk(pi)
  } finally {
    console.warn = originalWarn
  }
  handlers.get("session_start")({}, { ui: { setStatus: (_key, text) => statuses.push(text) } })
  return { handlers, calls, statuses, warnings }
}

const failures = [
  {
    name: "a timed-out probe (OMP)",
    probe: () => ({ code: -1, stdout: "", stderr: "", killed: true }),
    reason: "rtk --version timed out after 10s",
  },
  {
    name: "a timed-out probe whose exit code reads as success",
    probe: () => ({ code: 0, stdout: "", stderr: "", killed: true }),
    reason: "rtk --version timed out after 10s",
  },
  {
    name: "a nonzero exit",
    probe: () => ({ code: 7, stdout: "", stderr: "boom", killed: false }),
    reason: "rtk --version exited with code 7",
  },
  {
    name: "a missing binary (Pi resolves with the spawn error in stderr)",
    probe: () => ({ code: 1, stdout: "", stderr: "spawn rtk ENOENT", killed: false }),
    reason: "rtk binary not found in PATH",
  },
  {
    name: "a missing binary (OMP throws)",
    probe: () => {
      throw new Error('Executable not found in $PATH: "rtk"')
    },
    reason: "rtk binary not found in PATH",
  },
  {
    name: "any other thrown error",
    probe: () => {
      throw new Error("spawn rtk EACCES")
    },
    reason: "rtk --version failed: spawn rtk EACCES",
  },
]

for (const { name, probe, reason } of failures) {
  test(`reports ${name}`, async () => {
    const { handlers, statuses, warnings } = await load(probe)
    assert.deepEqual(statuses, [`RTK disabled: ${reason}`])
    assert.deepEqual(warnings, [`[rtk] ${reason} — extension disabled`])
    assert.equal(handlers.has("tool_call"), false)
  })
}

test("a healthy probe enables rewriting and has a larger budget than a rewrite", async () => {
  const { handlers, calls, statuses, warnings } = await load(() => ({
    code: 0,
    stdout: "rtk 1.4.0\n",
    stderr: "",
    killed: false,
  }))
  assert.deepEqual(statuses, [])
  assert.deepEqual(warnings, [])

  const event = { toolName: "bash", input: { command: "git status" } }
  await handlers.get("tool_call")(event, {})
  assert.equal(event.input.command, "rtk git status")

  const [probe, rewrite] = calls
  assert.ok(probe.options.timeout > rewrite.options.timeout)
})
