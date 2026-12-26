import assert from "node:assert/strict"
import test from "node:test"
import register from "./rtk.ts"

test("Pi leaves oversized commands alone without hiding unrelated errors", async t => {
  const warn = t.mock.method(console, "warn", () => {})
  const handlers = {}
  let failure
  await register({
    on(name, callback) { handlers[name] = callback },
    async exec(_, args) {
      if (args[0] === "--version") return { code: 0, stdout: "rtk 1.4.0" }
      if (failure === null) throw null
      if (failure) throw Object.assign(new Error("spawn failed"), { code: failure })
      return { code: 3, stdout: "rtk git status" }
    },
  })

  async function run(command, code) {
    failure = code
    const input = { command }
    await handlers.tool_call({ toolName: "bash", input }, {})
    return input.command
  }

  const long = "git status " + "a".repeat(33000)
  assert.equal(await run(long, "ENAMETOOLONG"), long)
  assert.equal(warn.mock.callCount(), 0)
  assert.equal(await run("git status", "ENOENT"), "git status")
  assert.equal(warn.mock.callCount(), 1)
  assert.equal(await run("git status", null), "git status")
  assert.equal(warn.mock.callCount(), 2)
  assert.equal(await run("git status"), "rtk git status")
})
