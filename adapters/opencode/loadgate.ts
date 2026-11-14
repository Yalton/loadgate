// loadgate adapter for OpenCode. Installed by `loadgate install --harness
// opencode --apply` into ~/.config/opencode/plugin/loadgate.ts.
//
// Before each shell command it asks `loadgate hook pre`: a deny becomes a
// failed tool call whose text the model reads, and an allowed command is
// rewritten to run under `loadgate metered`, which records its CPU use.
// Any failure here lets the command run unchanged.
import { Plugin } from "@opencode/plugin"
import { execFile, execFileSync } from "node:child_process"

const LOADGATE = "__LOADGATE__"
const RECORD_ONLY = __RECORD_ONLY__
const SHELL_TOOLS = new Set(["shell", "bash"])

export default Plugin.define({
  id: "local.loadgate",
  async setup(ctx) {
    await ctx.tool.hook("execute.before", (event) => {
      if (!SHELL_TOOLS.has(event.tool)) return
      const command = event.input?.command
      if (typeof command !== "string" || !command.trim()) return
      let reply: any
      try {
        const args = ["hook", "pre", "--harness", "opencode", "--meter"]
        if (RECORD_ONLY) args.push("--record-only")
        const out = execFileSync(LOADGATE, args, {
          input: JSON.stringify({
            session_id: event.sessionID,
            cwd: event.input.workdir ?? ctx.location?.directory ?? process.cwd(),
            tool_input: { command },
          }),
          encoding: "utf8",
          timeout: 5000,
          stdio: ["pipe", "pipe", "ignore"],
        }).trim()
        if (!out) return
        reply = JSON.parse(out)
      } catch {
        return
      }
      if (reply?.decision === "deny") throw new Error(String(reply.reason))
      const rewritten = reply?.hookSpecificOutput?.tool_input?.command
      if (typeof rewritten === "string") event.input.command = rewritten
    })
    await ctx.tool.hook("execute.after", (event) => {
      if (!SHELL_TOOLS.has(event.tool)) return
      try {
        const child = execFile(LOADGATE, ["hook", "post"], { timeout: 5000 }, () => {})
        child.stdin?.end()
      } catch { /* folding the ledger must never fail a tool call */ }
    })
  },
})
