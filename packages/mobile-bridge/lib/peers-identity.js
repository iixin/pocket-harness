/**
 * Peers identity listener for the desktop side.
 *
 * The phone's Rust Host scans `10.144.0.0/24:17873` and reads a token-free
 * `GET /api/device` from every host that answers. This server is that endpoint:
 * a read-only identity (`id`, `name`, `port`, `version`, `capabilities`) plus
 * the real `paired` flag.
 *
 * It also owns the **desktop pairing claim** (`POST /api/pair/claim`): the phone
 * sends the 6-digit code shown at `http://127.0.0.1:<gateway>/pair` and receives
 * a long-lived device token. The code/token pair lives in `pairing.js`; this
 * file only parses the HTTP request and never logs either secret.
 *
 * The advertised `id` is a random UUID persisted in `<dataDir>/identity.json`
 * (see `device-identity.js`), **never** derived from the display name: two
 * machines with the same name must stay two devices on the phone, and renaming
 * one must not lose its pairing.
 *
 * Everything else is forwarded to the gateway's loopback listener on the same
 * machine, so the phone can also load the desktop's official shell through the
 * gateway's authenticated desktop-UI proxy. Forwarded requests are marked with
 * `x-mobile-gateway-hop`, which makes the gateway refuse its desktop-only
 * `/pair` page for mesh traffic even though the TCP peer is 127.0.0.1.
 *
 * The listener intentionally binds `0.0.0.0` by default because the point of the
 * endpoint is mesh reachability. It exposes only the identity and the claim
 * without auth; all other paths stay behind the gateway's bearer/cookie auth.
 */

import { createServer, request as httpRequest } from 'node:http'
import { connect } from 'node:net'

import { legacyPeersIdentityId, sharedDeviceIdentity } from './device-identity.js'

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

function endToEndHeaders(source) {
  const out = {}
  for (const [name, value] of Object.entries(source ?? {})) {
    if (value === undefined) continue
    if (HOP_BY_HOP.has(name.toLowerCase())) continue
    out[name] = value
  }
  return out
}

/**
 * The **old** name-derived id (`desktop-<hostname>-<hash>`).
 *
 * Exported only so persisted rows written before the persistent UUID can be
 * recognised and migrated (`device-identity.js`); never use it as an id.
 */
export const peersIdentityId = legacyPeersIdentityId

/**
 * @param {object} options
 * @param {string} [options.dataDir] data directory holding `identity.json`
 *   (default: no persistence — a per-process id)
 * @param {string} [options.name] advertised display name (default: hostname)
 * @param {string} [options.id] explicit id override (config `identityId`)
 * @param {number} [options.port] identity/mesh port (default 17873)
 * @param {string} [options.host] bind address (default 0.0.0.0)
 * @param {string} [options.forwardHost] gateway loopback host (default 127.0.0.1)
 * @param {number} [options.forwardPort] gateway loopback port (default 17872)
 * @param {string} [options.version] advertised version
 * @param {string[]} [options.capabilities] advertised capabilities
 * @param {object} [options.pairing] PairingStore (see pairing.js); enables claim
 * @param {object} [options.logger]
 */
export function createPeersIdentityServer(options = {}) {
  const logger = options.logger ?? console
  // The id is a random UUID persisted at `<dataDir>/identity.json`; `name` is
  // display only, so two machines (or two data dirs) can share a name and still
  // be two devices. See device-identity.js for why this is not name-derived.
  const deviceIdentity = sharedDeviceIdentity({
    dataDir: options.dataDir,
    name: options.name,
    id: options.id,
    logger,
  })
  const name = deviceIdentity.name
  const id = deviceIdentity.id
  const pairing = options.pairing
  const host = options.host || '0.0.0.0'
  const requestedPort = Number.isInteger(options.port) ? options.port : 17873
  const forwardHost = options.forwardHost || '127.0.0.1'
  const forwardPort = Number.isInteger(options.forwardPort) ? options.forwardPort : 17872
  const version = options.version || '0.1.0'
  const capabilities = Array.isArray(options.capabilities) && options.capabilities.length > 0
    ? options.capabilities
    : ['identity', 'desktop-ui', 'sessions', 'voice']
  let server = null
  let actualPort = requestedPort

  function identity() {
    return {
      id,
      name,
      port: actualPort,
      version,
      capabilities,
      paired: pairing ? pairing.isPaired() : false,
    }
  }

  /** Read a small JSON request body; errors carry an HTTP status. */
  function readJson(req, limit = 8 * 1024) {
    return new Promise((resolvePromise, reject) => {
      let size = 0
      const chunks = []
      req.on('data', (chunk) => {
        size += chunk.length
        if (size > limit) {
          reject(Object.assign(new Error('request body too large'), { status: 413 }))
          req.destroy()
          return
        }
        chunks.push(chunk)
      })
      req.on('end', () => {
        if (size === 0) return resolvePromise({})
        try {
          resolvePromise(JSON.parse(Buffer.concat(chunks).toString('utf8')))
        } catch {
          reject(Object.assign(new Error('invalid JSON body'), { status: 400, code: 'bad-json' }))
        }
      })
      req.on('error', reject)
    })
  }

  function sendJson(res, status, payload) {
    const body = JSON.stringify(payload)
    res.writeHead(status, {
      'content-type': 'application/json; charset=utf-8',
      'content-length': Buffer.byteLength(body),
      'cache-control': 'no-store',
    })
    res.end(body)
  }

  /** `POST /api/pair/claim {code} -> {token}` (the one authenticated-by-code path). */
  async function handleClaim(req, res) {
    if (!pairing) {
      sendJson(res, 501, { ok: false, error: { code: 'pairing-unavailable', message: 'pairing is not configured' } })
      return
    }
    let body
    try {
      body = await readJson(req)
    } catch (error) {
      sendJson(res, error.status ?? 400, {
        ok: false,
        error: { code: error.code ?? 'bad-request', message: String(error.message ?? error) },
      })
      return
    }
    const device = body && typeof body.device === 'object' && body.device !== null ? body.device : {}
    const result = pairing.claim({
      code: body?.code,
      deviceId: typeof body?.deviceId === 'string' ? body.deviceId : device.id,
      deviceName: typeof body?.deviceName === 'string' ? body.deviceName : device.name,
      // Recorded so the desktop 「设备」 panel can match its discovery row (same
      // EasyTier address in `baseUrl`) to this gateway pairing row. Display
      // metadata only; never a credential.
      peerAddress: req.socket?.remoteAddress,
    })
    const peer = req.socket?.remoteAddress ?? 'unknown'
    if (!result.ok) {
      logger.warn?.(`[peers-identity] pair claim from ${peer} rejected: ${result.code}`)
      sendJson(res, result.status, {
        ok: false,
        error: { code: result.code, message: result.message },
      })
      return
    }
    logger.info?.(`[peers-identity] pair claim from ${peer} accepted for "${result.name}"`)
    sendJson(res, 200, {
      ok: true,
      token: result.token,
      deviceId: result.deviceId,
      name: result.name,
      codeExpiresAt: result.codeExpiresAt,
    })
  }

  /** Forward one HTTP exchange to the local gateway. */
  function forward(req, res) {
    const upstream = httpRequest({
      hostname: forwardHost,
      port: forwardPort,
      method: req.method,
      path: req.url ?? '/',
      headers: { ...req.headers, 'x-mobile-gateway-hop': 'peers' },
    }, (upstreamResponse) => {
      res.writeHead(upstreamResponse.statusCode ?? 502, endToEndHeaders(upstreamResponse.headers))
      upstreamResponse.pipe(res)
    })
    upstream.on('error', (error) => {
      logger.warn?.(`[peers-identity] forward error: ${error?.message ?? error}`)
      if (!res.headersSent) {
        res.writeHead(502, { 'content-type': 'application/json; charset=utf-8' })
      }
      res.end(JSON.stringify({ ok: false, error: 'peers-forward-unavailable' }))
    })
    if (req.method === 'GET' || req.method === 'HEAD') upstream.end()
    else req.pipe(upstream)
  }

  /** Pipe a WebSocket upgrade straight through to the gateway. */
  function forwardUpgrade(req, socket, head) {
    const upstream = connect(forwardPort, forwardHost, () => {
      const headers = endToEndHeaders(req.headers)
      headers.connection = 'Upgrade'
      headers.upgrade = req.headers.upgrade ?? 'websocket'
      let raw = `${req.method} ${req.url} HTTP/1.1\r\n`
      for (const [headerName, value] of Object.entries(headers)) {
        for (const item of Array.isArray(value) ? value : [value]) raw += `${headerName}: ${item}\r\n`
      }
      raw += '\r\n'
      upstream.write(raw)
      if (head?.length) upstream.write(head)
      upstream.pipe(socket)
      socket.pipe(upstream)
    })
    upstream.on('error', () => socket.destroy())
    socket.on('error', () => upstream.destroy())
  }

  function handler(req, res) {
    const path = new URL(req.url ?? '/', 'http://placeholder').pathname
    if (path === '/api/pair/claim') {
      if (req.method !== 'POST') {
        res.writeHead(405, { 'content-type': 'application/json; charset=utf-8', allow: 'POST' })
        res.end(JSON.stringify({ ok: false, error: { code: 'method-not-allowed', message: 'use POST' } }))
        return
      }
      void handleClaim(req, res).catch((error) => {
        logger.warn?.(`[peers-identity] claim handler failed: ${error?.message ?? error}`)
        if (!res.headersSent) {
          res.writeHead(500, { 'content-type': 'application/json; charset=utf-8' })
        }
        res.end(JSON.stringify({ ok: false, error: { code: 'internal', message: 'pair claim failed' } }))
      })
      return
    }
    if (path === '/api/device') {
      if (req.method !== 'GET' && req.method !== 'HEAD') {
        res.writeHead(405, { 'content-type': 'application/json; charset=utf-8', allow: 'GET, HEAD' })
        res.end(JSON.stringify({ ok: false, error: 'method-not-allowed' }))
        return
      }
      const body = JSON.stringify(identity())
      res.writeHead(200, {
        'content-type': 'application/json; charset=utf-8',
        'content-length': Buffer.byteLength(body),
        'cache-control': 'no-store',
      })
      res.end(req.method === 'HEAD' ? undefined : body)
      return
    }
    forward(req, res)
  }

  function start() {
    return new Promise((resolve, reject) => {
      server = createServer(handler)
      server.on('upgrade', forwardUpgrade)
      server.once('error', reject)
      server.listen(requestedPort, host, () => {
        const address = server.address()
        actualPort = address && typeof address === 'object' ? address.port : requestedPort
        server.removeListener('error', reject)
        logger.info?.(`[peers-identity] identity on ${host}:${actualPort} -> gateway ${forwardHost}:${forwardPort} (id=${id})`)
        resolve({ id, name, port: actualPort, url: `http://${host}:${actualPort}/api/device` })
      })
    })
  }

  async function stop() {
    const current = server
    server = null
    if (!current) return
    await new Promise((resolve) => current.close(resolve))
  }

  return { start, stop, identity }
}

export default { createPeersIdentityServer, peersIdentityId }
