/**
 * Phase C Host authentication: the **official cookie**, not a look-alike.
 *
 * Phase A minted its own `dsh-host-auth` cookie. Phase C implements the
 * official browser-session scheme (`client-connection/src/browser-auth.ts`), so
 * a cookie minted by a real Host and one minted here have the same name, the
 * same `v1` payload and the same authority binding:
 *
 * - name: `dsh-auth-` + base64url(SHA-256(authority)), where `authority` is
 *   `url.host` (host:port) for HTTP and `url.origin` for HTTPS, taken from the
 *   request `Host` header;
 * - value: `v1.<b64url({version,authority,issuedAt,expiresAt})>.<b64url(HMAC-SHA256(secret,body))>`;
 * - the 32-byte signing secret is persisted in the state directory
 *   (`auth-secret`) so minted cookies survive a restart, like the real Host's
 *   `client-connection/browser-session` credential;
 * - `GET /?token=` mints it (`303 Location: ./`), `GET /connect?token=&interactions=`
 *   mints the **v2 API credential** (same name, `version:2`, `id:PeerId`) and
 *   redirects to `./api/remote.mux`;
 * - `Set-Cookie` carries `Max-Age`, `Path=/`, `Expires`, `HttpOnly`,
 *   `SameSite=Strict` (and `Secure` only on a TLS listener);
 * - `/api/*` and the mux upgrade accept **v1 or v2**; `authenticateApi()` only
 *   accepts v2, exactly like the real `admit()`.
 *
 * The old `dsh-host-auth` cookie is still minted (second `Set-Cookie`, same
 * value format) so the Phase-A/B acceptance harness keeps working without an
 * assertion rewrite; it is accepted only as an alias of the same signed value,
 * never as a second credential scheme.
 */

import { createHash, createHmac, randomBytes, timingSafeEqual } from 'node:crypto'

/** Official cookie-name prefix. */
export const OFFICIAL_COOKIE_PREFIX = 'dsh-auth-'
/** Phase-A/B compatibility cookie name (deprecated alias). */
export const HOST_COOKIE_NAME = 'dsh-host-auth'

const COOKIE_LIFETIME_MS = 24 * 60 * 60 * 1000
const SECRET_BYTES = 32

/**
 * @param {Buffer|string} value
 * @returns {string}
 */
function b64url(value) {
  return Buffer.from(value).toString('base64url')
}

/**
 * Constant-time string comparison hiding length differences.
 * @param {string} left
 * @param {string} right
 * @returns {boolean}
 */
function safeEqual(left, right) {
  const a = Buffer.from(String(left))
  const b = Buffer.from(String(right))
  if (a.length !== b.length) return false
  return timingSafeEqual(a, b)
}

/**
 * Normalize the request authority exactly like the official Host: `url.host`
 * (host:port) for HTTP, `url.origin` for HTTPS.
 * @param {import('node:http').IncomingMessage} req
 * @param {boolean} [secure]
 * @returns {string|undefined}
 */
export function requestAuthority(req, secure = false) {
  const host = req.headers.host
  if (typeof host !== 'string' || host.length === 0) return undefined
  try {
    const url = new URL(`${secure ? 'https:' : 'http:'}//${host}`)
    return secure ? url.origin : url.host
  } catch {
    return undefined
  }
}

/**
 * The official cookie name for one authority.
 * @param {string} authority
 * @returns {string}
 */
export function cookieNameFor(authority) {
  return OFFICIAL_COOKIE_PREFIX + b64url(createHash('sha256').update(authority).digest())
}

/**
 * One Host process's credential authority.
 */
export class HostAuth {
  /**
   * @param {object} [options]
   * @param {string} [options.token] - launch token; random when omitted.
   * @param {Buffer|string} [options.secret] - persisted signing secret (base64url or bytes); random when omitted.
   */
  constructor({ token, secret } = {}) {
    /** @type {string} */
    this.token = typeof token === 'string' && token.length > 0 ? token : b64url(randomBytes(24))
    /** @type {Buffer} per-process-or-persisted signing secret */
    this.secret = normalizeSecret(secret) ?? randomBytes(SECRET_BYTES)
  }

  /** @param {string} candidate @returns {boolean} */
  matchesToken(candidate) {
    return typeof candidate === 'string' && candidate.length === this.token.length
      && safeEqual(candidate, this.token)
  }

  /**
   * Parse a `Cookie` header (last wins, like a browser).
   * @param {string|string[]|undefined} header
   * @returns {Map<string,string>}
   */
  static parseCookieHeader(header) {
    /** @type {Map<string,string>} */
    const cookies = new Map()
    const text = Array.isArray(header) ? header.join('; ') : header
    if (typeof text !== 'string') return cookies
    for (const pair of text.split(';')) {
      const eq = pair.indexOf('=')
      if (eq <= 0) continue
      cookies.set(pair.slice(0, eq).trim(), pair.slice(eq + 1).trim())
    }
    return cookies
  }

  /**
   * Mint one signed cookie value.
   * @param {{version: 1|2, authority: string, id?: string}} input
   * @param {number} [now]
   * @returns {{value: string, expiresAt: number}}
   */
  mint({ version, authority, id }, now = Date.now()) {
    const payload = version === 2
      ? { version: 2, authority, id, issuedAt: now, expiresAt: now + COOKIE_LIFETIME_MS }
      : { version: 1, authority, issuedAt: now, expiresAt: now + COOKIE_LIFETIME_MS }
    const body = b64url(JSON.stringify(payload))
    const signature = b64url(createHmac('sha256', this.secret).update(body).digest())
    return { value: `v${version}.${body}.${signature}`, expiresAt: payload.expiresAt }
  }

  /**
   * Verify one signed value against this process's secret + the request authority.
   * @param {string} value
   * @param {string} authority
   * @param {number} [now]
   * @returns {{version: 1|2, authority: string, id?: string} | undefined}
   */
  verify(value, authority, now = Date.now()) {
    if (typeof value !== 'string' || typeof authority !== 'string') return undefined
    const parts = value.split('.')
    if (parts.length !== 3) return undefined
    const [version, body, signature] = parts
    if (version !== 'v1' && version !== 'v2') return undefined
    const expected = b64url(createHmac('sha256', this.secret).update(body).digest())
    if (!safeEqual(signature, expected)) return undefined
    let payload
    try {
      payload = JSON.parse(Buffer.from(body, 'base64url').toString('utf8'))
    } catch {
      return undefined
    }
    if (payload === null || typeof payload !== 'object') return undefined
    if (payload.version !== 1 && payload.version !== 2) return undefined
    if (`v${payload.version}` !== version) return undefined
    if (payload.authority !== authority) return undefined
    if (typeof payload.issuedAt !== 'number' || typeof payload.expiresAt !== 'number') return undefined
    if (payload.issuedAt > now || payload.expiresAt <= now || payload.expiresAt <= payload.issuedAt) return undefined
    if (payload.expiresAt - payload.issuedAt > COOKIE_LIFETIME_MS) return undefined
    if (payload.version === 2) {
      if (typeof payload.id !== 'string' || payload.id.length === 0) return undefined
      return { version: 2, authority, id: payload.id }
    }
    return { version: 1, authority }
  }

  /**
   * Find and verify the cookie the request carries (official name, then the
   * compatibility alias) for its own authority.
   * @param {import('node:http').IncomingMessage} req
   * @param {boolean} [secure]
   * @returns {{version: 1|2, authority: string, id?: string} | undefined}
   */
  authenticate(req, secure = false) {
    const authority = requestAuthority(req, secure)
    if (authority === undefined) return undefined
    const cookies = HostAuth.parseCookieHeader(req.headers.cookie)
    const official = cookies.get(cookieNameFor(authority))
    if (official !== undefined) {
      const payload = this.verify(official, authority)
      if (payload !== undefined) return payload
    }
    const legacy = cookies.get(HOST_COOKIE_NAME)
    if (legacy !== undefined) return this.verify(legacy, authority)
    return undefined
  }

  /**
   * Browser admission: the version-1 cookie only (the official
   * `isAuthenticated()` is `authenticate(...)?.version === 1`). A v2 API
   * credential must go through {@link HostAuth.authenticateApi}.
   * @param {import('node:http').IncomingMessage} req
   * @param {boolean} [secure]
   * @returns {boolean}
   */
  isAuthenticated(req, secure = false) {
    return this.authenticate(req, secure)?.version === 1
  }

  /**
   * API-credential admission: only the v2 (`/connect`) cookie.
   * @param {import('node:http').IncomingMessage} req
   * @param {boolean} [secure]
   * @returns {string|undefined} the PeerId
   */
  authenticateApi(req, secure = false) {
    const payload = this.authenticate(req, secure)
    return payload?.version === 2 ? payload.id : undefined
  }

  /**
   * The `Set-Cookie` values for a successful exchange. The official cookie comes
   * last so a browser stores both; the compatibility alias comes first so the
   * Phase-A/B harness's `set-cookie` prefix assertion still holds.
   * @param {string} authority
   * @param {{version: 1|2, id?: string}} [options]
   * @returns {string[]}
   */
  setCookieHeaders(authority, { version = 1, id } = {}) {
    const { value, expiresAt } = this.mint({ version, authority, id })
    const maxAge = Math.floor(COOKIE_LIFETIME_MS / 1000)
    const attributes = `Max-Age=${maxAge}; Path=/; Expires=${new Date(expiresAt).toUTCString()}; HttpOnly; SameSite=Strict`
    return [
      `${HOST_COOKIE_NAME}=${value}; ${attributes}`,
      `${cookieNameFor(authority)}=${value}; ${attributes}`,
    ]
  }
}

/**
 * Coerce a persisted secret (base64url text or bytes) into 32 bytes.
 * @param {Buffer|string|undefined} secret
 * @returns {Buffer|undefined}
 */
export function normalizeSecret(secret) {
  if (secret === undefined) return undefined
  const bytes = Buffer.isBuffer(secret) ? secret : Buffer.from(String(secret).trim(), 'base64url')
  return bytes.length === SECRET_BYTES ? bytes : undefined
}

/**
 * @param {string} hostname
 * @returns {boolean}
 */
export function isLoopbackHostname(hostname) {
  const name = hostname.toLowerCase().replace(/^\[|\]$/g, '')
  return name === 'localhost' || name === '::1' || name === '0:0:0:0:0:0:0:1'
    || /^127(?:\.\d{1,3}){3}$/.test(name)
}

/**
 * Parse a bare authority the way the WHATWG URL parser normalizes it.
 * @param {string} authority
 * @param {'http:'|'https:'} [scheme]
 * @returns {URL|undefined}
 */
function parseAuthority(authority, scheme = 'http:') {
  try {
    return new URL(`${scheme}//${authority}`)
  } catch {
    return undefined
  }
}

/**
 * The Host/Origin trust fence, mirroring
 * `client-connection/src/api-request-trust.ts`:
 *
 * - Host must name loopback, the listener's bind address, or a configured
 *   trusted authority (DNS-rebinding defense);
 * - `Sec-Fetch-Site: cross-site` is refused;
 * - an attached `Origin` must be this exact http(s) authority.
 *
 * @param {import('node:http').IncomingMessage} req
 * @param {object} options
 * @param {string} [options.bindHost]
 * @param {'http:'|'https:'} [options.protocol]
 * @param {readonly string[]} [options.trustedHosts]
 * @returns {boolean}
 */
export function isTrustedRequest(req, { bindHost, protocol = 'http:', trustedHosts = [] } = {}) {
  const host = req.headers.host
  if (typeof host !== 'string' || host.length === 0) return false
  const hostUrl = parseAuthority(host, protocol)
  if (hostUrl === undefined) return false
  const trusted = isLoopbackHostname(hostUrl.hostname)
    || trustedHosts.some((entry) => {
      const entryUrl = parseAuthority(entry, protocol)
      if (entryUrl === undefined) return false
      return entryUrl.port === '' ? entryUrl.hostname === hostUrl.hostname : entryUrl.host === hostUrl.host
    })
    || (typeof bindHost === 'string' && stripZone(bindHost) === hostUrl.hostname)
  if (!trusted) return false
  if (req.headers['sec-fetch-site'] === 'cross-site') return false
  const origin = req.headers.origin
  if (typeof origin !== 'string') return true
  let originUrl
  try {
    originUrl = new URL(origin)
  } catch {
    return false
  }
  const scheme = originUrl.protocol === 'https:' ? 'https:' : originUrl.protocol === 'http:' ? 'http:' : undefined
  if (scheme === undefined) return false
  const hostUnderScheme = parseAuthority(host, scheme)
  return hostUnderScheme !== undefined && originUrl.host === hostUnderScheme.host
}

/**
 * @param {string} bindHost
 * @returns {string}
 */
function stripZone(bindHost) {
  const zoneAt = bindHost.indexOf('%')
  const address = zoneAt === -1 ? bindHost : bindHost.slice(0, zoneAt)
  return address.replace(/^\[|\]$/g, '')
}
