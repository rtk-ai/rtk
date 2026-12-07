import { execFile } from "node:child_process"

import { resolveRtkPath } from "../rtk"

// RTK OpenCode TUI part — shows "a new rtk release is available" as a toast.
//
// OpenCode 2.x gives a plugin's server part (../rtk.ts) no way to reach the
// user: whatever it writes into a tool call ends up in the model's context.
// A toast is drawn by the TUI and never enters the session, so the notice
// costs no tokens and the model is never asked to upgrade anything.
//
// OpenCode 2.x loads a TUI part from a plugin directory's `tui.ts`, which is
// why this file sits in its own `rtk-notice/` directory next to `rtk.ts`.
// OpenCode 1.x loads only the files directly under `plugins/` and never sees
// it. The notice itself comes from `rtk hook notice`, which prints it once per
// release (the same record the agent hooks use) and nothing otherwise, and
// honors RTK_NO_UPDATE_CHECK. Any failure shows nothing.

const RtkNoticePlugin = {
  id: "rtk.notice",
  setup(context: any) {
    const bin = resolveRtkPath()
    if (!bin) return
    execFile(bin, ["hook", "notice"], { timeout: 5000, windowsHide: true }, (error, stdout) => {
      const message = String(stdout ?? "").trim()
      if (error || !message) return
      try {
        context?.ui?.toast?.show?.({ title: "rtk", message, variant: "info", duration: 10000 })
      } catch {
        // A TUI without toasts shows nothing rather than failing to start.
      }
    })
  },
}

export default RtkNoticePlugin
