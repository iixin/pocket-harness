/**
 * Relay one browser `/api/remote.mux` WebSocket onto the stream source that owns
 * each endpoint.
 *
 * Phase A forwarded every allowed `open` onto one upstream mux socket. Phase B
 * adds a `localStreams` map: an endpoint present there is realized by this
 * process (`local-streams.mjs`) and gets its own generator; everything else is
 * still a logical upstream stream via {@link import('../client.mjs').MuxSocket}.
 *
 * In both cases the framing is the relay's:
 *
 * - one browser socket carries many logical streams, keyed by the **browser's**
 *   `streamId`;
 * - upstream/local `item`/`error`/`end` become the corresponding browser frames;
 * - browser `item`/`end`/`cancel` are forwarded through the uplink helpers on
 *   `MuxSocket` (uplink items are queued until the upstream `open` is out);
 *   local streams have no uplink payload, so their uplink frames are dropped.
 *
 * Errors that originate in this process keep their `host/` code; upstream
 * `RemoteError`s keep their code verbatim (`session/not-found`, ...).
 */

/** Parse one mux frame, returning `{ok:false}` for malformed JSON. */
function parseFrame(text) {
  try {
    return { ok: true, value: JSON.parse(text) }
  } catch {
    return { ok: false }
  }
}
/**
 * @typedef {object} RelayOptions
 * @property {import('./ws.mjs').WsConnection} ws
 * @property {import('../client.mjs').MuxSocket} mux
 * @property {Set<string>} allowedStreams
 * @property {Map<string, (args: Record<string, unknown>, context: {signal: AbortSignal}) => AsyncGenerator<unknown, void, undefined>>} [localStreams]
 * @property {import('./stats.mjs').HostStats} stats
 * @property {(line: string) => void} log
 * @property {(record: object) => void} [trace]
 */

/**
 * @param {RelayOptions} options
 * @returns {{handleMessage: (text: string) => void, close: () => void}}
 */
export function createMuxRelay({ ws, mux, allowedStreams, localStreams, stats, log, trace = () => {} }) {
  /** @type {Map<string, RelayStream>} */
  const streams = new Map()
  let closed = false

  /**
   * @typedef {object} RelayStream
   * @property {string} clientId
   * @property {string} upstreamId
   * @property {string} endpoint
   * @property {AsyncGenerator<unknown, void, undefined>} generator
   * @property {AbortController} controller
   * @property {boolean} cancelled
   * @property {boolean} uplinkEnded
   * @property {boolean} opened
   * @property {boolean} local
   * @property {Array<{kind: 'item', value: unknown} | {kind: 'end'}>} uplinkQueue
   */

  /**
   * @param {string} streamId
   * @param {{code: string, message: string, details?: object}} error
   */
  const sendError = (streamId, error) => {
    ws.sendText(JSON.stringify({
      type: 'error',
      streamId,
      error: {
        code: error.code,
        message: error.message,
        details: error.details ?? {},
      },
    }))
  }

  /**
   * Map a local/transport failure onto its contract code; upstream errors keep
   * their own code and details, and this Host's own `host/…` codes pass through
   * unchanged (that is how `host/upstream-unavailable` reaches the UI).
   * @param {unknown} thrown
   * @returns {{code: string, message: string, details: object}}
   */
  const mapFailure = (thrown) => {
    const error = /** @type {{code?: string, message?: string, details?: object, name?: string}} */ (thrown)
    const message = typeof error?.message === 'string' ? error.message : String(thrown)
    if (typeof error?.code === 'string' && error.code.startsWith('host/')) {
      return { code: error.code, message, details: error.details ?? {} }
    }
    if (typeof error?.code === 'string' && error.code.includes('/')
      && !error.code.startsWith('cli/')) {
      return { code: error.code, message, details: error.details ?? {} }
    }
    if (error?.code === 'cli/timeout' || error?.name === 'TimeoutError') {
      return { code: 'host/upstream-timeout', message, details: { upstream: mux.url } }
    }
    return { code: 'host/upstream-unavailable', message, details: { upstream: mux.url } }
  }

  /**
   * Send a queued uplink frame now that the upstream stream is open.
   * @param {RelayStream} stream
   * @param {{kind: 'item', value: unknown} | {kind: 'end'}} frame
   */
  const sendUplink = (stream, frame) => {
    if (closed || stream.cancelled) return
    // Local streams own their own state; the contract has no uplink payload for
    // them (`$events` answers through `$events/result`), so a client `item` is
    // acknowledged by being dropped instead of being forwarded upstream.
    if (stream.local) {
      log(`mux uplink dropped on local stream ${stream.endpoint}`)
      return
    }
    if (frame.kind === 'item') mux.sendItem(stream.upstreamId, frame.value)
    else mux.sendEnd(stream.upstreamId)
  }

  /**
   * @param {RelayStream} stream
   */
  const flushUplink = (stream) => {
    if (!stream.opened || stream.cancelled) return
    const queued = stream.uplinkQueue
    stream.uplinkQueue = []
    for (const frame of queued) sendUplink(stream, frame)
  }

  /**
   * @param {RelayStream} stream
   */
  const pump = async (stream) => {
    try {
      for await (const value of stream.generator) {
        if (closed || stream.cancelled) return
        ws.sendText(JSON.stringify({ type: 'item', streamId: stream.clientId, value }))
        stats.recordStreamItem(stream.endpoint)
      }
      if (!closed && !stream.cancelled) {
        ws.sendText(JSON.stringify({ type: 'end', streamId: stream.clientId }))
        stats.recordStreamEnd(stream.endpoint)
      }
    } catch (thrown) {
      if (closed || stream.cancelled) return
      const mapped = mapFailure(thrown)
      stats.recordStreamError(stream.endpoint)
      log(`mux error ${stream.endpoint} ${mapped.code}`)
      sendError(stream.clientId, mapped)
    } finally {
      streams.delete(stream.clientId)
    }
  }

  /**
   * @param {Record<string, unknown>} frame
   */
  const onOpen = (frame) => {
    const streamId = frame.streamId
    const endpoint = frame.endpoint
    if (typeof streamId !== 'string' || streamId.length === 0 || typeof endpoint !== 'string' || endpoint.length === 0) {
      sendError(typeof streamId === 'string' ? streamId : 'invalid', {
        code: 'gateway/bad-request',
        message: 'mux open requires string streamId and endpoint',
      })
      return
    }
    if (streams.has(streamId)) {
      sendError(streamId, {
        code: 'gateway/protocol',
        message: `duplicate open for stream ${streamId}`,
        details: { endpoint },
      })
      return
    }
    if (!allowedStreams.has(endpoint)) {
      stats.recordStreamBlocked(endpoint)
      log(`mux open ${endpoint} blocked(method-unavailable)`)
      sendError(streamId, {
        code: 'gateway/method-unavailable',
        message: `Phase-A host does not implement the ${endpoint} stream`,
        details: { endpoint },
      })
      return
    }

    const payload = frame.payload
    const args = payload !== null && typeof payload === 'object' && typeof payload.args === 'object' && payload.args !== null
      ? payload.args
      : {}
    const controller = new AbortController()
    /** @type {AsyncGenerator<unknown, void, undefined>} */
    let generator
    const localFactory = localStreams?.get(endpoint)
    const local = localFactory !== undefined
    if (local) {
      // Phase B: this endpoint is realized here. The generator may still read
      // upstream content (session/follow, session/control) but the stream
      // lifecycle, opening frame and error mapping are ours.
      try {
        generator = localFactory(args, { signal: controller.signal })
      } catch (thrown) {
        sendError(streamId, mapFailure(thrown))
        return
      }
      stats.recordStreamLocal(endpoint)
    } else {
      try {
        generator = mux.openStream(endpoint, args, { signal: controller.signal })
      } catch (thrown) {
        sendError(streamId, mapFailure(thrown))
        return
      }
    }
    /** @type {RelayStream} */
    const stream = {
      clientId: streamId,
      upstreamId: local ? '' : generator.streamId,
      endpoint,
      generator,
      controller,
      cancelled: false,
      uplinkEnded: false,
      opened: local,
      local,
      uplinkQueue: [],
    }
    streams.set(streamId, stream)
    stats.recordStreamAllowed(endpoint)
    trace({ at: Date.now(), kind: 'stream', endpoint, args, local })
    log(`mux open ${endpoint} client=${streamId.slice(0, 18)}${local ? ' local' : ` upstream=${generator.streamId.slice(0, 18)}`}`)
    if (!local) {
      generator.opened.then(() => {
        stream.opened = true
        flushUplink(stream)
      })
    }
    void pump(stream)
  }

  /**
   * @param {Record<string, unknown>} frame
   */
  const onItem = (frame) => {
    const streamId = frame.streamId
    if (typeof streamId !== 'string') return
    const stream = streams.get(streamId)
    if (stream === undefined || stream.cancelled) return // contract: frames for finished streams are dropped
    if (stream.uplinkEnded) {
      sendError(streamId, {
        code: 'host/uplink-after-end',
        message: 'uplink item after the stream uplink was half-closed',
        details: { upstream: stream.upstreamId },
      })
      return
    }
    const value = Object.prototype.hasOwnProperty.call(frame, 'value') ? frame.value : undefined
    const pending = { kind: 'item', value }
    if (!stream.opened) stream.uplinkQueue.push(pending)
    else sendUplink(stream, pending)
  }

  /**
   * @param {Record<string, unknown>} frame
   */
  const onEnd = (frame) => {
    const streamId = frame.streamId
    if (typeof streamId !== 'string') return
    const stream = streams.get(streamId)
    if (stream === undefined || stream.cancelled || stream.uplinkEnded) return
    stream.uplinkEnded = true
    const pending = { kind: 'end' }
    if (!stream.opened) stream.uplinkQueue.push(pending)
    else sendUplink(stream, pending)
  }

  /**
   * @param {Record<string, unknown>} frame
   */
  const onCancel = (frame) => {
    const streamId = frame.streamId
    if (typeof streamId !== 'string') return
    const stream = streams.get(streamId)
    if (stream === undefined || stream.cancelled) return
    stream.cancelled = true
    streams.delete(streamId)
    log(`mux cancel ${stream.endpoint}`)
    stream.controller.abort()
  }

  const handleMessage = (text) => {
    const parsed = parseFrame(text)
    if (!parsed.ok || parsed.value === null || typeof parsed.value !== 'object' || Array.isArray(parsed.value)) {
      sendError('invalid', {
        code: 'host/malformed-frame',
        message: 'mux frame is not a JSON object',
      })
      return
    }
    const frame = parsed.value
    switch (frame.type) {
      case 'open': onOpen(frame); break
      case 'item': onItem(frame); break
      case 'end': onEnd(frame); break
      case 'cancel': onCancel(frame); break
      default:
        sendError(typeof frame.streamId === 'string' ? frame.streamId : 'invalid', {
          code: 'host/unknown-frame',
          message: `unknown mux frame type ${JSON.stringify(frame.type)}`,
        })
    }
  }

  // `acceptWebSocket` was already given a handler closure; this closure reads
  // the current relay, so expose the dispatcher for the server to wire.
  const close = () => {
    if (closed) return
    closed = true
    for (const stream of [...streams.values()]) {
      stream.cancelled = true
      stream.controller.abort()
    }
    streams.clear()
    mux.close()
  }

  return {
    handleMessage,
    close,
  }
}
