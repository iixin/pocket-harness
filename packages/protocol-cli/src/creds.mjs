/**
 * The *portable* half of credential handling: Set-Cookie parsing, base-URL
 * normalization, Cookie-header composition and cookie description.
 *
 * This file imports nothing (no `node:*`), so `src/client.mjs`,
 * `src/commands.mjs` and `src/format.mjs` stay runtime-neutral: a non-Node front
 * end can reuse them and supply its own credential store. The filesystem jar
 * lives in `src/creds-store.mjs`, which is Node-only on purpose.
 *
 * The cookie shapes here are the ones `GET /?token=` mints (contract section 1):
 * one or more `dsh-auth-*` cookies. Values are printed nowhere; only names are.
 */

/** Base URL used when neither `--url`, `DSH_URL`, nor a saved jar names one. */
export const DEFAULT_BASE_URL = 'http://127.0.0.1:14856'

/** Cookie-name prefix minted by the Host (`browser-auth.ts:18,116-118`). */
export const AUTH_COOKIE_PREFIX = 'dsh-auth-'

/**
 * Normalize a user-supplied base URL to an origin (`scheme://host[:port]`).
 * A path, query, or fragment is dropped: the API always hangs off the origin.
 * @param {string} input - e.g. `http://127.0.0.1:14856/`.
 * @returns {{ baseUrl: string, authority: string, protocol: string }}
 */
export function normalizeBaseUrl(input) {
  let url
  try {
    url = new URL(String(input))
  } catch (cause) {
    throw new TypeError(`invalid base URL ${JSON.stringify(String(input))}: ${cause?.message ?? cause}`)
  }
  if (url.protocol !== 'http:' && url.protocol !== 'https:') {
    throw new TypeError(`unsupported base URL scheme ${JSON.stringify(url.protocol)}; use http: or https:`)
  }
  return { baseUrl: url.origin, authority: url.host, protocol: url.protocol }
}

/**
 * Parse every Set-Cookie header into a jar entry.
 *
 * `Max-Age` wins over `Expires` (RFC 6265). A cookie with neither is valid for
 * this process only; we bound it to 24 hours so it cannot outlive a restart
 * silently. Attributes are retained for diagnostics but never printed.
 *
 * @param {readonly string[]} setCookieHeaders - raw header values.
 * @param {number} [now] - injection point for tests.
 * @returns {Array<{name: string, value: string, expiresAt: number, attributes: Record<string,string|true>}>}
 */
export function parseSetCookies(setCookieHeaders, now = Date.now()) {
  const cookies = []
  for (const header of setCookieHeaders ?? []) {
    if (typeof header !== 'string') continue
    const segments = header.split(';')
    const pair = segments.shift() ?? ''
    const eq = pair.indexOf('=')
    if (eq <= 0) continue
    const name = pair.slice(0, eq).trim()
    const value = pair.slice(eq + 1).trim()
    if (name.length === 0) continue
    const attributes = {}
    for (const segment of segments) {
      const trimmed = segment.trim()
      if (trimmed.length === 0) continue
      const at = trimmed.indexOf('=')
      if (at === -1) attributes[trimmed.toLowerCase()] = true
      else attributes[trimmed.slice(0, at).trim().toLowerCase()] = trimmed.slice(at + 1).trim()
    }
    let expiresAt = now + 24 * 60 * 60 * 1000
    const maxAge = attributes['max-age']
    if (typeof maxAge === 'string' && /^-?\d+$/.test(maxAge)) {
      expiresAt = now + Number(maxAge) * 1000
    } else if (typeof attributes.expires === 'string') {
      const parsed = Date.parse(attributes.expires)
      if (Number.isFinite(parsed)) expiresAt = parsed
    }
    cookies.push({ name, value, expiresAt, attributes })
  }
  return cookies
}

/**
 * Compose a Cookie request header from the live entries of a jar.
 * @param {ReturnType<typeof import('./creds-store.mjs').loadCreds>} creds
 * @param {number} [now]
 * @returns {string} `name=value; name2=value2`, or `''` when nothing is usable.
 */
export function cookieHeader(creds, now = Date.now()) {
  if (!creds || !Array.isArray(creds.cookies)) return ''
  return creds.cookies
    .filter((cookie) => typeof cookie?.name === 'string' && typeof cookie?.value === 'string')
    .filter((cookie) => typeof cookie.expiresAt !== 'number' || cookie.expiresAt > now)
    .map((cookie) => `${cookie.name}=${cookie.value}`)
    .join('; ')
}

/**
 * Cookie names only, paired with their expiry - the only credential facts the
 * CLI is allowed to print.
 * @param {Array<{name: string, expiresAt: number}>} cookies
 * @param {number} now
 */
export function describeCookies(cookies, now = Date.now()) {
  return cookies.map((cookie) => ({
    name: cookie.name,
    expiresAt: cookie.expiresAt,
    expired: typeof cookie.expiresAt === 'number' ? cookie.expiresAt <= now : false,
  }))
}
