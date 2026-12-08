/**
 * In-process fake Host for the behaviours a live Host will not produce on
 * demand:
 *
 * 1. {@link startMockMuxHost} - drop a mux socket mid-stream and answer
 *    `session/wait` with a scripted backfill page (proves `follow` reconnect);
 * 2. {@link startMockEventsHost} - forward one `$events` waterfall and validate
 *    the `$events/result` answer the CLI posts back (proves the uplink path,
 *    including the exact `payload.args` shape the real gateway validates).
 *
 * Both implement just enough of PROTOCOL-CONTRACT.md section 2/4 to be a legal
 * peer. No dependency: `node:http` + `node:crypto` only.
 */

import { createHash } from 'node:crypto'
import { createServer } from 'node:http'

const WS_GUID = '258EAFA5-E914-47DA-95CA-C5AB0DC85B11'

/**
 * Encode one unmasked server->client text frame.
 * @param {string} text
 * @returns {Buffer}
 */
export function encodeTextFrame(text) {
  const payload = Buffer.from(text, 'utf8')
  const length = payload.length
  if (length < 126) {
    return Buffer.concat([Buffer.from([0x81, length]), payload])
  }
  if (length < 65_536) {
    const header = Buffer.alloc(4)
    header[0] = 0x81
    header[1] = 126
    header.writeUInt16BE(length, 2)
    return Buffer.concat([header, payload])
  }
  const header = Buffer.alloc(10)
  header[0] = 0x81
  header[1] = 127
  header.writeBigUInt64BE(BigInt(length), 2)
  return Buffer.concat([header, payload])
}

/**
 * Incremental client->server frame reader. Handles masked text frames, close,
 * ping and pong; ignores fragmentation (the client never fragments the small
 * control frames used here).
 * @param {(text: string) => void} onText
 * @param {() => void} onClose
 * @returns {(chunk: Buffer) => void}
 */
export function makeFrameParser(onText, onClose) {
  let buffer = Buffer.alloc(0)
  return (chunk) => {
    buffer = Buffer.concat([buffer, chunk])
    for (;;) {
      if (buffer.length < 2) return
      const opcode = buffer[0] & 0x0f
      const masked = (buffer[1] & 0x80) !== 0
      let length = buffer[1] & 0x7f
      let offset = 2
      if (length === 126) {
        if (buffer.length < 4) return
        length = buffer.readUInt16BE(2)
        offset = 4
      } else if (length === 127) {
        if (buffer.length < 10) return
        length = Number(buffer.readBigUInt64BE(2))
        offset = 10
      }
      const maskLength = masked ? 4 : 0
      if (buffer.length < offset + maskLength + length) return
      const mask = masked ? buffer.subarray(offset, offset + 4) : undefined
      offset += maskLength
      const payload = Buffer.from(buffer.subarray(offset, offset + length))
      if (mask !== undefined) {
        for (let index = 0; index < payload.length; index += 1) payload[index] ^= mask[index % 4]
      }
      buffer = buffer.subarray(offset + length)
      if (opcode === 0x1) onText(payload.toString('utf8'))
      else if (opcode === 0x8) onClose()
      // ping (0x9) / pong (0xa) / continuation are ignored by this fixture.
    }
  }
}

/**
 * @param {object} options
 * @param {string} options.sessionId
 * @param {boolean} [options.alwaysDrop] - drop *every* mux socket instead of
 *   playing the two-connection resume script. Used to observe the reconnect
 *   backoff schedule (1s → 2s → 4s) and the give-up path.
 * @returns {Promise<{url: string, state: object, close: () => Promise<void>}>}
 */
export async function startMockMuxHost({ sessionId, alwaysDrop = false }) {
  const state = {
    connections: 0,
    opens: [],
    waitCalls: [],
    cancels: 0,
    destroyed: 0,
  }

  /** @type {Array<{type: string, event: any}>} */
  const record = (seq, text, type = 'user/message') => ({
    type: 'event',
    event: {
      type,
      seq,
      time: 1_700_000_000_000 + seq,
      data: { content: [{ type: 'text', text }] },
    },
  })

  const server = createServer((request, response) => {
    const chunks = []
    request.on('data', (chunk) => chunks.push(chunk))
    request.on('end', () => {
      const raw = Buffer.concat(chunks).toString('utf8')
      const url = new URL(request.url ?? '/', 'http://mock')
      if (request.method === 'POST' && url.pathname === '/api/session/wait') {
        let envelope = {}
        try {
          envelope = JSON.parse(raw)
        } catch {
          envelope = {}
        }
        state.waitCalls.push(envelope?.payload?.args ?? {})
        const body = JSON.stringify({
          type: 'server-response',
          rpcId: envelope.rpcId,
          result: {
            ok: true,
            value: {
              reason: 'idle',
              state: { cursor: 5, active: true, running: false, queue: [], pendingInput: [] },
              output: { records: [record(4, 'mock-backfill-4')], truncated: false },
            },
          },
        })
        response.writeHead(200, { 'content-type': 'application/json' })
        response.end(body)
        return
      }
      response.writeHead(404, { 'content-type': 'text/plain' })
      response.end('mock: no such endpoint\n')
    })
  })

  server.on('upgrade', (request, socket) => {
    const key = request.headers['sec-websocket-key']
    if (typeof key !== 'string') {
      socket.destroy()
      return
    }
    const accept = createHash('sha1').update(`${key}${WS_GUID}`).digest('base64')
    socket.write(
      'HTTP/1.1 101 Switching Protocols\r\n' +
      'Upgrade: websocket\r\n' +
      'Connection: Upgrade\r\n' +
      `Sec-WebSocket-Accept: ${accept}\r\n\r\n`,
    )
    state.connections += 1
    const connection = state.connections

    /** @param {string} text */
    const sendText = (text) => {
      if (!socket.destroyed) socket.write(encodeTextFrame(text))
    }
    /** @param {unknown} value */
    const sendItem = (streamId, value) => sendText(JSON.stringify({ type: 'item', streamId, value }))

    let streamId
    let dropped = false
    const parse = makeFrameParser((text) => {
      let frame
      try {
        frame = JSON.parse(text)
      } catch {
        return
      }
      if (frame?.type === 'open') {
        streamId = frame.streamId
        state.opens.push({ connection, endpoint: frame.endpoint, args: frame.payload?.args })
        if (alwaysDrop) {
          sendItem(streamId, {
            type: 'snapshot',
            header: { version: 4, id: sessionId, createdAt: 1, isSeeded: false },
            projections: {},
            cursor: 1,
            records: [record(1, 'mock-1')],
            hasMore: false,
          })
          setTimeout(() => {
            dropped = true
            state.destroyed += 1
            socket.destroy()
          }, 60)
          return
        }
        if (connection === 1) {
          sendItem(streamId, {
            type: 'snapshot',
            header: { version: 4, id: sessionId, createdAt: 1, isSeeded: false },
            projections: {},
            cursor: 2,
            records: [record(1, 'mock-1'), record(2, 'mock-2')],
            hasMore: false,
          })
          setTimeout(() => {
            sendItem(streamId, { type: 'event', event: record(3, 'mock-3').event })
          }, 30)
          // Abrupt TCP drop: no WS close handshake, no mux `end` frame - the
          // "Host process died" case the CLI must survive.
          setTimeout(() => {
            dropped = true
            state.destroyed += 1
            socket.destroy()
          }, 120)
          return
        }
        sendItem(streamId, {
          type: 'snapshot',
          header: { version: 4, id: sessionId, createdAt: 1, isSeeded: false },
          projections: {},
          cursor: 5,
          records: [record(4, 'mock-4'), record(5, 'mock-5')],
          hasMore: false,
        })
        setTimeout(() => {
          sendItem(streamId, { type: 'event', event: record(6, 'mock-6').event })
        }, 30)
        return
      }
      if (frame?.type === 'cancel') state.cancels += 1
    }, () => {
      socket.destroy()
    })

    socket.on('data', parse)
    socket.on('error', () => {})
    socket.on('close', () => {
      if (!dropped) return
    })
  })

  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve))
  const { port } = server.address()
  return {
    url: `http://127.0.0.1:${port}`,
    state,
    close: () => new Promise((resolve) => {
      server.closeAllConnections?.()
      server.close(() => resolve())
    }),
  }
}

/**
 * Strict subset of the gateway's `parseRemoteEventResultPayload`
 * (`api-gateway/src/index.ts:1251-1259`, `stream-protocol.ts:102-138`):
 * `payload` has exactly one plain `args` field, `args` has exactly the three
 * correlation fields, and `outcome` is one of the three documented shapes.
 * A fake peer that accepted anything would not prove the client got it right.
 * @param {unknown} payload
 * @returns {string|null} an error message, or `null` when valid.
 */
export function validateEventResultPayload(payload) {
  const isPlain = (value) => value !== null && typeof value === 'object' && !Array.isArray(value)
  const exactKeys = (value, expected) => {
    const keys = Reflect.ownKeys(value)
    return keys.length === expected.length && expected.every((key) => Object.hasOwn(value, key))
  }
  if (!isPlain(payload) || !exactKeys(payload, ['args'])) {
    return 'payload must be exactly {args}'
  }
  const args = payload.args
  if (!isPlain(args) || !exactKeys(args, ['clientId', 'eventId', 'outcome'])) {
    return 'args must be exactly {clientId,eventId,outcome}'
  }
  if (typeof args.clientId !== 'string' || args.clientId.length === 0) return 'clientId must be a non-empty string'
  if (typeof args.eventId !== 'string' || args.eventId.length === 0) return 'eventId must be a non-empty string'
  const outcome = args.outcome
  if (!isPlain(outcome)) return 'outcome must be an object'
  if (outcome.kind === 'next' && exactKeys(outcome, ['kind'])) return null
  if (outcome.kind === 'result' && (exactKeys(outcome, ['kind']) || exactKeys(outcome, ['kind', 'value']))) return null
  if (outcome.kind === 'rejected' && exactKeys(outcome, ['kind', 'error'])) {
    const error = outcome.error
    if (!isPlain(error)) return 'outcome.error must be an object'
    const allowed = ['name', 'message', 'code', 'details']
    if (Object.keys(error).some((key) => !allowed.includes(key))) return 'outcome.error has unknown fields'
    if (typeof error.name !== 'string' || error.name.length === 0) return 'outcome.error.name is required'
    if (typeof error.message !== 'string') return 'outcome.error.message is required'
    if (Object.hasOwn(error, 'code') && typeof error.code !== 'string') return 'outcome.error.code must be a string'
    return null
  }
  return 'outcome.kind must be next|result|rejected'
}

/**
 * Fake Host for the `$events` consumer: forwards one `waterfall` frame and
 * validates the `$events/result` answer the CLI posts back.
 *
 * Contract section 4: the stream opens `{endpoint:'$events',payload:{args:{}}}`
 * (an empty `args`, exactly), the Host answers `{type:'ready',clientId,
 * host:{home}}`, and a waterfall is
 * `{type:'waterfall',event,eventId,agentId,request}`. The answer is a unary
 * `POST /api/$events/result` with `payload.args={clientId,eventId,outcome}` -
 * deliberately **not** an uplink `item` frame.
 *
 * @param {object} [options]
 * @param {'approval'|'question'} [options.shape] - which forwarded waterfall to play.
 * @returns {Promise<{url: string, state: object, close: () => Promise<void>}>}
 */
export async function startMockEventsHost({ shape = 'approval' } = {}) {
  const waterfall = shape === 'question'
    ? {
      type: 'waterfall',
      event: 'user-questions/request',
      eventId: 'evt-mock-q1',
      agentId: 'agent-mock-1',
      request: { questions: [{ id: 'q1', question: 'Proceed with the mock probe?', options: [{ label: 'yes' }, { label: 'no' }] }] },
    }
    : {
      type: 'waterfall',
      event: 'approval/request',
      eventId: 'evt-mock-a1',
      agentId: 'agent-mock-1',
      request: { toolName: 'bash', callId: 'call-mock-1', reason: 'the mock Host wants a decision' },
    }

  const state = {
    connections: 0,
    opens: [],
    cancels: 0,
    /** Raw `payload` of every `$events/result` call, in arrival order. */
    results: [],
    /** `{ok, error?}` per call, so a test can assert the shape was accepted. */
    verdicts: [],
    clientId: 'mock-client-1',
  }

  const server = createServer((request, response) => {
    const chunks = []
    request.on('data', (chunk) => chunks.push(chunk))
    request.on('end', () => {
      const raw = Buffer.concat(chunks).toString('utf8')
      const url = new URL(request.url ?? '/', 'http://mock')
      if (request.method === 'POST' && url.pathname === '/api/$events/result') {
        let envelope = {}
        try {
          envelope = JSON.parse(raw)
        } catch {
          envelope = {}
        }
        state.results.push(envelope.payload)
        const problem = validateEventResultPayload(envelope.payload)
        state.verdicts.push(problem === null ? { ok: true } : { ok: false, error: problem })
        const result = problem === null
          ? { ok: true }
          : { ok: false, error: { code: 'gateway/arguments-invalid', message: problem, details: {} } }
        response.writeHead(200, { 'content-type': 'application/json' })
        response.end(JSON.stringify({ type: 'server-response', rpcId: envelope.rpcId, result }))
        return
      }
      response.writeHead(404, { 'content-type': 'text/plain' })
      response.end('mock: no such endpoint\n')
    })
  })

  server.on('upgrade', (request, socket) => {
    const key = request.headers['sec-websocket-key']
    if (typeof key !== 'string') {
      socket.destroy()
      return
    }
    const accept = createHash('sha1').update(`${key}${WS_GUID}`).digest('base64')
    socket.write(
      'HTTP/1.1 101 Switching Protocols\r\n' +
      'Upgrade: websocket\r\n' +
      'Connection: Upgrade\r\n' +
      `Sec-WebSocket-Accept: ${accept}\r\n\r\n`,
    )
    state.connections += 1

    const send = (value) => {
      if (!socket.destroyed) socket.write(encodeTextFrame(JSON.stringify(value)))
    }
    const parse = makeFrameParser((text) => {
      let frame
      try {
        frame = JSON.parse(text)
      } catch {
        return
      }
      if (frame?.type === 'open') {
        state.opens.push({ endpoint: frame.endpoint, args: frame.payload?.args })
        // Ready, then one broadcast notification, then the pending waterfall -
        // the three downlink frame kinds a complete consumer must handle.
        send({ type: 'item', streamId: frame.streamId, value: { type: 'ready', clientId: state.clientId, host: { home: '/mock/home' } } })
        send({ type: 'item', streamId: frame.streamId, value: { type: 'emit', event: 'mock/hello', args: ['mock'] } })
        send({ type: 'item', streamId: frame.streamId, value: waterfall })
        return
      }
      if (frame?.type === 'cancel') state.cancels += 1
    }, () => {
      socket.destroy()
    })

    socket.on('data', parse)
    socket.on('error', () => {})
  })

  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve))
  const { port } = server.address()
  return {
    url: `http://127.0.0.1:${port}`,
    state,
    close: () => new Promise((resolve) => {
      server.closeAllConnections?.()
      server.close(() => resolve())
    }),
  }
}
