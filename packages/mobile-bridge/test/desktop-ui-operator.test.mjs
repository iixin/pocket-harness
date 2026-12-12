/**
 * Paired-device credentials on the desktop-UI proxy.
 *
 * The phone authenticates to this gateway with a pairing token, but the
 * official shell only accepts its own `dsh-auth-*` cookie. The proxy must swap
 * the forwarded device Bearer for an operator cookie it minted through
 * `GET /connect?token=<launchToken>`, minted for the authority the shell sees.
 *
 * The stub upstream below asserts what actually reaches the shell: no
 * `authorization` header, the operator cookie, and every other header intact.
 * It also proves the 401 refresh-once path (including POST body replay) and the
 * readable failure envelope.
 */

import assert from 'node:assert/strict'
import { createHash } from 'node:crypto'
import { mkdtempSync, rmSync } from 'node:fs'
import { createServer } from 'node:http'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import test from 'node:test'

import { createDesktopUiProxy } from '../lib/desktop-ui-proxy.js'
import { createGateway } from '../lib/gateway.js'
import { PairingStore } from '../lib/pairing.js'

const LAUNCH_TOKEN = 'launch-token-for-tests'
const silent = { info() {}, warn() {}, error() {} }

/** Cookie name the shell mints for one authority (`browser-auth.ts:116-118`). */
function authorityCookieName(authority) {
  return `dsh-auth-${createHash('sha256').update(authority).digest('base64url')}`
}

/**
 * Stub of the official shell.
 * @param {'ok'|'retry'|'reject'|'operator'} mode
 *   - `ok`: the first minted cookie is accepted
 *   - `retry`: the first minted cookie is stale, the second one works
 *   - `reject`: no minted cookie is ever accepted
 *   - `operator`: accepts the operator's own shell cookie (passthrough test)
 */
async function startShell(mode) {
  const requests = []
  let mints = 0
  let validCookie = null
  const server = createServer((req, res) => {
    const chunks = []
    req.on('data', (chunk) => chunks.push(chunk))
    req.on('end', () => {
      const body = Buffer.concat(chunks).toString('utf8')
      const url = new URL(req.url ?? '/', 'http://stub')
      requests.push({ method: req.method, path: url.pathname, headers: req.headers, body })

      if (url.pathname === '/connect') {
        if (url.searchParams.get('token') !== LAUNCH_TOKEN) {
          res.writeHead(401, { 'content-type': 'text/plain; charset=utf-8' })
          res.end('unauthorized')
          return
        }
        mints += 1
        const cookie = `${authorityCookieName(req.headers.host ?? '')}=v2.mint${mints}.payload`
        // `retry` rejects only the first cookie; `reject` rejects them all.
        validCookie = mode === 'reject' || (mode === 'retry' && mints === 1) ? null : cookie
        res.writeHead(302, {
          location: './api/remote.mux',
          'cache-control': 'no-store',
          'set-cookie': `${cookie}; Max-Age=2592000; Path=/; HttpOnly; SameSite=Strict`,
        })
        res.end()
        return
      }

      if (url.pathname.startsWith('/api/')) {
        const shellCookie = String(req.headers.cookie ?? '')
        const accepted = mode === 'operator'
          ? shellCookie.includes('dsh-auth-op=operator-shell-cookie')
          : validCookie !== null
            && req.headers.authorization === undefined
            && shellCookie.split(';').map((part) => part.trim()).includes(validCookie)
        if (!accepted) {
          res.writeHead(401, { 'content-type': 'text/plain; charset=utf-8' })
          res.end('unauthorized')
          return
        }
        const payload = JSON.stringify([{ id: 's1', title: 'hello from the shell' }])
        res.writeHead(200, {
          'content-type': 'application/json; charset=utf-8',
          'content-length': String(Buffer.byteLength(payload)),
        })
        res.end(payload)
        return
      }

      res.writeHead(404, { 'content-type': 'text/plain; charset=utf-8' })
      res.end('not found')
    })
  })
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve))
  return {
    origin: `http://127.0.0.1:${server.address().port}`,
    requests,
    close: () => new Promise((resolve) => server.close(resolve)),
  }
}

/** Real gateway + real pairing store + a stub shell, on ephemeral ports. */
async function startRig(mode) {
  const shell = await startShell(mode)
  const directory = mkdtempSync(join(tmpdir(), 'dsh-operator-proxy-'))
  const pairing = new PairingStore({ dataDir: directory, logger: silent })
  const desktopUi = createDesktopUiProxy({
    resolveUpstream: async () => ({ origin: shell.origin, token: LAUNCH_TOKEN }),
    logger: silent,
  })
  const gateway = createGateway({
    dataDir: directory,
    tokenFile: join(directory, 'token'),
    listenPort: 0,
    listenHost: '127.0.0.1',
    desktopUiProxy: true,
    logger: silent,
    pairing,
    desktopUi,
    source: { open: async () => ({ close() {} }), listSessions: async () => [] },
  })
  const started = await gateway.start()
  return {
    base: `http://127.0.0.1:${started.port}`,
    port: started.port,
    token: started.token,
    pairing,
    shell,
    async close() {
      await gateway.stop().catch(() => {})
      await shell.close().catch(() => {})
      rmSync(directory, { recursive: true, force: true })
    },
  }
}

/** Claim one device token through the production pairing flow and grant it. */
function claimDevice(rig, allow) {
  const device = rig.pairing.claim({
    code: rig.pairing.current().code,
    deviceId: 'phone-a',
    deviceName: 'PLK110',
  })
  assert.equal(device.ok, true)
  if (allow) assert.equal(rig.pairing.setAllowInbound('phone-a', true).allowInbound, true)
  return device
}

/** POST one JSON-RPC call the way the phone's Host does. */
function rpc(base, token, method, body, extraHeaders = {}) {
  return fetch(`${base}/api/${method}`, {
    method: 'POST',
    headers: {
      authorization: `Bearer ${token}`,
      'content-type': 'application/json',
      ...extraHeaders,
    },
    body: JSON.stringify(body),
  })
}

test('paired device: /api/session/list reaches the shell with the operator cookie', async () => {
  const rig = await startRig('ok')
  try {
    const phone = claimDevice(rig, true)
    const body = { includeArchived: false }
    const response = await rpc(rig.base, phone.token, 'session/list', body, {
      'x-mobile-gateway-hop': 'peers',
    })
    assert.equal(response.status, 200)
    const sessions = await response.json()
    assert.equal(Array.isArray(sessions), true)
    assert.equal(sessions[0].id, 's1')

    const connects = rig.shell.requests.filter((request) => request.path === '/connect')
    assert.equal(connects.length, 1, 'one operator credential per authority')
    assert.equal(
      connects[0].headers.host,
      `127.0.0.1:${rig.port}`,
      'the exchange must mint for the authority the shell will see',
    )

    const proxied = rig.shell.requests.filter((request) => request.path === '/api/session/list')
    assert.equal(proxied.length, 1)
    assert.equal(proxied[0].headers.authorization, undefined, 'the device Bearer must be removed')
    assert.equal(
      proxied[0].headers.cookie,
      `${authorityCookieName(`127.0.0.1:${rig.port}`)}=v2.mint1.payload`,
      'the operator cookie replaces every forwarded shell cookie',
    )
    assert.equal(proxied[0].headers['x-mobile-gateway-hop'], 'peers', 'other headers stay intact')
    assert.equal(proxied[0].body, JSON.stringify(body), 'the request body is forwarded verbatim')

    // A second call reuses the cached credential instead of minting a new Peer.
    const again = await rpc(rig.base, phone.token, 'session/list', body)
    assert.equal(again.status, 200)
    assert.equal(rig.shell.requests.filter((request) => request.path === '/connect').length, 1)
  } finally {
    await rig.close()
  }
})

test('operator request: the shell cookie passes through untouched', async () => {
  const rig = await startRig('operator')
  try {
    const shellCookie = `mobile_gateway=${rig.token}; dsh-auth-op=operator-shell-cookie`
    const response = await fetch(`${rig.base}/api/session/list`, {
      method: 'POST',
      headers: { cookie: shellCookie, 'content-type': 'application/json' },
      body: '{}',
    })
    assert.equal(response.status, 200)
    assert.equal(rig.shell.requests.filter((request) => request.path === '/connect').length, 0)
    const proxied = rig.shell.requests.filter((request) => request.path === '/api/session/list')
    assert.equal(proxied.length, 1)
    assert.equal(proxied[0].headers.cookie, shellCookie, 'the operator credential must not be rewritten')
    assert.equal(proxied[0].headers.authorization, undefined)
  } finally {
    await rig.close()
  }
})

test('paired device with the control grant off: 403, never proxied', async () => {
  const rig = await startRig('ok')
  try {
    const phone = claimDevice(rig, false)
    const response = await rpc(rig.base, phone.token, 'session/list', {})
    assert.equal(response.status, 403)
    const body = await response.json()
    assert.equal(body.error.code, 'forbidden')
    assert.equal(rig.shell.requests.length, 0, 'a denied device must not reach the shell at all')
  } finally {
    await rig.close()
  }
})

test('stale operator cookie: re-mint once and replay the POST body', async () => {
  const rig = await startRig('retry')
  try {
    const phone = claimDevice(rig, true)
    const body = { includeArchived: true }
    const response = await rpc(rig.base, phone.token, 'session/list', body)
    assert.equal(response.status, 200)

    assert.equal(rig.shell.requests.filter((request) => request.path === '/connect').length, 2)
    const proxied = rig.shell.requests.filter((request) => request.path === '/api/session/list')
    assert.equal(proxied.length, 2, 'one rejected attempt plus one retry')
    assert.match(proxied[0].headers.cookie, /=v2\.mint1\.payload$/u)
    assert.match(proxied[1].headers.cookie, /=v2\.mint2\.payload$/u)
    assert.equal(proxied[0].body, JSON.stringify(body))
    assert.equal(proxied[1].body, JSON.stringify(body), 'the retry replays the same body')
  } finally {
    await rig.close()
  }
})

test('shell keeps rejecting: readable desktop-shell-unauthorized, not a bare 401', async () => {
  const rig = await startRig('reject')
  try {
    const phone = claimDevice(rig, true)
    const response = await rpc(rig.base, phone.token, 'session/list', {})
    assert.equal(response.status, 502)
    const body = await response.json()
    assert.equal(body.ok, false)
    assert.equal(body.error.code, 'desktop-shell-unauthorized')
    assert.match(body.error.message, /rejected the gateway operator credential/u)
    assert.equal(rig.shell.requests.filter((request) => request.path === '/connect').length, 2)
    assert.equal(rig.shell.requests.filter((request) => request.path === '/api/session/list').length, 2)
  } finally {
    await rig.close()
  }
})
