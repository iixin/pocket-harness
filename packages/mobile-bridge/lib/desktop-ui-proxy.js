/**
 * Reverse proxy that puts the official DSH web shell behind this gateway.
 *
 * Why: the desktop UI is built from the official client plugins, so serving the
 * real shell (instead of a look-alike) is what makes new official features show
 * up on the phone without work — one origin, one tunnel, official cookie.
 *
 * Verified against a live DSH instance:
 *   - the proxied page renders byte-identically to loading the shell directly
 *   - `/api/remote.mux` completes the WebSocket upgrade (101) with a real cookie
 *
 * Trust boundary: the official server checks Host/Origin itself, so this proxy
 * forwards `host` untouched (the page's Origin must equal the Host it receives).
 * The launch token is injected on the first document request because the phone
 * never sees the tokenized URL.
 *
 * Device credentials: a paired phone presents **this gateway's** bearer token,
 * but the official shell only accepts its own `dsh-auth-*` cookie and answers
 * `401 unauthorized` to anything else. For a paired device's `/api/*` request
 * the proxy therefore drops the forwarded `authorization` header and injects an
 * operator cookie that the gateway itself minted:
 *
 *   GET <upstream>/connect?token=<launchToken>  ->  302 + v2 API cookie
 *
 * The cookie is bound to the request **authority** (`host:port`) by the shell
 * (`browser-auth.ts:79-88,116-118`), and this proxy forwards the phone's Host
 * untouched, so the exchange is performed once per authority and cached. A
 * still-failing 401/403 evicts and re-mints the cookie exactly once (the buffered
 * body is replayed for POSTs); a second failure becomes a readable
 * `desktop-shell-unauthorized` error instead of the shell's bare text.
 */

import { request as httpRequest } from 'node:http'
import { connect } from 'node:net'

const HOP_BY_HOP = new Set([
  'connection',
  'keep-alive',
  'proxy-authenticate',
  'proxy-authorization',
  'te',
  'trailer',
  'transfer-encoding',
  'upgrade',
])

/** Prefix the shell uses for both browser and API cookies (`browser-auth.ts:18`). */
const SHELL_COOKIE_PREFIX = 'dsh-auth-'
/** Cap on a buffered operator-API body (the stale-cookie retry replays it). */
const MAX_OPERATOR_BODY_BYTES = 16 * 1024 * 1024
/** Deadline for the launch-token -> operator-cookie exchange. */
const MINT_TIMEOUT_MS = 5000
/**
 * How many authority-keyed operator cookies to retain. A phone's forwarded
 * authority can change on reconnect, so this is a small LRU-ish bound: an
 * evicted cookie is simply re-minted by the next request for that authority.
 */
const MAX_OPERATOR_COOKIES = 64

/** Copy headers minus the hop-by-hop ones. */
function endToEndHeaders(source) {
  const out = {}
  for (const [name, value] of Object.entries(source)) {
    if (value === undefined) continue
    if (HOP_BY_HOP.has(name.toLowerCase())) continue
    out[name] = value
  }
  return out
}

/** Pick the shell's own cookie pairs (`name=value`) out of a `Set-Cookie` header. */
function shellCookiePairs(setCookie) {
  const raw = Array.isArray(setCookie) ? setCookie : setCookie === undefined ? [] : [setCookie]
  const pairs = []
  for (const value of raw) {
    if (typeof value !== 'string') continue
    const pair = value.split(';', 1)[0].trim()
    const at = pair.indexOf('=')
    if (at <= 0) continue
    const name = pair.slice(0, at).trim()
    if (!name.startsWith(SHELL_COOKIE_PREFIX)) continue
    pairs.push(`${name}=${pair.slice(at + 1).trim()}`)
  }
  return pairs
}

/**
 * Replace every forwarded shell cookie with the operator cookie, keeping
 * unrelated cookies (e.g. the gateway's own session cookie).
 *
 * Dropping the stale/foreign `dsh-auth-*` values also avoids sending two values
 * under one name: the shell reads the first match, so keeping the phone's old
 * cookie could shadow the fresh one.
 */
function withOperatorCookie(cookieHeader, operatorCookie) {
  const kept = (typeof cookieHeader === 'string' ? cookieHeader : '')
    .split(';')
    .map((part) => part.trim())
    .filter((part) => part.length > 0 && !part.startsWith(SHELL_COOKIE_PREFIX))
  return [...kept, operatorCookie].join('; ')
}

/** `true` for the two answers that mean "credential rejected". */
function isAuthFailure(status) {
  return status === 401 || status === 403
}

/**
 * @param {object} options
 * @param {() => Promise<{origin: string, token: string} | null>} options.resolveUpstream
 * @param {{info?: Function, warn?: Function, error?: Function}} [options.logger]
 */
export function createDesktopUiProxy({ resolveUpstream, logger = console }) {
  let cached
  /** authority -> operator cookie value (`dsh-auth-*=<v2 payload>`). */
  const operatorCookies = new Map()

  /** Resolve the official shell's origin + launch token, cached until it fails. */
  async function upstream() {
    if (cached) return cached
    let resolved
    try {
      resolved = await resolveUpstream()
    } catch (error) {
      // A resolution failure must degrade to the 503 envelope, never to a 500
      // from the caller's request handler.
      logger.warn?.(`[mobile-gateway] desktop-ui upstream resolution failed: ${error?.message ?? error}`)
      return null
    }
    if (!resolved || !resolved.origin) return null
    const parsed = new URL(resolved.origin)
    cached = {
      origin: resolved.origin,
      hostname: parsed.hostname,
      port: Number(parsed.port),
      token: resolved.token ?? '',
    }
    return cached
  }

  /** Forget the cached origin and every authority-bound operator cookie. */
  function invalidate() {
    cached = undefined
    operatorCookies.clear()
  }

  /**
   * Exchange the launch token for an operator cookie that the shell accepts on
   * `/api/*`.
   *
   * `/connect?token=` (`browser-auth.ts:307-348`) answers 302 with a version-2
   * API cookie and publishes one API Peer. The request carries the **phone's**
   * Host because the cookie name and payload are bound to that authority — the
   * shell's own loopback origin would mint a cookie it then rejects on the
   * forwarded request.
   *
   * @param {{hostname: string, port: number, token: string}} target
   * @param {string} authority value the shell will see in the `host` header
   * @param {boolean} force skip the cache (the stale-cookie retry)
   * @returns {Promise<string|null>} `name=value`, never a credential in a log
   */
  function mintOperatorCookie(target, authority, force) {
    if (!authority) return Promise.resolve(null)
    if (!force) {
      const existing = operatorCookies.get(authority)
      if (existing !== undefined) return Promise.resolve(existing)
    }
    return new Promise((resolve) => {
      let settled = false
      const finish = (value) => {
        if (settled) return
        settled = true
        resolve(value)
      }
      let request
      try {
        request = httpRequest({
          hostname: target.hostname,
          port: target.port,
          method: 'GET',
          path: `/connect?token=${encodeURIComponent(target.token)}`,
          headers: { host: authority, accept: '*/*', connection: 'close' },
        }, (response) => {
          const status = response.statusCode ?? 0
          const pairs = shellCookiePairs(response.headers['set-cookie'])
          response.resume()
          if (status !== 302 && status !== 303 && status !== 200) {
            logger.warn?.(`[mobile-gateway] operator cookie exchange rejected with HTTP ${status}`)
            finish(null)
            return
          }
          if (pairs.length === 0) {
            logger.warn?.(`[mobile-gateway] operator cookie exchange answered ${status} without a shell cookie`)
            finish(null)
            return
          }
          const cookie = pairs.join('; ')
          operatorCookies.set(authority, cookie)
          // Bounded: iteration order is insertion order, so the first key is
          // the oldest authority this process has seen.
          while (operatorCookies.size > MAX_OPERATOR_COOKIES) {
            const oldest = operatorCookies.keys().next().value
            if (oldest === undefined) break
            operatorCookies.delete(oldest)
          }
          logger.info?.('[mobile-gateway] operator credential acquired for the paired-device proxy')
          finish(cookie)
        })
      } catch (error) {
        logger.warn?.(`[mobile-gateway] operator cookie exchange failed: ${error?.message ?? error}`)
        finish(null)
        return
      }
      request.setTimeout(MINT_TIMEOUT_MS, () => request.destroy(new Error('operator cookie exchange timed out')))
      request.on('error', (error) => {
        logger.warn?.(`[mobile-gateway] operator cookie exchange failed: ${error?.message ?? error}`)
        finish(null)
      })
      request.end()
    })
  }

  /**
   * Read a request body so a rejected POST can be retried once.
   * Buffering is scoped to paired-device API calls; everything else streams.
   */
  function readBody(req) {
    return new Promise((resolve, reject) => {
      const chunks = []
      let size = 0
      let failed = false
      req.on('data', (chunk) => {
        if (failed) return
        size += chunk.length
        if (size > MAX_OPERATOR_BODY_BYTES) {
          // Keep draining without buffering so the 413 can still be written;
          // destroying the request here would reset the connection first.
          failed = true
          chunks.length = 0
          reject(Object.assign(new Error('request body too large'), { code: 'request-too-large' }))
          return
        }
        chunks.push(chunk)
      })
      req.on('end', () => {
        if (!failed) resolve(Buffer.concat(chunks))
      })
      req.on('aborted', () => {
        if (!failed) reject(new Error('client aborted the request'))
      })
      req.on('error', (error) => {
        if (!failed) reject(error)
      })
    })
  }

  /**
   * Add the launch token to a document request.
   *
   * `force` skips the cookie check. Only used on the retry after the shell
   * rejected a stale cookie: the shell answers 303 and drops the token itself
   * (`browser-auth.ts:267-289`), so injecting unconditionally on every load
   * would 303 forever.
   */
  function withLaunchToken(requestUrl, headers, token, force) {
    if (!token) return requestUrl
    if (!force && (headers.cookie ?? '').includes('dsh')) return requestUrl
    const url = new URL(requestUrl ?? '/', 'http://placeholder')
    if (url.pathname !== '/') return requestUrl
    url.searchParams.set('token', token)
    return `${url.pathname}${url.search}`
  }

  /** Drop `dsh-*` cookies from a Cookie header (the stale-cookie retry). */
  function withoutShellCookies(cookieHeader) {
    if (typeof cookieHeader !== 'string' || cookieHeader.length === 0) return cookieHeader
    const kept = cookieHeader
      .split(';')
      .map((part) => part.trim())
      .filter((part) => part.length > 0 && !part.startsWith('dsh'))
    return kept.join('; ')
  }

  /**
   * Send one upstream request and resolve with its response.
   *
   * A GET/HEAD carries no body, so the incoming request can be skipped and the
   * same exchange retried. When a body was buffered (operator-API mode) the
   * buffer is replayed; otherwise the body streams exactly once.
   */
  function send(target, req, path, { stripShellCookie = false, operatorCookie = null, body } = {}) {
    return new Promise((resolve, reject) => {
      const headers = endToEndHeaders(req.headers)
      if (operatorCookie) {
        // The shell ignores a device Bearer and answers 401; replacing it with
        // its own cookie is the whole point of the operator swap.
        delete headers.authorization
        headers.cookie = withOperatorCookie(headers.cookie, operatorCookie)
      }
      if (stripShellCookie) headers.cookie = withoutShellCookies(headers.cookie)
      let payload = body
      if (payload === undefined && (req.method === 'GET' || req.method === 'HEAD')) payload = Buffer.alloc(0)
      const upstreamRequest = httpRequest({
        hostname: target.hostname,
        port: target.port,
        method: req.method,
        path,
        headers,
      }, resolve)
      upstreamRequest.on('error', reject)
      if (payload !== undefined) upstreamRequest.end(payload)
      else req.pipe(upstreamRequest)
    })
  }

  /** Readable failure: the gateway reached the shell but its credential failed. */
  function shellUnauthorized(res, detail) {
    if (res.writableEnded) return true
    const body = Buffer.from(JSON.stringify({
      ok: false,
      error: {
        code: 'desktop-shell-unauthorized',
        message: 'the DSH web shell rejected the gateway operator credential'
          + (detail ? ` (${detail})` : '')
          + '; reload the desktop UI, or check GET /api/diagnostics on the gateway',
      },
    }))
    res.writeHead(502, {
      'content-type': 'application/json; charset=utf-8',
      'content-length': String(body.length),
      'cache-control': 'no-store',
    })
    res.end(body)
    return true
  }

  /**
   * Proxy one HTTP exchange.
   * @param {import('node:http').IncomingMessage} req
   * @param {import('node:http').ServerResponse} res
   * @param {{pairedDevice?: boolean, authority?: string}} [options]
   *   `pairedDevice` is set by the gateway when the presented credential is a
   *   device token minted by pairing (not the operator's own token).
   * @returns {Promise<true>} always true: the exchange is owned here
   */
  async function handleHttp(req, res, options = {}) {
    const target = await upstream()
    if (!target) {
      res.writeHead(503, { 'content-type': 'application/json; charset=utf-8' })
      res.end(JSON.stringify({
        ok: false,
        error: { code: 'desktop-ui-unavailable', message: 'the DSH web shell is not reachable' },
      }))
      return true
    }

    const pathname = new URL(req.url ?? '/', 'http://placeholder').pathname
    const documentRequest = (req.method === 'GET' || req.method === 'HEAD') && pathname === '/'
    const authority = typeof options.authority === 'string' && options.authority
      ? options.authority
      : typeof req.headers.host === 'string' ? req.headers.host : ''
    // A paired device's API call needs the credential swap; the operator's own
    // browser already carries the shell cookie and must pass through untouched.
    const needsOperator = options.pairedDevice === true && pathname.startsWith('/api/')

    let body
    if (needsOperator && req.method !== 'GET' && req.method !== 'HEAD') {
      try {
        body = await readBody(req)
      } catch (error) {
        const message = String(error?.message ?? error)
        const payload = Buffer.from(JSON.stringify({
          ok: false,
          error: { code: 'request-too-large', message: `the paired-device proxy could not buffer this request: ${message}` },
        }))
        if (!res.headersSent) {
          res.writeHead(413, {
            'content-type': 'application/json; charset=utf-8',
            'content-length': String(payload.length),
            'cache-control': 'no-store',
          })
        }
        res.end(payload)
        return true
      }
    }

    const hadShellCookie = (req.headers.cookie ?? '').includes(SHELL_COOKIE_PREFIX)
    const firstPath = withLaunchToken(req.url ?? '/', req.headers, target.token, false)

    try {
      let operatorCookie = null
      if (needsOperator) {
        operatorCookie = await mintOperatorCookie(target, authority, false)
        if (!operatorCookie) return shellUnauthorized(res, 'the launch token could not be exchanged')
      }

      let upstreamResponse = await send(target, req, firstPath, {
        stripShellCookie: false,
        operatorCookie,
        body,
      })

      // The cached operator cookie went stale (shell restarted with a rotated
      // signing secret). Re-mint exactly once and replay the same request.
      if (needsOperator && isAuthFailure(upstreamResponse.statusCode)) {
        upstreamResponse.resume()
        operatorCookies.delete(authority)
        operatorCookie = await mintOperatorCookie(target, authority, true)
        if (!operatorCookie) return shellUnauthorized(res, 'the refreshed operator cookie was rejected')
        upstreamResponse = await send(target, req, firstPath, { operatorCookie, body })
      }

      // A stale document cookie (the shell signs hostname+port, and the phone's
      // tunnel port changes on reconnect) is rejected. Trade the launch token
      // once without the stale cookie instead of dead-ending the UI.
      if (!needsOperator && documentRequest && hadShellCookie && firstPath === (req.url ?? '/')
        && isAuthFailure(upstreamResponse.statusCode)) {
        upstreamResponse.resume()
        const retryPath = withLaunchToken(req.url ?? '/', {}, target.token, true)
        upstreamResponse = await send(target, req, retryPath, { stripShellCookie: true })
      }

      if (needsOperator && isAuthFailure(upstreamResponse.statusCode)) {
        upstreamResponse.resume()
        return shellUnauthorized(res, `the shell answered HTTP ${upstreamResponse.statusCode}`)
      }

      res.writeHead(upstreamResponse.statusCode ?? 502, endToEndHeaders(upstreamResponse.headers))
      upstreamResponse.pipe(res)
    } catch (error) {
      invalidate()
      logger.warn?.(`[mobile-gateway] desktop-ui proxy error: ${error?.message ?? error}`)
      if (!res.headersSent) {
        res.writeHead(502, { 'content-type': 'text/plain; charset=utf-8' })
      }
      res.end('desktop ui proxy error')
    }
    return true
  }

  /** Pipe a WebSocket upgrade straight through to the official server. */
  async function handleUpgrade(req, socket, head) {
    const target = await upstream()
    if (!target) {
      socket.destroy()
      return true
    }
    const targetSocket = connect(target.port, target.hostname, () => {
      const headers = endToEndHeaders(req.headers)
      headers.connection = 'Upgrade'
      headers.upgrade = req.headers.upgrade ?? 'websocket'
      let raw = `${req.method} ${req.url} HTTP/1.1\r\n`
      for (const [name, value] of Object.entries(headers)) {
        for (const item of Array.isArray(value) ? value : [value]) raw += `${name}: ${item}\r\n`
      }
      raw += '\r\n'
      targetSocket.write(raw)
      if (head?.length) targetSocket.write(head)
      targetSocket.pipe(socket)
      socket.pipe(targetSocket)
    })
    targetSocket.on('error', (error) => {
      invalidate()
      logger.warn?.(`[mobile-gateway] desktop-ui upgrade error: ${error?.message ?? error}`)
      socket.destroy()
    })
    socket.on('error', () => targetSocket.destroy())
    return true
  }

  return { handleHttp, handleUpgrade, invalidate, upstream, mintOperatorCookie }
}
