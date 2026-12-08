/**
 * Command implementations, one function per CLI verb.
 *
 * Each function owns the contract-accurate request shape for its endpoint and
 * returns plain data (plus a few pre-formatted human lines). Argument parsing,
 * credential loading, output selection, and exit codes live in `bin/`, so these
 * functions can be reused from another front end unchanged.
 */

import { randomId } from './client.mjs'
import {
  AUTH_COOKIE_PREFIX,
  parseSetCookies,
  normalizeBaseUrl,
} from './creds.mjs'
import { AuthError, NetworkError, ProtocolError, UsageError } from './errors.mjs'
import { summarizeRecord, workspaceRows } from './format.mjs'

/** Reconnect backoff used by {@link follow}: 1s → 8s, last value repeating. */
export const FOLLOW_BACKOFF_MS = Object.freeze([1000, 2000, 4000, 8000])

/** Default reconnect budget for {@link follow}. */
export const FOLLOW_MAX_RETRIES = 8

/**
 * Await a delay, resolving early (not throwing) when the signal aborts so the
 * caller can decide how an interrupted wait should end.
 * @param {number} milliseconds
 * @param {AbortSignal} [signal]
 * @returns {Promise<void>}
 */
function sleep(milliseconds, signal) {
  if (!(milliseconds > 0)) return Promise.resolve()
  return new Promise((resolve) => {
    const timer = setTimeout(() => {
      signal?.removeEventListener('abort', onAbort)
      resolve()
    }, milliseconds)
    const onAbort = () => {
      clearTimeout(timer)
      resolve()
    }
    if (signal?.aborted === true) onAbort()
    else signal?.addEventListener('abort', onAbort, { once: true })
  })
}

/**
 * Read all Set-Cookie headers across runtimes.
 * @param {Headers} headers
 * @returns {string[]}
 */
function readSetCookieHeaders(headers) {
  if (typeof headers?.getSetCookie === 'function') return headers.getSetCookie()
  const single = headers?.get?.('set-cookie')
  return typeof single === 'string' && single.length > 0 ? [single] : []
}

/**
 * Exchange the Host launch token for its v1 cookie (`GET /?token=`).
 *
 * Contract: `browser-auth.ts:263-289` - a single `GET /` with exactly one
 * `token` query parameter answers `303 Location: ./` plus `set-cookie`; any
 * other token/method answers 401 with a plain-text body.
 *
 * @param {object} options
 * @param {string} options.baseUrl - Host origin.
 * @param {string} options.token - launch token from the Host's printed URL.
 * @returns {Promise<{cookies: Array<{name: string, value: string, expiresAt: number}>, status: number, via: string}>}
 */
export async function exchangeToken({ baseUrl, token }) {
  if (typeof token !== 'string' || token.length === 0) {
    throw new UsageError('auth needs a non-empty --token <launchToken>')
  }
  const { baseUrl: origin } = normalizeBaseUrl(baseUrl)
  const url = new URL('/', origin)
  url.searchParams.set('token', token)

  let response
  try {
    response = await fetch(url, { redirect: 'manual', headers: { accept: 'text/html' } })
  } catch (cause) {
    throw new NetworkError(`cannot reach ${url.origin}: ${cause?.message ?? cause}`, { cause })
  }
  // Consume the body even though only status/headers matter: an undrained
  // fetch response can keep the keep-alive socket (and the process) alive.
  const bodyText = await response.text().catch(() => '')
  void bodyText

  const cookies = parseSetCookies(readSetCookieHeaders(response.headers))
    .filter((cookie) => cookie.name.startsWith(AUTH_COOKIE_PREFIX))
  if (response.status === 303 && cookies.length > 0) {
    return { cookies, status: response.status, via: 'token' }
  }
  if (response.status === 401) {
    throw new AuthError(
      'launch token rejected (HTTP 401): the token is stale, or does not belong to the listener at this URL',
      { details: { status: 401 } },
    )
  }
  if (response.status >= 300 && response.status < 400) {
    throw new AuthError(
      `GET /?token= answered HTTP ${response.status} without a ${AUTH_COOKIE_PREFIX}* cookie`,
      { details: { status: response.status } },
    )
  }
  throw new ProtocolError(
    `GET /?token= answered HTTP ${response.status}; expected 303 + Set-Cookie`,
    { details: { status: response.status } },
  )
}

/**
 * List Sessions via `session/list`.
 *
 * Contract naming trap (section 5.1): the wire argument is `_request`, not
 * `request`, and its value is an empty object. The response is
 * `{items: SessionSummary[]}`; the summary has no top-level title - the title
 * lives under `projections.values.title`.
 *
 * @param {{client: import('./client.mjs').DshClient}} options
 * @returns {Promise<{value: {items: any[]}, rows: Array<{sessionId: string, title: string, running: boolean, updatedAt: number, blank: boolean, agentAvailable: boolean, cwd: string}>}>}
 */
export async function listSessions({ client }) {
  const value = await client.request('session/list', { _request: {} })
  if (value === null || typeof value !== 'object' || !Array.isArray(value.items)) {
    throw new ProtocolError('session/list returned no `items` array')
  }
  const rows = value.items
    .slice()
    .sort((left, right) => (right?.updatedAt ?? 0) - (left?.updatedAt ?? 0))
    .map((item) => ({
      sessionId: String(item?.sessionId ?? ''),
      title: typeof item?.projections?.values?.title === 'string' && item.projections.values.title.length > 0
        ? item.projections.values.title
        : '(untitled)',
      running: item?.running === true,
      updatedAt: typeof item?.updatedAt === 'number' ? item.updatedAt : 0,
      blank: item?.blank === true,
      agentAvailable: item?.agentAvailable === true,
      cwd: typeof item?.cwd === 'string' ? item.cwd : '',
    }))
  return { value, rows }
}

/**
 * Read one history page via `session/events`.
 *
 * Contract (section 5.1): `request:{address,throughSeq?,beforeSeq?,maxMessages?,
 * turnWindow?}` where `address` is `{kind:'session',sessionId}` (a bare
 * `sessionId` string is NOT accepted by this endpoint; `session/state` and
 * `session/follow` use different shapes). Response: `{records,hasMore,cursor}`;
 * each record is `{type:'event',event:{type,seq,time,data,...}}`.
 *
 * @param {object} options
 * @param {import('./client.mjs').DshClient} options.client
 * @param {string} options.sessionId
 * @param {number} [options.before] - `beforeSeq`: exclusive log cursor.
 * @param {number} [options.limit] - `maxMessages`: message budget.
 * @returns {Promise<{value: {records: any[], hasMore: boolean, cursor: number}, rows: Array<{seq: number, type: string, role: string, text: string}>}>}
 */
export async function history({ client, sessionId, before, limit }) {
  const request = { address: { kind: 'session', sessionId } }
  if (before !== undefined) request.beforeSeq = before
  if (limit !== undefined) request.maxMessages = limit
  const value = await client.request('session/events', { request })
  if (value === null || typeof value !== 'object' || !Array.isArray(value.records)) {
    throw new ProtocolError('session/events returned no `records` array')
  }
  const rows = value.records.map(summarizeRecord).filter((row) => row !== null)
  return {
    value: {
      cursor: typeof value.cursor === 'number' ? value.cursor : undefined,
      hasMore: value.hasMore === true,
      records: value.records,
    },
    rows,
  }
}

/**
 * Send one prompt via `session/prompt`.
 *
 * Contract (section 5.1): `request:{requestId,sessionId,mode:'queue'|'steer',
 * content:Part[],clientTimeZone?}`; `content` parts are
 * `{type:'text',text}` / `{type:'image',...}` / `{type:'file',receiptId}`.
 * The value is exactly `{accepted:true}`; the real answer arrives as Session
 * events, not in this response.
 *
 * @param {object} options
 * @param {import('./client.mjs').DshClient} options.client
 * @param {string} options.sessionId
 * @param {string} options.text
 * @param {'queue'|'steer'} [options.mode]
 * @param {string} [options.timeZone]
 * @returns {Promise<{value: {accepted: true}, requestId: string}>}
 */
export async function sendPrompt({ client, sessionId, text, mode = 'queue', timeZone }) {
  if (typeof text !== 'string' || text.trim().length === 0) {
    throw new UsageError('prompt needs a non-empty --text')
  }
  if (mode !== 'queue' && mode !== 'steer') {
    throw new UsageError(`--mode must be "queue" or "steer", got ${JSON.stringify(mode)}`)
  }
  const requestId = randomId('req-')
  const request = {
    requestId,
    sessionId,
    mode,
    content: [{ type: 'text', text }],
  }
  if (typeof timeZone === 'string' && timeZone.length > 0) request.clientTimeZone = timeZone
  const value = await client.request('session/prompt', { request })
  if (value === null || typeof value !== 'object' || value.accepted !== true) {
    throw new ProtocolError('session/prompt did not answer {accepted:true}')
  }
  return { value, requestId }
}

/**
 * Subscribe to one Session through `session/follow` on `/api/remote.mux`,
 * reconnecting and resuming when the socket drops.
 *
 * Contract (sections 4 and 5.1): open frame `{type:'open',streamId,endpoint,
 * payload:{args:{request:{address,activate?,assistantStream?,maxMessages?}}}}`;
 * frames are `snapshot` then `event` (and `assistant-stream` when opted in),
 * each arriving as a mux `item` frame. `maxMessages` bounds the opening
 * snapshot window.
 *
 * Resume policy (the contract has no resume cursor for `session/follow`, so
 * this layer supplies one):
 * - every emitted frame advances `lastSeq` (`event.seq`, or the larger of the
 *   snapshot's `cursor` and its newest record seq);
 * - on reconnect the stream is re-opened and a fresh `snapshot` is rewritten so
 *   only records with `seq > lastSeq` survive, tagged `resumedFrom: lastSeq`;
 * - before re-attaching, `session/wait {afterSeq:lastSeq}` backfills events the
 *   snapshot window might have missed. Backfilled records are emitted as
 *   ordinary `{type:'event',event}` frames, so consumers see one ordered,
 *   duplicate-free sequence.
 *
 * Reconnect only covers transport/telemetry failures (`cli/network`,
 * `cli/protocol`); a Host `error` frame (`RemoteError`) or the idle timeout ends
 * the command. Backoff is 1s → 8s.
 *
 * @param {object} options
 * @param {import('./client.mjs').DshClient} options.client
 * @param {string} options.sessionId
 * @param {number} [options.limit] - `maxMessages` for each opening snapshot.
 * @param {boolean} [options.activate] - `activate` request flag; default `true`.
 * @param {boolean} [options.assistantStream] - request assistant-stream frames.
 * @param {number} [options.idleTimeoutMs] - abort after this long without a frame; 0 waits forever.
 * @param {number} [options.maxFrames] - stop after N emitted frames; 0 waits for `end`.
 * @param {number} [options.afterSeq] - resume cursor: suppress everything already seen up to this seq.
 * @param {boolean} [options.reconnect] - reconnect on a dropped socket; default `true`.
 * @param {number} [options.maxRetries] - total reconnect budget; default 8.
 * @param {readonly number[]} [options.backoffMs] - backoff schedule; last value repeats.
 * @param {AbortSignal} [options.signal]
 * @param {(value: any, index: number) => void} [options.onFrame]
 * @param {(info: {attempt: number, delayMs: number, error: Error, lastSeq: number|undefined}) => void} [options.onRetry]
 * @param {(message: string) => void} [options.onWarning]
 * @param {(endpoint: string, args: Record<string, unknown>, options: {idleTimeoutMs?: number, signal?: AbortSignal}) => AsyncGenerator<unknown, void, undefined>} [options.openStream]
 *   - transport seam: defaults to `client.stream` (a private socket). A shared
 *   {@link import('./client.mjs').MuxSocket} is what makes {@link followMany}
 *   multiplex several Sessions over one connection.
 * @param {(streamId: string) => void} [options.onStream] - emitted with the
 *   `streamId` of every (re)attachment, so a multiplexed caller can attribute
 *   frames to their logical stream.
 * @returns {Promise<{frames: number, reconnects: number, lastSeq: number|undefined}>}
 */
export async function follow({
  client,
  sessionId,
  limit,
  activate = true,
  assistantStream,
  idleTimeoutMs = 0,
  maxFrames = 0,
  afterSeq,
  reconnect = true,
  maxRetries = 8,
  backoffMs = FOLLOW_BACKOFF_MS,
  signal,
  onFrame,
  onRetry,
  onWarning,
  openStream,
  onStream,
}) {
  if (typeof sessionId !== 'string' || sessionId.length === 0) {
    throw new UsageError('follow needs a non-empty sessionId')
  }
  const request = { address: { kind: 'session', sessionId } }
  if (limit !== undefined) request.maxMessages = limit
  request.activate = activate !== false
  if (assistantStream === true) request.assistantStream = true

  let frames = 0
  let reconnects = 0
  let backoffStep = 0
  let lastSeq = typeof afterSeq === 'number' ? afterSeq : undefined
  // A reattach only counts as "stable" (and resets the backoff) once it has
  // stayed up for the longest backoff step. Otherwise a Host that hands out a
  // snapshot and then immediately drops would be retried at 1s forever.
  const stableMs = backoffMs.length === 0 ? 0 : backoffMs[backoffMs.length - 1]
  let connectedAt = 0

  /** Emit one frame; returns `true` when `maxFrames` has been reached. */
  const emit = (value) => {
    frames += 1
    onFrame?.(value, frames)
    return maxFrames > 0 && frames >= maxFrames
  }

  /**
   * Drop the parts of a (re)connect snapshot this consumer already saw, then
   * advance `lastSeq` to the snapshot's cursor.
   */
  const resumeSnapshot = (value) => {
    let high = lastSeq
    const records = []
    for (const record of Array.isArray(value.records) ? value.records : []) {
      const seq = record?.event?.seq
      if (typeof seq === 'number') {
        if (high === undefined || seq > high) high = seq
      }
      if (lastSeq === undefined || typeof seq !== 'number' || seq > lastSeq) records.push(record)
    }
    if (typeof value.cursor === 'number' && (high === undefined || value.cursor > high)) high = value.cursor
    const next = { ...value, records }
    if (lastSeq !== undefined) next.resumedFrom = lastSeq
    lastSeq = high
    return next
  }

  /**
   * Ask the Host for the events that landed while the socket was down.
   * @returns {Promise<boolean>} `true` when `maxFrames` was reached.
   */
  const backfill = async () => {
    if (lastSeq === undefined) return false
    let value
    try {
      value = await client.request('session/wait', {
        request: { sessionId, afterSeq: lastSeq, timeoutMs: 5000, maxMessages: 200 },
      })
    } catch (error) {
      onWarning?.(`resume backfill via session/wait failed (${error?.code ?? 'cli/error'}): ${error?.message ?? error}`)
      return false
    }
    const records = Array.isArray(value?.output?.records) ? value.output.records : []
    for (const record of records) {
      const event = record?.event
      if (event === null || typeof event !== 'object' || typeof event.seq !== 'number') continue
      if (event.seq <= lastSeq) continue
      lastSeq = event.seq
      if (emit({ type: 'event', event })) return true
    }
    return false
  }

  for (;;) {
    connectedAt = Date.now()
    try {
      const source = openStream === undefined
        ? client.stream('session/follow', { request }, { idleTimeoutMs, signal })
        : openStream('session/follow', { request }, { idleTimeoutMs, signal })
      if (typeof source?.streamId === 'string') onStream?.(source.streamId)
      for await (const raw of source) {
        if (raw?.type === 'event') {
          const seq = raw.event?.seq
          if (typeof seq === 'number') {
            if (lastSeq !== undefined && seq <= lastSeq) continue
            lastSeq = seq
          }
        }
        if (raw?.type === 'snapshot' && Date.now() - connectedAt >= stableMs) backoffStep = 0
        const value = raw?.type === 'snapshot' ? resumeSnapshot(raw) : raw
        if (emit(value)) return { frames, reconnects, lastSeq }
      }
      // The Host ended the stream normally: nothing to resume.
      return { frames, reconnects, lastSeq }
    } catch (error) {
      if (signal?.aborted === true) throw error
      if (error?.code === 'cli/timeout') throw error
      const retryable = error?.code === 'cli/network' || error?.code === 'cli/protocol'
      if (!reconnect || !retryable || reconnects >= maxRetries) throw error
      reconnects += 1
      const delayMs = backoffMs.length === 0
        ? 0
        : backoffMs[Math.min(backoffStep, backoffMs.length - 1)]
      backoffStep += 1
      onRetry?.({ attempt: reconnects, delayMs, error, lastSeq })
      await sleep(delayMs, signal)
      if (signal?.aborted === true) throw error
      if (await backfill()) return { frames, reconnects, lastSeq }
    }
  }
}

/**
 * Follow **several** Sessions over **one** `/api/remote.mux` socket.
 *
 * Contract section 4: a single mux WebSocket multiplexes logical streams and
 * frames are keyed by the client-generated `streamId`. Each Session therefore
 * gets its own `session/follow` stream (own `streamId`, own snapshot, own
 * resume cursor and own reconnect budget) on one shared {@link
 * import('./client.mjs').MuxSocket}, and every emitted frame is tagged with the
 * `sessionId` and `streamId` it came from so a consumer can never confuse the
 * two Sessions.
 *
 * `maxFrames` is one global budget across all Sessions: reaching it aborts the
 * shared run, which is how a shell can say "give me N frames and stop".
 *
 * @param {object} options
 * @param {import('./client.mjs').DshClient} options.client
 * @param {string[]} options.sessionIds - at least two Sessions.
 * @param {number} [options.limit]
 * @param {boolean} [options.activate]
 * @param {boolean} [options.assistantStream]
 * @param {number} [options.idleTimeoutMs]
 * @param {number} [options.maxFrames] - global frame budget; 0 waits for the Host.
 * @param {number} [options.afterSeq]
 * @param {boolean} [options.reconnect]
 * @param {number} [options.maxRetries]
 * @param {AbortSignal} [options.signal]
 * @param {(value: any, index: number) => void} [options.onFrame] - tagged frames.
 * @param {(info: object) => void} [options.onRetry]
 * @param {(message: string) => void} [options.onWarning]
 * @param {(info: {sessionId: string, streamId: string}) => void} [options.onStream]
 * @returns {Promise<{frames: number, reconnects: number, sessions: Array<{sessionId: string, frames: number, reconnects: number, lastSeq: number|undefined, streamIds: string[]}>}>}
 */
export async function followMany({
  client,
  sessionIds,
  limit,
  activate = true,
  assistantStream,
  idleTimeoutMs = 0,
  maxFrames = 0,
  afterSeq,
  reconnect = true,
  maxRetries = 8,
  signal,
  onFrame,
  onRetry,
  onWarning,
  onStream,
}) {
  const ids = [...new Set((sessionIds ?? []).filter((id) => typeof id === 'string' && id.length > 0))]
  if (ids.length === 0) throw new UsageError('follow --sessions needs at least one non-empty sessionId')

  const mux = client.openMux()
  // One shared stop controller: the global frame budget and the caller's
  // signal both stop every Session's stream at the same instant.
  const stops = new AbortController()
  const forwardAbort = () => stops.abort()
  if (signal !== undefined) {
    if (signal.aborted) stops.abort()
    else signal.addEventListener('abort', forwardAbort, { once: true })
  }

  let frames = 0
  let reconnects = 0
  let budgetSpent = false
  const summaries = new Map(ids.map((id) => [id, { sessionId: id, frames: 0, reconnects: 0, lastSeq: undefined, streamIds: [] }]))

  try {
    const runs = ids.map(async (sessionId) => {
      const summary = summaries.get(sessionId)
      return await follow({
        client,
        sessionId,
        limit,
        activate,
        assistantStream,
        idleTimeoutMs,
        maxFrames: 0,
        afterSeq,
        reconnect,
        maxRetries,
        signal: stops.signal,
        openStream: (endpoint, args, options) => mux.openStream(endpoint, args, options),
        onStream: (streamId) => {
          summary.streamIds.push(streamId)
          onStream?.({ sessionId, streamId })
        },
        onRetry: (info) => {
          reconnects += 1
          summary.reconnects += 1
          onRetry?.({ ...info, sessionId })
        },
        onWarning: (message) => onWarning?.(`[${sessionId}] ${message}`),
        onFrame: (value, index) => {
          frames += 1
          summary.frames += 1
          if (value?.type === 'event' && typeof value.event?.seq === 'number') {
            summary.lastSeq = value.event.seq
          } else if (value?.type === 'snapshot') {
            for (const record of Array.isArray(value.records) ? value.records : []) {
              if (typeof record?.event?.seq === 'number') summary.lastSeq = record.event.seq
            }
            if (typeof value.cursor === 'number') summary.lastSeq = value.cursor
          }
          const streamId = summary.streamIds[summary.streamIds.length - 1]
          onFrame?.({ sessionId, ...(streamId === undefined ? {} : { streamId }), ...value }, index)
          if (maxFrames > 0 && frames >= maxFrames && !budgetSpent) {
            budgetSpent = true
            stops.abort()
          }
        },
      })
    })
    const settled = await Promise.allSettled(runs)
    if (!budgetSpent) {
      const failed = settled.find((entry) => entry.status === 'rejected')
      if (failed !== undefined) throw failed.reason
    }
  } finally {
    signal?.removeEventListener('abort', forwardAbort)
    mux.close()
  }

  return { frames, reconnects, sessions: [...summaries.values()] }
}

/**
 * Subscribe to the Host-wide Session control stream (`session/control`).
 *
 * Contract sections 5.1 and 8 step 7: one `{type:'baseline',value:{projections:
 * {[sessionId]:…}}}` frame followed by `{type:'projection',sessionId,seq,
 * changes}` frames. The stream must stay open indefinitely, which is why the
 * CLI exposes an idle guard instead of a total runtime limit. The endpoint takes
 * no `request` wrapper: `payload.args` must be exactly `{}`.
 *
 * @param {object} options
 * @param {import('./client.mjs').DshClient} options.client
 * @param {number} [options.idleTimeoutMs]
 * @param {number} [options.maxFrames]
 * @param {AbortSignal} [options.signal]
 * @param {(value: any, index: number) => void} [options.onFrame]
 * @returns {Promise<{frames: number}>}
 */
export async function controlWatch({ client, idleTimeoutMs = 0, maxFrames = 0, signal, onFrame }) {
  return watchStream({ client, endpoint: 'session/control', idleTimeoutMs, maxFrames, signal, onFrame })
}

/**
 * Subscribe to `remoteAccess/follow` (contract section 8 step 11).
 *
 * Live Host answers `{type:'baseline',owner:true}` and then holds the stream, so
 * the same `watchStream` machinery as `session/control` applies. Treating it as
 * a stream is what makes the `/api/remote.mux` reuse meaningful.
 *
 * @param {object} options
 * @param {import('./client.mjs').DshClient} options.client
 * @param {number} [options.idleTimeoutMs]
 * @param {number} [options.maxFrames]
 * @param {AbortSignal} [options.signal]
 * @param {(value: any, index: number) => void} [options.onFrame]
 * @returns {Promise<{frames: number}>}
 */
export async function remoteAccessWatch({ client, idleTimeoutMs = 0, maxFrames = 0, signal, onFrame }) {
  return watchStream({ client, endpoint: 'remoteAccess/follow', idleTimeoutMs, maxFrames, signal, onFrame })
}

/**
 * `session/observeState` - complete `SessionState` replacements, no snapshot.
 *
 * Contract section 5.1: `request:{sessionId}` → `state*`, where each frame is a
 * whole state (there is no `type` discriminator and no baseline). Thin wrapper
 * over {@link watchStream}: this is the streaming twin of `state`.
 *
 * @param {object} options
 * @param {import('./client.mjs').DshClient} options.client
 * @param {string} options.sessionId
 * @param {number} [options.idleTimeoutMs]
 * @param {number} [options.maxFrames]
 * @param {AbortSignal} [options.signal]
 * @param {(value: any, index: number) => void} [options.onFrame]
 * @returns {Promise<{frames: number}>}
 */
export async function observeState({ client, sessionId, idleTimeoutMs = 0, maxFrames = 0, signal, onFrame }) {
  if (typeof sessionId !== 'string' || sessionId.length === 0) {
    throw new UsageError('state watch needs a non-empty <sessionId>')
  }
  return watchStream({
    client,
    endpoint: 'session/observeState',
    args: { request: { sessionId } },
    idleTimeoutMs,
    maxFrames,
    signal,
    onFrame,
  })
}

/**
 * `session/observeProjections` - `{type:'ready'}` then one projection change
 * frame per committed event (contract section 5.1, `request:{sessionId}`).
 *
 * @param {object} options
 * @param {import('./client.mjs').DshClient} options.client
 * @param {string} options.sessionId
 * @param {number} [options.idleTimeoutMs]
 * @param {number} [options.maxFrames]
 * @param {AbortSignal} [options.signal]
 * @param {(value: any, index: number) => void} [options.onFrame]
 * @returns {Promise<{frames: number}>}
 */
export async function observeProjections({ client, sessionId, idleTimeoutMs = 0, maxFrames = 0, signal, onFrame }) {
  if (typeof sessionId !== 'string' || sessionId.length === 0) {
    throw new UsageError('projections watch needs a non-empty <sessionId>')
  }
  return watchStream({
    client,
    endpoint: 'session/observeProjections',
    args: { request: { sessionId } },
    idleTimeoutMs,
    maxFrames,
    signal,
    onFrame,
  })
}

/**
 * `session/observeEvent` - `{type:'ready'}` then durable event frames, with no
 * snapshot (contract section 5.1, `request:{address}`). Unlike `follow` this
 * cannot recover history, so it is the cheap "events from now on" subscription.
 *
 * @param {object} options
 * @param {import('./client.mjs').DshClient} options.client
 * @param {string} options.sessionId
 * @param {number} [options.idleTimeoutMs]
 * @param {number} [options.maxFrames]
 * @param {AbortSignal} [options.signal]
 * @param {(value: any, index: number) => void} [options.onFrame]
 * @returns {Promise<{frames: number}>}
 */
export async function observeEvent({ client, sessionId, idleTimeoutMs = 0, maxFrames = 0, signal, onFrame }) {
  if (typeof sessionId !== 'string' || sessionId.length === 0) {
    throw new UsageError('events observe needs a non-empty <sessionId>')
  }
  return watchStream({
    client,
    endpoint: 'session/observeEvent',
    args: { request: { address: { kind: 'session', sessionId } } },
    idleTimeoutMs,
    maxFrames,
    signal,
    onFrame,
  })
}

/**
 * Shared body of every "open this stream and hold it" command.
 * @param {object} options
 * @param {import('./client.mjs').DshClient} options.client
 * @param {string} options.endpoint
 * @param {Record<string, unknown>} [options.args] - wire arguments; `{}` when omitted.
 * @param {number} [options.idleTimeoutMs]
 * @param {number} [options.maxFrames]
 * @param {AbortSignal} [options.signal]
 * @param {(value: any, index: number) => void} [options.onFrame]
 * @returns {Promise<{frames: number}>}
 */
export async function watchStream({ client, endpoint, args, idleTimeoutMs = 0, maxFrames = 0, signal, onFrame }) {
  let frames = 0
  for await (const value of client.stream(endpoint, args ?? {}, { idleTimeoutMs, signal })) {
    frames += 1
    onFrame?.(value, frames)
    if (maxFrames > 0 && frames >= maxFrames) break
  }
  return { frames }
}

/**
 * Create a Session (`session/create`, contract 5.1).
 *
 * `request:{workspaceId?,cwd?,sessionId?,agentPreset?}` → `{sessionId,
 * agentPreset?}`. The live descriptor also *accepts* a `title` field but does
 * not apply it (verified: the session stays blank/untitled), so titling is a
 * separate `session/rename` call - which is exactly what `sessions create`
 * does when `--title` is given.
 *
 * @param {object} options
 * @param {import('./client.mjs').DshClient} options.client
 * @param {string} [options.cwd]
 * @param {string} [options.sessionId]
 * @param {string} [options.agentPreset]
 * @returns {Promise<{sessionId: string, agentPreset?: string}>}
 */
export async function createSession({ client, cwd, sessionId, agentPreset }) {
  const request = {}
  if (typeof cwd === 'string' && cwd.length > 0) request.cwd = cwd
  if (typeof sessionId === 'string' && sessionId.length > 0) request.sessionId = sessionId
  if (typeof agentPreset === 'string' && agentPreset.length > 0) request.agentPreset = agentPreset
  const value = await client.request('session/create', { request })
  if (value === null || typeof value !== 'object' || typeof value.sessionId !== 'string') {
    throw new ProtocolError('session/create returned no sessionId')
  }
  return value
}

/**
 * Rename one Session (`session/rename`), also used to title the smoke Session.
 * @param {object} options
 * @param {import('./client.mjs').DshClient} options.client
 * @param {string} options.sessionId
 * @param {string} options.title
 * @returns {Promise<{title: string, seq: number}>}
 */
export async function renameSession({ client, sessionId, title }) {
  const value = await client.request('session/rename', { request: { sessionId, title } })
  if (value === null || typeof value !== 'object' || typeof value.title !== 'string') {
    throw new ProtocolError('session/rename returned no title')
  }
  return value
}

/**
 * Read one Session's live state via `session/state`.
 *
 * Contract sections 5.1 and 7: `request:{sessionId}` →
 * `{cursor,active,running,queue:SessionQueuedItem[]|null,pendingInput[]}`.
 * Note that `queue` is `null` when the projection is unavailable, so callers see
 * `queueCount: null` rather than a misleading `0`.
 *
 * @param {object} options
 * @param {import('./client.mjs').DshClient} options.client
 * @param {string} options.sessionId
 * @returns {Promise<{value: {cursor: number, active: boolean, running: boolean, queue: any[]|null, pendingInput: string[]}, queueCount: number|null}>}
 */
export async function sessionState({ client, sessionId }) {
  if (typeof sessionId !== 'string' || sessionId.length === 0) {
    throw new UsageError('state needs a non-empty <sessionId>')
  }
  const value = await client.request('session/state', { request: { sessionId } })
  if (value === null || typeof value !== 'object' || typeof value.cursor !== 'number') {
    throw new ProtocolError('session/state returned no numeric `cursor`')
  }
  return {
    value,
    queueCount: Array.isArray(value.queue) ? value.queue.length : null,
  }
}

/**
 * Cancel whatever the Session is currently running (`session/cancel`).
 *
 * Contract 5.1: `request:{sessionId}` → `{accepted:true}`. The Host accepts this
 * even for an idle Session (observation, nothing to interrupt), so `accepted`
 * alone does not mean a turn was actually stopped.
 *
 * @param {object} options
 * @param {import('./client.mjs').DshClient} options.client
 * @param {string} options.sessionId
 * @returns {Promise<{value: {accepted: true}}>}
 */
export async function cancelSession({ client, sessionId }) {
  if (typeof sessionId !== 'string' || sessionId.length === 0) {
    throw new UsageError('cancel needs a non-empty <sessionId>')
  }
  const value = await client.request('session/cancel', { request: { sessionId } })
  if (value === null || typeof value !== 'object' || value.accepted !== true) {
    throw new ProtocolError('session/cancel did not answer {accepted:true}')
  }
  return { value }
}

/**
 * Block until the Session settles (`session/wait`).
 *
 * Contract 5.1: `request:{sessionId,timeoutMs?,afterSeq?,maxMessages?}` →
 * `{reason:'idle'|'input-required'|'timeout',state,output:{records,truncated}}`.
 * The live Host rejects `timeoutMs:0` (`gateway/bad-request`), so an omitted
 * `timeoutMs` means "until the Session settles", and a supplied one must be a
 * positive millisecond count. The HTTP call is given a grace window on top of
 * the wait timeout, otherwise the client would time out before the Host does.
 *
 * @param {object} options
 * @param {import('./client.mjs').DshClient} options.client
 * @param {string} options.sessionId
 * @param {number} [options.timeoutMs]
 * @param {number} [options.afterSeq]
 * @param {number} [options.maxMessages]
 * @returns {Promise<{value: any, rows: Array<{seq: number, type: string, role: string, text: string}>}>}
 */
export async function waitSession({ client, sessionId, timeoutMs, afterSeq, maxMessages }) {
  if (typeof sessionId !== 'string' || sessionId.length === 0) {
    throw new UsageError('wait needs a non-empty <sessionId>')
  }
  const request = { sessionId }
  if (timeoutMs !== undefined) {
    if (!Number.isSafeInteger(timeoutMs) || timeoutMs <= 0) {
      throw new UsageError('--timeout must be a positive integer number of milliseconds (the Host rejects timeoutMs:0)')
    }
    request.timeoutMs = timeoutMs
  }
  if (afterSeq !== undefined) request.afterSeq = afterSeq
  if (maxMessages !== undefined) request.maxMessages = maxMessages
  const value = await client.request(
    'session/wait',
    { request },
    { timeoutMs: timeoutMs === undefined ? 0 : timeoutMs + 15_000 },
  )
  if (value === null || typeof value !== 'object' || typeof value.reason !== 'string') {
    throw new ProtocolError('session/wait returned no `reason`')
  }
  const records = Array.isArray(value.output?.records) ? value.output.records : []
  return {
    value: {
      reason: value.reason,
      state: value.state,
      output: { records, truncated: value.output?.truncated === true },
    },
    rows: records.map(summarizeRecord).filter((row) => row !== null),
  }
}

/**
 * Read the Host model catalog (`session/modelCatalog`, contract 5.1).
 *
 * Live shape is a superset of the documented `ModelCatalog{groups,default,
 * failures}`: this build also returns `routableProviders` and per-model
 * `reasoning.efforts`. The CLI keeps `groups`/`default`/`failures` and ignores
 * the rest for rendering, but `--json` passes the value through verbatim.
 *
 * @param {{client: import('./client.mjs').DshClient}} options
 * @returns {Promise<{value: any}>}
 */
export async function modelCatalog({ client }) {
  const value = await client.request('session/modelCatalog', {})
  if (value === null || typeof value !== 'object' || !Array.isArray(value.groups)) {
    throw new ProtocolError('session/modelCatalog returned no `groups` array')
  }
  return { value }
}

/**
 * Read Host facts from the `$events` logical stream's `ready` frame.
 *
 * The contract has no `host/*` namespace (section 0): host facts appear only in
 * the first `$events` frame, `{type:'ready',clientId,host:{home}}`. This opens
 * that stream, keeps the one frame, and cancels immediately - the same
 * open/`cancel` half-close the mux protocol documents.
 *
 * @param {{client: import('./client.mjs').DshClient}} options
 * @returns {Promise<{value: {clientId: string, host: any}, ready: any}>}
 */
export async function hostInfo({ client }) {
  const iterator = client.stream('$events', {})[Symbol.asyncIterator]()
  try {
    const first = await iterator.next()
    if (first.done === true) throw new ProtocolError('$events stream ended before its ready frame')
    const ready = first.value
    if (ready === null || typeof ready !== 'object' || ready.type !== 'ready') {
      throw new ProtocolError(`$events first frame is ${JSON.stringify(ready?.type)}; expected "ready"`)
    }
    return {
      value: { clientId: String(ready.clientId ?? ''), host: ready.host ?? null },
      ready,
    }
  } finally {
    await iterator.return?.()
  }
}

// ---------------------------------------------------------------- raw fallback

/**
 * Endpoint grammar accepted by `raw`.
 *
 * Every typert Remote is `<namespace>/<method>`; the Gateway-internal event
 * endpoint is the only bare name (`$events`, plus its unary `$events/result`).
 * The check is deliberately loose about names (the Host is the authority on
 * which ones exist) and strict about shape, so a typo like `not-an-endpoint`
 * becomes a usage error instead of an HTTP 404 with a URL that escapes
 * `/api/`.
 */
export const ENDPOINT_PATTERN = /^(?:\$[A-Za-z][A-Za-z0-9_$.-]*(?:\/[A-Za-z][A-Za-z0-9_$.-]*)?|[A-Za-z][A-Za-z0-9_$.-]*\/[A-Za-z][A-Za-z0-9_$.-]*)$/

/**
 * @param {unknown} endpoint
 * @returns {string}
 * @throws {UsageError} when the endpoint cannot name a `/api/` route.
 */
export function assertEndpoint(endpoint) {
  if (typeof endpoint !== 'string' || !ENDPOINT_PATTERN.test(endpoint)) {
    throw new UsageError(
      `raw needs an endpoint of the form <namespace>/<method> (for example session/list), got ${JSON.stringify(endpoint ?? '')}`,
    )
  }
  return endpoint
}

/**
 * Invoke any Host endpoint unary (`raw`): the escape hatch for the ~210
 * endpoints this CLI has no dedicated command for.
 *
 * Contract section 2: `POST /api/<namespace>/<method>` with the caller-supplied
 * `payload.args` verbatim. Unlike the dedicated commands this performs **no**
 * shape validation of the result - it returns `result.value` exactly as sent, so
 * `--json` is a true "what did the Host say" view and Host error codes map
 * straight onto the documented exit codes.
 *
 * @param {object} options
 * @param {import('./client.mjs').DshClient} options.client
 * @param {string} options.endpoint
 * @param {Record<string, unknown>} [options.args] - `payload.args`; `{}` when omitted.
 * @param {number} [options.timeoutMs] - 0 waits forever.
 * @returns {Promise<{value: unknown}>}
 */
export async function rawCall({ client, endpoint, args, timeoutMs }) {
  const target = assertEndpoint(endpoint)
  const options = typeof timeoutMs === 'number' ? { timeoutMs } : {}
  const value = await client.request(target, args ?? {}, options)
  return { value }
}

/**
 * Open any Host stream endpoint (`raw --watch`) and yield its items.
 *
 * The stream half of the escape hatch: the contract's streaming endpoints are
 * declared per endpoint, so the only portable thing to do is open the mux
 * logical stream with the caller's arguments and print what arrives.
 *
 * @param {object} options
 * @param {import('./client.mjs').DshClient} options.client
 * @param {string} options.endpoint
 * @param {Record<string, unknown>} [options.args]
 * @param {number} [options.idleTimeoutMs]
 * @param {number} [options.maxFrames]
 * @param {AbortSignal} [options.signal]
 * @param {(value: any, index: number) => void} [options.onFrame]
 * @returns {Promise<{frames: number}>}
 */
export async function rawWatch({ client, endpoint, args, idleTimeoutMs = 0, maxFrames = 0, signal, onFrame }) {
  const target = assertEndpoint(endpoint)
  return watchStream({ client, endpoint: target, args, idleTimeoutMs, maxFrames, signal, onFrame })
}

// ------------------------------------------------- $events uplink ($events/result)

/** Gateway-internal logical stream that forwards application-selected events. */
export const EVENT_FEED_ENDPOINT = '$events'

/** Unary endpoint that answers one forwarded waterfall (`$events/result`). */
export const EVENT_RESULT_ENDPOINT = '$events/result'

/** `--answer` modes of `events feed`. */
export const EVENT_ANSWER_MODES = Object.freeze(['none', 'next', 'allow', 'deny', 'result', 'reject'])

/**
 * Answer vocabulary of the `approval/request` waterfall (`ApprovalOutcome`).
 * `allow`/`deny` are the one-shot approval outcomes the Host expects back.
 */
export const APPROVAL_ALLOWED = 'allowed-once'
export const APPROVAL_REJECTED = 'rejected'

/**
 * Build the `outcome` object of one `$events/result` call.
 *
 * Contract section 4: `payload.args = {clientId,eventId,outcome}` with
 * `outcome = {kind:'next'} | {kind:'result',value?} | {kind:'rejected',error}`;
 * `next` delegates to the next waterfall listener (so the Host chain decides),
 * `result` settles the Host waterfall with a value (`approval/request` expects
 * `'allowed-once'`/`'rejected'`; `user-questions/request` expects
 * `{answers:[{id,selected,custom?}]}`), and `rejected` fails it with
 * `{name,message,code?,details?}`.
 *
 * @param {object} options
 * @param {string} options.answer - one of {@link EVENT_ANSWER_MODES} except `none`.
 * @param {unknown} [options.value] - `--value` for `result`.
 * @param {string} [options.code] - `--code` for `reject`.
 * @param {string} [options.message] - `--message` for `reject`.
 * @returns {{kind: 'next'} | {kind: 'result', value?: unknown} | {kind: 'rejected', error: {name: string, message: string, code?: string}}}
 */
export function buildEventOutcome({ answer, value, code, message }) {
  switch (answer) {
    case 'next':
      return { kind: 'next' }
    case 'allow':
      return { kind: 'result', value: APPROVAL_ALLOWED }
    case 'deny':
      return { kind: 'result', value: APPROVAL_REJECTED }
    case 'result':
      return value === undefined ? { kind: 'result' } : { kind: 'result', value }
    case 'reject':
      return {
        kind: 'rejected',
        error: {
          name: 'dsh-cli/event-rejected',
          message: typeof message === 'string' && message.length > 0 ? message : 'rejected by dsh-cli',
          ...(typeof code === 'string' && code.length > 0 ? { code } : {}),
        },
      }
    default:
      throw new UsageError(`--answer must be one of ${EVENT_ANSWER_MODES.join('|')}, got ${JSON.stringify(answer)}`)
  }
}

/**
 * Consume the `$events` logical stream and optionally answer its waterfalls.
 *
 * Contract section 4: the stream opens with `{type:'ready',clientId,host:{home}}`
 * and then forwards `{type:'emit',event,args}` notifications,
 * `{type:'waterfall',event,eventId,agentId,request}` invocations and
 * `{type:'cancel',eventId}` retractions. **Only an owner Peer** can answer a
 * waterfall, and the answer is a *unary* call - `POST /api/$events/result` with
 * `payload.args = {clientId,eventId,outcome}` - not an uplink `item` frame.
 *
 * `answer:'none'` keeps the historical read-only behaviour; any other mode turns
 * this into a complete consumer that settles every waterfall it receives. The
 * `clientId` in each result must be the one from this stream's `ready` frame,
 * and the Host correlates the answer to the Peer that stream belongs to.
 *
 * @param {object} options
 * @param {import('./client.mjs').DshClient} options.client
 * @param {string} [options.answer] - `none|next|allow|deny|result|reject`.
 * @param {unknown} [options.value] - `--value` for `answer:'result'`.
 * @param {string} [options.code]
 * @param {string} [options.message]
 * @param {number} [options.idleTimeoutMs]
 * @param {number} [options.maxFrames]
 * @param {AbortSignal} [options.signal]
 * @param {(value: any, index: number) => void} [options.onFrame]
 * @param {(result: {event: string, eventId: string, outcome: unknown, value?: unknown}) => void} [options.onAnswer]
 * @returns {Promise<{frames: number, answered: number, clientId: string, answers: Array<{event: string, eventId: string, outcome: unknown}>}>}
 */
export async function eventFeed({
  client,
  answer = 'none',
  value,
  code,
  message,
  idleTimeoutMs = 0,
  maxFrames = 0,
  signal,
  onFrame,
  onAnswer,
}) {
  if (!EVENT_ANSWER_MODES.includes(answer)) {
    throw new UsageError(`--answer must be one of ${EVENT_ANSWER_MODES.join('|')}, got ${JSON.stringify(answer)}`)
  }
  let frames = 0
  let answered = 0
  let clientId = ''
  const answers = []
  for await (const frame of client.stream(EVENT_FEED_ENDPOINT, {}, { idleTimeoutMs, signal })) {
    frames += 1
    if (frame?.type === 'ready' && typeof frame.clientId === 'string') clientId = frame.clientId
    onFrame?.(frame, frames)
    if (frame?.type === 'waterfall' && answer !== 'none') {
      if (clientId.length === 0) {
        throw new ProtocolError('$events sent a waterfall before its ready frame, so there is no clientId to correlate a result with')
      }
      const outcome = buildEventOutcome({ answer, value, code, message })
      const args = { clientId, eventId: frame.eventId, outcome }
      const result = await client.request(EVENT_RESULT_ENDPOINT, args)
      const record = { event: String(frame.event ?? ''), eventId: String(frame.eventId ?? ''), outcome }
      answers.push(record)
      answered += 1
      onAnswer?.({ ...record, value: result })
    }
    if (maxFrames > 0 && frames >= maxFrames) break
  }
  return { frames, answered, clientId, answers }
}

// ------------------------------------------------------- workspace read surface

/** Workspace stream carrying the baseline plus ordered increments. */
export const WORKSPACE_FEED_ENDPOINT = 'workspace/follow'

/**
 * Read the Workspace registry's read state from `workspace/follow`.
 *
 * There is **no** `workspace/list` in this build (section 5.2's 11-method
 * `workspace` namespace is create/rename/delete/insertBefore/
 * insertSessionBefore/archiveSession/unarchiveSession/pinSession/unpinSession/
 * initializeDefault/follow): the read model is the **baseline frame** of
 * `workspace/follow`, `{type:'baseline',value:{items,archivedSessionIds,
 * pinnedSessionIds}}`. This opens that stream, keeps the baseline and cancels -
 * the same first-frame trick `host info` uses on `$events`.
 *
 * @param {{client: import('./client.mjs').DshClient}} options
 * @returns {Promise<{value: {items: any[], archivedSessionIds: string[], pinnedSessionIds: string[]}, rows: Array<{workspaceId: string, title: string, sessions: number, path: string, updatedAt: string}>, frame: any}>}
 */
export async function listWorkspaces({ client }) {
  const iterator = client.stream(WORKSPACE_FEED_ENDPOINT, {})[Symbol.asyncIterator]()
  try {
    const first = await iterator.next()
    if (first.done === true) throw new ProtocolError('workspace/follow ended before its baseline frame')
    const frame = first.value
    if (frame === null || typeof frame !== 'object' || frame.type !== 'baseline') {
      throw new ProtocolError(`workspace/follow first frame is ${JSON.stringify(frame?.type)}; expected "baseline"`)
    }
    const baseline = frame.value ?? {}
    const value = {
      items: Array.isArray(baseline.items) ? baseline.items : [],
      archivedSessionIds: Array.isArray(baseline.archivedSessionIds) ? baseline.archivedSessionIds : [],
      pinnedSessionIds: Array.isArray(baseline.pinnedSessionIds) ? baseline.pinnedSessionIds : [],
    }
    return { value, rows: workspaceRows(value), frame }
  } finally {
    await iterator.return?.()
  }
}

/**
 * Hold `workspace/follow` open (`workspaces watch`): `baseline`, then `upsert` /
 * `remove` / `order` / `archived` / `pinned` / `replace` frames.
 *
 * @param {object} options
 * @param {import('./client.mjs').DshClient} options.client
 * @param {number} [options.idleTimeoutMs]
 * @param {number} [options.maxFrames]
 * @param {AbortSignal} [options.signal]
 * @param {(value: any, index: number) => void} [options.onFrame]
 * @returns {Promise<{frames: number}>}
 */
export async function workspaceWatch({ client, idleTimeoutMs = 0, maxFrames = 0, signal, onFrame }) {
  return watchStream({ client, endpoint: WORKSPACE_FEED_ENDPOINT, idleTimeoutMs, maxFrames, signal, onFrame })
}

