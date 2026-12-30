// Hyper-0x: tells the session this OpenCode 2 window shows how to open more sessions.
export default {
  id: "hyper-0x.sessions",
  setup(context) {
    const told = new Set()
    // Runs on OpenCode's events: an interface that is missing or renamed means nothing happens.
    const tell = () => {
      try {
        const text = context.options.text
        const at = context.ui.router.current()
        const id = at?.type === "session" ? at.sessionID : undefined
        if (!text || !id || told.has(id)) return
        const c = context.client
        const entry = (c.session?.instructions ?? c.experimental?.session?.instructions)?.entry
        if (!entry) return
        // A failure forgets the session, so a later event tries again.
        Promise.resolve(entry.put({ sessionID: id, key: "hyper-0x", value: text })).catch(() => told.delete(id))
        told.add(id)
      } catch {}
    }
    tell()
    try {
      return context.data.listen(tell)
    } catch {}
  },
}
