/**
 * Server side of RFC 6455 for the Host's `/api/remote.mux` endpoint.
 *
 * The official shell opens one browser `WebSocket` and muxes every logical
 * stream over it. Phase C adds the two transport details the contract requires
 * and Phase A/B skipped:
 *
 * - **heartbeat**: the Host pings the browser every `websocketHeartbeatIntervalMs`
 *   (2 s by default) and terminates a socket with no activity for two periods
 *   (`api-gateway/src/stream-server.ts:140-146`). Browser pongs are protocol
 *   frames and update the activity clock;
 * - **`permessage-deflate`**: negotiated with
 *   `server_no_context_takeover; client_no_context_takeover`, so both directions
 *   compress every message independently. Only frames whose payload is at least
 *   1024 bytes are compressed on the way out (the contract's threshold); any
 *   compressed inbound message is inflated (client frames are always masked).
 *
 * Fragmentation, masked-frame validation, ping/pong and close are unchanged from
 * Phase A.
 */

import { createHash } from 'node:crypto'
import { constants as zlibConstants, deflateRawSync, inflateRawSync } from 'node:zlib'

const WS_GUID = '258EAFA5-E914-47DA-95CA-C5AB0DC85B11'
const MAX_MESSAGE_BYTES = 8 * 1024 * 1024
/** Contract: only downstream frames of at least this many chars are deflated. */
const DEFLATE_THRESHOLD = 1024
/** RFC 7692: the empty DEFLATE block appended before compressing / after inflating. */
const DEFLATE_TAIL = Buffer.from([0x00, 0x00, 0xff, 0xff])

const OPCODE = Object.freeze({
  continuation: 0x0,
  text: 0x1,
  binary: 0x2,
  close: 0x8,
  ping: 0x9,
  pong: 0xa,
})

const EXTENSION_ACCEPT = 'permessage-deflate; server_no_context_takeover; client_no_context_takeover'

/**
 * Build one unmasked server-to-client frame.
 * @param {number} opcode
 * @param {Buffer} payload
 * @param {boolean} [compressed] - set RSV1 (first frame of a deflated message)
 * @returns {Buffer}
 */
function frame(opcode, payload, compressed = false) {
  const length = payload.length
  let header
  if (length < 126) {
    header = Buffer.from([0x80 | opcode, length])
  } else if (length <= 0xffff) {
    header = Buffer.alloc(4)
    header[0] = 0x80 | opcode
    header[1] = 126
    header.writeUInt16BE(length, 2)
  } else {
    header = Buffer.alloc(10)
    header[0] = 0x80 | opcode
    header[1] = 127
    header.writeBigUInt64BE(BigInt(length), 2)
  }
  if (compressed) header[0] |= 0x40
  return Buffer.concat([header, payload])
}

/**
 * Deflate one message for `permessage-deflate` (no context takeover): flush the
 * DEFLATE stream with `Z_SYNC_FLUSH` (which ends in the RFC's empty stored
 * block) and strip those four octets, as RFC 7692 section 7.2.1 requires.
 * @param {Buffer} payload
 * @returns {Buffer}
 */
export function deflateMessage(payload) {
  try {
    const deflated = deflateRawSync(payload, { finishFlush: zlibConstants.Z_SYNC_FLUSH })
    return deflated.length >= 4 && deflated.subarray(deflated.length - 4).equals(DEFLATE_TAIL)
      ? deflated.subarray(0, deflated.length - 4)
      : deflated
  } catch {
    return payload
  }
}

/**
 * Inflate one `permessage-deflate` message (no context takeover).
 * @param {Buffer} payload
 * @returns {Buffer|undefined} undefined when the payload is not valid DEFLATE
 */
export function inflateMessage(payload) {
  try {
    // The sender strips the trailing empty stored block; restoring it and
    // flushing at Z_SYNC_FLUSH completes the DEFLATE stream without requiring a
    // final block (the message may contain a continuation).
    return inflateRawSync(Buffer.concat([payload, DEFLATE_TAIL]), { finishFlush: zlibConstants.Z_SYNC_FLUSH })
  } catch {
    return undefined
  }
}

/**
 * Complete the HTTP upgrade and return a connection object. The caller is
 * responsible for feeding the upgrade request's trailing `head` bytes into
 * {@link WsConnection.consume} *after* wiring its message handlers (a client
 * may pipeline its first frame into the upgrade packet).
 *
 * @param {import('node:http').IncomingMessage} req
 * @param {import('node:stream').Duplex} socket
 * @param {object} handlers
 * @param {(text: string) => void} handlers.onMessage
 * @param {(info: {code?: number}) => void} [handlers.onClose]
 * @param {(message: string) => void} [handlers.onError]
 * @param {{deflate?: boolean}} [options] - `deflate:false` refuses the extension
 * @returns {WsConnection|null} null when the request was rejected.
 */
export function acceptWebSocket(req, socket, { onMessage, onClose, onError }, { deflate: allowDeflate = true } = {}) {
  const key = req.headers['sec-websocket-key']
  const upgrade = String(req.headers.upgrade ?? '').toLowerCase()
  if (req.method !== 'GET' || upgrade !== 'websocket' || typeof key !== 'string' || key.length === 0) {
    socket.write('HTTP/1.1 400 Bad Request\r\nConnection: close\r\nContent-Length: 0\r\n\r\n')
    socket.destroy()
    return null
  }
  if (req.headers['sec-websocket-version'] !== '13') {
    socket.write('HTTP/1.1 426 Upgrade Required\r\nSec-WebSocket-Version: 13\r\nConnection: close\r\nContent-Length: 0\r\n\r\n')
    socket.destroy()
    return null
  }
  const offered = String(req.headers['sec-websocket-extensions'] ?? '')
  const deflate = allowDeflate && offered.split(',').some((entry) => entry.trim().toLowerCase().startsWith('permessage-deflate'))
  const accept = createHash('sha1').update(key + WS_GUID).digest('base64')
  socket.write(
    'HTTP/1.1 101 Switching Protocols\r\n'
    + 'Upgrade: websocket\r\n'
    + 'Connection: Upgrade\r\n'
    + `Sec-WebSocket-Accept: ${accept}\r\n`
    + (deflate ? `Sec-WebSocket-Extensions: ${EXTENSION_ACCEPT}\r\n` : '')
    + '\r\n',
  )
  return new WsConnection(socket, { onMessage, onClose, onError, deflate })
}

/**
 * One accepted browser WebSocket: frame parser, deflate codec, heartbeat and
 * text sender.
 */
export class WsConnection {
  /**
   * @param {import('node:stream').Duplex} socket
   * @param {{onMessage: (text: string) => void, onClose?: (info: {code?: number}) => void, onError?: (message: string) => void, deflate?: boolean}} handlers
   */
  constructor(socket, { onMessage, onClose, onError, deflate = false }) {
    this.socket = socket
    this.onMessage = onMessage
    this.onClose = onClose
    this.onError = onError ?? (() => {})
    this.deflate = deflate === true
    this.buffer = Buffer.alloc(0)
    this.fragmentOpcode = undefined
    this.fragmentParts = []
    this.fragmentCompressed = false
    this.closed = false
    /** Updated by every inbound frame; the heartbeat compares against it. */
    this.lastActivity = Date.now()
    /** @type {NodeJS.Timeout|undefined} */
    this.heartbeat = undefined
    socket.setNoDelay?.(true)
    socket.on('data', (chunk) => this.consume(chunk))
    socket.on('error', (error) => this.#finish(undefined, error))
    socket.on('close', () => this.#finish(undefined))
  }

  /**
   * Feed raw socket bytes into the frame parser.
   * @param {Buffer} chunk
   */
  consume(chunk) {
    if (this.closed) return
    this.buffer = this.buffer.length === 0 ? chunk : Buffer.concat([this.buffer, chunk])
    for (;;) {
      if (this.buffer.length < 2) return
      const first = this.buffer[0]
      const second = this.buffer[1]
      const fin = (first & 0x80) !== 0
      const rsv1 = (first & 0x40) !== 0
      const opcode = first & 0x0f
      const masked = (second & 0x80) !== 0
      let length = second & 0x7f
      let offset = 2
      if (length === 126) {
        if (this.buffer.length < offset + 2) return
        length = this.buffer.readUInt16BE(offset)
        offset += 2
      } else if (length === 127) {
        if (this.buffer.length < offset + 8) return
        const wide = this.buffer.readBigUInt64BE(offset)
        if (wide > BigInt(MAX_MESSAGE_BYTES)) {
          this.close(1009, 'message too big')
          return
        }
        length = Number(wide)
        offset += 8
      }
      if (!masked) {
        // RFC 6455: every client frame must be masked.
        this.close(1002, 'client frames must be masked')
        return
      }
      if (this.buffer.length < offset + 4 + length) return
      const mask = this.buffer.subarray(offset, offset + 4)
      offset += 4
      const payload = Buffer.from(this.buffer.subarray(offset, offset + length))
      for (let i = 0; i < payload.length; i += 1) payload[i] ^= mask[i & 3]
      this.buffer = this.buffer.subarray(offset + length)
      this.lastActivity = Date.now()
      this.#onFrame({ fin, opcode, rsv1, payload })
      if (this.closed) return
    }
  }

  /**
   * @param {{fin: boolean, opcode: number, rsv1: boolean, payload: Buffer}} frame
   */
  #onFrame({ fin, opcode, rsv1, payload }) {
    if (opcode === OPCODE.ping) {
      this.#write(frame(OPCODE.pong, payload))
      return
    }
    if (opcode === OPCODE.pong) return
    if (opcode === OPCODE.close) {
      const code = payload.length >= 2 ? payload.readUInt16BE(0) : undefined
      if (!this.closed) {
        const reply = Buffer.alloc(2)
        reply.writeUInt16BE(code ?? 1000, 0)
        this.#write(frame(OPCODE.close, reply))
      }
      this.#finish(code)
      this.socket.end()
      return
    }
    if (opcode === OPCODE.continuation) {
      if (this.fragmentOpcode === undefined) {
        this.close(1002, 'continuation without a start frame')
        return
      }
      this.fragmentParts.push(payload)
    } else if (opcode === OPCODE.text || opcode === OPCODE.binary) {
      if (this.fragmentOpcode !== undefined) {
        this.close(1002, 'new message before the fragmented one finished')
        return
      }
      this.fragmentOpcode = opcode
      this.fragmentCompressed = rsv1
      this.fragmentParts = [payload]
    } else {
      this.close(1003, `unsupported opcode ${opcode}`)
      return
    }
    if (!fin) return
    let message = Buffer.concat(this.fragmentParts)
    const messageOpcode = this.fragmentOpcode
    const compressed = this.fragmentCompressed
    this.fragmentOpcode = undefined
    this.fragmentParts = []
    this.fragmentCompressed = false
    if (message.length > MAX_MESSAGE_BYTES) {
      this.close(1009, 'message too big')
      return
    }
    if (compressed) {
      const inflated = inflateMessage(message)
      if (inflated === undefined) {
        this.close(1007, 'invalid compressed message')
        return
      }
      message = inflated
    }
    if (messageOpcode === OPCODE.text || messageOpcode === OPCODE.binary) {
      this.onMessage(message.toString('utf8'))
    }
  }

  /**
   * Send one JSON text message (deflated when negotiated and large enough).
   * @param {string} text
   * @returns {boolean} false once the socket is gone.
   */
  sendText(text) {
    if (this.closed) return false
    const payload = Buffer.from(text, 'utf8')
    if (this.deflate && payload.length >= DEFLATE_THRESHOLD) {
      return this.#write(frame(OPCODE.text, deflateMessage(payload), true))
    }
    return this.#write(frame(OPCODE.text, payload))
  }

  /**
   * Start the contract's heartbeat: ping every `intervalMs`, terminate after two
   * quiet periods.
   * @param {{intervalMs?: number, onTimeout?: () => void}} [options]
   * @returns {() => void} stop function
   */
  startHeartbeat({ intervalMs = 2_000, onTimeout } = {}) {
    if (this.heartbeat !== undefined) return () => {}
    this.heartbeat = setInterval(() => {
      if (this.closed) return
      if (Date.now() - this.lastActivity > intervalMs * 2) {
        onTimeout?.()
        this.#write(frame(OPCODE.close, Buffer.alloc(0)))
        this.terminate()
        return
      }
      this.#write(frame(OPCODE.ping, Buffer.alloc(0)))
    }, intervalMs)
    this.heartbeat.unref?.()
    return () => {
      if (this.heartbeat !== undefined) clearInterval(this.heartbeat)
      this.heartbeat = undefined
    }
  }

  /**
   * @param {Buffer} bytes
   * @returns {boolean}
   */
  #write(bytes) {
    if (this.closed) return false
    try {
      this.socket.write(bytes)
      return true
    } catch {
      return false
    }
  }

  /**
   * Send a close frame and end the TCP socket.
   * @param {number} [code]
   * @param {string} [reason]
   */
  close(code = 1000, reason = '') {
    if (this.closed) return
    const payload = Buffer.alloc(2 + Buffer.byteLength(reason))
    payload.writeUInt16BE(code, 0)
    payload.write(reason, 2)
    this.#write(frame(OPCODE.close, payload))
    this.socket.end()
    this.#finish(code)
  }

  /** Drop the TCP connection without a close handshake (heartbeat timeout). */
  terminate() {
    this.#finish(1006)
    try {
      this.socket.destroy()
    } catch {
      // already gone
    }
  }

  /**
   * @param {number|undefined} code
   * @param {Error} [error]
   */
  #finish(code, error) {
    if (this.closed) return
    this.closed = true
    if (this.heartbeat !== undefined) {
      clearInterval(this.heartbeat)
      this.heartbeat = undefined
    }
    if (error !== undefined) this.onError(error.message)
    this.onClose?.({ code })
  }
}
