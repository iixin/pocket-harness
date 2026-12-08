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

/**
 * @param {object} options
 * @param {() => Promise<{origin: string, token: string} | null>} options.resolveUpstream
 * @param {{info?: Function, warn?: Function, error?: Function}} [options.logger]
 */
export function createDesktopUiProxy({ resolveUpstream, logger = console }) {
  let cached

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

  /** Forget the cached origin (the desktop listener changed after a restart). */
  function invalidate() {
    cached = undefined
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
   * A GET/HEAD carries no body, so the incoming request can be skipped and the
   * same exchange retried; other methods stream the body exactly once.
   */
  function send(target, req, path, stripShellCookie) {
    return new Promise((resolve, reject) => {
      const headers = endToEndHeaders(req.headers)
      if (stripShellCookie) headers.cookie = withoutShellCookies(headers.cookie)
      const upstreamRequest = httpRequest({
        hostname: target.hostname,
        port: target.port,
        method: req.method,
        path,
        headers,
      }, resolve)
      upstreamRequest.on('error', reject)
      if (req.method === 'GET' || req.method === 'HEAD') upstreamRequest.end()
      else req.pipe(upstreamRequest)
    })
  }

  /**
   * Proxy one HTTP exchange.
   * @returns {Promise<true>} always true: the exchange is owned here
   */
  async function handleHttp(req, res) {
    const target = await upstream()
    if (!target) {
      res.writeHead(503, { 'content-type': 'application/json; charset=utf-8' })
      res.end(JSON.stringify({
        ok: false,
        error: { code: 'desktop-ui-unavailable', message: 'the DSH web shell is not reachable' },
      }))
      return true
    }

    const documentRequest = (req.method === 'GET' || req.method === 'HEAD')
      && new URL(req.url ?? '/', 'http://placeholder').pathname === '/'
    const hadShellCookie = (req.headers.cookie ?? '').includes('dsh')
    const firstPath = withLaunchToken(req.url ?? '/', req.headers, target.token, false)

    try {
      let upstreamResponse = await send(target, req, firstPath, false)
      // A stale cookie (the shell signs hostname+port, and the phone's tunnel
      // port changes on reconnect) is rejected. Trade the launch token once
      // without the stale cookie instead of dead-ending the UI.
      if (documentRequest && hadShellCookie && firstPath === (req.url ?? '/')
        && (upstreamResponse.statusCode === 401 || upstreamResponse.statusCode === 403)) {
        upstreamResponse.resume()
        const retryPath = withLaunchToken(req.url ?? '/', {}, target.token, true)
        upstreamResponse = await send(target, req, retryPath, true)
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

  return { handleHttp, handleUpgrade, invalidate, upstream }
}
