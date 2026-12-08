/**
 * Phase C's locally-realized mux streams.
 *
 * The Phase-A relay forwarded a browser `open` onto an upstream logical stream
 * and copied frames. Phase B kept the *stream lifecycle* here and chose the
 * source per endpoint. Phase C adds the offline answer path:
 *
 * | endpoint | first frame | then |
 * |---|---|---|
 * | `workspace/follow` | local `baseline` from the persisted registry | local `upsert`/`remove`/`order`/`archived`/`pinned`/`replace` frames emitted by registry mutations (including the Phase-C `workspace/*` writes) |
 * | `session/control` | upstream `baseline` (cached when it was read) **or** the local baseline offline | upstream `projection` frames **and** locally emitted projections |
 * | `session/follow` | upstream `snapshot` **or** the local snapshot for a locally-owned Session | upstream `event` / `assistant-stream` **or** local `event` frames from the local turn pipeline |
 * | `$events` | local `ready` (client id + host home) | upstream `emit`/`waterfall` frames when the upstream is reachable **and** local `api-session/added` emits; stays open quietly otherwise |
 * | `remoteAccess/follow` | cached upstream baseline (or `{owner:true}`) | upstream frames when reachable; stays open otherwise |
 * | `account/watch`, `terminal/watch`, `job/list` | the Phase-C degraded panel answer | stays open (whole-set semantics, no updates) |
 *
 * A conversation is served locally when the local turn pipeline owns it; an
 * index-only Session falls back to an empty local snapshot when the upstream is
 * unreachable (so the UI can open it and start a local turn). Errors never kill
 * the browser socket.
 */

import { homedir } from 'node:os'

import { PANEL_STREAMS, panelStream } from './panels.mjs'
import { HostCallError, isUpstreamUnavailable, localId } from './native.mjs'

/**
 * Minimal async queue used to merge an upstream item source with locally
 * generated frames without losing order or backpressure.
 */
class Channel {
  constructor() {
    /** @type {any[]} */
    this.items = []
    /** @type {Array<() => void>} */
    this.waiters = []
    this.done = false
    /** @type {unknown} */
    this.failure = undefined
  }

  /** @param {unknown} item */
  push(item) {
    if (this.done) return
    this.items.push(item)
    this.#wake()
  }

  end() {
    this.done = true
    this.#wake()
  }

  /** @param {unknown} failure */
  fail(failure) {
    if (this.failure === undefined) this.failure = failure
    this.done = true
    this.#wake()
  }

  #wake() {
    const waiters = this.waiters
    this.waiters = []
    for (const resume of waiters) resume()
  }

  async *drain() {
    for (;;) {
      if (this.items.length > 0) {
        yield this.items.shift()
        continue
      }
      if (this.failure !== undefined) throw this.failure
      if (this.done) return
      await new Promise((resolve) => this.waiters.push(resolve))
    }
  }
}

/**
 * Resolve when the stream is cancelled (used to hold a degradable stream open
 * without spinning).
 * @param {AbortSignal|undefined} signal
 * @returns {Promise<void>}
 */
function sleepUntilAbort(signal) {
  return new Promise((resolve) => {
    if (signal?.aborted === true) {
      resolve()
      return
    }
    signal?.addEventListener('abort', () => resolve(), { once: true })
  })
}

/**
 * @param {Record<string, unknown>} args
 * @returns {string}
 */
function sessionIdOf(args) {
  const request = args?.request !== null && typeof args?.request === 'object'
    ? /** @type {any} */ (args.request)
    : /** @type {any} */ (args ?? {})
  return typeof request?.address?.sessionId === 'string'
    ? request.address.sessionId
    : typeof request?.sessionId === 'string' ? request.sessionId : ''
}

/**
 * @typedef {object} LocalStreamOptions
 * @property {import('./state.mjs').HostState} state
 * @property {import('../client.mjs').DshClient} client
 * @property {{refreshRegistry: () => Promise<unknown>, refreshSessions: () => Promise<unknown>}} native
 * @property {import('./turns.mjs').LocalTurns} turns
 * @property {string} upstreamUrl
 * @property {(line: string) => void} [log]
 */

/**
 * Build the local stream map consumed by `mux-relay.mjs`.
 * @param {LocalStreamOptions} options
 * @returns {Map<string, (args: Record<string, unknown>, context: {signal: AbortSignal}) => AsyncGenerator<unknown, void, undefined>>}
 */
export function createLocalStreams({ state, client, native, turns, upstreamUrl, log = () => {} }) {
  /** @type {Map<string, (args: Record<string, unknown>, context: {signal: AbortSignal}) => AsyncGenerator<unknown, void, undefined>>} */
  const streams = new Map()

  /**
   * `workspace/follow`: baseline is *ours*, increments are *ours*.
   * @param {Record<string, unknown>} _args
   * @param {{signal: AbortSignal}} context
   */
  async function* workspaceFollow(_args, { signal }) {
    // Read through the upstream once when it is reachable, so the baseline
    // counts match the real Host at open time; otherwise the persisted registry
    // is the baseline.
    try {
      await native.refreshRegistry()
    } catch (cause) {
      const error = /** @type {{code?: string}} */ (cause)
      log(`[local] workspace/follow baseline from the local registry (upstream ${error?.code ?? 'error'})`)
    }
    yield state.baselineFrame()

    const channel = new Channel()
    const unsubscribe = state.subscribeWorkspace((frame) => channel.push(frame))
    const abort = () => channel.end()
    signal.addEventListener('abort', abort, { once: true })
    try {
      for await (const frame of channel.drain()) yield frame
    } finally {
      signal.removeEventListener('abort', abort)
      unsubscribe()
    }
  }

  /**
   * Forward one upstream stream while guaranteeing its opening frame type.
   * @param {string} endpoint
   * @param {Record<string, unknown>} args
   * @param {{signal: AbortSignal}} context
   * @param {'snapshot'|'baseline'} opening
   * @param {() => unknown} synthesiseOpening
   * @param {(push: (frame: unknown) => void) => (() => void)} [subscribeLocal]
   */
  async function* forwardWithOpening(endpoint, args, { signal }, opening, synthesiseOpening, subscribeLocal) {
    const mux = client.openMux()
    const source = mux.openStream(endpoint, args, { signal })
    const iterator = source[Symbol.asyncIterator]()
    let first
    try {
      first = await iterator.next()
    } catch (cause) {
      mux.close()
      const error = /** @type {{code?: string, message?: string}} */ (cause)
      // A dead upstream port is "unavailable", not "the stream broke": the UI
      // handles the former as a degraded panel and the latter as a retry loop.
      throw new HostCallError(
        'host/upstream-unavailable',
        `${endpoint} needs the upstream Agent Host: ${error?.message ?? String(cause)}`,
        { endpoint, upstream: upstreamUrl, cause: error?.code ?? error?.name ?? 'error' },
      )
    }
    if (first.done === true) {
      mux.close()
      throw new HostCallError(
        'host/upstream-unavailable',
        `${endpoint} ended before its opening frame`,
        { endpoint, upstream: upstreamUrl },
      )
    }
    const channel = new Channel()
    const unsubscribe = subscribeLocal === undefined ? undefined : subscribeLocal((frame) => channel.push(frame))
    const abort = () => channel.end()
    signal.addEventListener('abort', abort, { once: true })
    void (async () => {
      try {
        for await (const item of { [Symbol.asyncIterator]: () => iterator }) channel.push(item)
        channel.end()
      } catch (cause) {
        channel.fail(cause)
      } finally {
        mux.close()
      }
    })()

    try {
      if (/** @type {any} */ (first.value)?.type === opening) yield first.value
      else {
        yield synthesiseOpening()
        channel.push(first.value)
      }
      for await (const item of channel.drain()) yield item
    } finally {
      signal.removeEventListener('abort', abort)
      unsubscribe?.()
      channel.end()
      mux.close()
    }
  }

  /**
   * Forward with an offline fallback: once the first frame arrived the stream is
   * "real" and a later drop is an error; only a failure before any frame falls
   * back to the local source.
   * @param {string} endpoint
   * @param {Record<string, unknown>} args
   * @param {{signal: AbortSignal}} context
   * @param {'snapshot'|'baseline'} opening
   * @param {() => unknown} synthesiseOpening
   * @param {() => AsyncGenerator<unknown, void, undefined>} fallback
   * @param {(push: (frame: unknown) => void) => (() => void)} [subscribeLocal]
   */
  async function* forwardOrLocal(endpoint, args, { signal }, opening, synthesiseOpening, fallback, subscribeLocal) {
    let forwarded = false
    try {
      for await (const frame of forwardWithOpening(endpoint, args, { signal }, opening, synthesiseOpening, subscribeLocal)) {
        forwarded = true
        yield frame
      }
    } catch (cause) {
      if (forwarded || !isUpstreamUnavailable(cause)) throw cause
      log(`[local] ${endpoint} answered locally (upstream unavailable)`)
      yield* fallback()
    }
  }

  streams.set('workspace/follow', workspaceFollow)

  /**
   * `session/control`: upstream baseline + projections, plus this Host's own
   * projection frames for sessions it created; the local baseline offline.
   * @param {Record<string, unknown>} args
   * @param {{signal: AbortSignal}} context
   */
  streams.set('session/control', (args, { signal }) => forwardOrLocal(
    'session/control',
    args,
    { signal },
    'baseline',
    () => state.controlBaseline() ?? { type: 'baseline', value: { projections: {} } },
    () => turns.control({ signal }),
    (push) => {
      const offState = state.subscribeSession((frame) => push(frame))
      const offTurns = turns.subscribeProjections((frame) => push(frame))
      return () => {
        offState()
        offTurns()
      }
    },
  ))

  /**
   * `session/follow`: upstream snapshot/event/assistant-stream, with a
   * guaranteed `snapshot` first frame; a locally-owned conversation is served
   * from the local event log even when the upstream is reachable.
   * @param {Record<string, unknown>} args
   * @param {{signal: AbortSignal}} context
   */
  streams.set('session/follow', async function* sessionFollow(args, { signal }) {
    const sessionId = sessionIdOf(args)
    if (turns.isLocal(sessionId)) {
      const entry = turns.entry(sessionId)
      if (entry !== undefined) {
        yield* turns.follow(entry, { signal })
        return
      }
    }
    yield* forwardOrLocal(
      'session/follow',
      args,
      { signal },
      'snapshot',
      () => {
        const request = /** @type {any} */ (args?.request ?? {})
        void request
        return {
          type: 'snapshot',
          header: {
            version: 4,
            id: sessionId,
            createdAt: Date.now(),
            cwd: '',
            isSeeded: false,
            delegationDepth: 0,
          },
          projections: { asOfSeq: 0, values: {} },
          cursor: -1,
          records: [],
          hasMore: false,
          assistantStream: { revision: 0 },
        }
      },
      () => {
        const entry = turns.ensureFromIndex(sessionId)
        if (entry === undefined) {
          throw new HostCallError('session/not-found', `no session ${sessionId}`, { sessionId, endpoint: 'session/follow' })
        }
        log(`[local] session/follow ${sessionId} served from the local event log (${entry.events.length} events)`)
        return turns.follow(entry, { signal })
      },
    )
  })

  /**
   * `$events`: a locally minted `ready` frame, then upstream emits when the
   * upstream is reachable, merged with this Host's own local notifications.
   * Never fails the socket: account/UI notifications are degradable.
   * @param {Record<string, unknown>} args
   * @param {{signal: AbortSignal}} context
   */
  async function* dollarEvents(args, { signal }) {
    const clientId = localId('events-')
    yield {
      type: 'ready',
      clientId,
      host: { home: homedir() },
    }

    const channel = new Channel()
    const unsubscribeLocal = turns.subscribeHost((frame) => channel.push(frame))
    const mux = client.openMux()
    const source = mux.openStream('$events', args, { signal })
    const abort = () => channel.end()
    signal.addEventListener('abort', abort, { once: true })
    void (async () => {
      try {
        for await (const item of source) channel.push(item)
        log('[local] $events upstream forwarding ended; the local channel stays open')
      } catch (cause) {
        log(`[local] $events upstream forwarding stopped: ${/** @type {any} */ (cause)?.code ?? cause}`)
      } finally {
        mux.close()
      }
    })()
    try {
      // The channel is ended only by the client's abort: the official `$events`
      // stream has no natural end, and a dead upstream must not stop the local
      // `api-session/*` notifications (the local turn pipeline pushes them in).
      for await (const item of channel.drain()) yield item
    } finally {
      signal.removeEventListener('abort', abort)
      unsubscribeLocal()
      mux.close()
    }
  }

  streams.set('$events', dollarEvents)

  /**
   * `remoteAccess/follow`: baseline from cache (or the owner default), then
   * upstream frames; quiet when offline.
   * @param {Record<string, unknown>} args
   * @param {{signal: AbortSignal}} context
   */
  async function* remoteAccessFollow(args, { signal }) {
    const cached = /** @type {any} */ (state.accessBaseline())
    yield cached !== null && typeof cached === 'object' && cached.type === 'baseline'
      ? cached
      : { type: 'baseline', owner: true }

    const channel = new Channel()
    const mux = client.openMux()
    const source = mux.openStream('remoteAccess/follow', args, { signal })
    const abort = () => channel.end()
    signal.addEventListener('abort', abort, { once: true })
    void (async () => {
      try {
        for await (const item of source) channel.push(item)
        channel.end()
      } catch (cause) {
        log(`[local] remoteAccess/follow upstream forwarding stopped: ${/** @type {any} */ (cause)?.code ?? cause}`)
        channel.end()
      } finally {
        mux.close()
      }
    })()
    try {
      for await (const item of channel.drain()) yield item
      await sleepUntilAbort(signal)
    } finally {
      signal.removeEventListener('abort', abort)
      mux.close()
    }
  }

  streams.set('remoteAccess/follow', remoteAccessFollow)

  // Phase C degraded panels: `account/watch`, `terminal/watch`, `job/list`.
  for (const endpoint of PANEL_STREAMS) streams.set(endpoint, panelStream(endpoint))

  return streams
}
