/**
 * The compatible Host: Phase A's proxy surface, Phase B's native hot path and
 * Phase C's self-composed shell + local conversation pipeline.
 *
 * Outward (what the official shell sees, on 127.0.0.1:17901 by default):
 * - `GET /` / `GET /index.html` - the official shell document, **composed here**
 *   from the module registry (`__DSH_BOOT__` + preload/bootstrap injections) and
 *   the official `dist/index.html`; no upstream sync is needed.
 * - `POST /api/<namespace>/<method>` - the contract's unary envelope. The boot
 *   enumerations, `session/list`, the `workspace/*` writes, the degraded panel
 *   catalogues and (offline) the local turn pipeline answer here; everything
 *   else forwards to the upstream when it is reachable.
 * - `GET /api/remote.mux` (WebSocket upgrade) - one browser socket, logical
 *   streams dispatched either to `local-streams.mjs` or to an upstream mux
 *   stream; heartbeat + permessage-deflate.
 * - `GET /plugins/*` - client modules from the local registry, `/plugins/events`
 *   as the local HMR SSE channel, cache/proxy as a fallback.
 * - Static assets: read from the official `dist/` inside `app.asar`, with weak
 *   ETag, `If-None-Match`, `Range` and gzip.
 * - `/__host/health`, `/__host/stats`, `/__host/sync`, `/__host/registry/op`,
 *   `/__host/hmr/*`, `/__host/modules` - instrumentation and drivers (cookie
 *   required except health).
 *
 * Inward: `src/client.mjs` is the upstream client. Upstream error codes pass
 * through unchanged; this process's own failures use the `host/` prefix. The
 * Host/Origin trust fence runs before authentication on every `/api/*`,
 * `/connect` and mux request (`client-connection/src/api-request-trust.ts`).
 */

import { createHash, randomBytes, randomUUID } from 'node:crypto'
import { createServer, request as httpRequest } from 'node:http'
import { homedir } from 'node:os'
import { join } from 'node:path'
import { gzipSync } from 'node:zlib'

import { DshClient } from '../client.mjs'
import { AuthError, ForbiddenError, NetworkError, ProtocolError, RemoteError, TimeoutError } from '../errors.mjs'
import { HOST_COOKIE_NAME, HostAuth, cookieNameFor, isTrustedRequest, requestAuthority } from './auth.mjs'
import { MIME, openDist } from './dist.mjs'
import { createHmrHub, createModuleRegistry } from './modules.mjs'
import { createLocalStreams } from './local-streams.mjs'
import { createMuxRelay } from './mux-relay.mjs'
import { BOOT_ENUMS, HostCallError, WORKSPACE_WRITE_UNARY, createNativeApi } from './native.mjs'
import { PANEL_STREAMS, PANEL_UNARY } from './panels.mjs'
import { SETTINGS_UNARY } from './settings.mjs'
import { HostState } from './state.mjs'
import { HostStats } from './stats.mjs'
import { createLocalTurns } from './turns.mjs'
import { acceptWebSocket } from './ws.mjs'

/** Default listen port for Phase A. */
export const DEFAULT_PORT = 17901
/** Default upstream Host origin. */
export const DEFAULT_UPSTREAM = 'http://127.0.0.1:14856'

/**
 * Contract section 8's minimal unary surface (plus the `$events/result` answer
 * endpoint and the deprecated `session/page` alias of `session/events`).
 */
export const A_TIER_UNARY = Object.freeze(new Set([
  'session/list',
  'session/events',
  'session/page',
  'session/prompt',
  'session/state',
  'session/create',
  'session/cancel',
  'session/modelCatalog',
  '$events/result',
]))

/** Contract section 8's minimal stream surface. */
export const A_TIER_STREAMS = Object.freeze(new Set([
  'session/follow',
  'session/control',
  'workspace/follow',
  'remoteAccess/follow',
  '$events',
]))

/**
 * Extra unary methods the official shell asks for while booting (observed in
 * the Phase-A proxy log and listed in README "A-tier methods the UI calls").
 * They are *not* part of the §8 minimum; they were added because their absence
 * leaves visible holes (no workspace/session grouping, no model menu). The
 * proxy still refuses everything outside this union with
 * `gateway/method-unavailable`.
 */
export const BOOT_COMPAT_UNARY = Object.freeze(new Set([
  'settings/describe',
  'agentPresets/list',
  'permissionPresets/catalog',
  'credentials/describe',
  'web/listProviders',
]))

/**
 * Phase C: the full local unary surface. Everything here answers without an
 * upstream; `session/*` conversation calls fall back to the local turn pipeline.
 */
export const C_UNARY = Object.freeze(new Set([
  ...A_TIER_UNARY,
  ...BOOT_COMPAT_UNARY,
  ...PANEL_UNARY,
  ...WORKSPACE_WRITE_UNARY,
  ...SETTINGS_UNARY,
  'pluginInventory/list',
  'pluginManager/listPlugins',
  'pluginManager/listBundles',
  'session/wait',
  'session/rename',
]))

/** Phase C: every stream the official shell opens during boot/panels. */
export const C_STREAMS = Object.freeze(new Set([
  ...A_TIER_STREAMS,
  ...PANEL_STREAMS,
]))

/**
 * Phase B: methods answered by this Host's own implementation (`native.mjs`).
 * The boot enumerations come from the persisted cache; `session/list` is the
 * persisted session index. They work with the upstream port closed.
 */
export const B_NATIVE_UNARY = Object.freeze(new Set([
  ...BOOT_ENUMS,
  'session/list',
  ...PANEL_UNARY,
  ...WORKSPACE_WRITE_UNARY,
  ...SETTINGS_UNARY,
  'pluginInventory/list',
  'pluginManager/listPlugins',
  'pluginManager/listBundles',
]))

/**
 * Phase B: methods that need the upstream Agent Host (they own a conversation).
 * Without it they answer the explicit `host/upstream-unavailable` failure.
 */
export const B_UPSTREAM_UNARY = Object.freeze(new Set([
  'session/create',
  'session/prompt',
  'session/state',
  'session/events',
  'session/page',
  'session/cancel',
  'session/wait',
  'session/rename',
  '$events/result',
]))

/** Phase B/C: streams realized by `local-streams.mjs`. */
export const B_LOCAL_STREAMS = Object.freeze(new Set([
  'workspace/follow',
  'session/control',
  'session/follow',
  '$events',
  'remoteAccess/follow',
  ...PANEL_STREAMS,
]))

/** Default state directory (`DSH_PORTS_HOME`-aware). */
export function defaultStateDir() {
  const home = process.env.DSH_PORTS_HOME?.trim()
  return join(home !== undefined && home.length > 0 ? home : join(homedir(), '.dsh-ports'), 'host-b')
}

const INDEX_CACHE_MS = 1500
const MAX_BODY_BYTES = 16 * 1024 * 1024
const AUTH_FAILURE_BODY = 'dsh web authentication required; reopen the URL printed by dsh web.\n'

/**
 * @typedef {object} HostOptions
 * @property {number} [port]
 * @property {string} [host]
 * @property {string} [upstreamUrl]
 * @property {string} [upstreamCookie]
 * @property {string} [token]
 * @property {string} [distDir]
 * @property {string} [asarPath]
 * @property {ReadonlySet<string>} [allowedUnary]
 * @property {ReadonlySet<string>} [allowedStreams]
 * @property {string} [stateDir] - Phase-B/C persisted state directory
 * @property {string} [fixturePath] - Phase-C client-module fixture
 * @property {number} [enumTtlMs] - how long a cached enumeration is trusted
 * @property {readonly string[]} [trustedHosts] - extra authorities for the Host/Origin fence
 * @property {number} [heartbeatMs] - mux ping interval (0 disables the heartbeat)
 * @property {boolean} [deflate] - negotiate `permessage-deflate` (default true)
 * @property {(line: string) => void} [log]
 * @property {(record: object) => void} [trace] - structured call trace: one record per unary call / stream open
 * @property {boolean} [quiet]
 */

/**
 * Create (but do not start) a Host.
 * @param {HostOptions} [options]
 */
export function createHostServer(options = {}) {
  const port = Number(options.port ?? DEFAULT_PORT)
  const host = options.host ?? '127.0.0.1'
  const upstreamUrl = new URL(options.upstreamUrl ?? DEFAULT_UPSTREAM).origin
  const upstreamCookie = options.upstreamCookie ?? ''
  const allowedUnary = options.allowedUnary ?? C_UNARY
  const allowedStreams = options.allowedStreams ?? C_STREAMS
  const trustedHosts = Array.isArray(options.trustedHosts) ? options.trustedHosts : []
  const heartbeatMs = options.heartbeatMs ?? 2_000
  const deflate = options.deflate !== false
  const quiet = options.quiet === true
  const log = options.log ?? ((line) => {
    if (!quiet) process.stdout.write(`${line}\n`)
  })
  const trace = options.trace ?? (() => {})

  const stateDir = options.stateDir ?? defaultStateDir()
  const state = new HostState({ dir: stateDir, log }).load()
  // The official Host persists its cookie-signing secret (`browser-session`
  // credential); keep the same property across restarts in the state directory.
  let authSecret = state.readAuthSecret()
  if (authSecret === null) {
    authSecret = randomBytes(32)
    state.writeAuthSecret(authSecret)
  }
  const auth = new HostAuth({ token: options.token, secret: authSecret })
  const stats = new HostStats()
  const client = new DshClient({ baseUrl: upstreamUrl, cookie: upstreamCookie, timeoutMs: 120_000 })
  const turns = createLocalTurns({ state, log })
  const registry = createModuleRegistry({
    fixturePath: options.fixturePath,
    asarPath: options.asarPath,
    log,
  })
  const native = createNativeApi({
    state,
    client,
    upstreamUrl,
    turns,
    registry,
    log,
    enumTtlMs: options.enumTtlMs ?? 60_000,
  })
  const localStreams = createLocalStreams({ state, client, native, turns, upstreamUrl, log })
  const dist = openDist({
    distDir: options.distDir,
    asarPath: options.asarPath,
    warn: (message) => log(`[host] warn: ${message}`),
  })
  const hmr = createHmrHub({ registry, log })
  log(`[host] dist ${dist.available ? `${dist.kind} ${dist.root}` : 'unavailable (assets proxied upstream)'}`)
  log(`[host] modules ${JSON.stringify(registry.snapshot())}`)
  log(`[host] upstream ${upstreamUrl}${upstreamCookie.length > 0 ? ' (cookie loaded)' : ' (NO cookie)'}`)
  log(`[host] state ${stateDir} ${JSON.stringify(state.snapshot())}`)

  /**
   * v2 API Peers minted by `GET /connect` (`id` -> interactions + socket claim).
   * @type {Map<string, {interactions: string, ownsSocket: boolean}>}
   */
  const peers = new Map()

  /** @type {{text: string, at: number} | undefined} */
  let indexCache

  /**
   * Fetch the official index from the upstream Host. The page already carries
   * the complete `<base href="./">` + `__DSH_BOOT__` injection and every boot
   * URL is origin-relative, so serving it verbatim keeps the shell loading
   * *from this origin* (`/plugins/*` and `/assets/*` come back to us).
   * @returns {Promise<string|null>}
   */
  async function upstreamIndex() {
    if (indexCache !== undefined && Date.now() - indexCache.at < INDEX_CACHE_MS) return indexCache.text
    try {
      const headers = {}
      if (upstreamCookie.length > 0) headers.cookie = upstreamCookie
      const response = await fetch(`${upstreamUrl}/`, {
        headers,
        redirect: 'manual',
        signal: AbortSignal.timeout(10_000),
      })
      const text = await response.text()
      if (response.status !== 200) {
        log(`[host] warn: upstream index answered HTTP ${response.status}`)
        return indexCache?.text ?? null
      }
      if (!text.includes('__DSH_BOOT__')) {
        log('[host] warn: upstream index has no __DSH_BOOT__ injection')
      }
      indexCache = { text, at: Date.now() }
      // Phase B: persist the boot-injected document, which is what lets the
      // official shell start with the upstream port closed.
      state.cacheShell(text)
      return text
    } catch (cause) {
      log(`[host] warn: cannot fetch upstream index: ${cause?.message ?? cause}`)
      return indexCache?.text ?? null
    }
  }

  /**
   * Raw local dist index (the official document **without** the boot
   * injections). Phase C composes the injections; this is the composition base.
   * @returns {string|null}
   */
  function localIndex() {
    const bytes = dist.read('index.html')
    return bytes === null ? null : bytes.toString('utf8')
  }

  /**
   * The shell document, composed locally.
   *
   * Order: the local registry's `__DSH_BOOT__` composition over the installed
   * `dist/index.html` (no upstream needed at all), then the Phase-B cached
   * upstream document (older state directories), then a live upstream fetch,
   * then the bare dist index.
   * @returns {string|null}
   */
  function composedIndex() {
    const base = localIndex()
    if (base !== null) {
      const composed = registry.composeIndex(base)
      if (composed !== null) return composed
    }
    return state.readShell()
  }

  /**
   * Serve the shell index for an authenticated browser request.
   * @param {import('node:http').ServerResponse} res
   * @param {string} method
   * @param {import('node:http').IncomingMessage} req
   */
  async function serveIndex(res, method, req) {
    stats.indexRequests += 1
    let text = composedIndex()
    if (text !== null) stats.shellCacheHits += 1
    text ??= await upstreamIndex()
    text ??= localIndex()
    if (text === null) {
      res.writeHead(502, { 'content-type': 'text/plain; charset=utf-8' })
      res.end('host: cannot obtain the official shell index\n')
      return
    }
    sendText(res, req, method, Buffer.from(text, 'utf8'), 'text/html; charset=utf-8', {
      cacheControl: 'no-store',
      etag: null,
    })
  }

  /**
   * Is this MIME type safe (and useful) to gzip on the fly?
   * @param {string} contentType
   */
  function compressible(contentType) {
    return /^(text\/|application\/(javascript|json|manifest\+json|wasm)|image\/svg)/.test(contentType)
  }

  /**
   * Send one byte buffer with the official static-resource semantics:
   * `Range`/`206`, gzip when accepted, `HEAD`, weak ETag and `304`.
   *
   * @param {import('node:http').ServerResponse} res
   * @param {import('node:http').IncomingMessage} req
   * @param {string} method
   * @param {Buffer} bytes
   * @param {string} contentType
   * @param {{cacheControl?: string, etag?: string, extra?: Record<string, string>}} [options]
   */
  function sendText(res, req, method, bytes, contentType, { cacheControl = 'no-cache', etag = etagOf(bytes), extra = {} } = {}) {
    const headers = {
      'content-type': contentType,
      'cache-control': cacheControl,
      'accept-ranges': 'bytes',
      ...(etag === null ? {} : { etag }),
      ...extra,
    }
    const ifNoneMatch = req.headers['if-none-match']
    if (etag !== null && typeof ifNoneMatch === 'string' && ifNoneMatch === etag && method !== 'HEAD') {
      res.writeHead(304, headers)
      res.end()
      return
    }
    /** @type {{start: number, end: number}|null} */
    const range = parseRange(req.headers.range, bytes.length)
    if (range === 'invalid') {
      res.writeHead(416, { 'content-range': `bytes */${bytes.length}`, 'content-type': contentType })
      res.end()
      return
    }
    if (range !== null) {
      const slice = bytes.subarray(range.start, range.end + 1)
      res.writeHead(206, {
        ...headers,
        'content-range': `bytes ${range.start}-${range.end}/${bytes.length}`,
        'content-length': String(slice.length),
      })
      res.end(method === 'HEAD' ? undefined : slice)
      return
    }
    const acceptsGzip = /\bgzip\b/.test(String(req.headers['accept-encoding'] ?? ''))
    if (acceptsGzip && bytes.length >= 1024 && compressible(contentType)) {
      const gzipped = gzipSync(bytes)
      res.writeHead(200, {
        ...headers,
        'content-encoding': 'gzip',
        'content-length': String(gzipped.length),
        vary: 'accept-encoding',
      })
      res.end(method === 'HEAD' ? undefined : gzipped)
      return
    }
    res.writeHead(200, { ...headers, 'content-length': String(bytes.length) })
    res.end(method === 'HEAD' ? undefined : bytes)
  }

  /**
   * Parse one `Range: bytes=…` header (single range only).
   * @param {string|undefined} header
   * @param {number} size
   * @returns {{start: number, end: number} | 'invalid' | null}
   */
  function parseRange(header, size) {
    if (typeof header !== 'string' || !header.startsWith('bytes=')) return null
    const spec = header.slice('bytes='.length).split(',')[0].trim()
    const match = /^(\d*)-(\d*)$/.exec(spec)
    if (match === null || (match[1] === '' && match[2] === '')) return 'invalid'
    let start
    let end
    if (match[1] === '') {
      const suffix = Number(match[2])
      if (suffix <= 0) return 'invalid'
      start = Math.max(0, size - suffix)
      end = size - 1
    } else {
      start = Number(match[1])
      end = match[2] === '' ? size - 1 : Number(match[2])
    }
    if (!Number.isSafeInteger(start) || !Number.isSafeInteger(end)) return 'invalid'
    if (start >= size || start > end) return 'invalid'
    return { start, end: Math.min(end, size - 1) }
  }

  /**
   * Resolve a URL path inside the local dist. Returns null on traversal and
   * `undefined` when the file does not exist.
   * @param {string} pathname
   * @returns {Buffer|null|undefined}
   */
  function readDistAsset(pathname) {
    let decoded
    try {
      decoded = decodeURIComponent(pathname)
    } catch {
      return null
    }
    const relative = decoded.replace(/^\/+/, '')
    if (relative.length === 0 || relative.includes('\0') || relative.includes('\\')) return null
    const segments = relative.split('/')
    if (segments.some((segment) => segment === '..' || segment === '.')) return null
    return dist.read(relative) ?? undefined
  }

  /**
   * Compute the official static resource's weak ETag.
   * @param {Buffer} bytes
   * @returns {string}
   */
  function etagOf(bytes) {
    return `W/"${createHash('sha1').update(bytes).digest('base64url')}"`
  }

  /**
   * Proxy one non-API request to the upstream Host, streaming the body so
   * `/plugins/events` (SSE) and large assets work.
   * @param {import('node:http').IncomingMessage} req
   * @param {import('node:http').ServerResponse} res
   * @param {string} pathname
   * @param {string} search
   * @param {{cachePlugin?: boolean}} [options]
   */
  function proxyUpstream(req, res, pathname, search, { cachePlugin = false } = {}) {
    stats.recordStatic(pathname)
    let target
    try {
      target = new URL(pathname + search, upstreamUrl)
    } catch {
      res.writeHead(400, { 'content-type': 'text/plain; charset=utf-8' })
      res.end('host: bad path\n')
      return
    }
    /** @type {import('node:http').OutgoingHttpHeaders} */
    const headers = { ...req.headers }
    delete headers.connection
    delete headers.host
    delete headers.cookie
    delete headers['accept-encoding']
    if (upstreamCookie.length > 0) headers.cookie = upstreamCookie
    if (headers['sec-fetch-site'] !== undefined) delete headers['sec-fetch-site']
    const upstreamReq = httpRequest({
      hostname: target.hostname,
      port: target.port === '' ? 80 : Number(target.port),
      method: req.method,
      path: `${target.pathname}${target.search}`,
      headers,
    }, (upstreamRes) => {
      const status = upstreamRes.statusCode ?? 502
      res.writeHead(status, upstreamRes.headers)
      if (cachePlugin && req.method === 'GET' && status === 200) {
        /** @type {Buffer[]} */
        const chunks = []
        upstreamRes.on('data', (chunk) => chunks.push(Buffer.from(chunk)))
        upstreamRes.on('end', () => {
          state.cachePlugin(pathname + search, {
            status,
            contentType: String(upstreamRes.headers['content-type'] ?? 'application/javascript; charset=utf-8'),
            body: Buffer.concat(chunks),
          })
        })
      }
      upstreamRes.pipe(res)
    })
    upstreamReq.setTimeout(120_000, () => upstreamReq.destroy(new Error('upstream request timeout')))
    upstreamReq.on('error', (cause) => {
      if (res.headersSent) {
        res.destroy(cause)
        return
      }
      res.writeHead(502, { 'content-type': 'text/plain; charset=utf-8' })
      res.end(`host: upstream asset request failed: ${cause?.message ?? cause}\n`)
    })
    req.pipe(upstreamReq)
  }

  /**
   * Serve one `/plugins/*` client module.
   *
   * Phase B keeps every boot-referenced plugin bundle on disk, so the official
   * shell can load its client modules with the upstream port closed. Cache
   * misses fall back to the upstream (and are cached for next time); a miss with
   * no upstream answers 503 with an explicit `host/upstream-unavailable` body
   * instead of a bare proxy error.
   * @param {import('node:http').IncomingMessage} req
   * @param {import('node:http').ServerResponse} res
   * @param {string} pathname
   * @param {string} search
   */
  function servePlugin(req, res, pathname, search) {
    const key = pathname + search
    const cached = state.readPlugin(key)
    if (cached !== null) {
      stats.pluginCacheHits += 1
      res.writeHead(cached.status, {
        'content-type': cached.contentType,
        'cache-control': 'no-cache',
        'x-host-cache': 'plugin',
      })
      res.end(req.method === 'HEAD' ? undefined : cached.body)
      return
    }
    stats.pluginCacheMisses += 1
    proxyUpstream(req, res, pathname, search, { cachePlugin: true })
  }

  /**
   * Serve one `/plugins/??…` combo (one or more client modules in one response).
   *
   * The official combo URL puts the module list in the query string
   * (`plugins/??<id>/client.js[&rev=…][,<id>/client.js…]`), so the pathname is
   * `/plugins/` and `URL.search` starts with `??`. Phase C answers it from the
   * local registry (official `lib/client.js` files inside `app.asar`) instead of
   * from the upstream Host.
   * @param {import('node:http').IncomingMessage} req
   * @param {import('node:http').ServerResponse} res
   * @param {string} search
   * @returns {boolean} whether the request was a combo and was answered
   */
  function serveCombo(req, res, search) {
    if (!search.startsWith('??')) return false
    const combo = registry.combo(search)
    if (combo === null) {
      stats.pluginCacheMisses += 1
      res.writeHead(404, { 'content-type': 'text/plain; charset=utf-8' })
      res.end('client module not found\n')
      return true
    }
    stats.pluginCacheHits += 1
    stats.recordModuleBundle(combo.ids.length, combo.body.length)
    sendText(res, req, req.method, combo.body, 'text/javascript; charset=utf-8', {
      extra: { 'x-host-module': 'registry', 'x-host-modules': String(combo.ids.length) },
    })
    return true
  }

  /**
   * Apply the Host/Origin trust fence (DNS-rebinding + cross-site defense). This
   * runs **before** authentication, like the real Host (`admit()` rejects 403
   * first, then 401).
   * @param {import('node:http').IncomingMessage} req
   * @param {import('node:http').ServerResponse} res
   * @returns {boolean} true when the request was rejected
   */
  function fenceRejects(req, res) {
    const ok = isTrustedRequest(req, { bindHost: host, protocol: 'http:', trustedHosts })
    if (ok) return false
    stats.fenceRejections += 1
    log(`[host] trust fence rejected ${req.method} ${req.url} (host=${String(req.headers.host)} origin=${String(req.headers.origin)})`)
    res.writeHead(403, { 'content-type': 'text/plain; charset=utf-8' })
    res.end('forbidden')
    return true
  }

  /**
   * Admit one request for `/api/*`, `/connect` or the mux upgrade: v1 browser
   * cookie, or the v2 API credential minted by `/connect`.
   * @param {import('node:http').IncomingMessage} req
   * @returns {{ok: true, peer?: string} | {ok: false, status: 401|403|409, body: string}}
   */
  function admit(req) {
    if (auth.isAuthenticated(req)) return { ok: true }
    const id = auth.authenticateApi(req)
    if (id === undefined) return { ok: false, status: 401, body: 'unauthorized' }
    const peer = peers.get(id)
    if (peer === undefined) return { ok: false, status: 401, body: 'unauthorized' }
    return { ok: true, peer: id }
  }

  /**
   * Send one `server-response` envelope.
   * @param {import('node:http').ServerResponse} res
   * @param {string} rpcId
   * @param {{ok: true, value: unknown} | {ok: false, error: {code: string, message: string, details?: object}}} result
   */
  function sendEnvelope(res, rpcId, result) {
    const body = JSON.stringify({
      type: 'server-response',
      rpcId,
      result: result.ok ? result : { ok: false, error: { code: result.error.code, message: result.error.message, details: result.error.details ?? {} } },
    })
    res.writeHead(200, {
      'content-type': 'application/json; charset=utf-8',
      'cache-control': 'no-store',
    })
    res.end(body)
  }

  /**
   * Read and parse one unary request body.
   * @param {import('node:http').IncomingMessage} req
   * @returns {Promise<{ok: true, value: any} | {ok: false, code: 'too-large'|'bad-json'}>}
   */
  function readJsonBody(req) {
    return new Promise((resolve) => {
      const chunks = []
      let length = 0
      let settled = false
      const finish = (result) => {
        if (settled) return
        settled = true
        resolve(result)
      }
      req.on('data', (chunk) => {
        length += chunk.length
        if (length > MAX_BODY_BYTES) {
          finish({ ok: false, code: 'too-large' })
          // Drain instead of destroying the socket: the caller still needs to
          // write the contract error envelope on this response.
          req.removeAllListeners('data')
          req.resume()
          return
        }
        chunks.push(chunk)
      })
      req.on('end', () => {
        if (settled) return
        try {
          finish({ ok: true, value: JSON.parse(Buffer.concat(chunks).toString('utf8')) })
        } catch {
          finish({ ok: false, code: 'bad-json' })
        }
      })
      req.on('error', () => finish({ ok: false, code: 'bad-json' }))
    })
  }

  /**
   * Map a thrown failure onto the contract error shape.
   *
   * - this Host's own `host/…` codes pass through unchanged (that is how
   *   `host/upstream-unavailable` reaches the UI),
   * - upstream `RemoteError`s keep their code,
   * - a dead/unreachable upstream port maps to `host/upstream-unavailable`
   *   (Phase B renamed Phase A's `host/upstream-unreachable`: one name for "the
   *   upstream is not there" is what the acceptance and the UI both read).
   * @param {unknown} thrown
   * @returns {{code: string, message: string, details: object}}
   */
  function mapApiFailure(thrown) {
    const error = /** @type {any} */ (thrown)
    if (error instanceof HostCallError) {
      return { code: error.code, message: error.message, details: error.details ?? {} }
    }
    if (typeof error?.code === 'string' && error.code.startsWith('host/')) {
      return { code: error.code, message: error.message ?? String(thrown), details: error.details ?? {} }
    }
    if (error instanceof RemoteError || (typeof error?.code === 'string' && error.code.includes('/')
      && !error.code.startsWith('cli/'))) {
      return {
        code: typeof error.code === 'string' ? error.code : 'host/upstream-error',
        message: typeof error.message === 'string' ? error.message : String(thrown),
        details: error.details ?? {},
      }
    }
    if (error instanceof AuthError) {
      return {
        code: 'host/upstream-auth',
        message: `the upstream Host rejected the saved cookie: ${error.message}`,
        details: { upstream: upstreamUrl },
      }
    }
    if (error instanceof ForbiddenError) {
      return {
        code: 'host/upstream-forbidden',
        message: `the upstream Host trust fence rejected the saved cookie: ${error.message}`,
        details: { upstream: upstreamUrl },
      }
    }
    if (error instanceof TimeoutError) {
      return { code: 'host/upstream-timeout', message: error.message, details: { upstream: upstreamUrl } }
    }
    if (error instanceof NetworkError || error instanceof ProtocolError) {
      return { code: 'host/upstream-unavailable', message: error.message, details: { upstream: upstreamUrl } }
    }
    return {
      code: 'host/upstream-unavailable',
      message: `host failed while answering the call: ${error?.message ?? String(thrown)}`,
      details: { upstream: upstreamUrl },
    }
  }

  /**
   * Handle `POST /api/<ns>/<method>`.
   * @param {import('node:http').IncomingMessage} req
   * @param {import('node:http').ServerResponse} res
   * @param {string} pathname
   */
  async function handleApi(req, res, pathname) {
    const match = /^\/api\/([^/]+)\/([^/]+)$/.exec(pathname)
    if (match === null) {
      res.writeHead(404, { 'content-type': 'text/plain; charset=utf-8' })
      res.end('not found')
      return
    }
    const method = `${match[1]}/${match[2]}`
    const admission = admit(req)
    if (!admission.ok) {
      stats.unauthorized += 1
      res.writeHead(admission.status, { 'content-type': 'text/plain; charset=utf-8', 'cache-control': 'no-store' })
      res.end(admission.body)
      return
    }
    const contentType = String(req.headers['content-type'] ?? '')
    if (!contentType.toLowerCase().startsWith('application/json') && allowedUnary.has(method)) {
      res.writeHead(415, { 'content-type': 'text/plain; charset=utf-8' })
      res.end('unsupported media type')
      return
    }

    const body = await readJsonBody(req)
    if (!body.ok) {
      const code = body.code === 'too-large' ? 'gateway/bad-request' : 'gateway/bad-request'
      const message = body.code === 'too-large'
        ? `request body exceeds ${MAX_BODY_BYTES} bytes`
        : 'request body is not JSON'
      sendEnvelope(res, '', { ok: false, error: { code, message } })
      return
    }
    const envelope = body.value
    if (envelope === null || typeof envelope !== 'object'
      || envelope.type !== 'client-request'
      || typeof envelope.rpcId !== 'string'
      || typeof envelope.method !== 'string'
      || envelope.payload === null || typeof envelope.payload !== 'object'
      || envelope.payload.args === null || typeof envelope.payload.args !== 'object') {
      sendEnvelope(res, typeof envelope?.rpcId === 'string' ? envelope.rpcId : '', {
        ok: false,
        error: { code: 'gateway/bad-request', message: 'malformed client-request envelope' },
      })
      return
    }
    const rpcId = envelope.rpcId
    if (envelope.method !== method) {
      sendEnvelope(res, rpcId, {
        ok: false,
        error: {
          code: 'gateway/bad-request',
          message: `envelope method ${JSON.stringify(envelope.method)} does not match path ${JSON.stringify(method)}`,
        },
      })
      return
    }
    if (!allowedUnary.has(method)) {
      stats.recordApiBlocked(method)
      log(`[host] api ${method} blocked(method-unavailable) ${JSON.stringify(envelope.payload.args).slice(0, 240)}`)
      sendEnvelope(res, rpcId, {
        ok: false,
        error: {
          code: 'gateway/method-unavailable',
          message: `this host does not implement ${method}`,
          details: { endpoint: method },
        },
      })
      return
    }

    const started = Date.now()
    const presetLocal = B_NATIVE_UNARY.has(method)
    try {
      trace({ at: Date.now(), kind: 'api', method, args: envelope.payload.args, local: presetLocal })
      const outcome = await native.call(method, envelope.payload.args)
      const value = outcome.value
      const local = outcome.local === true
      if (local) stats.recordApiLocal(method)
      else stats.recordApiAllowed(method)
      const elapsed = Date.now() - started
      const items = value !== null && typeof value === 'object'
        ? Array.isArray(value.items) ? value.items.length
          : Array.isArray(value.jobs) ? value.jobs.length
            : Array.isArray(value.skills) ? value.skills.length : 0
        : 0
      stats.recordApiResult(method, elapsed, items)
      if (method === 'session/list') stats.recordSessionList(items)
      log(`[host] api ${method} ${local ? 'local' : 'forwarded'} ok${items > 0 ? ` items=${items}` : ''} ${elapsed}ms`)
      sendEnvelope(res, rpcId, { ok: true, value })
    } catch (thrown) {
      const error = mapApiFailure(thrown)
      const elapsed = Date.now() - started
      stats.recordApiError(method)
      stats.recordApiResult(method, elapsed)
      log(`[host] api ${method} ${presetLocal ? 'local' : 'forwarded'} error ${error.code} ${elapsed}ms`)
      sendEnvelope(res, rpcId, { ok: false, error })
    }
  }

  /**
   * @param {import('node:http').IncomingMessage} req
   * @param {import('node:http').ServerResponse} res
   */
  const server = createServer((req, res) => {
    void (async () => {
      let url
      try {
        url = new URL(req.url ?? '/', 'http://host')
      } catch {
        res.writeHead(400, { 'content-type': 'text/plain; charset=utf-8' })
        res.end('host: bad request URL\n')
        return
      }
      const pathname = url.pathname
      const search = url.search

      // Health / instrumentation (non-official, clearly namespaced).
      if (pathname === '/__host/health') {
        res.writeHead(200, { 'content-type': 'application/json; charset=utf-8', 'cache-control': 'no-store' })
        res.end(JSON.stringify({
          ok: true,
          upstream: upstreamUrl,
          uptimeMs: Date.now() - stats.startedAt,
          state: state.snapshot(),
          modules: registry.snapshot(),
          hmr: hmr.clientCount,
        }))
        return
      }
      if (pathname === '/__host/stats') {
        if (fenceRejects(req, res)) return
        const admission = admit(req)
        if (!admission.ok) {
          res.writeHead(admission.status, { 'content-type': 'text/plain; charset=utf-8' })
          res.end(admission.body)
          return
        }
        res.writeHead(200, { 'content-type': 'application/json; charset=utf-8', 'cache-control': 'no-store' })
        res.end(JSON.stringify({
          ...stats.snapshot(),
          upstream: upstreamUrl,
          cookieName: HOST_COOKIE_NAME,
          cookieNameOfficial: cookieNameFor(requestAuthority(req) ?? ''),
          state: state.snapshot(),
          modules: registry.snapshot(),
          hmr: { clients: hmr.clientCount },
        }))
        return
      }

      // Phase C introspection: the local client-module registry (the module
      // table served as `__DSH_BOOT__`) and the HMR driver. Not official
      // routes; the UI never calls them.
      if (pathname === '/__host/modules') {
        if (fenceRejects(req, res)) return
        const admission = admit(req)
        if (!admission.ok) {
          res.writeHead(admission.status, { 'content-type': 'text/plain; charset=utf-8' })
          res.end(admission.body)
          return
        }
        res.writeHead(200, { 'content-type': 'application/json; charset=utf-8', 'cache-control': 'no-store' })
        res.end(JSON.stringify({
          ok: true,
          registry: registry.snapshot(),
          boot: registry.boot(),
          hmr: { clients: hmr.clientCount },
        }))
        return
      }
      if (pathname === '/__host/hmr/rebuild' || pathname === '/__host/hmr/graph') {
        if (fenceRejects(req, res)) return
        const admission = admit(req)
        if (!admission.ok) {
          res.writeHead(admission.status, { 'content-type': 'text/plain; charset=utf-8', 'cache-control': 'no-store' })
          res.end(admission.body)
          return
        }
        if (req.method !== 'POST') {
          res.writeHead(405, { 'content-type': 'text/plain; charset=utf-8', allow: 'POST' })
          res.end('method not allowed')
          return
        }
        const body = await readJsonBody(req)
        const id = body.ok && typeof body.value?.id === 'string' ? body.value.id : undefined
        if (pathname === '/__host/hmr/graph') {
          const snapshot = hmr.reloadGraph()
          res.writeHead(200, { 'content-type': 'application/json; charset=utf-8', 'cache-control': 'no-store' })
          res.end(JSON.stringify({ ok: true, registry: snapshot, hmr: { clients: hmr.clientCount } }))
          return
        }
        if (id === undefined) {
          res.writeHead(400, { 'content-type': 'application/json; charset=utf-8' })
          res.end(JSON.stringify({ ok: false, error: 'body must be {"id":"<module id>"}' }))
          return
        }
        const rebuilt = hmr.rebuild(id)
        if (rebuilt === null) {
          res.writeHead(404, { 'content-type': 'application/json; charset=utf-8' })
          res.end(JSON.stringify({ ok: false, error: `no bundle for ${id}` }))
          return
        }
        res.writeHead(200, { 'content-type': 'application/json; charset=utf-8', 'cache-control': 'no-store' })
        res.end(JSON.stringify({ ok: true, rebuilt, clients: hmr.clientCount, requestId: body.ok ? body.value?.requestId ?? null : null }))
        return
      }

      // Phase-B introspection: re-run the one-shot upstream→disk sync. Not an
      // official route; used by the smoke test and by an operator after the
      // upstream came back.
      if (pathname === '/__host/sync') {
        if (fenceRejects(req, res)) return
        const admission = admit(req)
        if (!admission.ok) {
          res.writeHead(admission.status, { 'content-type': 'text/plain; charset=utf-8' })
          res.end(admission.body)
          return
        }
        if (req.method !== 'POST') {
          res.writeHead(405, { 'content-type': 'text/plain; charset=utf-8', allow: 'POST' })
          res.end('method not allowed')
          return
        }
        const body = await readJsonBody(req)
        const assets = body.ok && body.value?.assets === false ? false : true
        let report
        try {
          report = await native.syncAll({ assets })
        } catch (cause) {
          res.writeHead(500, { 'content-type': 'application/json; charset=utf-8' })
          res.end(JSON.stringify({ ok: false, error: `${cause?.message ?? cause}` }))
          return
        }
        res.writeHead(200, { 'content-type': 'application/json; charset=utf-8', 'cache-control': 'no-store' })
        res.end(JSON.stringify({ ok: true, report, state: state.snapshot() }))
        return
      }

      // Phase-B registry driver: apply one local registry mutation and observe
      // the exact `workspace/follow` increment frame it emits. Not an official
      // route; it is how the smoke test proves the local frame family without a
      // workspace-mutating UI.
      if (pathname === '/__host/registry/op') {
        if (fenceRejects(req, res)) return
        const admission = admit(req)
        if (!admission.ok) {
          res.writeHead(admission.status, { 'content-type': 'text/plain; charset=utf-8' })
          res.end(admission.body)
          return
        }
        if (req.method !== 'POST') {
          res.writeHead(405, { 'content-type': 'text/plain; charset=utf-8', allow: 'POST' })
          res.end('method not allowed')
          return
        }
        const body = await readJsonBody(req)
        if (!body.ok) {
          res.writeHead(400, { 'content-type': 'application/json; charset=utf-8' })
          res.end(JSON.stringify({ ok: false, error: 'body is not JSON' }))
          return
        }
        const op = body.value ?? {}
        /** @type {any} */
        let frame
        try {
          switch (op.op) {
            case 'upsert':
              frame = state.upsertWorkspace(op.workspace)
              break
            case 'remove':
              frame = state.removeWorkspace(String(op.workspaceId ?? ''))
              break
            case 'order':
              frame = state.orderWorkspaces(Array.isArray(op.workspaceIds) ? op.workspaceIds.map(String) : [])
              break
            case 'archived':
              frame = state.archiveSession(String(op.sessionId ?? ''), op.value !== false)
              break
            case 'pinned':
              frame = state.pinSession(String(op.sessionId ?? ''), op.value !== false)
              break
            case 'replace': {
              state.replaceRegistry(op.value ?? {})
              frame = state.baselineFrame()
              state.emitWorkspace(frame)
              break
            }
            default:
              res.writeHead(400, { 'content-type': 'application/json; charset=utf-8' })
              res.end(JSON.stringify({ ok: false, error: `unknown op ${JSON.stringify(op.op)}` }))
              return
          }
        } catch (cause) {
          res.writeHead(400, { 'content-type': 'application/json; charset=utf-8' })
          res.end(JSON.stringify({ ok: false, error: `${cause?.message ?? cause}` }))
          return
        }
        res.writeHead(200, { 'content-type': 'application/json; charset=utf-8', 'cache-control': 'no-store' })
        res.end(JSON.stringify({ ok: true, frame, state: state.snapshot() }))
        return
      }

      // `GET /?token=` → 303 + the official authority-bound cookie (contract
      // section 1). An already-authenticated request with a token is redirected
      // to the clean URL without re-signing.
      if ((req.method === 'GET' || req.method === 'HEAD') && (pathname === '/' || pathname === '/index.html')) {
        const tokens = url.searchParams.getAll('token')
        const authority = requestAuthority(req)
        if (tokens.length > 0) {
          if (tokens.length === 1 && auth.matchesToken(tokens[0]) && authority !== undefined
            && req.method === 'GET' && pathname === '/') {
            stats.tokenExchanges += 1
            res.writeHead(303, {
              location: './',
              'set-cookie': auth.setCookieHeaders(authority, { version: 1 }),
              'cache-control': 'no-store',
              'referrer-policy': 'no-referrer',
              'content-type': 'text/plain; charset=utf-8',
            })
            res.end()
            return
          }
          if (req.method === 'GET' && pathname === '/' && auth.isAuthenticated(req)) {
            res.writeHead(303, { location: './', 'cache-control': 'no-store', 'referrer-policy': 'no-referrer' })
            res.end()
            return
          }
          stats.unauthorized += 1
          res.writeHead(401, { 'content-type': 'text/plain; charset=utf-8', 'cache-control': 'no-store' })
          res.end(AUTH_FAILURE_BODY)
          return
        }
        if (!auth.isAuthenticated(req)) {
          stats.unauthorized += 1
          res.writeHead(401, { 'content-type': 'text/plain; charset=utf-8', 'cache-control': 'no-store' })
          res.end(AUTH_FAILURE_BODY)
          return
        }
        await serveIndex(res, req.method, req)
        return
      }

      // Contract section 1's v2 API credential: `GET /connect?token=&interactions=`
      // → 302 to the mux with a `version:2` cookie carrying this Peer's id.
      if (pathname === '/connect') {
        if (fenceRejects(req, res)) return
        const declarations = url.searchParams.getAll('interactions')
        const interactions = declarations[0] ?? 'none'
        if (declarations.length > 1 || (interactions !== 'answer' && interactions !== 'none')) {
          res.writeHead(400, { 'cache-control': 'no-store', 'content-type': 'text/plain; charset=utf-8' })
          res.end('interactions must be declared once as answer or none\n')
          return
        }
        const tokens = url.searchParams.getAll('token')
        const authority = requestAuthority(req)
        if (req.method !== 'GET' || tokens.length !== 1 || authority === undefined || !auth.matchesToken(tokens[0])) {
          stats.unauthorized += 1
          res.writeHead(401, { 'content-type': 'text/plain; charset=utf-8', 'cache-control': 'no-store' })
          res.end(AUTH_FAILURE_BODY)
          return
        }
        const peerId = `peer-${randomUUID()}`
        peers.set(peerId, { interactions, ownsSocket: false })
        stats.apiPeersMinted = (stats.apiPeersMinted ?? 0) + 1
        log(`[host] /connect peer=${peerId} interactions=${interactions}`)
        res.writeHead(302, {
          location: './api/remote.mux',
          'set-cookie': auth.setCookieHeaders(authority, { version: 2, id: peerId }),
          'cache-control': 'no-store',
          'referrer-policy': 'no-referrer',
        })
        res.end()
        return
      }

      if (pathname.startsWith('/api/')) {
        if (fenceRejects(req, res)) return
        if (req.method !== 'POST') {
          res.writeHead(405, { 'content-type': 'text/plain; charset=utf-8', allow: 'POST' })
          res.end('method not allowed')
          return
        }
        await handleApi(req, res, pathname)
        return
      }

      if (req.method !== 'GET' && req.method !== 'HEAD') {
        res.writeHead(405, { 'content-type': 'text/plain; charset=utf-8', allow: 'GET, HEAD' })
        res.end('method not allowed')
        return
      }

      // Phase C: the local HMR channel, then the local module registry, then the
      // Phase-B plugin cache/upstream for anything the registry does not own.
      if (pathname === '/plugins/events') {
        stats.hmrConnections += 1
        hmr.handle(req, res)
        return
      }
      if (pathname === '/plugins/' && serveCombo(req, res, search)) return

      // Local dist first (official static resource semantics), then the Phase-B
      // plugin cache, then upstream for `/plugins/*` and anything the installed
      // dist does not contain.
      const asset = readDistAsset(pathname)
      if (asset === null) {
        res.writeHead(403, { 'content-type': 'text/plain; charset=utf-8' })
        res.end('forbidden')
        return
      }
      if (asset !== undefined) {
        const contentType = MIME[pathname.slice(pathname.lastIndexOf('.'))] ?? 'application/octet-stream'
        sendText(res, req, req.method, asset, contentType)
        return
      }
      if (pathname.startsWith('/plugins/')) {
        servePlugin(req, res, pathname, search)
        return
      }
      proxyUpstream(req, res, pathname, search)
    })().catch((cause) => {
      log(`[host] internal error: ${cause?.stack ?? cause}`)
      if (!res.headersSent) {
        res.writeHead(500, { 'content-type': 'text/plain; charset=utf-8' })
        res.end('host: internal error\n')
      } else {
        res.destroy()
      }
    })
  })

  // `/api/remote.mux`: one browser WebSocket per upstream mux socket.
  server.on('upgrade', (req, socket, head) => {
    let pathname
    try {
      pathname = new URL(req.url ?? '/', 'http://host').pathname
    } catch {
      socket.destroy()
      return
    }
    if (pathname !== '/api/remote.mux') {
      socket.write('HTTP/1.1 404 Not Found\r\nConnection: close\r\nContent-Length: 0\r\n\r\n')
      socket.destroy()
      return
    }
    const reject = (status, text) => {
      stats.unauthorized += 1
      stats.muxConnectionsRejected += 1
      socket.write(`HTTP/1.1 ${status} ${text}\r\nConnection: close\r\nContent-Length: 0\r\n\r\n`)
      socket.destroy()
    }
    if (!isTrustedRequest(req, { bindHost: host, protocol: 'http:', trustedHosts })) {
      stats.fenceRejections += 1
      reject(403, 'Forbidden')
      return
    }
    const admission = admit(req)
    if (!admission.ok) {
      reject(admission.status, admission.status === 403 ? 'Forbidden' : 'Unauthorized')
      return
    }
    if (admission.peer !== undefined) {
      const record = peers.get(admission.peer)
      if (record === undefined) {
        reject(401, 'Unauthorized')
        return
      }
      if (record.ownsSocket) {
        reject(409, 'Conflict')
        return
      }
      record.ownsSocket = true
    }
    const mux = client.openMux()
    /** @type {{handle?: (text: string) => void, close?: () => void, release?: () => void}} */
    const dispatcher = {}
    const ws = acceptWebSocket(req, socket, {
      onMessage: (text) => dispatcher.handle?.(text),
      onClose: () => dispatcher.close?.(),
      onError: (message) => log(`[host] mux socket error: ${message}`),
    }, { deflate })
    if (ws === null) {
      mux.close()
      dispatcher.release?.()
      return
    }
    if (heartbeatMs > 0) {
      ws.startHeartbeat({
        intervalMs: heartbeatMs,
        onTimeout: () => log(`[host] mux heartbeat timeout (no pong for ${heartbeatMs * 2}ms)`),
      })
    }
    const relay = createMuxRelay({ ws, mux, allowedStreams, localStreams, stats, log, trace })
    dispatcher.handle = relay.handleMessage
    dispatcher.close = () => {
      relay.close()
      if (admission.peer !== undefined) {
        const record = peers.get(admission.peer)
        if (record !== undefined) record.ownsSocket = false
      }
    }
    stats.muxConnections += 1
    log(`[host] mux socket open #${stats.muxConnections} (heartbeat=${heartbeatMs}ms deflate=${deflate ? 'offered' : 'disabled'})`)
    if (head.length > 0) ws.consume(head)
  })

  server.on('clientError', (error, socket) => {
    if (socket.writable) socket.end('HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\n')
    log(`[host] client error: ${error.message}`)
  })

  /**
   * Start listening. The one-shot upstream→disk sync runs in the background
   * (`options.syncOnStart`, default true) so the acceptance line is never held
   * hostage to a slow or dead upstream; unary calls fill their own cache
   * synchronously when they need it.
   * @param {{sync?: boolean}} [startOptions]
   * @returns {Promise<{port: number, host: string, token: string, sync?: Promise<unknown>}>}
   */
  function start(startOptions = {}) {
    return new Promise((resolve, reject) => {
      server.once('error', reject)
      server.listen(port, host, () => {
        server.off('error', reject)
        const address = server.address()
        const actualPort = typeof address === 'object' && address !== null ? address.port : port
        const shouldSync = startOptions.sync ?? options.syncOnStart !== false
        /** @type {Promise<unknown>|undefined} */
        let sync
        if (shouldSync) {
          sync = native.syncAll({ assets: true }).catch((cause) => {
            log(`[host] warn: startup sync failed: ${cause?.message ?? cause}`)
          })
        }
        resolve({ port: actualPort, host, token: auth.token, sync })
      })
    })
  }

  /**
   * Stop the server and every relay.
   * @returns {Promise<void>}
   */
  function stop() {
    return new Promise((resolve) => {
      try {
        server.closeAllConnections?.()
      } catch {
        // older Node
      }
      server.close(() => {
        hmr.close()
        registry.close()
        dist.close()
        resolve()
      })
      // A server with no connections closes on the next turn; make it prompt.
      setTimeout(resolve, 500).unref?.()
    })
  }

  return {
    server,
    auth,
    stats,
    dist,
    client,
    native,
    state,
    localStreams,
    turns,
    registry,
    hmr,
    stateDir,
    upstreamUrl,
    upstreamCookie,
    token: auth.token,
    start,
    stop,
  }
}

/**
 * Build a random-ish default token for logs (when the caller did not choose one).
 * @returns {string}
 */
export function randomToken() {
  return randomBytes(24).toString('base64url')
}

/**
 * Extract cookie names from a Cookie header (for startup logs only).
 * @param {string} header
 * @returns {string[]}
 */
export function cookieNames(header) {
  return header.split(';').map((pair) => pair.slice(0, pair.indexOf('='))).filter((name) => name.length > 0)
}

// Re-exported so `bin/dsh-host.mjs` can keep its imports small.
export { HOST_COOKIE_NAME }
