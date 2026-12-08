/**
 * Optional local bridge: obtain a Host v1 cookie without knowing the launch
 * token.
 *
 * Why this exists: the Host's launch token is minted per process and is not
 * persisted anywhere on disk, so a script cannot always read it. On this
 * machine the desktop `mobile-gateway` plugin runs in the same process as the
 * Host and reverse-proxies the official shell (`desktop-ui-proxy.js`), injecting
 * the launch token on `GET /`. That proxy is gated by the plugin's own token
 * file (`~/.dsh/.../mobile-gateway/data/token`). This module performs the
 * exchange server-side:
 *
 *   GET <gateway>/auth?t=<pluginToken>   -> plugin cookie
 *   GET <gateway>/  (Host: <Host authority>, Cookie: plugin cookie)
 *                                        -> 303 + dsh-auth-* cookie
 *
 * The second request sends `Host: <target authority>` so the Host mints a
 * cookie bound to the authority we will actually use (the plugin forwards Host
 * untouched). Nothing is restarted and no official package is used.
 *
 * This is the only Node-specific module (`node:http`, needed because `fetch`
 * forbids setting the `Host` header). The core client does not import it.
 */

import { request as httpRequest } from 'node:http'
import { readFileSync } from 'node:fs'

import { AUTH_COOKIE_PREFIX, parseSetCookies } from './creds.mjs'
import { AuthError, NetworkError, UsageError } from './errors.mjs'

/** @returns {boolean} whether the hostname is a loopback literal. */
function isLoopbackHostname(hostname) {
  const host = hostname.toLowerCase().replace(/^\[|\]$/g, '')
  return host === 'localhost' || host === '::1' || host.startsWith('127.')
}

/**
 * Read the mobile-gateway plugin token from its 0600 file.
 * @param {string} file
 * @returns {string}
 */
export function readGatewayToken(file) {
  if (typeof file !== 'string' || file.length === 0) {
    throw new UsageError('the bridge needs a gateway token file (--gateway-token-file) or a token (--gateway-token)')
  }
  let raw
  try {
    raw = readFileSync(file, 'utf8')
  } catch (cause) {
    throw new AuthError(`cannot read gateway token file ${file}: ${cause?.message ?? cause}`, { cause })
  }
  const token = raw.trim()
  if (token.length === 0) throw new AuthError(`gateway token file ${file} is empty`)
  return token
}

/**
 * Perform one GET against the local gateway.
 * @param {URL} gateway
 * @param {string} path
 * @param {Record<string,string>} headers
 * @returns {Promise<{status: number, setCookie: string[], body: string}>}
 */
function get(gateway, path, headers) {
  return new Promise((resolve, reject) => {
    const request = httpRequest({
      hostname: gateway.hostname,
      port: gateway.port === '' ? 80 : Number(gateway.port),
      method: 'GET',
      path,
      headers,
    }, (response) => {
      const chunks = []
      response.on('data', (chunk) => chunks.push(chunk))
      response.on('end', () => resolve({
        status: response.statusCode ?? 0,
        setCookie: Array.isArray(response.headers['set-cookie'])
          ? response.headers['set-cookie']
          : response.headers['set-cookie'] === undefined ? [] : [response.headers['set-cookie']],
        body: Buffer.concat(chunks).toString('utf8'),
      }))
    })
    request.setTimeout(10_000, () => request.destroy(new Error('gateway request timed out after 10000ms')))
    request.on('error', (cause) => reject(new NetworkError(
      `cannot reach local gateway ${gateway.origin}: ${cause?.message ?? cause}`,
      { cause },
    )))
    request.end()
  })
}

/**
 * Exchange the local gateway's cookie for a Host `dsh-auth-*` cookie.
 *
 * @param {object} options
 * @param {string} options.gatewayUrl - e.g. `http://127.0.0.1:17872`.
 * @param {string} options.gatewayToken - mobile-gateway plugin token.
 * @param {string} options.hostAuthority - Host authority to mint for, e.g. `127.0.0.1:14856`.
 * @returns {Promise<{cookies: Array<{name: string, value: string, expiresAt: number, attributes: object}>}>}
 */
export async function gatewayLaunchCookie({ gatewayUrl, gatewayToken, hostAuthority }) {
  let gateway
  try {
    gateway = new URL(String(gatewayUrl))
  } catch (cause) {
    throw new UsageError(`invalid --gateway URL ${JSON.stringify(String(gatewayUrl))}: ${cause?.message ?? cause}`)
  }
  if (gateway.protocol !== 'http:') {
    throw new UsageError('--gateway must be an http: URL (the local proxy is plain HTTP)')
  }
  if (!isLoopbackHostname(gateway.hostname)) {
    throw new UsageError('--gateway must be a loopback address; the bridge is a local convenience only')
  }
  if (typeof hostAuthority !== 'string' || hostAuthority.length === 0) {
    throw new UsageError('the bridge needs the Host authority to mint the cookie for')
  }

  const auth = await get(gateway, `/auth?t=${encodeURIComponent(gatewayToken)}`, { accept: 'text/plain' })
  if (auth.status !== 302 && auth.status !== 303) {
    throw new AuthError(
      `local gateway rejected the token (HTTP ${auth.status}); check --gateway-token-file`,
    )
  }
  const gatewayCookies = parseSetCookies(auth.setCookie)
  if (gatewayCookies.length === 0) {
    throw new AuthError('local gateway accepted the token but set no cookie')
  }
  const gatewayCookieHeader = gatewayCookies.map((cookie) => `${cookie.name}=${cookie.value}`).join('; ')

  const proxied = await get(gateway, '/', {
    host: hostAuthority,
    cookie: gatewayCookieHeader,
    accept: 'text/html',
  })
  const cookies = parseSetCookies(proxied.setCookie).filter((cookie) => cookie.name.startsWith(AUTH_COOKIE_PREFIX))
  if (cookies.length === 0) {
    const hint = proxied.status === 401
      ? 'the proxy is not injecting the launch token'
      : `the proxy answered HTTP ${proxied.status}`
    throw new AuthError(`bridge produced no ${AUTH_COOKIE_PREFIX}* cookie: ${hint}`)
  }
  return { cookies }
}
