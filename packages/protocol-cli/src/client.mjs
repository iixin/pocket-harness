/**
 * Standalone DSH Host client: the only module that speaks the wire protocol.
 *
 * Transport is intentionally minimal and runtime-portable: HTTP uses the global
 * `fetch`, streams use the global `WebSocket`. No dependency on the official
 * `@deepseek-ai/*` packages and no `node:*` import at all - the file can be
 * lifted into another JS runtime that provides `fetch`, `WebSocket`, `crypto`
 * and `AbortController`. (WebSocket cookie auth needs a runtime whose
 * constructor accepts a `{ headers }` init; pass `createSocket` to override.)
 *
 * Wire facts implemented here (PROTOCOL-CONTRACT.md):
 * - unary: `POST /api/<namespace>/<method>` with
 *   `{type:'client-request',rpcId,method,payload:{args:{<wireName>:value}}}`
 *   and response `{type:'server-response',rpcId,result:{ok,...}}` (section 2).
 * - stream: one `GET /api/remote.mux` WebSocket; open a logical stream with
 *   `{type:'open',streamId,endpoint,payload:{args}}`, then read Host
 *   `item`/`error`/`end` frames and optionally half-close/cancel (section 4).
 *   **One socket carries many logical streams**, keyed by the client-generated
 *   `streamId`; already-ended streams drop late frames and only a duplicate
 *   `open` is an error. {@link MuxSocket} implements that demultiplexing, and
 *   {@link DshClient.openMux} hands out the shared socket.
 * - failures are `{code,message,details}` (section 6) and keep their code.
 */

import { AuthError, ForbiddenError, NetworkError, ProtocolError, RemoteError, TimeoutError } from './errors.mjs'

/** WebSocket path shared by every streaming endpoint. */
export const MUX_PATH = '/api/remote.mux'

/**
 * Fresh correlation id for `rpcId`/`streamId`.
 * @param {string} [prefix]
 * @returns {string}
 */
export function randomId(prefix = '') {
  const cryptoApi = globalThis.crypto
  const raw = typeof cryptoApi?.randomUUID === 'function'
    ? cryptoApi.randomUUID()
    : `${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 10)}`
  return `${prefix}${raw}`
}

/**
 * Inbox, idle guard and terminal state of one logical stream on a
 * {@link MuxSocket}. The socket owns the transport; one of these owns exactly
 * one `streamId`, so streams cannot observe each other's frames.
 */
class LogicalStream {
  /**
   * @param {object} options
   * @param {string} options.streamId
   * @param {number} options.idleTimeoutMs - 0 disables the guard.
   */
  constructor({ streamId, idleTimeoutMs }) {
    this.streamId = streamId
    this.idleTimeoutMs = idleTimeoutMs
    /** @type {Array<{kind: 'item', value: unknown} | {kind: 'end'}>} */
    this.inbox = []
    this.finished = false
    /** @type {Error|undefined} */
    this.failure = undefined
    /** True once the Host ended this stream (`end`/`error`), so no `cancel` is owed. */
    this.remoteEnded = false
    this.wake = undefined
    this.timer = undefined
    /** True once the `open` frame reached the socket; uplink frames wait for it. */
    this.opened = false
    /** @type {Promise<void>} resolves when {@link markOpened} ran. */
    this.openedPromise = new Promise((resolveOpened) => {
      this.resolveOpened = resolveOpened
    })
  }

  /** Mark the `open` frame as sent and wake anything waiting to send uplink. */
  markOpened() {
    if (this.opened) return
    this.opened = true
    this.resolveOpened()
  }

  /** Resume the pump waiting on this stream. */
  notify() {
    if (this.wake !== undefined) {
      const resume = this.wake
      this.wake = undefined
      resume()
    }
  }

  /** @param {unknown} value */
  push(value) {
    this.inbox.push({ kind: 'item', value })
    this.notify()
  }

  /** Host `end` frame: a normal terminator. */
  end() {
    this.remoteEnded = true
    this.inbox.push({ kind: 'end' })
    this.finished = true
    this.notify()
  }

  /**
   * Terminal failure.
   * @param {Error} error
   * @param {{remote?: boolean}} [options] - `remote` marks a Host-authored
   *   `error` frame, which must not be answered with an extra `cancel`.
   */
  fail(error, { remote = false } = {}) {
    if (remote) this.remoteEnded = true
    this.failure ??= error
    this.finished = true
    this.notify()
  }

  /** (Re)arm the per-stream idle guard. */
  arm() {
    if (!(this.idleTimeoutMs > 0)) return
    this.disarm()
    this.timer = setTimeout(() => {
      this.fail(new TimeoutError(`no stream frame for ${this.idleTimeoutMs}ms`))
    }, this.idleTimeoutMs)
    this.timer?.unref?.()
  }

  /** Stop the idle guard. */
  disarm() {
    if (this.timer !== undefined) {
      clearTimeout(this.timer)
      this.timer = undefined
    }
  }
}

/**
 * One `/api/remote.mux` WebSocket carrying N logical streams.
 *
 * Contract section 4: `streamId` is client-generated and unique per logical
 * stream; one socket multiplexes them, `item`/`error`/`end` frames are keyed by
 * that id, and frames for a stream that already ended are dropped by the
 * receiver (this class does the same). A socket is opened lazily by the first
 * {@link openStream}, retired when its last stream detaches, and transparently
 * replaced by the next {@link openStream} after a drop - which is what lets a
 * reconnecting consumer re-attach without owning socket state.
 */
export class MuxSocket {
  /**
   * @param {object} options
   * @param {string} options.url - `ws(s)://host/api/remote.mux`.
   * @param {(url: string, init: object) => WebSocket} options.createSocket - WebSocket factory seam.
   * @param {string} [options.cookie] - Cookie request header value.
   */
  constructor({ url, createSocket, cookie = '' }) {
    if (typeof url !== 'string' || url.length === 0) throw new TypeError('MuxSocket requires a url')
    if (typeof createSocket !== 'function') throw new TypeError('MuxSocket requires a createSocket factory')
    this.url = url
    this.createSocket = createSocket
    this.cookie = cookie
    /** @type {WebSocket|undefined} */
    this.socket = undefined
    /** @type {Promise<void>|undefined} */
    this.ready = undefined
    this.opened = false
    this.closed = false
    /** @type {Map<string, LogicalStream>} */
    this.streams = new Map()
  }

  /** `true` while the shared socket is up. */
  get live() {
    return this.socket !== undefined && this.opened === true
  }

  /** Number of logical streams currently attached to the shared socket. */
  get size() {
    return this.streams.size
  }

  /**
   * Open one logical stream on the shared socket.
   *
   * Nothing is sent until the returned generator is first advanced, so a frame
   * can never arrive for a stream whose inbox does not exist yet. The object
   * carries the `streamId` it will send, which is what a multiplexed consumer
   * uses to attribute frames.
   *
   * @param {string} endpoint - streaming endpoint, e.g. `session/follow`.
   * @param {Record<string, unknown>} args - wire arguments (`payload.args`).
   * @param {object} [options]
   * @param {number} [options.idleTimeoutMs] - fail after this long without a frame; 0 disables.
   * @param {AbortSignal} [options.signal]
   * @returns {AsyncGenerator<unknown, void, undefined> & {streamId: string}}
   */
  openStream(endpoint, args, { idleTimeoutMs = 0, signal } = {}) {
    const streamId = randomId('stream-')
    const stream = new LogicalStream({ streamId, idleTimeoutMs })
    const generator = this.#pump(stream, endpoint, args ?? {}, signal)
    generator.streamId = streamId
    /** Resolves once the mux `open` frame for this stream was handed to the socket. */
    generator.opened = stream.openedPromise
    return generator
  }

  /**
   * Send one Client-to-Host uplink item for an already-open logical stream.
   * A stream whose `open` frame is not out yet must wait on its `opened`.
   * @param {string} streamId
   * @param {unknown} value
   */
  sendItem(streamId, value) {
    this.#send({ type: 'item', streamId, value })
  }

  /**
   * Half-close a logical stream's uplink (`end` frame) without ending its
   * downlink.
   * @param {string} streamId
   */
  sendEnd(streamId) {
    this.#send({ type: 'end', streamId })
  }

  /**
   * Send the contract's `cancel` frame for a logical stream.
   * @param {string} streamId
   */
  sendCancel(streamId) {
    this.#send({ type: 'cancel', streamId })
  }

  /** Close the shared socket and fail every attached stream. Idempotent. */
  close() {
    this.closed = true
    const socket = this.socket
    this.socket = undefined
    this.ready = undefined
    this.opened = false
    if (socket !== undefined) {
      try {
        socket.close()
      } catch {
        // already closed
      }
    }
    for (const stream of [...this.streams.values()]) {
      stream.fail(new NetworkError('mux socket was closed by the caller', { details: { url: this.url } }))
    }
    this.streams.clear()
  }

  /**
   * Ensure a socket exists and is open.
   * @returns {Promise<void>}
   */
  #requireReady() {
    if (this.closed) throw new NetworkError('mux socket was closed by the caller')
    if (this.socket !== undefined && this.ready !== undefined) return this.ready

    const init = this.cookie.length > 0 ? { headers: { cookie: this.cookie } } : undefined
    let socket
    try {
      socket = init === undefined ? this.createSocket(this.url, {}) : this.createSocket(this.url, init)
    } catch (cause) {
      throw new NetworkError(`cannot open ${this.url}: ${cause?.message ?? cause}`, { cause })
    }
    this.socket = socket
    this.opened = false
    this.ready = new Promise((resolveReady, rejectReady) => {
      socket.addEventListener('open', () => {
        if (this.socket !== socket) return
        this.opened = true
        resolveReady()
      })
      socket.addEventListener('message', (event) => {
        if (this.socket !== socket) return
        this.#onMessage(event)
      })
      socket.addEventListener('error', () => {
        // Runtimes report both a rejected upgrade and an abnormal drop through
        // `error`; only the open-frame milestone tells them apart.
        if (this.socket !== socket) return
        const error = this.opened
          ? new NetworkError(`mux socket to ${this.url} failed (stream interrupted)`)
          : new NetworkError(`WebSocket to ${this.url} failed: upgrade rejected (cookie/trust fence) or Host unreachable`)
        if (!this.opened) rejectReady(error)
        this.#failAll(error)
        this.#retire()
      })
      socket.addEventListener('close', () => {
        // A close *without* a Host `end`/`error` frame is an interrupted
        // stream, not a completed one: report it as transport failure so
        // callers (for example `follow`'s reconnect loop) can tell them apart.
        if (this.socket !== socket) return
        const error = this.opened
          ? new NetworkError(
            `mux socket to ${this.url} closed before the Host sent an end frame`,
            { details: { url: this.url } },
          )
          : new NetworkError(`mux socket to ${this.url} closed before it opened`)
        if (!this.opened) rejectReady(error)
        this.#failAll(error)
        this.socket = undefined
        this.ready = undefined
        this.opened = false
      })
    })
    return this.ready
  }

  /**
   * Route one Host frame to the stream it names. Frames for streams that
   * already ended are dropped (contract section 4).
   * @param {MessageEvent} event
   */
  #onMessage(event) {
    const raw = typeof event.data === 'string' ? event.data : String(event.data)
    let frame
    try {
      frame = JSON.parse(raw)
    } catch (cause) {
      this.#failAll(new ProtocolError(`mux frame is not JSON: ${cause?.message ?? cause}`, { cause }))
      return
    }
    if (frame === null || typeof frame !== 'object') return
    const stream = this.streams.get(frame.streamId)
    if (stream === undefined) return
    stream.arm()
    if (frame.type === 'item') {
      stream.push(frame.value)
      return
    }
    if (frame.type === 'error') {
      this.streams.delete(stream.streamId)
      stream.fail(new RemoteError(frame.error), { remote: true })
      return
    }
    if (frame.type === 'end') {
      this.streams.delete(stream.streamId)
      stream.end()
    }
  }

  /** @param {Error} error */
  #failAll(error) {
    for (const stream of this.streams.values()) stream.fail(error)
  }

  /** @param {{type: string, streamId: string} & Record<string, unknown>} frame */
  #send(frame) {
    const socket = this.socket
    if (socket === undefined) return
    try {
      socket.send(JSON.stringify(frame))
    } catch {
      // socket already closed
    }
  }

  /**
   * Close the socket because it carries no stream any more, keeping this
   * `MuxSocket` reusable: the next {@link openStream} dials a fresh socket.
   */
  #retire() {
    const socket = this.socket
    this.socket = undefined
    this.ready = undefined
    this.opened = false
    if (socket === undefined) return
    try {
      socket.close()
    } catch {
      // already closed
    }
  }

  /**
   * Drive one logical stream: register the inbox, send `open`, yield items.
   *
   * The generator owns its `streamId` only: it sends `cancel` on early
   * `return`/`throw` (never after a Host `end`/`error`), unregisters itself, and
   * retires the shared socket when it was the last stream - it never closes a
   * socket another stream is still using.
   */
  async *#pump(stream, endpoint, args, signal) {
    const streamId = stream.streamId
    this.streams.set(streamId, stream)

    const onAbort = () => {
      stream.fail(new TimeoutError('stream cancelled by caller', { code: 'cli/cancelled' }))
    }
    if (signal !== undefined) {
      if (signal.aborted) onAbort()
      else signal.addEventListener('abort', onAbort, { once: true })
    }

    try {
      if (stream.failure !== undefined) throw stream.failure
      await this.#requireReady()
      if (stream.failure !== undefined) throw stream.failure
      this.#send({ type: 'open', streamId, endpoint, payload: { args } })
      stream.markOpened()
      stream.arm()
      for (;;) {
        if (stream.inbox.length > 0) {
          const entry = stream.inbox.shift()
          if (entry.kind === 'item') {
            yield entry.value
            continue
          }
          return
        }
        if (stream.failure !== undefined) throw stream.failure
        if (stream.finished) return
        await new Promise((resolve) => {
          stream.wake = resolve
        })
      }
    } finally {
      stream.disarm()
      if (signal !== undefined) signal.removeEventListener('abort', onAbort)
      // A consumer that walks away owes the Host a cancel frame; a stream the
      // Host already ended (or whose socket died) does not.
      if (!stream.remoteEnded) this.#send({ type: 'cancel', streamId })
      this.streams.delete(streamId)
      if (this.streams.size === 0 && !this.closed) this.#retire()
    }
  }
}

/**
 * One HTTP RPC + mux stream connection to a Host origin.
 */
export class DshClient {
  /**
   * @param {object} options
   * @param {string} options.baseUrl - origin such as `http://127.0.0.1:14856`.
   * @param {string} [options.cookie] - Cookie request header value (`dsh-auth-...=...`).
   * @param {number} [options.timeoutMs] - per-unary-call timeout; default 30s.
   * @param {(url: string, init: object) => WebSocket} [options.createSocket] - WebSocket factory seam.
   */
  constructor({ baseUrl, cookie = '', timeoutMs = 30_000, createSocket } = {}) {
    if (typeof baseUrl !== 'string' || baseUrl.length === 0) {
      throw new TypeError('DshClient requires a baseUrl')
    }
    const url = new URL(baseUrl)
    this.baseUrl = url.origin
    this.cookie = cookie
    this.timeoutMs = timeoutMs
    this.createSocket = createSocket ?? ((socketUrl, init) => new WebSocket(socketUrl, init))
  }

  /** @returns {string} `ws(s)://host/api/remote.mux` */
  get muxUrl() {
    const url = new URL(MUX_PATH, this.baseUrl)
    url.protocol = url.protocol === 'https:' ? 'wss:' : 'ws:'
    return url.href
  }

  /**
   * Open a shared mux socket that several logical streams can multiplex on.
   * The caller owns it and must call {@link MuxSocket.close} when done.
   * @returns {MuxSocket}
   */
  openMux() {
    return new MuxSocket({ url: this.muxUrl, createSocket: this.createSocket, cookie: this.cookie })
  }

  /**
   * Perform one unary Remote call.
   *
   * @param {string} endpoint - `namespace/method`, e.g. `session/list`.
   * @param {Record<string, unknown>} args - wire arguments (`payload.args`).
   * @param {{timeoutMs?: number, signal?: AbortSignal}} [options]
   * @returns {Promise<unknown>} the endpoint value (`result.value`).
   * @throws {NetworkError|ProtocolError|RemoteError} mapped transport/Host failures.
   */
  async request(endpoint, args, { timeoutMs = this.timeoutMs, signal } = {}) {
    const rpcId = randomId('rpc-')
    const body = JSON.stringify({
      type: 'client-request',
      rpcId,
      method: endpoint,
      payload: { args: args ?? {} },
    })
    const headers = { 'content-type': 'application/json', accept: 'application/json' }
    if (this.cookie.length > 0) headers.cookie = this.cookie

    const controller = new AbortController()
    const timer = timeoutMs > 0
      ? setTimeout(() => controller.abort(new TimeoutError(`request ${endpoint} timed out after ${timeoutMs}ms`)), timeoutMs)
      : undefined
    timer?.unref?.()
    const onAbort = () => controller.abort(signal?.reason)
    if (signal !== undefined) {
      if (signal.aborted) onAbort()
      else signal.addEventListener('abort', onAbort, { once: true })
    }

    let response
    try {
      response = await fetch(`${this.baseUrl}/api/${endpoint}`, {
        method: 'POST',
        headers,
        body,
        signal: controller.signal,
        redirect: 'manual',
      })
    } catch (cause) {
      if (signal?.aborted) throw cause
      if (controller.signal.aborted && controller.signal.reason instanceof TimeoutError) throw controller.signal.reason
      throw new NetworkError(
        `cannot reach ${this.baseUrl}/api/${endpoint}: ${cause?.message ?? cause}`,
        { cause },
      )
    } finally {
      if (timer !== undefined) clearTimeout(timer)
      if (signal !== undefined) signal.removeEventListener('abort', onAbort)
    }

    const text = await response.text()
    if (response.status === 401) {
      throw new AuthError(
        'Host answered 401 unauthorized: the saved cookie is missing, expired, or bound to another authority; run `dsh-cli auth` again',
        { details: { status: response.status } },
      )
    }
    if (response.status === 403) {
      throw new ForbiddenError(
        'Host answered 403 forbidden: the Host/Origin trust fence rejected this request',
        { details: { status: response.status } },
      )
    }
    if (response.status === 409) {
      throw new ProtocolError('Host answered 409 conflict for this channel', { details: { status: response.status } })
    }
    if (response.status === 404) {
      // The live Host answers a bare HTTP 404 for an unrouted endpoint instead of
      // the contract's `gateway/method-unavailable` envelope (section 8 step 4).
      // Map it to the not-found exit code so `raw` can distinguish "this build
      // has no such endpoint" from a real protocol/transport failure.
      throw new RemoteError({
        code: 'gateway/not-found',
        message: `Host answered HTTP 404 for ${endpoint}: no such route on this Host (the contract promises a gateway/method-unavailable envelope instead)`,
        details: { status: 404, endpoint },
      })
    }
    if (response.status !== 200) {
      const snippet = text.length > 200 ? `${text.slice(0, 200)}...` : text
      throw new ProtocolError(
        `Host answered HTTP ${response.status} for ${endpoint}: ${snippet.trim() || '(empty body)'}`,
        { details: { status: response.status } },
      )
    }

    let decoded
    try {
      decoded = JSON.parse(text)
    } catch (cause) {
      throw new ProtocolError(`response for ${endpoint} is not JSON: ${cause?.message ?? cause}`, { cause })
    }
    if (decoded === null || typeof decoded !== 'object' || decoded.type !== 'server-response') {
      throw new ProtocolError(`response for ${endpoint} is not a server-response envelope`)
    }
    if (decoded.rpcId !== rpcId) {
      throw new ProtocolError(`response rpcId ${JSON.stringify(decoded.rpcId)} does not match request ${JSON.stringify(rpcId)}`)
    }
    const result = decoded.result
    if (result === null || typeof result !== 'object') {
      throw new ProtocolError(`response for ${endpoint} has no result object`)
    }
    if (result.ok !== true) throw new RemoteError(result.error)
    return result.value
  }

  /**
   * Open one logical Remote stream on a **private** mux socket and yield its
   * items.
   *
   * The generator owns the socket: it closes it on normal end, on error, and on
   * early `return`/`throw` (sending a `cancel` frame first when the Host did not
   * end the stream). `item` values are yielded verbatim; `error` frames throw a
   * {@link RemoteError}; `end` finishes iteration. A socket that closes or fails
   * before the Host sends `end` throws {@link NetworkError}, which is what lets
   * a caller distinguish "stream completed" from "stream interrupted".
   *
   * Use {@link openMux} instead when several streams must share one socket.
   *
   * @param {string} endpoint - streaming endpoint, e.g. `session/follow`.
   * @param {Record<string, unknown>} args - wire arguments (`payload.args`).
   * @param {object} [options]
   * @param {number} [options.idleTimeoutMs] - close and throw after this long without a frame; 0 disables.
   * @param {AbortSignal} [options.signal]
   * @returns {AsyncGenerator<unknown, void, undefined>}
   */
  async *stream(endpoint, args, { idleTimeoutMs = 0, signal } = {}) {
    const mux = this.openMux()
    try {
      const source = mux.openStream(endpoint, args, { idleTimeoutMs, signal })
      for await (const value of source) yield value
    } finally {
      mux.close()
    }
  }
}
