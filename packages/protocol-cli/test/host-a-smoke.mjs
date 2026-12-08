#!/usr/bin/env node
/**
 * Phase-A smoke test for the minimal compatible Host (`bin/dsh-host.mjs`).
 *
 * Covers the acceptance list:
 *   401 without a cookie, 303 + cookie for `GET /?token=`,
 *   `session/list` (>=100 items, identical to the real Host),
 *   a mux WebSocket that opens and carries `session/control` / `session/follow`,
 *   `gateway/method-unavailable` for an endpoint outside the Phase-A set,
 *   and the `[host] listening ...` startup line.
 *
 * The upstream cookie comes from `DSH_COOKIE`, or from the normal dsh-cli jar
 * (`node bin/dsh-cli.mjs auth`). The test exits 3 with a clear message when the
 * cookie is missing or the real Host is unreachable, because the interesting
 * assertions then cannot be made.
 */

import assert from 'node:assert/strict'
import { spawn } from 'node:child_process'
import { randomBytes } from 'node:crypto'
import { request as httpRequest } from 'node:http'
import { fileURLToPath } from 'node:url'
import { dirname, join } from 'node:path'

import { cookieHeader } from '../src/creds.mjs'
import { loadCreds } from '../src/creds-store.mjs'

const here = dirname(fileURLToPath(import.meta.url))
const repoRoot = join(here, '..')
const hostBin = join(repoRoot, 'bin', 'dsh-host.mjs')

let passed = 0
let failed = 0

/**
 * @param {string} name
 * @param {() => Promise<void>|void} body
 */
async function check(name, body) {
  try {
    await body()
    passed += 1
    process.stdout.write(`[smoke] PASS ${name}\n`)
  } catch (error) {
    failed += 1
    process.stdout.write(`[smoke] FAIL ${name}: ${error?.stack ?? error}\n`)
  }
}

/**
 * Resolve the upstream cookie exactly like `bin/dsh-host.mjs` does.
 * @returns {{cookie: string, baseUrl: string}}
 */
function upstreamCredential() {
  if (typeof process.env.DSH_COOKIE === 'string' && process.env.DSH_COOKIE.length > 0) {
    return { cookie: process.env.DSH_COOKIE, baseUrl: process.env.DSH_URL ?? 'http://127.0.0.1:14856' }
  }
  const creds = loadCreds()
  if (creds === null) return { cookie: '', baseUrl: '' }
  return { cookie: cookieHeader(creds), baseUrl: creds.baseUrl }
}

/**
 * Spawn the Host and wait for its acceptance line.
 * @param {{token: string, upstreamCookie: string}} options
 * @returns {Promise<{child: import('node:child_process').ChildProcess, port: number, stdout: () => string}>}
 */
async function startHost({ token, upstreamCookie }) {
  const child = spawn(process.execPath, [hostBin, '--port', '0', '--token', token], {
    cwd: repoRoot,
    env: { ...process.env, DSH_HOST_UPSTREAM_COOKIE: upstreamCookie },
    stdio: ['ignore', 'pipe', 'pipe'],
  })
  let stdout = ''
  let stderr = ''
  child.stdout.setEncoding('utf8')
  child.stderr.setEncoding('utf8')
  child.stdout.on('data', (chunk) => { stdout += chunk })
  child.stderr.on('data', (chunk) => { stderr += chunk })

  const port = await new Promise((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error(`host did not start in 15s\nstdout:\n${stdout}\nstderr:\n${stderr}`)), 15_000)
    const onData = () => {
      const match = /\[host\] listening 127\.0\.0\.1:(\d+)/.exec(stdout)
      if (match === null) return
      clearTimeout(timer)
      child.stdout.off('data', onData)
      resolve(Number(match[1]))
    }
    child.stdout.on('data', onData)
    child.once('exit', (code) => {
      clearTimeout(timer)
      reject(new Error(`host exited early with code ${code}\nstdout:\n${stdout}\nstderr:\n${stderr}`))
    })
  })
  return { child, port, stdout: () => stdout + stderr }
}

/**
 * @param {number} port
 * @param {string} path
 * @param {Record<string, string>} headers
 * @returns {Promise<{status: number|undefined, error?: Error}>}
 */
function rawUpgrade(port, path, headers) {
  return new Promise((resolve) => {
    const req = httpRequest({
      hostname: '127.0.0.1',
      port,
      path,
      method: 'GET',
      headers: {
        Connection: 'Upgrade',
        Upgrade: 'websocket',
        'Sec-WebSocket-Version': '13',
        'Sec-WebSocket-Key': randomBytes(16).toString('base64'),
        ...headers,
      },
    }, (response) => {
      response.resume()
      resolve({ status: response.statusCode })
    })
    req.on('upgrade', (response, socket) => {
      socket.destroy()
      resolve({ status: response.statusCode })
    })
    req.on('error', (error) => resolve({ status: undefined, error }))
    req.end()
  })
}

/**
 * Open one browser-style mux WebSocket.
 * @param {number} port
 * @param {string} cookie
 * @returns {Promise<{ws: WebSocket, frames: any[], waitFor: (predicate: (frame: any) => boolean, timeoutMs?: number) => Promise<any>, close: () => void}>}
 */
async function openMux(port, cookie) {
  const ws = new WebSocket(`ws://127.0.0.1:${port}/api/remote.mux`, { headers: { cookie } })
  /** @type {any[]} */
  const frames = []
  ws.addEventListener('message', (event) => {
    try {
      frames.push(JSON.parse(event.data))
    } catch {
      frames.push({ type: 'unparseable', raw: String(event.data) })
    }
  })
  await new Promise((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error('mux did not open in 5s')), 5_000)
    ws.addEventListener('open', () => { clearTimeout(timer); resolve() })
    ws.addEventListener('error', () => { clearTimeout(timer); reject(new Error('mux upgrade failed')) })
  })
  return {
    ws,
    frames,
    waitFor: (predicate, timeoutMs = 8_000) => new Promise((resolve, reject) => {
      const started = Date.now()
      const tick = () => {
        const hit = frames.find(predicate)
        if (hit !== undefined) { resolve(hit); return }
        if (Date.now() - started > timeoutMs) { reject(new Error(`frame not seen in ${timeoutMs}ms; frames=${JSON.stringify(frames).slice(0, 600)}`)); return }
        setTimeout(tick, 100)
      }
      tick()
    }),
    close: () => { try { ws.close() } catch { /* already closed */ } },
  }
}

const credential = upstreamCredential()
if (credential.cookie.length === 0) {
  process.stderr.write('[smoke] no upstream cookie: run `node bin/dsh-cli.mjs auth` or set DSH_COOKIE\n')
  process.exit(3)
}

const token = 'host-a-smoke-token'
const host = await startHost({ token, upstreamCookie: credential.cookie })
const origin = `http://127.0.0.1:${host.port}`
process.stdout.write(`[smoke] host on ${origin}\n`)

/** @type {string} */
let cookie = ''

try {
  await check('startup prints [host] listening', () => {
    assert.match(host.stdout(), /\[host\] listening 127\.0\.0\.1:\d+/)
  })

  await check('GET / without cookie → 401', async () => {
    const response = await fetch(origin + '/', { redirect: 'manual' })
    assert.equal(response.status, 401)
    const body = await response.text()
    assert.match(body, /authentication required/i)
  })

  await check('GET /?token=<wrong> → 401', async () => {
    const response = await fetch(`${origin}/?token=nope`, { redirect: 'manual' })
    assert.equal(response.status, 401)
  })

  await check('GET /?token=<right> → 303 + dsh-host-auth cookie', async () => {
    const response = await fetch(`${origin}/?token=${encodeURIComponent(token)}`, { redirect: 'manual' })
    assert.equal(response.status, 303)
    assert.equal(response.headers.get('location'), './')
    const setCookie = response.headers.get('set-cookie') ?? ''
    assert.match(setCookie, /dsh-host-auth=/)
    assert.match(setCookie, /HttpOnly/)
    cookie = setCookie.split(';')[0]
    assert.ok(cookie.length > 'dsh-host-auth='.length)
    const again = await fetch(`${origin}/?token=${encodeURIComponent(token)}`, { redirect: 'manual' })
    assert.equal(again.status, 303, 'a replayed token still redirects without re-minting')
  })

  await check('GET / with cookie → official shell index with boot injection', async () => {
    const response = await fetch(origin + '/', { headers: { cookie }, redirect: 'manual' })
    assert.equal(response.status, 200)
    assert.match(response.headers.get('content-type') ?? '', /text\/html/)
    const html = await response.text()
    assert.ok(html.includes('__DSH_BOOT__'), 'index must carry __DSH_BOOT__')
    assert.ok(html.includes('<base href="./">'), 'index must carry the relative base')
    assert.ok(html.includes('DeepSeek Harness'), 'index must be the official shell')
  })

  await check('local dist asset served from app.asar with ETag/304', async () => {
    const indexResponse = await fetch(origin + '/', { headers: { cookie } })
    const html = await indexResponse.text()
    const match = /src="\.\/(assets\/index-[^"]+\.js)"/.exec(html)
    assert.ok(match !== null, 'index.html names its entry bundle')
    const asset = await fetch(`${origin}/${match[1]}`)
    assert.equal(asset.status, 200)
    assert.match(asset.headers.get('content-type') ?? '', /javascript/)
    const etag = asset.headers.get('etag')
    assert.ok(typeof etag === 'string' && etag.startsWith('W/"'))
    const bytes = (await asset.arrayBuffer()).byteLength
    assert.ok(bytes > 100_000, `entry bundle should be large, got ${bytes}`)
    const cached = await fetch(`${origin}/${match[1]}`, { headers: { 'if-none-match': etag } })
    assert.equal(cached.status, 304)
  })

  await check('POST /api/session/list without cookie → 401', async () => {
    const response = await fetch(origin + '/api/session/list', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ type: 'client-request', rpcId: 'smoke-1', method: 'session/list', payload: { args: { _request: {} } } }),
    })
    assert.equal(response.status, 401)
  })

  /** @type {any[]} */
  let sessions = []
  await check('POST /api/session/list → >=100 sessions, same as the real Host', async () => {
    const response = await fetch(origin + '/api/session/list', {
      method: 'POST',
      headers: { 'content-type': 'application/json', cookie },
      body: JSON.stringify({ type: 'client-request', rpcId: 'smoke-2', method: 'session/list', payload: { args: { _request: {} } } }),
    })
    assert.equal(response.status, 200)
    const envelope = await response.json()
    assert.equal(envelope.type, 'server-response')
    assert.equal(envelope.rpcId, 'smoke-2', 'rpcId is echoed, not the proxy-internal one')
    assert.equal(envelope.result.ok, true)
    sessions = envelope.result.value.items
    assert.ok(Array.isArray(sessions) && sessions.length >= 100, `expected >=100 sessions, got ${sessions.length}`)

    const upstream = await fetch(`${credential.baseUrl}/api/session/list`, {
      method: 'POST',
      headers: { 'content-type': 'application/json', cookie: credential.cookie },
      body: JSON.stringify({ type: 'client-request', rpcId: 'smoke-upstream', method: 'session/list', payload: { args: { _request: {} } } }),
    })
    const upstreamEnvelope = await upstream.json()
    assert.equal(
      sessions.length,
      upstreamEnvelope.result.value.items.length,
      'proxy session count must equal the upstream Host',
    )
  })

  await check('endpoint outside the Phase-A set → gateway/method-unavailable', async () => {
    const response = await fetch(origin + '/api/forgePanel/refresh', {
      method: 'POST',
      headers: { 'content-type': 'application/json', cookie },
      body: JSON.stringify({ type: 'client-request', rpcId: 'smoke-3', method: 'forgePanel/refresh', payload: { args: { request: { sessionId: 'nope' } } } }),
    })
    assert.equal(response.status, 200)
    const envelope = await response.json()
    assert.equal(envelope.result.ok, false)
    assert.equal(envelope.result.error.code, 'gateway/method-unavailable')
    assert.equal(envelope.result.error.details.endpoint, 'forgePanel/refresh')
  })

  /** @param {string} method @param {object} args @param {string} rpcId */
  const callApi = async (method, args, rpcId) => {
    const response = await fetch(`${origin}/api/${method}`, {
      method: 'POST',
      headers: { 'content-type': 'application/json', cookie },
      body: JSON.stringify({ type: 'client-request', rpcId, method, payload: { args } }),
    })
    assert.equal(response.status, 200)
    const envelope = await response.json()
    assert.equal(envelope.type, 'server-response')
    assert.equal(envelope.result.ok, true, `${method} failed: ${JSON.stringify(envelope.result.error)}`)
    return envelope.result.value
  }

  await check('A-tier unary: session/create, session/state, session/events, session/cancel', async () => {
    const sessionId = `session-host-a-smoke-${Date.now()}`
    const created = await callApi('session/create', { request: { sessionId, cwd: process.cwd() } }, 'smoke-create')
    assert.equal(created.sessionId, sessionId)
    const state = await callApi('session/state', { request: { sessionId } }, 'smoke-state')
    assert.equal(typeof state.cursor, 'number')
    assert.ok(Array.isArray(state.queue) || state.queue === null)
    const events = await callApi('session/events', {
      request: { address: { kind: 'session', sessionId }, maxMessages: 1 },
    }, 'smoke-events')
    assert.ok(Array.isArray(events.records))
    const cancelled = await callApi('session/cancel', { request: { sessionId } }, 'smoke-cancel')
    assert.equal(cancelled.accepted, true)
  })

  await check('mux upgrade without cookie → 401', async () => {
    const result = await rawUpgrade(host.port, '/api/remote.mux', {})
    assert.equal(result.status, 401)
  })

  await check('mux accepts cookie, opens session/control and a session/follow stream', async () => {
    const mux = await openMux(host.port, cookie)
    try {
      mux.ws.send(JSON.stringify({ type: 'open', streamId: 'ctl', endpoint: 'session/control', payload: { args: {} } }))
      const baseline = await mux.waitFor((frame) => frame.type === 'item' && frame.streamId === 'ctl')
      assert.equal(baseline.value.type, 'baseline')

      const target = sessions.find((session) => session.parentSessionId === undefined && session.blank !== true) ?? sessions[0]
      mux.ws.send(JSON.stringify({
        type: 'open',
        streamId: 'follow',
        endpoint: 'session/follow',
        payload: { args: { request: { address: { kind: 'session', sessionId: target.sessionId }, activate: false, maxMessages: 5 } } },
      }))
      const snapshot = await mux.waitFor((frame) => frame.type === 'item' && frame.streamId === 'follow', 20_000)
      assert.equal(snapshot.value.type, 'snapshot')
      assert.equal(snapshot.value.header.id, target.sessionId)

      mux.ws.send(JSON.stringify({ type: 'open', streamId: 'ev', endpoint: '$events', payload: { args: {} } }))
      const ready = await mux.waitFor((frame) => frame.type === 'item' && frame.streamId === 'ev')
      assert.equal(ready.value.type, 'ready')
      assert.ok(typeof ready.value.clientId === 'string')

      // A stream outside the implemented set still answers the contract's
      // method-unavailable error frame. (`terminal/watch` moved into the Phase-C
      // set, so the observeState stream is the one that is still unimplemented.)
      mux.ws.send(JSON.stringify({ type: 'open', streamId: 'nope', endpoint: 'session/observeState', payload: { args: { request: { sessionId: target.sessionId } } } }))
      const blocked = await mux.waitFor((frame) => frame.type === 'error' && frame.streamId === 'nope')
      assert.equal(blocked.error.code, 'gateway/method-unavailable')

      mux.ws.send(JSON.stringify({ type: 'cancel', streamId: 'ctl' }))
      mux.ws.send(JSON.stringify({ type: 'cancel', streamId: 'follow' }))
      mux.ws.send(JSON.stringify({ type: 'cancel', streamId: 'ev' }))
    } finally {
      mux.close()
    }
  })

  await check('/__host/stats records forwarded and blocked calls', async () => {
    const response = await fetch(origin + '/__host/stats', { headers: { cookie } })
    assert.equal(response.status, 200)
    const stats = await response.json()
    assert.equal(stats.lastSessionListItems, sessions.length)
    // Phase B replaced the Phase-A session/list passthrough with the local
    // session index, so the counter that moves is `local`, not `forwarded`
    // (the index is refreshed through the upstream before answering, which is
    // why the item count still equals the real Host's).
    assert.ok((stats.api['session/list'].local ?? 0) >= 1, 'session/list was not answered by the local index')
    assert.ok(stats.api['forgePanel/refresh'].blocked >= 1)
    assert.ok(stats.streams['session/control'].allowed >= 1)
    assert.ok(stats.streams['session/control'].local >= 1, 'session/control is not the local stream object')
    // Phase C implements terminal/watch locally; an observeState stream is still
    // outside the implemented set and must be refused by the relay.
    assert.ok(stats.streams['session/observeState'].blocked >= 1)
    assert.ok(stats.muxConnections >= 1)
  })
} finally {
  host.child.kill()
  await new Promise((resolve) => {
    host.child.once('exit', resolve)
    setTimeout(resolve, 3_000).unref?.()
  })
}

process.stdout.write(`\n[smoke] ${passed} passed, ${failed} failed\n`)
if (failed > 0) {
  process.stdout.write('--- host output ---\n')
  process.stdout.write(host.stdout())
  process.exit(1)
}
process.exit(0)
