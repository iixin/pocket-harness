/**
 * Session deep link for the official DSH web shell.
 *
 * The shell keeps the selected Session in client state only — no URL routing —
 * so a phone launcher cannot open a Session by address. This browser plugin
 * adds exactly that: `?session=<id>` selects the Session through the public
 * `ctx.uiWorkspace.openSession()` action, then drops the parameter so a reload
 * does not re-force it.
 *
 * Selection is retention-based in this shell: the visible Session is the one
 * holding a `mainView` reference (`ui-session/src/client/index.ts:460-475`), and
 * `uiWorkspace.openSession` is what takes it (`navigation.ts:293-295,523-553`).
 */

window.__ModuleLoader__.load({
  id: 'dsh-plugin-session-link',
  factory: (require) => {
    const module = { exports: {} }
    const exports = module.exports
    Object.defineProperty(exports, Symbol.toStringTag, { value: 'Module' })

    const PARAM = 'session'
    const LOG = '[session-link]'
    /** Give up when the Session never appears in the list (deleted or foreign id). */
    const GIVE_UP_MS = 8000

    /** The requested Session id, or undefined when the URL has none. */
    function requestedSession() {
      try {
        const value = new URL(window.location.href).searchParams.get(PARAM)
        return value === null || value === '' ? undefined : value
      } catch {
        return undefined
      }
    }

    /** Remove the parameter from the address bar without adding history entries. */
    function stripParam() {
      try {
        const url = new URL(window.location.href)
        if (!url.searchParams.has(PARAM)) return
        url.searchParams.delete(PARAM)
        const search = url.searchParams.toString()
        window.history.replaceState(null, '', `${url.pathname}${search === '' ? '' : `?${search}`}${url.hash}`)
      } catch {
        // A URL we cannot rewrite is not worth failing the navigation over.
      }
    }

    /** Whether the Session list already knows this id. */
    function listed(ctx, sessionId) {
      try {
        const state = ctx.sessions?.list?.getSnapshot?.()
        if (state === undefined) return false
        if (state.byId?.[sessionId] !== undefined) return true
        // A pending list answers "not yet"; a ready one is authoritative.
        return state.phase !== 'pending' && state.phase !== 'loading'
      } catch {
        return false
      }
    }

    /**
     * Select the linked Session once the list can resolve it.
     * @param ctx - browser plugin context.
     */
    function apply(ctx) {
      const sessionId = requestedSession()
      if (sessionId === undefined) return

      ctx.effect(() => {
        let settled = false
        let inFlight = false
        let attempt = 0

        const finish = (result) => {
          if (settled) return
          settled = true
          if (result === 'opened') {
            stripParam()
            console.info(`${LOG} opened ${sessionId}`)
          } else {
            // Unknown id: drop it too, or every reload retries a dead link.
            stripParam()
            console.warn(`${LOG} gave up on ${sessionId}: ${result}`)
          }
        }

        const tryOpen = () => {
          // `openSession` writes Session state, which notifies this very
          // subscription synchronously; without this gate the retry re-enters
          // itself and overflows the stack.
          if (settled || inFlight) return
          attempt += 1
          if (!listed(ctx, sessionId)) {
            return
          }
          inFlight = true
          try {
            ctx.uiWorkspace.openSession(sessionId)
            finish('opened')
          } catch (error) {
            finish(`openSession failed: ${error?.message ?? error}`)
          } finally {
            inFlight = false
          }
        }

        // Retry on every list change, and once more after the deadline for the
        // unknown-id case.
        const dispose = ctx.sessions.list.subscribe(tryOpen)
        const giveUp = setTimeout(() => {
          if (!settled) finish(attempt === 0 ? 'list never loaded' : 'not in the list')
        }, GIVE_UP_MS)
        tryOpen()

        return () => {
          clearTimeout(giveUp)
          dispose()
        }
      }, 'session-link: ?session= deep link')
    }

    exports.apply = apply
    exports.inject = ['sessions', 'uiWorkspace']
    return module.exports
  },
})
