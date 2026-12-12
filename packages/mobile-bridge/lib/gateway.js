/**
 * Zero-dependency HTTP + SSE gateway.
 *
 * The wire protocol is a re-implementation of the nearby-agent Rust `agentd`
 * server (`nearby-agent/agent/src/server.rs`), so the existing phone SPA can
 * load this origin unchanged:
 *
 *   GET  /auth?t=<token>                    -> HttpOnly cookie + 302 /
 *   GET  /api/health                        -> {ok:true} (no auth)
 *   GET  /api/bootstrap                     -> sessions/model/projections/tasks/...
 *   POST /api/session.list                  -> SessionSummary[]
 *   POST /api/session.create                -> SessionSummary
 *   POST /api/session.prompt                -> {messageId,rpcId,queued}
 *   POST /api/session.cancel                -> {cancelled:true}
 *   GET  /api/session.history?sessionId=&lastSeq= -> {frames}
 *   POST /api/question.respond              -> {accepted:true}
 *   POST /api/approval.respond              -> {resolved,approved}
 *   GET  /api/events?sessionId=&lastSeq=    -> SSE `event: frame`
 *   GET  /, /assets/*                       -> SPA dist (or an explainer page)
 *
 * Everything else under /api/ answers the Rust `unknown-method` 404 envelope.
 *
 * This file contains no DSH imports. A data source is injected:
 *
 *   source = {
 *     async listSessions(): SessionSummary[],
 *     async open(sessionId, onFrame): {frames: Frame[], unsubscribe(): void},
 *     async createSession({title}): SessionSummary,
 *     async prompt({sessionId,text,rpcId}): {messageId,rpcId,queued},
 *     async cancel({sessionId}): {cancelled:boolean},
 *     async respondQuestion({...}): {accepted:boolean},
 *     async respondApproval({...}): {resolved:boolean,approved:boolean},
 *     async bootstrapInfo(): {$model, cwd, capabilities, projections, tasks, captures, repairMode},
 *     async close(): void,
 *   }
 *
 * Frame `seq` is owned by this module: every frame that enters a session log
 * gets the next integer, so a reconnecting client can replay `seq > last` with
 * no holes and no duplicates (the log is in-memory, see README limits).
 */

import { createServer } from 'node:http'
import { existsSync, mkdirSync, readFileSync, writeFileSync } from 'node:fs'
import { readFile, stat } from 'node:fs/promises'
import { dirname, extname, isAbsolute, join, relative, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import { randomBytes, timingSafeEqual } from 'node:crypto'
import { hostname as osHostname } from 'node:os'

import { PRIVATE_FILE_MODE, hardenFileModeSync } from './platform.js'
import { sharedDeviceIdentity } from './device-identity.js'

const MODULE_ROOT = resolve(dirname(fileURLToPath(import.meta.url)), '..')

export const VERSION = '0.1.0'
export const DEFAULT_LISTEN_HOST = '127.0.0.1'
export const DEFAULT_LISTEN_PORT = 17872
export const DEFAULT_MAX_TOOL_RESULT_BYTES = 8192
export const DEFAULT_MAX_BUFFERED_FRAMES = 5000
export const DEFAULT_HEARTBEAT_MS = 15000
export const MAX_BODY_BYTES = 1024 * 1024
/**
 * Default session cookie name.
 *
 * Deliberately NOT the Rust agent's `agentd`: Android WebView shares one cookie
 * jar per host and ignores ports, so a phone that shows both the local agent and
 * this gateway (both on 127.0.0.1) would otherwise have the two sessions
 * overwrite each other. Distinct names let both backends stay signed in.
 */
export const DEFAULT_COOKIE_NAME = 'mobile_gateway'

const CAPABILITIES = [
  'session.events',
  'question',
  'projections',
  'cancel',
  'tools',
]

const MIME = {
  '.html': 'text/html; charset=utf-8',
  '.htm': 'text/html; charset=utf-8',
  '.js': 'text/javascript; charset=utf-8',
  '.mjs': 'text/javascript; charset=utf-8',
  '.css': 'text/css; charset=utf-8',
  '.json': 'application/json; charset=utf-8',
  '.map': 'application/json; charset=utf-8',
  '.webmanifest': 'application/manifest+json; charset=utf-8',
  '.svg': 'image/svg+xml',
  '.png': 'image/png',
  '.jpg': 'image/jpeg',
  '.jpeg': 'image/jpeg',
  '.webp': 'image/webp',
  '.gif': 'image/gif',
  '.ico': 'image/x-icon',
  '.woff': 'font/woff',
  '.woff2': 'font/woff2',
  '.ttf': 'font/ttf',
  '.txt': 'text/plain; charset=utf-8',
  '.wasm': 'application/wasm',
}

/** Normalize user configuration; never throws on absent fields. */
export function normalizeConfig(raw = {}) {
  const value = raw && typeof raw === 'object' ? raw : {}
  const integer = (candidate, fallback, minimum) => {
    const number = Number(candidate)
    return Number.isFinite(number) && number >= minimum ? Math.floor(number) : fallback
  }
  const text = (candidate, fallback = '') =>
    typeof candidate === 'string' ? candidate.trim() : fallback
  return {
    listenHost: text(value.listenHost, DEFAULT_LISTEN_HOST),
    listenPort: integer(value.listenPort, DEFAULT_LISTEN_PORT, 0),
    token: text(value.token),
    tokenFile: text(value.tokenFile),
    pairingCode: text(value.pairingCode),
    webRoot: text(value.webRoot),
    maxToolResultBytes: integer(value.maxToolResultBytes, DEFAULT_MAX_TOOL_RESULT_BYTES, 0),
    maxBufferedFrames: integer(value.maxBufferedFrames, DEFAULT_MAX_BUFFERED_FRAMES, 16),
    heartbeatMs: integer(value.heartbeatMs, DEFAULT_HEARTBEAT_MS, 1000),
    bodyLimitBytes: integer(value.bodyLimitBytes, MAX_BODY_BYTES, 1024),
    model: text(value.model),
    cwd: text(value.cwd),
    locked: value.locked === true,
    // Session cookie name; see DEFAULT_COOKIE_NAME for why it is not `agentd`.
    cookieName: text(value.cookieName, DEFAULT_COOKIE_NAME),
    // Serve the official DSH web shell behind this gateway (opt-in). When on,
    // everything except /auth, /api/health and /api/diagnostics is proxied to
    // the desktop listener, so the phone runs the real UI instead of a copy.
    desktopUiProxy: value.desktopUiProxy === true,
    // Mesh-side identity listener for the phone's peer discovery: token-free
    // `GET /api/device`, everything else forwarded to this gateway. 0 = off.
    peersListenHost: text(value.peersListenHost, '0.0.0.0'),
    peersListenPort: integer(value.peersListenPort, 0, 0),
    peersName: text(value.peersName),
    serverName: text(value.serverName, 'dsh-mobile-gateway'),
    dataDir: text(value.dataDir),
    logger: value.logger ?? console,
  }
}

/**
 * Resolve the bearer token: explicit config wins, then the token file, then a
 * freshly generated random token persisted to the token file (mode 0600).
 * @returns {{token: string, tokenFile: string, generated: boolean, ephemeral: boolean}}
 */
export function loadOrCreateToken(config, dataDir) {
  const logger = config.logger ?? console
  if (config.token) {
    return { token: config.token, tokenFile: config.tokenFile, generated: false, ephemeral: false }
  }
  const tokenFile = config.tokenFile
    ? resolve(config.tokenFile)
    : dataDir
      ? join(dataDir, 'token')
      : ''
  if (tokenFile && existsSync(tokenFile)) {
    const stored = readFileSync(tokenFile, 'utf8').trim()
    if (stored) {
      // Repair a token file inherited from an install created with a looser
      // umask. Windows ignores POSIX modes; see platform.js.
      hardenFileModeSync(tokenFile)
      return { token: stored, tokenFile, generated: false, ephemeral: false }
    }
  }
  const token = randomBytes(24).toString('hex')
  if (!tokenFile) {
    logger.warn?.('[mobile-gateway] no token/tokenFile configured; using an ephemeral token')
    return { token, tokenFile: '', generated: true, ephemeral: true }
  }
  try {
    mkdirSync(dirname(tokenFile), { recursive: true })
    writeFileSync(tokenFile, `${token}\n`, { mode: PRIVATE_FILE_MODE })
    hardenFileModeSync(tokenFile)
    logger.info?.(`[mobile-gateway] generated token at ${tokenFile}`)
    return { token, tokenFile, generated: true, ephemeral: false }
  } catch (error) {
    logger.warn?.(`[mobile-gateway] cannot write token file ${tokenFile}: ${error?.message ?? error}; token is ephemeral`)
    return { token, tokenFile: '', generated: true, ephemeral: true }
  }
}

function constantTimeEqual(expected, candidate) {
  if (typeof candidate !== 'string' || candidate.length !== expected.length) return false
  try {
    return timingSafeEqual(Buffer.from(expected), Buffer.from(candidate))
  } catch {
    return false
  }
}

function cookieToken(headers, cookieName) {
  const raw = headers?.cookie
  if (typeof raw !== 'string') return undefined
  for (const part of raw.split(';')) {
    const trimmed = part.trim()
    if (trimmed.startsWith(`${cookieName}=`)) return trimmed.slice(cookieName.length + 1)
  }
  return undefined
}

function bearerToken(headers) {
  const raw = headers?.authorization
  if (typeof raw !== 'string') return undefined
  const match = /^Bearer\s+(.+)$/i.exec(raw)
  return match ? match[1].trim() : undefined
}

/** Same precedence as the Rust agent: cookie first, then bearer. */
function authorized(expected, headers, cookieName = DEFAULT_COOKIE_NAME) {
  const candidate = cookieToken(headers, cookieName) ?? bearerToken(headers)
  return candidate !== undefined && constantTimeEqual(expected, candidate)
}

function json(res, status, payload, extraHeaders = {}) {
  if (res.writableEnded) return
  const body = Buffer.from(JSON.stringify(payload))
  res.writeHead(status, {
    'content-type': 'application/json; charset=utf-8',
    'content-length': String(body.length),
    'cache-control': 'no-store',
    ...extraHeaders,
  })
  res.end(body)
}

const ok = (res, value) => json(res, 200, { ok: true, value })
const fail = (res, status, code, message, extraHeaders) =>
  json(res, status, { ok: false, error: { code, message } }, extraHeaders)

function unauthorized(res) {
  fail(res, 401, 'unauthorized', 'missing or invalid agent token')
}

const STATUS_BY_CODE = new Map([
  ['bad-request', 400],
  ['bad-json', 400],
  ['empty-prompt', 400],
  ['unauthorized', 401],
  ['forbidden', 403],
  ['not-found', 404],
  ['session/not-found', 404],
  ['unknown-method', 404],
  ['conflict', 409],
  ['session/conflict', 409],
  ['session/agent-busy', 409],
  ['session/writer-held', 409],
  ['locked', 503],
  ['not-implemented', 501],
])

function statusForCode(code) {
  return STATUS_BY_CODE.get(code) ?? 500
}

function errorEnvelope(res, error) {
  if (res.writableEnded) return
  const code = typeof error?.code === 'string' && error.code ? error.code : 'internal'
  const status = statusForCode(code)
  const message = code === 'internal'
    ? String(error?.message ?? error ?? 'internal error')
    : String(error?.message ?? code)
  fail(res, status, code, message)
}

/** Read a JSON body with a hard byte cap; an empty body becomes {}. */
function readJsonBody(req, limit) {
  return new Promise((resolvePromise, reject) => {
    let size = 0
    const chunks = []
    req.on('data', (chunk) => {
      size += chunk.length
      if (size > limit) {
        const error = new Error('request body too large')
        error.code = 'bad-request'
        req.destroy()
        reject(error)
        return
      }
      chunks.push(chunk)
    })
    req.on('end', () => {
      if (size === 0) return resolvePromise({})
      try {
        resolvePromise(JSON.parse(Buffer.concat(chunks).toString('utf8')))
      } catch {
        const error = new Error('invalid JSON body')
        error.code = 'bad-json'
        reject(error)
      }
    })
    req.on('error', (error) => reject(error))
  })
}

/**
 * Truncate a UTF-8 string to at most `maxBytes` bytes without leaving a lone
 * surrogate. Returns the clipped string and the original byte length.
 */
export function truncateUtf8(text, maxBytes) {
  const originalBytes = Buffer.byteLength(text, 'utf8')
  if (originalBytes <= maxBytes) return { text, originalBytes, truncated: false }
  let clipped = Buffer.from(text, 'utf8').subarray(0, maxBytes).toString('utf8')
  // A cut inside a multi-byte sequence yields U+FFFD at the tail; drop it.
  if (clipped.endsWith('\uFFFD')) clipped = clipped.slice(0, -1)
  return { text: clipped, originalBytes, truncated: true }
}

/**
 * Protocol-level trimming applied before a frame enters the replay log, so a
 * huge tool result never reaches a phone twice (live or on reconnect).
 * Mirrors the requirement: > maxToolResultBytes gets `truncated` + `originalBytes`.
 */
export function trimFrame(frame, maxToolResultBytes) {
  if (frame?.type !== 'tool/result' || !frame.data || typeof frame.data !== 'object') return frame
  const output = frame.data.output
  if (typeof output !== 'string') return frame
  const { text, originalBytes, truncated } = truncateUtf8(output, maxToolResultBytes)
  if (!truncated) return frame
  return {
    ...frame,
    data: {
      ...frame.data,
      output: text,
      truncated: true,
      originalBytes,
    },
  }
}

function frameEvent(entry) {
  return `event: frame\nid: ${entry.seq}\ndata: ${JSON.stringify(entry)}\n\n`
}

function safeWrite(res, chunk) {
  if (res.writableEnded || res.destroyed) return false
  try {
    // Protect the Host from a phone that stops reading: drop the connection
    // instead of growing an unbounded socket buffer.
    if (res.writableLength > 8 * 1024 * 1024) {
      res.destroy()
      return false
    }
    return res.write(chunk)
  } catch {
    res.destroy()
    return false
  }
}

/** One session's ordered frame log plus its live SSE clients. */
class SessionStream {
  constructor(gateway, sessionId) {
    this.gateway = gateway
    this.sessionId = sessionId
    this.seq = 0
    this.log = []
    this.clients = new Set()
    this.opening = undefined
    this.unsubscribe = undefined
    this.closed = false
  }

  async ensure() {
    if (this.opening) return this.opening
    this.opening = (async () => {
      if (this.closed) return
      const opened = await this.gateway.source.open(this.sessionId, (frame) => {
        this.ingest(frame)
      })
      for (const frame of opened?.frames ?? []) this.ingest(frame)
      this.unsubscribe = typeof opened?.unsubscribe === 'function' ? opened.unsubscribe : undefined
    })().catch((error) => {
      this.opening = undefined
      throw error
    })
    return this.opening
  }

  ingest(raw) {
    if (this.closed) return
    if (!raw || typeof raw !== 'object' || typeof raw.type !== 'string' || !raw.type) return
    const frame = trimFrame(
      { type: raw.type, data: raw.data ?? {}, ts: Number(raw.ts) || Date.now() },
      this.gateway.config.maxToolResultBytes,
    )
    this.seq += 1
    const entry = { seq: this.seq, type: frame.type, data: frame.data, ts: frame.ts }
    this.log.push(entry)
    if (this.log.length > this.gateway.config.maxBufferedFrames) {
      this.log.splice(0, this.log.length - this.gateway.config.maxBufferedFrames)
    }
    for (const client of this.clients) {
      safeWrite(client, frameEvent(entry))
    }
  }

  attach(response, startedAt) {
    this.clients.add(response)
    for (const entry of this.log) {
      if (entry.seq > startedAt) safeWrite(response, frameEvent(entry))
    }
    const heartbeat = setInterval(() => {
      safeWrite(response, ': ping\n\n')
    }, this.gateway.config.heartbeatMs)
    heartbeat.unref?.()
    const detach = () => {
      clearInterval(heartbeat)
      this.clients.delete(response)
      this.gateway.maybeCloseStream(this)
    }
    response.once('close', detach)
    response.once('error', detach)
  }

  close() {
    this.closed = true
    this.clients.clear()
    try {
      this.unsubscribe?.()
    } catch {
      // A data-source disposer must never take the gateway down.
    }
    this.unsubscribe = undefined
  }
}

/**
 * Create the gateway. Nothing listens until `start()` is called.
 * @param {object} options configuration plus `source` and `dataDir`.
 */
export function createGateway(options = {}) {
  const config = normalizeConfig(options)
  const source = options.source
  if (!source || typeof source.open !== 'function') {
    throw new TypeError('createGateway requires a data source with open()')
  }
  /** Optional reverse proxy for the official DSH shell (see desktop-ui-proxy.js). */
  const desktopUi = options.desktopUi
  /** Optional desktop pairing state; its per-device tokens are accepted too. */
  const pairing = options.pairing
  const logger = config.logger ?? console
  const tokenState = loadOrCreateToken(config, config.dataDir)
  const streams = new Map()
  let server
  let started = undefined
  let stopping = undefined
  let webRoots
  let pairingUsed = false
  let startedAt = 0
  let listenPort = config.listenPort

  const sourceWithDefaults = {
    listSessions: () => Promise.resolve([]),
    createSession: () => {
      const error = new Error('session.create is not supported by this data source')
      error.code = 'not-implemented'
      throw error
    },
    prompt: () => {
      const error = new Error('session.prompt is not supported by this data source')
      error.code = 'not-implemented'
      throw error
    },
    cancel: () => {
      const error = new Error('session.cancel is not supported by this data source')
      error.code = 'not-implemented'
      throw error
    },
    respondQuestion: () => {
      const error = new Error('question.respond is not implemented')
      error.code = 'not-implemented'
      throw error
    },
    respondApproval: () => {
      const error = new Error('approval.respond is not implemented')
      error.code = 'not-implemented'
      throw error
    },
    bootstrapInfo: () => Promise.resolve({}),
    ...source,
  }

  const gateway = {
    config,
    token: tokenState.token,
    tokenFile: tokenState.tokenFile,
    getToken: () => tokenState.token,
    pairing,
    source: sourceWithDefaults,
    sessions: streams,
    frameLogSize: (sessionId) => streams.get(sessionId)?.log.length ?? 0,

    /** Lazily resolve candidate SPA roots (first one containing index.html). */
    resolveWebRoot: async () => {
      if (webRoots) return webRoots
      const candidates = []
      if (config.webRoot) {
        candidates.push(resolve(process.cwd(), config.webRoot), resolve(config.webRoot))
      } else {
        candidates.push(
          resolve(process.cwd(), 'web/dist'),
          resolve(packageRoot(), 'web/dist'),
        )
      }
      // nearby-agent layout after this directory moves to desktop-gateway/.
      const root = packageRoot()
      candidates.push(resolve(root, '..', 'web/dist'), resolve(root, '..', '..', 'web/dist'))
      for (const candidate of candidates) {
        try {
          const entry = await stat(join(candidate, 'index.html'))
          if (entry.isFile()) {
            webRoots = candidate
            return candidate
          }
        } catch {
          // try the next candidate
        }
      }
      webRoots = ''
      return ''
    },

    async start() {
      if (started) return started
      started = new Promise((resolveStart, rejectStart) => {
        server = createServer((req, res) => {
          handle(req, res).catch((error) => {
            logger.error?.(`[mobile-gateway] unhandled request error: ${error?.stack ?? error}`)
            errorEnvelope(res, error)
          })
        })
        if (desktopUi !== undefined) {
          server.on('upgrade', (req, socket, head) => {
            desktopUi.handleUpgrade(req, socket, head).catch((error) => {
              logger.warn?.(`[mobile-gateway] desktop-ui upgrade failed: ${error?.message ?? error}`)
              socket.destroy()
            })
          })
        }
        const onStartupError = (error) => rejectStart(error)
        server.once('error', onStartupError)
        server.listen(config.listenPort, config.listenHost, () => {
          server.off('error', onStartupError)
          server.on('error', (error) => {
            logger.error?.(`[mobile-gateway] server error: ${error?.message ?? error}`)
          })
          const address = server.address()
          const host = address.address === '::' || address.address === '0.0.0.0'
            ? address.address
            : config.listenHost
          logger.info?.(
            `[mobile-gateway] listening on http://${formatHost(host)}:${address.port} (webRoot=${webRoots || 'pending'})`,
          )
          if (!isLoopback(config.listenHost)) {
            logger.warn?.(
              `[mobile-gateway] WARNING: bound to ${config.listenHost}, not loopback; the token is the only access control`,
            )
          }
          if (tokenState.ephemeral) {
            logger.warn?.('[mobile-gateway] token is ephemeral; configure token or tokenFile to persist it')
          }
          listenPort = address.port
          resolveStart({
            host,
            port: address.port,
            token: tokenState.token,
            pairingCode: config.pairingCode ? 'configured' : '',
            ephemeralToken: tokenState.ephemeral,
            url: `http://${formatHost(host)}:${address.port}`,
          })
          startedAt = Date.now()
        })
      })
      return started
    },

    async stop() {
      if (stopping) return stopping
      stopping = (async () => {
        for (const stream of streams.values()) {
          for (const client of stream.clients) {
            try {
              client.end()
            } catch {
              // ignore
            }
          }
          stream.close()
        }
        streams.clear()
        try {
          await sourceWithDefaults.close?.()
        } catch (error) {
          logger.warn?.(`[mobile-gateway] data-source close failed: ${error?.message ?? error}`)
        }
        if (!server) return
        const closing = new Promise((resolveClose) => server.close(() => resolveClose()))
        server.closeAllConnections?.()
        await closing
        server = undefined
      })()
      return stopping
    },

    /**
     * Structured self-report, served at `GET /api/diagnostics` (authenticated).
     * Exists because the desktop plugin's first mount is otherwise a black box:
     * a missing SPA dist, a wrong bind or a dead data source all look like
     * "the phone shows nothing". Deliberately cheap and side-effect free.
     */
    async diagnostics() {
      const address = server?.address()
      // resolveWebRoot is lazy (it only runs when a page is served), so ask for
      // it here instead of reporting an unresolved value as "missing".
      let resolvedRoot = webRoots
      if (!resolvedRoot) {
        try {
          resolvedRoot = await gateway.resolveWebRoot()
        } catch {
          resolvedRoot = ''
        }
      }
      let indexHtml = false
      if (resolvedRoot) {
        try {
          indexHtml = (await stat(join(resolvedRoot, 'index.html'))).isFile()
        } catch {
          indexHtml = false
        }
      }
      let source = null
      try {
        source = (await sourceWithDefaults.diagnostics?.()) ?? null
      } catch (error) {
        source = { error: String(error?.message ?? error) }
      }
      // Proxy mode: report whether the official shell resolved, without ever
      // exposing its launch token. This is the one-glance check after a restart.
      let desktopUiUpstream
      if (config.desktopUiProxy && desktopUi !== undefined) {
        try {
          const up = await desktopUi.upstream()
          desktopUiUpstream = up === null || up === undefined ? null : up.origin
        } catch {
          desktopUiUpstream = null
        }
      }
      return {
        version: VERSION,
        uptimeMs: startedAt === 0 ? 0 : Date.now() - startedAt,
        listen: address ? { host: config.listenHost, port: address.port } : null,
        webRoot: resolvedRoot || null,
        indexHtml,
        streams: streams.size,
        locked: config.locked,
        desktopUi: config.desktopUiProxy ? desktopUi !== undefined : false,
        desktopUiUpstream,
        pairing: pairing === undefined
          ? null
          : { paired: pairing.isPaired(), devices: pairing.pairedCount() },
        source,
      }
    },

    maybeCloseStream() {
      // The frame log and the upstream subscription are intentionally kept for
      // the gateway's lifetime: dropping them would reset `seq` and break
      // Last-Event-ID replay for a client that reconnects. Memory is bounded
      // by `maxBufferedFrames`; `stop()` tears everything down.
    },
  }

  function packageRoot() {
    return MODULE_ROOT
  }

  /**
   * True only for a direct request to this gateway's own loopback listener.
   * Requests relayed by the mesh identity server are marked with a hop header
   * and are never treated as local, even though their TCP peer is 127.0.0.1.
   */
  function isDirectDesktopRequest(req) {
    if (req.headers['x-mobile-gateway-hop'] !== undefined) return false
    const host = String(req.headers.host ?? '')
    const match = /^(\[[^\]]+\]|[^:]+):(\d+)$/u.exec(host)
    if (!match) return false
    const hostname = match[1].replace(/^\[/u, '').replace(/\]$/u, '')
    const port = Number(match[2])
    return port === listenPort
      && (hostname === '127.0.0.1' || hostname === 'localhost' || hostname === '::1')
  }

  /** Accept the gateway's own token or any token minted by pairing. */
  function authorizedRequest(headers) {
    const candidate = cookieToken(headers, config.cookieName) ?? bearerToken(headers)
    if (candidate === undefined) return false
    if (constantTimeEqual(tokenState.token, candidate)) return true
    return pairing !== undefined && pairing.hasToken(candidate) === true
  }

  /**
   * Which paths are *control* for a paired device.
   *
   * Pairing alone must not let a phone drive this desktop: the per-device
   * 「允许它控制我」 grant gates every session/API surface. Discovery and
   * health stay reachable so an unauthorized phone can still show "paired but
   * not allowed" instead of a dead panel, and `/peers/api/self` (which answers
   * that exact question) must not be gated or it could never say "no".
   */
  function controlPathOf(path) {
    if (!path.startsWith('/api/')) return false
    return path !== '/api/health' && path !== '/api/diagnostics'
  }

  /** The device id behind a presented token, or null for the main token. */
  function pairedCaller(headers) {
    if (pairing === undefined) return null
    const supplied = cookieToken(headers, config.cookieName) ?? bearerToken(headers)
    if (supplied === undefined) return null
    if (constantTimeEqual(tokenState.token, supplied)) return null
    const deviceId = pairing.deviceForToken(supplied)
    return deviceId === null ? null : deviceId
  }

  /** Pairing snapshot safe for the desktop page (code + device rows, no tokens). */
  function pairingState(state = pairing.ensureCode()) {
    return {
      ...state,
      deviceRows: pairing.deviceRows(),
    }
  }

  /**
   * Revoke every device token, rotate the code and drop live SSE streams.
   *
   * Dropping the streams matters for "immediately": an already-open
   * `/api/events` connection carries frames without re-checking the bearer on
   * each frame. Authorization of new requests is enforced in `handle()` before
   * any route sees them, so a revoked token is a 401 for `/api/*`, `/dist/*` and
   * the proxied desktop UI alike.
   */
  function revokeAllPairing() {
    const result = pairing.revokeAll()
    for (const stream of streams.values()) {
      for (const client of stream.clients) {
        try {
          client.end()
        } catch {
          // A broken client must not stop the remaining revocations.
        }
      }
      stream.close()
    }
    streams.clear()
    logger.info?.(`[mobile-gateway] pairing revoked for all devices (${String(result.revoked)})`)
    return result
  }

  /** Desktop pairing page: the 6-digit code, countdown and paired devices. */
  function servePairingPage(req, res) {
    const state = pairingState()
    const codeText = `${state.code.slice(0, 3)} ${state.code.slice(3)}`
    const rows = state.deviceRows.length === 0
      ? '<p class="dim">还没有设备配对。</p>'
      : `<ul class="devices">${state.deviceRows.map((row) => (
          `<li><strong>${escapeHtml(row.name)}</strong><span class="dim">${escapeHtml(row.id)}</span>`
          + `<label class="allow"><input type="checkbox" data-allow="${escapeHtml(row.id)}"${row.allowInbound === true ? ' checked' : ''}> 允许它控制我</label>`
          + `<button type="button" data-revoke="${escapeHtml(row.id)}">解除</button></li>`
        )).join('')}</ul>`
    const body = Buffer.from(`<!doctype html>
<html lang="zh-CN"><meta charset="utf-8"><meta name="viewport" content="width=device-width">
<title>DSH 桌面配对</title>
<style>
body{font:16px/1.6 system-ui,sans-serif;max-width:36rem;margin:6vh auto;padding:0 1.2rem;color:#1f2328}
h1{font-size:20px;margin:0 0 4px}
.dim{color:#6b7280}.code{font:700 44px/1.1 ui-monospace,SFMono-Regular,Menlo,monospace;letter-spacing:.12em;margin:18px 0 6px}
.count{font-size:13px;color:#6b7280}
.card{border:1px solid #d0d7de;border-radius:12px;padding:18px 20px;margin:18px 0;background:#f8fafc}
button{font:inherit;padding:5px 12px;border-radius:8px;border:1px solid #d0d7de;background:#fff;cursor:pointer}
.devices{list-style:none;padding:0;margin:8px 0 0}.devices li{display:flex;gap:8px;align-items:center;padding:4px 0;flex-wrap:wrap}
.devices .allow{display:flex;align-items:center;gap:4px;font-size:12px;white-space:nowrap;cursor:pointer}
.devices .dim{flex:1;font-size:12px;min-width:0;overflow:hidden;text-overflow:ellipsis;white-space:nowrap}
.tip{font-size:13px;color:#6b7280}
</style>
<h1>DSH 桌面配对</h1>
<p class="tip">在手机 App 的「设备」面板里扫描到 <strong>${escapeHtml(osHostname())}</strong>，点「配对」，输入下面的 6 位码。</p>
<div class="card">
  <div class="code">${escapeHtml(codeText)}</div>
  <div class="count">剩余 <span id="left">--</span> 秒 · 一次性，配对成功后自动换新码</div>
  <p><button type="button" id="again">换一个配对码</button></p>
</div>
<h2 style="font-size:15px;margin:18px 0 0">已配对设备（${String(state.devices)}）</h2>
${rows}
<p class="tip">配对只交换令牌，<strong>不会自动授权控制</strong>。每行的「允许它控制我」是单独的运行时开关，立即生效、不需要重新配对。</p>
<p class="tip">「解除」只让这一台设备的 token 失效；「吊销全部」会清空所有设备、换新配对码，已发出的长期 token 立刻返回 401。</p>
<p><button type="button" id="revoke-all"${state.devices === 0 ? ' disabled' : ''}>吊销全部</button></p>
<script>
const expiresAt=${JSON.stringify(state.expiresAt)};
const left=document.getElementById('left');
function tick(){const s=Math.max(0,Math.round((expiresAt-Date.now())/1000));left.textContent=String(s);if(s<=0)setTimeout(()=>location.reload(),1500)}
tick();setInterval(tick,1000);
document.getElementById('again').addEventListener('click',async()=>{await fetch('/api/pair/regenerate',{method:'POST'});location.reload()});
document.getElementById('revoke-all').addEventListener('click',async()=>{
  if(!confirm('吊销全部已配对设备？已发出的 token 会立刻失效，需要在手机上重新配对。'))return;
  await fetch('/pair/revoke',{method:'POST'});
  location.reload();
});
for(const button of document.querySelectorAll('[data-revoke]')){button.addEventListener('click',async()=>{await fetch('/api/pair/revoke',{method:'POST',headers:{'content-type':'application/json'},body:JSON.stringify({id:button.dataset.revoke})});location.reload()})}
for(const input of document.querySelectorAll('[data-allow]')){input.addEventListener('change',async()=>{await fetch('/api/pair/allow',{method:'POST',headers:{'content-type':'application/json'},body:JSON.stringify({id:input.dataset.allow,allow:input.checked})});location.reload()})}
</script>
</html>`)
    res.writeHead(200, {
      'content-type': 'text/html; charset=utf-8',
      'content-length': String(body.length),
      'cache-control': 'no-store',
      'x-frame-options': 'DENY',
    })
    res.end(req.method === 'HEAD' ? undefined : body)
  }

  function streamFor(sessionId) {
    let stream = streams.get(sessionId)
    if (!stream || stream.closed) {
      stream = new SessionStream(gateway, sessionId)
      streams.set(sessionId, stream)
    }
    return stream
  }

  async function handle(req, res) {
    const url = new URL(req.url ?? '/', `http://${req.headers.host ?? 'localhost'}`)
    let path = url.pathname
    const method = req.method ?? 'GET'

    // `/mobile/api/*` is this gateway's own namespace and stays local even when
    // the desktop-UI proxy owns `/api`. It is how the phone aggregates sessions
    // while the WebView renders the official shell.
    const mobileApi = path.startsWith('/mobile/api/')
    if (mobileApi) path = path.slice('/mobile'.length)

    // /auth is the token exchange and must stay reachable without a cookie.
    if (path === '/auth') {
      if (method !== 'GET') return fail(res, 405, 'method-not-allowed', 'use GET /auth?t=<token>')
      return handleAuth(url, res)
    }

    // Health is deliberately unauthenticated: it is the phone's "test
    // connection" probe and carries no session data.
    if (path === '/api/health') {
      if (method !== 'GET') return fail(res, 405, 'method-not-allowed', 'use GET /api/health')
      return json(res, 200, { ok: true, value: { ok: true }, version: VERSION })
    }

    // Desktop-only pairing surface (no token: the operator reads the code here).
    // It is refused when the request came through the mesh identity forwarder
    // (the `x-mobile-gateway-hop` header) or when the Host header is not this
    // gateway's own loopback authority, so a remote device can never read it.
    if (pairing !== undefined && isDirectDesktopRequest(req)) {
      if (path === '/pair') {
        if (method !== 'GET' && method !== 'HEAD') {
          return fail(res, 405, 'method-not-allowed', 'use GET /pair')
        }
        return servePairingPage(req, res)
      }
      if (path === '/api/pair/state') {
        if (method !== 'GET') return fail(res, 405, 'method-not-allowed', 'use GET /api/pair/state')
        return ok(res, pairingState())
      }
      if (path === '/api/pair/regenerate') {
        if (method !== 'POST') {
          return fail(res, 405, 'method-not-allowed', 'use POST /api/pair/regenerate')
        }
        return ok(res, pairingState(pairing.regenerate()))
      }
      if (path === '/api/pair/revoke') {
        if (method !== 'POST') return fail(res, 405, 'method-not-allowed', 'use POST /api/pair/revoke')
        const body = await readJsonBody(req, config.bodyLimitBytes)
        if (body?.all === true) {
          const result = revokeAllPairing()
          return ok(res, { ...result, ...pairingState() })
        }
        const id = typeof body?.id === 'string' ? body.id.trim() : ''
        if (!id) return fail(res, 400, 'bad-request', 'id is required (or {"all":true})')
        const removed = pairing.revoke(id)
        logger.info?.(`[mobile-gateway] pairing revoked: ${removed ? 'yes' : 'no (unknown id)'}`)
        return ok(res, { removed, ...pairingState() })
      }
      // Independent runtime grant: "this device may control me". It never
      // touches the device's token, so off -> on -> off needs no re-pairing.
      if (path === '/api/pair/allow') {
        if (method !== 'POST') return fail(res, 405, 'method-not-allowed', 'use POST /api/pair/allow')
        const body = await readJsonBody(req, config.bodyLimitBytes)
        const id = typeof body?.id === 'string' ? body.id.trim() : ''
        if (!id) return fail(res, 400, 'bad-request', 'id is required')
        if (typeof body?.allow !== 'boolean') return fail(res, 400, 'bad-request', 'allow must be a boolean')
        const updated = pairing.setAllowInbound(id, body.allow)
        if (updated === null) return fail(res, 404, 'unknown-device', 'no paired device with that id')
        logger.info?.(`[mobile-gateway] inbound grant ${updated.allowInbound ? 'on' : 'off'} for ${id}`)
        return ok(res, { ...updated, ...pairingState() })
      }
      // The task-level name for "revoke everything". Kept next to the desktop
      // pairing page (`/pair`) rather than under `/api/` because it is an
      // operator action, not a phone RPC.
      if (path === '/pair/revoke') {
        if (method !== 'POST') return fail(res, 405, 'method-not-allowed', 'use POST /pair/revoke')
        const result = revokeAllPairing()
        return ok(res, { ...result, ...pairingState() })
      }
    }

    if (!authorizedRequest(req.headers)) return unauthorized(res)

    // Pairing is not permission: a paired phone may call control endpoints only
    // while the desktop operator has its 「允许它控制我」 switch on. The main
    // desktop token is never gated (it is the operator's own shell).
    const callerDevice = pairedCaller(req.headers)
    if (callerDevice !== null) {
      if (controlPathOf(path) && pairing.allowInbound(callerDevice) !== true) {
        logger.info?.(`[mobile-gateway] control denied device=${callerDevice} path=${path}`)
        return fail(
          res,
          403,
          'forbidden',
          'this device is paired but its inbound control grant is off (enable 「允许它控制我」 on the desktop)',
        )
      }
      if (controlPathOf(path)) {
        logger.info?.(`[mobile-gateway] control allowed device=${callerDevice} path=${path}`)
      }
    }

    // The phone asks "may I control this desktop?" with the token this desktop
    // issued to it. Read-only: answers only about the caller's own grant.
    if (path === '/peers/api/self') {
      if (method !== 'GET' && method !== 'HEAD') {
        return fail(res, 405, 'method-not-allowed', 'use GET /peers/api/self')
      }
      if (pairing === undefined) {
        return fail(res, 404, 'control-policy-unavailable', 'pairing is not configured')
      }
      const supplied = cookieToken(req.headers, config.cookieName) ?? bearerToken(req.headers)
      const deviceId = pairing.deviceForToken(supplied)
      if (deviceId === null) return unauthorized(res)
      const row = pairing.deviceRows().find((item) => item.id === deviceId)
      // The id this desktop advertises to the mesh (`/api/device`), not a
      // name-derived guess: a peer matching itself by id must compare against
      // the same persistent UUID the identity listener reports.
      const identity = sharedDeviceIdentity({
        dataDir: config.dataDir,
        name: config.peersName || undefined,
        logger,
      })
      const name = identity.name
      return json(res, 200, {
        id: identity.id,
        name,
        paired: true,
        youMayControl: row?.allowInbound === true,
      })
    }

    if (config.locked && path.startsWith('/api/')) {
      return fail(res, 503, 'locked', 'gateway is in update-drain mode')
    }

    // Desktop-UI proxy mode: hand the official shell everything except the
    // endpoints this gateway owns (`/mobile/api/*` was remapped above and never
    // reaches the shell). The phone reaches it through /auth, so the cookie
    // check above still gates the whole UI.
    //
    // A paired device is authorized here by *this gateway's* token, but the
    // official shell only accepts its own `dsh-auth-*` cookie: forwarding the
    // device Bearer makes every `/api/*` call answer `401 unauthorized` (the
    // phone's "paired but cannot open a session" symptom). Flag the caller so
    // the proxy swaps the bearer for an operator cookie it mints itself. The
    // control gate above already ran, so an ungranted device still gets 403
    // before the proxy is involved.
    if (config.desktopUiProxy && desktopUi !== undefined && !mobileApi) {
      const local = path === '/api/health' || path === '/api/diagnostics'
      if (!local) {
        return desktopUi.handleHttp(req, res, {
          pairedDevice: callerDevice !== null,
          authority: req.headers.host,
        })
      }
    }

    try {
      if (path === '/api/events') {
        if (method !== 'GET') return fail(res, 405, 'method-not-allowed', 'use GET /api/events')
        return await handleEvents(req, res, url)
      }
      if (path === '/api/bootstrap') {
        if (method !== 'GET') return fail(res, 405, 'method-not-allowed', 'use GET /api/bootstrap')
        return await handleBootstrap(res)
      }
      if (path === '/api/diagnostics') {
        if (method !== 'GET') return fail(res, 405, 'method-not-allowed', 'use GET /api/diagnostics')
        return ok(res, await gateway.diagnostics())
      }
      if (path === '/api/session.history') {
        if (method !== 'GET') return fail(res, 405, 'method-not-allowed', 'use GET /api/session.history')
        return await handleHistory(res, url)
      }
      if (path.startsWith('/api/')) {
        if (method !== 'POST') {
          return fail(res, 405, 'method-not-allowed', `use POST ${path}`)
        }
        const body = await readJsonBody(req, config.bodyLimitBytes)
        return await handleRpc(res, path.slice('/api/'.length), body)
      }
      return await serveStatic(res, url)
    } catch (error) {
      logger.warn?.(`[mobile-gateway] request failed ${method} ${path}: ${error?.stack ?? error}`)
      return errorEnvelope(res, error)
    }
  }

  function handleAuth(url, res) {
    const supplied = url.searchParams.get('t') ?? ''
    const tokenHit = constantTimeEqual(tokenState.token, supplied)
    const pairingHit = !pairingUsed
      && config.pairingCode.length > 0
      && constantTimeEqual(config.pairingCode, supplied)
    if (!tokenHit && !pairingHit) return unauthorized(res)
    if (pairingHit) pairingUsed = true
    const cookie = `${config.cookieName}=${tokenState.token}; Path=/; HttpOnly; SameSite=Lax`
    res.writeHead(302, {
      location: '/',
      'set-cookie': cookie,
      'cache-control': 'no-store',
    })
    res.end()
    logger.info?.(`[mobile-gateway] /auth accepted${pairingHit ? ' (pairing code consumed)' : ''}`)
  }

  async function handleEvents(req, res, url) {
    const sessionId = url.searchParams.get('sessionId') ?? ''
    if (!sessionId) return fail(res, 400, 'bad-request', 'sessionId is required')
    const headerLast = Number(req.headers['last-event-id'] ?? 0)
    const queryLast = Number(url.searchParams.get('lastSeq') ?? 0)
    const lastSeq = Math.max(
      Number.isFinite(headerLast) ? headerLast : 0,
      Number.isFinite(queryLast) ? queryLast : 0,
    )
    const stream = streamFor(sessionId)
    try {
      await stream.ensure()
    } catch (error) {
      streams.delete(sessionId)
      return errorEnvelope(res, error)
    }
    if (res.writableEnded) return
    res.writeHead(200, {
      'content-type': 'text/event-stream; charset=utf-8',
      'cache-control': 'no-cache, no-transform',
      connection: 'keep-alive',
      'x-accel-buffering': 'no',
    })
    res.write(': connected\n\n')
    stream.attach(res, lastSeq)
  }

  async function handleBootstrap(res) {
    const sessions = await sourceWithDefaults.listSessions()
    const info = (await sourceWithDefaults.bootstrapInfo?.()) ?? {}
    const activeSessionId = info.activeSessionId
      ?? sessions.find((session) => session?.running)?.id
      ?? sessions[0]?.id
      ?? null
    const marked = sessions.map((session) => ({
      ...session,
      kind: session?.id === activeSessionId ? 'main' : session?.kind && session.kind !== 'main' ? session.kind : 'chat',
    }))
    ok(res, {
      sessions: marked,
      activeSessionId,
      model: info.model ?? config.model ?? '',
      cwd: info.cwd ?? config.cwd ?? '',
      server: { name: config.serverName, version: VERSION },
      capabilities: info.capabilities ?? CAPABILITIES,
      repairMode: info.repairMode === true,
      projections: info.projections ?? {},
      tasks: info.tasks ?? [],
      captures: info.captures ?? [],
    })
  }

  async function handleHistory(res, url) {
    const sessionId = url.searchParams.get('sessionId') ?? ''
    if (!sessionId) return fail(res, 400, 'bad-request', 'sessionId is required')
    const lastSeq = Math.max(0, Number(url.searchParams.get('lastSeq') ?? 0) || 0)
    const stream = streamFor(sessionId)
    try {
      await stream.ensure()
    } catch (error) {
      streams.delete(sessionId)
      return errorEnvelope(res, error)
    }
    ok(res, { frames: stream.log.filter((entry) => entry.seq > lastSeq), hasMore: false })
  }

  async function handleRpc(res, method, body) {
    switch (method) {
      case 'session.list': {
        const sessions = await sourceWithDefaults.listSessions()
        const includeArchived = body?.includeArchived === true
        return ok(res, includeArchived ? sessions : sessions.filter((session) => session?.archived !== true))
      }
      case 'session.create': {
        const title = typeof body?.title === 'string' && body.title.trim()
          ? body.title.trim()
          : undefined
        const created = await sourceWithDefaults.createSession({ title })
        return ok(res, created)
      }
      case 'session.prompt': {
        const sessionId = String(body?.sessionId ?? '')
        if (!sessionId) return fail(res, 400, 'bad-request', 'sessionId is required')
        const text = typeof body?.text === 'string' ? body.text.trim() : ''
        if (!text) return fail(res, 400, 'empty-prompt', 'text is required')
        const rpcId = typeof body?.rpcId === 'string' && body.rpcId ? body.rpcId : undefined
        const result = await sourceWithDefaults.prompt({ sessionId, text, rpcId })
        return ok(res, result)
      }
      case 'session.cancel': {
        const sessionId = String(body?.sessionId ?? '')
        if (!sessionId) return fail(res, 400, 'bad-request', 'sessionId is required')
        const result = await sourceWithDefaults.cancel({ sessionId })
        return ok(res, { cancelled: result?.cancelled !== false })
      }
      case 'question.respond': {
        const sessionId = String(body?.sessionId ?? '')
        const questionId = String(body?.questionId ?? '')
        if (!sessionId || !questionId) {
          return fail(res, 400, 'bad-request', 'sessionId and questionId are required')
        }
        const answers = body?.answers && typeof body.answers === 'object' ? body.answers : {}
        const cancelled = body?.cancelled === true
        const result = await sourceWithDefaults.respondQuestion({ sessionId, questionId, answers, cancelled })
        return ok(res, { accepted: result?.accepted !== false })
      }
      case 'approval.respond': {
        const sessionId = String(body?.sessionId ?? '')
        const approvalId = String(body?.approvalId ?? '')
        if (!sessionId || !approvalId) {
          return fail(res, 400, 'bad-request', 'sessionId and approvalId are required')
        }
        const approved = body?.approved === true
        const result = await sourceWithDefaults.respondApproval({ sessionId, approvalId, approved })
        return ok(res, {
          resolved: result?.resolved === true,
          approved,
        })
      }
      // Phone-local concepts a remote DSH Host genuinely does not have. Empty
      // collections are the truthful answer, and they keep the App's 2.5s
      // refresh (App.tsx:245-275 reads value.tasks / value.captures /
      // value.count / value.schedules) from logging three 404s per tick.
      case 'task.list':
        return ok(res, { tasks: [] })
      case 'capture.list':
        return ok(res, { captures: [] })
      case 'trigger.queue':
        return ok(res, { count: 0 })
      case 'schedule.list':
        return ok(res, { schedules: [] })
      default:
        // Same envelope as the Rust server's catch-all arm (server.rs:3009).
        return fail(res, 404, 'unknown-method', method)
    }
  }

  async function serveStatic(res, url) {
    const root = await gateway.resolveWebRoot()
    if (!root) {
      // No SPA build: answer navigations with the explainer, but keep asset
      // requests honest so a broken bundle is visible in the console.
      return extname(url.pathname) ? fail(res, 404, 'not-found', 'SPA dist not found') : explainer(res, 'SPA dist not found')
    }
    let pathname
    try {
      pathname = decodeURIComponent(url.pathname)
    } catch {
      return fail(res, 400, 'bad-request', 'malformed path')
    }
    if (pathname.includes('\0')) return fail(res, 400, 'bad-request', 'malformed path')
    const relativePath = pathname === '/' ? '/index.html' : pathname
    let filePath = resolve(root, `.${relativePath}`)
    if (!isInside(root, filePath)) return fail(res, 404, 'not-found', 'not found')
    let entry = await stat(filePath).catch(() => undefined)
    if (entry?.isDirectory()) {
      filePath = join(filePath, 'index.html')
      entry = await stat(filePath).catch(() => undefined)
    }
    if (!entry?.isFile()) {
      // SPA deep links without an extension fall back to index.html; asset
      // paths that are genuinely missing stay 404.
      if (extname(pathname)) return fail(res, 404, 'not-found', 'not found')
      filePath = join(root, 'index.html')
      entry = await stat(filePath).catch(() => undefined)
      if (!entry?.isFile()) return explainer(res, 'SPA dist not found')
    }
    const body = await readFile(filePath)
    res.writeHead(200, {
      'content-type': MIME[extname(filePath).toLowerCase()] ?? 'application/octet-stream',
      'content-length': String(body.length),
      'cache-control': extname(filePath) === '.html' ? 'no-cache' : 'public, max-age=0',
      'x-content-type-options': 'nosniff',
    })
    res.end(body)
  }

  function explainer(res, reason) {
    const body = Buffer.from(`<!doctype html>
<html lang="zh-CN"><meta charset="utf-8"><meta name="viewport" content="width=device-width">
<title>DSH Mobile Gateway</title>
<style>body{font:16px/1.6 system-ui,sans-serif;max-width:44rem;margin:8vh auto;padding:0 1.2rem;color:#1f2328}
code{background:#f2f4f7;padding:.1em .35em;border-radius:4px}li{margin:.35rem 0}</style>
<h1>DSH Mobile Gateway 已启动</h1>
<p>${escapeHtml(reason)}：<code>webRoot</code> 指向的目录里没有 <code>index.html</code>。</p>
<ul>
<li>在 <code>nearby-agent/web</code> 里执行 <code>pnpm build</code>，再把 <code>webRoot</code> 指到 <code>web/dist</code>。</li>
<li>健康检查：<code>GET /api/health</code></li>
<li>WebView 入口：<code>GET /auth?t=&lt;token&gt;</code>（换取 HttpOnly cookie 后 302 到 <code>/</code>）</li>
<li>事件流：<code>GET /api/events?sessionId=&lt;id&gt;</code></li>
</ul>
<p>版本 ${VERSION}</p>
</html>`)
    res.writeHead(200, {
      'content-type': 'text/html; charset=utf-8',
      'content-length': String(body.length),
      'cache-control': 'no-store',
    })
    res.end(body)
  }

  return gateway
}

function escapeHtml(value) {
  return String(value).replace(/[&<>"']/g, (character) => ({
    '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;',
  }[character]))
}

function isInside(root, target) {
  const base = resolve(root)
  const absolute = resolve(target)
  if (absolute === base) return true
  const rel = relative(base, absolute)
  return rel !== '' && !rel.startsWith('..') && !isAbsolute(rel)
}

function isLoopback(host) {
  return host === '127.0.0.1' || host === '::1' || host === 'localhost' || host === '::ffff:127.0.0.1'
}

function formatHost(host) {
  return host.includes(':') && !host.startsWith('[') ? `[${host}]` : host
}
