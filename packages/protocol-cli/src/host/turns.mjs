/**
 * Phase C: the **local turn pipeline**.
 *
 * Phase B forwarded every conversation call to the upstream Agent Host, so with
 * the upstream port closed the official UI could browse but not talk. Phase C
 * owns a small, real pipeline behind the same wire protocol:
 *
 * - every locally-owned Session has an **event log with real `seq` numbers**
 *   (`session/events`, `session/follow` snapshots, `session/state.cursor`);
 * - `session/prompt` runs a deterministic local turn
 *   (`turn/start` → `user/message` → `assistant/message` → `turn/end`) that
 *   echoes the prompt, so "create a Session and send one message" works with no
 *   upstream at all;
 * - `session/follow` is a live stream (snapshot, then `event` frames for every
 *   appended event), `session/control` emits projection frames for the same
 *   events, and `$events` gets `api-session/added` notifications;
 * - it is deliberately **not an Agent Host**: no model call, no tool execution,
 *   no compaction. The reply is fixed. Everything else (routing, frames,
 *   cursors, error codes) is the real protocol.
 *
 * Sessions are persisted in the Host state (`state.turns`), so an offline turn
 * survives a restart. The `local` marker is what the router uses to keep
 * answering locally even after the upstream comes back: a locally-owned
 * conversation must not suddenly be forwarded to a Host that never saw it.
 */

import { randomUUID } from 'node:crypto'

/** Permission preset local sessions run under (matches the observed Host). */
const LOCAL_PRESET = 'danger-full-access'
/** How long a local turn pretends to "think" before the fixed reply lands. */
const REPLY_DELAY_MS = 180

/**
 * Minimal async queue (same shape as `local-streams.mjs`'s Channel, kept local
 * so the turn store has no import cycle).
 */
class Channel {
  constructor() {
    /** @type {any[]} */
    this.items = []
    /** @type {Array<() => void>} */
    this.waiters = []
    this.done = false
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
      if (this.done) return
      await new Promise((resolve) => this.waiters.push(resolve))
    }
  }
}

/**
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

/** @param {number} ms */
function sleep(ms) {
  return new Promise((resolve) => {
    const timer = setTimeout(resolve, ms)
    timer.unref?.()
  })
}

/**
 * The Session projection map the official snapshot carries. Values match the
 * live Host's shape (`session/follow` snapshot); only the fields a local turn
 * touches are dynamic.
 * @param {{cwd: string, agentPreset: string, title: string|null, blank: boolean, lastPromptAt: number|null, turns: number, steps: number}} facts
 */
function projectionValues(facts) {
  return {
    sessionStats: {
      turns: facts.turns,
      steps: facts.steps,
      llmMs: 0,
      toolMs: 0,
      ttftMs: 0,
      ttftSteps: 0,
      decodeMs: 0,
      decodeTokens: 0,
    },
    turnOutline: [],
    userQuestions: { active: [], settled: [] },
    tokenUsage: { uncachedInputTokens: 0, outputTokens: 0, cacheReadTokens: 0, cacheWriteTokens: 0 },
    contextPressure: {},
    title: facts.title,
    goal: null,
    agentPreset: facts.agentPreset,
    modelSelection: { lastUsed: null, next: null },
    workingDirectory: facts.cwd,
    contextBreakdown: { systemTokens: 0, toolsTokens: 0, messageTokens: 0 },
    inbox: { 'next-turn': [], 'next-step': [] },
    permissions: { currentValue: LOCAL_PRESET },
    subagentCatalog: [],
    subagentTiming: { settledMs: 0 },
    subagent: null,
    agentTeam: { enabled: false, tasks: [] },
    todos: null,
    plan: { active: false, pending: false },
    conversationContinuation: null,
    sessionListMetadata: { blank: facts.blank, lastPromptAt: facts.lastPromptAt },
    imageLimits: {
      maxImageBytes: 52_428_800,
      maxImagesPerMessage: 20,
      maxMessageImageBytes: 209_715_200,
      maxImagePixels: 64_000_000,
      maxImageDimension: 65_535,
      mediaTypes: ['image/png', 'image/jpeg', 'image/webp', 'image/gif'],
    },
  }
}

/**
 * The deterministic local reply. It embeds the prompt so a UI assertion can see
 * a user message and a distinct assistant message.
 * @param {string} text
 */
export function localReply(text) {
  const trimmed = text.trim()
  return trimmed.length === 0 ? '（本地回显：空消息）' : `【本地回显】${trimmed}`
}

/**
 * @typedef {object} LocalTurnsOptions
 * @property {import('./state.mjs').HostState} state
 * @property {(line: string) => void} [log]
 */

export class LocalTurns {
  /**
   * @param {LocalTurnsOptions} options
   */
  constructor({ state, log = () => {} }) {
    this.state = state
    this.log = log
    /** @type {Map<string, Set<(frame: any) => void>>} */
    this.followers = new Map()
    /** @type {Set<(frame: any) => void>} */
    this.projectionListeners = new Set()
    /** @type {Set<(frame: any) => void>} */
    this.hostListeners = new Set()
  }

  // ------------------------------------------------------------------ storage

  /** @returns {Record<string, any>} */
  get data() {
    if (this.state.data.turns === null || typeof this.state.data.turns !== 'object') this.state.data.turns = {}
    return this.state.data.turns
  }

  /** @param {string} sessionId @returns {any|undefined} */
  entry(sessionId) {
    return this.data[sessionId]
  }

  /** Is this conversation owned by the local pipeline (so never forwarded)? */
  isLocal(sessionId) {
    return this.data[sessionId]?.local === true
  }

  /** @param {string} sessionId */
  hasEvents(sessionId) {
    return (this.data[sessionId]?.events?.length ?? 0) > 0
  }

  /** Every locally-owned session id. @returns {string[]} */
  sessionIds() {
    return Object.keys(this.data)
  }

  // ------------------------------------------------------------- subscriptions

  /**
   * @param {string} sessionId
   * @param {(frame: any) => void} listener
   * @returns {() => void}
   */
  subscribe(sessionId, listener) {
    let set = this.followers.get(sessionId)
    if (set === undefined) {
      set = new Set()
      this.followers.set(sessionId, set)
    }
    set.add(listener)
    return () => {
      set.delete(listener)
      if (set.size === 0) this.followers.delete(sessionId)
    }
  }

  /** @param {(frame: any) => void} listener @returns {() => void} */
  subscribeProjections(listener) {
    this.projectionListeners.add(listener)
    return () => this.projectionListeners.delete(listener)
  }

  /** @param {(frame: any) => void} listener @returns {() => void} */
  subscribeHost(listener) {
    this.hostListeners.add(listener)
    return () => this.hostListeners.delete(listener)
  }

  /**
   * @param {string} kind
   * @param {unknown} payload
   */
  emitHost(kind, payload) {
    const frame = { type: 'emit', event: kind, args: [payload] }
    for (const listener of [...this.hostListeners]) {
      try {
        listener(frame)
      } catch (cause) {
        this.log(`[turns] host listener failed: ${cause?.message ?? cause}`)
      }
    }
  }

  // ------------------------------------------------------------------- events

  /**
   * Append one Session wire event and fan it out.
   * @param {any} entry
   * @param {string} type
   * @param {Record<string, unknown>} data
   * @param {{surfaceOp?: string}} [extra]
   * @returns {any} the event envelope
   */
  append(entry, type, data, extra = {}) {
    const event = {
      type,
      seq: entry.events.length,
      time: Date.now(),
      data,
      ...(extra.surfaceOp === undefined ? {} : { surfaceOp: extra.surfaceOp }),
    }
    entry.events.push(event)
    entry.cursor = event.seq
    // Keep a bounded log: the local pipeline is a demo, not an archive.
    if (entry.events.length > 4_000) entry.events = entry.events.slice(-2_000)
    const frame = { type: 'event', event }
    for (const listener of [...(this.followers.get(entry.sessionId) ?? [])]) {
      try {
        listener(frame)
      } catch (cause) {
        this.log(`[turns] follow listener failed: ${cause?.message ?? cause}`)
      }
    }
    this.emitProjection(entry)
    return event
  }

  /**
   * Emit the projection frame the official Host emits for one changed Session.
   * @param {any} entry
   */
  emitProjection(entry) {
    const frame = {
      type: 'projection',
      sessionId: entry.sessionId,
      seq: entry.cursor,
      changes: [{ key: 'sessionListMetadata', val: this.projectionValues(entry).sessionListMetadata }],
    }
    for (const listener of [...this.projectionListeners]) {
      try {
        listener(frame)
      } catch (cause) {
        this.log(`[turns] projection listener failed: ${cause?.message ?? cause}`)
      }
    }
  }

  /** @param {any} entry */
  projectionValues(entry) {
    return projectionValues({
      cwd: entry.cwd,
      agentPreset: entry.agentPreset,
      title: entry.title ?? null,
      blank: entry.blank === true,
      lastPromptAt: entry.lastPromptAt ?? null,
      turns: entry.turn ?? 0,
      steps: entry.turn ?? 0,
    })
  }

  /** @param {any} entry */
  summary(entry) {
    return {
      sessionId: entry.sessionId,
      updatedAt: entry.updatedAt ?? entry.createdAt,
      agentAvailable: true,
      formatStatus: 'current',
      running: entry.running === true,
      blank: entry.blank === true,
      cwd: entry.cwd,
      projections: { kind: 'sequenced', asOfSeq: entry.cursor, values: this.projectionValues(entry) },
    }
  }

  // ----------------------------------------------------------------- creation

  /**
   * Create (or return) one locally-owned Session.
   * @param {{sessionId?: string, cwd?: string, workspaceId?: string, agentPreset?: string}} input
   */
  create(input = {}) {
    const sessionId = typeof input.sessionId === 'string' && input.sessionId.length > 0
      ? input.sessionId
      : `session-host-${randomUUID()}`
    const existing = this.data[sessionId]
    if (existing !== undefined) {
      return { sessionId, agentPreset: existing.agentPreset, created: false }
    }
    const cwd = typeof input.cwd === 'string' && input.cwd.length > 0 ? input.cwd : process.cwd()
    /** @type {any} */
    const entry = {
      sessionId,
      local: true,
      cwd,
      workspaceId: typeof input.workspaceId === 'string' ? input.workspaceId : null,
      agentPreset: typeof input.agentPreset === 'string' ? input.agentPreset : 'standard',
      createdAt: Date.now(),
      updatedAt: Date.now(),
      title: null,
      blank: true,
      turn: 0,
      running: false,
      cancelled: false,
      generation: 0,
      queue: [],
      cursor: -1,
      events: [],
      lastPromptAt: null,
    }
    this.data[sessionId] = entry
    // The official Host opens every Session with these three policy events.
    this.append(entry, 'permission/preset', { preset: LOCAL_PRESET })
    this.append(entry, 'sandbox/mode', { mode: LOCAL_PRESET })
    this.append(entry, 'approval/policy', { policy: 'never' })
    entry.cursor = entry.events.length - 1
    this.commit(entry)
    return { sessionId, agentPreset: entry.agentPreset, created: true }
  }

  /**
   * Ensure an entry exists for a Session that only the index knows (offline
   * browsing): it starts with an empty event log, so a prompt creates the first
   * local turn. The real history is not invented.
   * @param {string} sessionId
   * @returns {any|undefined}
   */
  ensureFromIndex(sessionId) {
    const existing = this.data[sessionId]
    if (existing !== undefined) return existing
    const row = this.state.session(sessionId)
    if (row === undefined) return undefined
    /** @type {any} */
    const entry = {
      sessionId,
      local: true,
      cwd: typeof row.cwd === 'string' ? row.cwd : process.cwd(),
      workspaceId: null,
      agentPreset: typeof row.projections?.values?.agentPreset === 'string' ? row.projections.values.agentPreset : 'standard',
      createdAt: typeof row.updatedAt === 'number' ? row.updatedAt : Date.now(),
      updatedAt: typeof row.updatedAt === 'number' ? row.updatedAt : Date.now(),
      title: typeof row.projections?.values?.title === 'string' ? row.projections.values.title : null,
      blank: row.blank === true,
      turn: 0,
      running: false,
      cancelled: false,
      generation: 0,
      queue: [],
      cursor: -1,
      events: [],
      lastPromptAt: null,
      seededFromIndex: true,
    }
    this.data[sessionId] = entry
    return entry
  }

  /**
   * Persist + index + notify after a state change.
   * @param {any} entry
   */
  commit(entry, { index = true } = {}) {
    entry.updatedAt = Date.now()
    this.state.save()
    if (index) this.state.upsertSession(this.summary(entry))
    this.emitHost('api-session/added', this.summary(entry))
  }

  // -------------------------------------------------------------------- turns

  /**
   * Admit one local prompt. The turn runs asynchronously (the unary call
   * answers `{accepted:true}` immediately, exactly like the real Host).
   * @param {{requestId?: string, sessionId: string, mode?: string, content?: any[], clientTimeZone?: string}} request
   */
  prompt(request) {
    const entry = this.data[request.sessionId]
    if (entry === undefined) throw new Error(`session/${request.sessionId} is not locally owned`)
    const content = Array.isArray(request.content) ? request.content : []
    const text = content
      .filter((part) => part?.type === 'text' && typeof part.text === 'string')
      .map((part) => part.text)
      .join('\n')
    entry.blank = false
    entry.cancelled = false
    entry.lastPromptAt = Date.now()
    entry.queue.push({ requestId: request.requestId ?? `req-${randomUUID()}`, text, clientTimeZone: request.clientTimeZone })
    if (entry.running !== true) void this.#run(entry)
    return { accepted: true }
  }

  /**
   * Run queued turns one at a time.
   * @param {any} entry
   */
  async #run(entry) {
    if (entry.running === true) return
    entry.running = true
    try {
      while (entry.queue.length > 0) {
        const job = entry.queue.shift()
        entry.turn = (entry.turn ?? 0) + 1
        const turn = entry.turn
        const generation = entry.generation ?? 0
        const messageId = randomUUID()
        const userMessage = {
          content: job.text.length === 0 ? [] : [{ type: 'text', text: job.text }],
          source: {
            kind: 'user',
            rpcId: job.requestId,
            ...(typeof job.clientTimeZone === 'string' ? { clientTimeZone: job.clientTimeZone } : {}),
          },
          role: 'user',
          id: messageId,
        }
        this.append(entry, 'agent/inbox/spliced', { target: 'next-turn', start: 0, inserted: [userMessage] })
        this.append(entry, 'turn/start', { turn })
        this.append(entry, 'agent/inbox/spliced', { target: 'next-turn', start: 0, removedCount: 1, inserted: [] })
        this.append(entry, 'step/start', { turn, step: 1 })
        this.append(entry, 'user/message', userMessage, { surfaceOp: 'append' })
        await sleep(REPLY_DELAY_MS)
        if ((entry.generation ?? 0) !== generation || entry.cancelled === true) break
        const replyText = localReply(job.text)
        this.append(entry, 'assistant/message', {
          turn,
          step: 1,
          message: {
            role: 'assistant',
            content: [{ type: 'text', text: replyText }],
            source: { kind: 'model', provider: 'host-c-local', model: 'local-echo' },
            id: randomUUID(),
          },
          usage: { inputTokens: 0, outputTokens: 0, cacheReadTokens: 0, cacheWriteTokens: 0, totalTokens: 0 },
          stream: [],
        }, { surfaceOp: 'append' })
        this.append(entry, 'step/end', { turn, step: 1 })
        this.append(entry, 'turn/end', { turn, reason: { kind: 'completed' } })
      }
    } finally {
      entry.running = false
      entry.updatedAt = Date.now()
      this.commit(entry)
    }
  }

  /**
   * Cancel queued/running local work.
   * @param {string} sessionId
   */
  cancel(sessionId) {
    const entry = this.data[sessionId]
    if (entry === undefined) return { accepted: true }
    entry.queue = []
    if (entry.running === true) {
      entry.running = false
      entry.cancelled = true
      entry.generation = (entry.generation ?? 0) + 1
      const turn = entry.turn ?? 1
      this.append(entry, 'step/end', { turn, step: 1 })
      this.append(entry, 'turn/end', { turn, reason: { kind: 'cancelled' } })
      this.commit(entry)
    }
    return { accepted: true }
  }

  /**
   * `session/rename` for a locally-owned Session.
   * @param {string} sessionId
   * @param {string} title
   */
  rename(sessionId, title) {
    const entry = this.data[sessionId]
    if (entry === undefined) return null
    entry.title = title
    this.commit(entry)
    return { title, seq: entry.cursor }
  }

  /**
   * `session/state` for a locally-owned Session.
   * @param {any} entry
   */
  stateValue(entry) {
    return {
      cursor: entry.cursor,
      active: true,
      running: entry.running === true,
      queue: [],
      pendingInput: [],
    }
  }

  /**
   * `session/events` (and the deprecated `session/page`) for a locally-owned
   * Session. Records are wrapped as `{type:'event',event}`, like the real Host.
   * @param {any} entry
   * @param {{beforeSeq?: number, maxMessages?: number}} request
   */
  eventsValue(entry, request = {}) {
    const beforeSeq = typeof request.beforeSeq === 'number' ? request.beforeSeq : Infinity
    const maxMessages = typeof request.maxMessages === 'number' && request.maxMessages > 0 ? request.maxMessages : undefined
    let events = entry.events.filter((event) => event.seq < beforeSeq)
    if (maxMessages !== undefined && events.length > maxMessages) events = events.slice(-maxMessages)
    return {
      cursor: entry.cursor,
      records: events.map((event) => ({ type: 'event', event })),
      hasMore: events.length < entry.events.length,
    }
  }

  /**
   * `session/wait`: resolve as soon as the Session is idle, or with `timeout`.
   * @param {any} entry
   * @param {{timeoutMs?: number, afterSeq?: number, maxMessages?: number}} request
   */
  async waitValue(entry, request = {}) {
    const deadline = Date.now() + (typeof request.timeoutMs === 'number' && request.timeoutMs > 0 ? request.timeoutMs : 30_000)
    while (entry.running === true && Date.now() < deadline) await sleep(50)
    const reason = entry.running === true ? 'timeout' : 'idle'
    const events = Number.isInteger(request.afterSeq)
      ? entry.events.filter((event) => event.seq > request.afterSeq)
      : entry.events
    const maxMessages = typeof request.maxMessages === 'number' && request.maxMessages > 0 ? request.maxMessages : 200
    return {
      reason,
      state: this.stateValue(entry),
      output: {
        records: events.slice(-maxMessages).map((event) => ({ type: 'event', event })),
        truncated: events.length > maxMessages,
      },
    }
  }

  // ------------------------------------------------------------------ streams

  /**
   * `session/follow` for a locally-owned Session: snapshot, then every event.
   * @param {any} entry
   * @param {{signal?: AbortSignal}} context
   */
  async *follow(entry, { signal } = {}) {
    const records = entry.events.map((event) => ({ type: 'event', event }))
    yield {
      type: 'snapshot',
      header: {
        version: 4,
        id: entry.sessionId,
        createdAt: entry.createdAt,
        cwd: entry.cwd,
        isSeeded: false,
        origin: 'user',
        delegationDepth: 0,
        agentPreset: entry.agentPreset,
      },
      projections: { asOfSeq: entry.cursor, values: this.projectionValues(entry) },
      cursor: entry.cursor,
      records,
      hasMore: false,
      // The official `session/follow` client opts into `assistantStream:true` and
      // throws when the opening snapshot omits the baseline revision. The local
      // pipeline emits no live chunks, so the baseline stays at revision 0.
      assistantStream: { revision: 0 },
    }
    const channel = new Channel()
    const unsubscribe = this.subscribe(entry.sessionId, (frame) => channel.push(frame))
    const abort = () => channel.end()
    signal?.addEventListener('abort', abort, { once: true })
    try {
      for await (const frame of channel.drain()) yield frame
    } finally {
      signal?.removeEventListener('abort', abort)
      unsubscribe()
    }
  }

  /** The `session/control` baseline over every locally-owned Session. */
  controlBaseline() {
    /** @type {Record<string, unknown>} */
    const projections = {}
    for (const entry of Object.values(this.data)) {
      projections[entry.sessionId] = { kind: 'sequenced', asOfSeq: entry.cursor, values: this.projectionValues(entry) }
    }
    return { type: 'baseline', value: { projections } }
  }

  /**
   * `session/control` for a locally-owned conversation set: baseline, then
   * projection frames. Never fails and never ends on its own.
   * @param {{signal?: AbortSignal}} context
   */
  async *control({ signal } = {}) {
    yield this.controlBaseline()
    const channel = new Channel()
    const unsubscribe = this.subscribeProjections((frame) => channel.push(frame))
    const abort = () => channel.end()
    signal?.addEventListener('abort', abort, { once: true })
    try {
      for await (const frame of channel.drain()) yield frame
    } finally {
      signal?.removeEventListener('abort', abort)
      unsubscribe()
    }
  }
}

/**
 * @param {import('./state.mjs').HostState} state
 * @param {(line: string) => void} [log]
 */
export function createLocalTurns({ state, log }) {
  return new LocalTurns({ state, log })
}
