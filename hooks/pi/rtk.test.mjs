import test from "node:test"
import assert from "node:assert/strict"
import RtkPiExtension from "./rtk.ts"

// Exercises the extension through the ExtensionAPI a Pi/OMP host injects.
// `exec` answers like `rtk rewrite` does: exit 3 with the rewritten command,
// or exit 1 with no output when there is nothing to rewrite.
async function loadExtension(rewrites) {
  const calls = []
  const handlers = new Map()
  const pi = {
    async exec(command, args, options) {
      calls.push({ command, args, options })
      if (args.length === 1 && args[0] === "--version") {
        return { code: 0, killed: false, stdout: "rtk 1.2.0\n", stderr: "" }
      }
      if (args[0] === "rewrite") {
        const input = args[args.length - 1]
        const rewritten = rewrites[input]
        if (rewritten === undefined) {
          return { code: 1, killed: false, stdout: "", stderr: "" }
        }
        return { code: 3, killed: false, stdout: `${rewritten}\n`, stderr: "" }
      }
      return { code: 1, killed: false, stdout: "", stderr: "" }
    },
    on(event, handler) {
      handlers.set(event, handler)
    },
  }

  await RtkPiExtension(pi)
  const toolCall = handlers.get("tool_call")
  assert.equal(typeof toolCall, "function", "extension must register a tool_call handler")
  const rewriteCalls = () => calls.filter(({ args }) => args[0] === "rewrite")
  return { toolCall, rewriteCalls }
}

async function runBash(toolCall, command) {
  const event = { toolName: "bash", input: { command } }
  await toolCall(event, { signal: undefined })
  return event.input.command
}

test("rewrites the rest of a chain that starts with an already wrapped command", async () => {
  const { toolCall, rewriteCalls } = await loadExtension({
    "rtk git status && git diff --stat": "rtk git status && rtk git diff --stat",
  })

  const command = await runBash(toolCall, "rtk git status && git diff --stat")

  assert.equal(command, "rtk git status && rtk git diff --stat")
  const calls = rewriteCalls()
  assert.equal(calls.length, 1)
  assert.deepEqual(calls[0].args, ["rewrite", "--", "rtk git status && git diff --stat"])
})

test("delegates an already wrapped standalone command without changing it", async () => {
  // rtk rewrite answers exit 3 with the same command for an rtk-prefixed input.
  const { toolCall, rewriteCalls } = await loadExtension({
    "rtk git status": "rtk git status",
  })

  const command = await runBash(toolCall, "rtk git status")

  assert.equal(command, "rtk git status")
  assert.equal(rewriteCalls().length, 1)
})

test("leaves a fully wrapped chain unchanged when rtk reports no rewrite", async () => {
  const { toolCall, rewriteCalls } = await loadExtension({})

  const command = await runBash(toolCall, "rtk git status && rtk git diff --stat")

  assert.equal(command, "rtk git status && rtk git diff --stat")
  assert.equal(rewriteCalls().length, 1)
})

test("still rewrites an unwrapped chain", async () => {
  const { toolCall } = await loadExtension({
    "git status && git diff --stat": "rtk git status && rtk git diff --stat",
  })

  assert.equal(
    await runBash(toolCall, "git status && git diff --stat"),
    "rtk git status && rtk git diff --stat"
  )
})
