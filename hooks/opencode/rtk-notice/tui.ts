import { execFile } from "node:child_process"

import { resolveRtkPath } from "../rtk"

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
      } catch {}
    })
  },
}

export default RtkNoticePlugin
