#!/usr/bin/env node
/**
 * Phase-C smoke: the **complete compatible Host**, with the upstream port
 * closed for the whole run (only the protocol is exercised; no real Agent Host
 * is involved).
 *
 * Five blocks, in the order of the Phase-C scope:
 *
 *  1. **self-built `__DSH_BOOT__`** - the shell document is composed from
 *     `fixtures/host-c/client-modules.json` + the official install; every
 *     `plugins/??…` combo is served by the local module registry; `/plugins/events`
 *     is a local SSE HMR channel that broadcasts `rebuilt`/`graph` frames.
 *  2. **local `$events` + turn pipeline** - `session/create`, `session/prompt`,
 *     `session/events`, `session/state`, `session/wait`, `session/cancel`,
 *     `session/rename` and a live `session/follow` with real `seq`/`cursor`.
 *  3. **`workspace/*` writes** - create/rename/delete/insertBefore/
 *     insertSessionBefore/archive/unarchive/pin/unpin/initializeDefault on the
 *     registry, each answering the live Host's result shape and emitting the
 *     documented increment frame.
 *  4. **degraded panels** - `commands/list`, `skills/list`, `llm/listProviders`,
 *     `llm/listConfigurableProviders`, `schedule/catalog`, `job/list` (stream),
 *     `terminal/watch` (stream), `account/watch` (stream),
 *     `dynamicCordisRunner/inventory`, `dynamicCordisRunner/syncInspectManifest`
 *     plus the plugin-inventory lists answer valid shapes, never
 *     `gateway/method-unavailable`.
 *  5. **protocol completeness** - authority-bound official v1 cookie, the v2
 *     `/connect` + Peer credential (with the one-socket rule), the Host/Origin
 *     trust fence (403 before auth), mux heartbeat (ping + no-pong terminate),
 *     `permessage-deflate`, static `Range`/gzip/HEAD/304.
 *
 * It also restarts the Host over the same state directory to prove the local
 * conversation log is persisted.
 */

import assert from 'node:assert/strict'
import { spawn } from 'node:child_process'
import { randomBytes, createHash } from 'node:crypto'
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs'
import { request as httpRequest } from 'node:http'
import { tmpdir } from 'node:os'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'

const here = dirname(fileURLToPath(import.meta.url))
const repoRoot = join(here, '..')
const hostBin = join(repoRoot, 'bin', 'dsh-host.mjs')
const DEAD_UPSTREAM = 'http://127.0.0.1:1'
const TOKEN = 'host-c-smoke-token'
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms))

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
    process.stdout.write(`[c] PASS ${name}\n`)
  } catch (error) {
    failed += 1
    process.stdout.write(`[c] FAIL ${name}: ${error?.stack ?? error}\n`)
  }
}

/**
 * @param {{stateDir: string, upstream?: string, sync?: boolean, env?: Record<string, string>}} options
 * @returns {Promise<{child: any, port: number, output: () => string}>}
 */
async function startHost({ stateDir, upstream = DEAD_UPSTREAM, sync = false, env = {} }) {
  const args = [hostBin, '--port', '0', '--token', TOKEN, '--upstream', upstream, '--state-dir', stateDir]
  if (!sync) args.push('--no-sync')
  const child = spawn(process.execPath, args, {
    cwd: repoRoot,
    env: { ...process.env, DSH_HOST_UPSTREAM_COOKIE: '', ...env },
    stdio: ['ignore', 'pipe', 'pipe'],
  })
  let stdout = ''
  let stderr = ''
  child.stdout.setEncoding('utf8')
  child.stderr.setEncoding('utf8')
  child.stdout.on('data', (chunk) => { stdout += chunk })
  child.stderr.on('data', (chunk) => { stderr += chunk })
  const port = await new Promise((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error(`host did not start in 20s\n${stdout}\n${stderr}`)), 20_000)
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
      reject(new Error(`host exited early (${code})\n${stdout}\n${stderr}`))
    })
  })
  return { child, port, output: () => stdout + stderr }
}

/** @param {any} child */
async function stopHost(child) {
  child.kill()
  await new Promise((resolve) => {
    child.once('exit', resolve)
    setTimeout(resolve, 3_000).unref?.()
  })
}

/**
 * @param {string} origin
 * @returns {Promise<string>} Cookie header value (all minted cookies joined).
 */
async function mintCookie(origin) {
  const response = await fetch(`${origin}/?token=${encodeURIComponent(TOKEN)}`, { redirect: 'manual' })
  assert.equal(response.status, 303, 'token exchange must answer 303')
  const setCookies = response.headers.getSetCookie()
  assert.ok(Array.isArray(setCookies) && setCookies.length >= 1, 'token exchange must set cookies')
  return setCookies.map((cookie) => cookie.split(';')[0]).join('; ')
}

/**
 * @param {string} origin
 * @param {string} cookie
 * @param {string} method
 * @param {Record<string, unknown>} args
 * @param {string} [rpcId]
 * @returns {Promise<any>}
 */
async function apiEnvelope(origin, cookie, method, args, rpcId = `c-${Math.random().toString(36).slice(2)}`) {
  const response = await fetch(`${origin}/api/${method}`, {
    method: 'POST',
    headers: { 'content-type': 'application/json', cookie },
    body: JSON.stringify({ type: 'client-request', rpcId, method, payload: { args } }),
  })
  assert.equal(response.status, 200, `${method} answered HTTP ${response.status}`)
  const envelope = await response.json()
  assert.equal(envelope.type, 'server-response')
  assert.equal(envelope.rpcId, rpcId)
  return envelope
}

/**
 * @param {string} origin
 * @param {string} cookie
 * @param {string} method
 * @param {Record<string, unknown>} args
 * @returns {Promise<any>}
 */
async function apiOk(origin, cookie, method, args) {
  const envelope = await apiEnvelope(origin, cookie, method, args)
  assert.equal(envelope.result.ok, true, `${method} failed: ${JSON.stringify(envelope.result.error)}`)
  return envelope.result.value
}

/**
 * @param {string} origin
 * @param {string} cookie
 * @param {string} method
 * @param {Record<string, unknown>} args
 * @returns {Promise<{code: string, message: string, details: any}>}
 */
async function apiError(origin, cookie, method, args) {
  const envelope = await apiEnvelope(origin, cookie, method, args)
  assert.equal(envelope.result.ok, false, `${method} unexpectedly succeeded`)
  return envelope.result.error
}

/**
 * @param {string} origin
 * @param {string} cookie
 * @param {string} path
 * @param {Record<string, unknown>} [body]
 * @returns {Promise<any>}
 */
async function hostJson(origin, cookie, path, body = {}) {
  const response = await fetch(`${origin}${path}`, {
    method: 'POST',
    headers: { 'content-type': 'application/json', cookie },
    body: JSON.stringify(body),
  })
  assert.equal(response.status, 200, `${path} answered HTTP ${response.status}`)
  return response.json()
}

/**
 * One raw HTTP request with caller-chosen headers (the Host fence needs a
 * forged `Host`, which `fetch` will not send).
 * @param {number} port
 * @param {{method?: string, path?: string, headers?: Record<string,string>, body?: string}} options
 */
function rawRequest(port, { method = 'GET', path = '/', headers = {}, body = undefined }) {
  return new Promise((resolve, reject) => {
    const req = httpRequest({ hostname: '127.0.0.1', port, method, path, headers }, (res) => {
      /** @type {Buffer[]} */
      const chunks = []
      res.on('data', (chunk) => chunks.push(Buffer.from(chunk)))
      res.on('end', () => resolve({ status: res.statusCode ?? 0, headers: res.headers, body: Buffer.concat(chunks).toString('utf8') }))
    })
    req.on('error', reject)
    if (body !== undefined) req.write(body)
    req.end()
  })
}

/**
 * One raw WebSocket upgrade; resolves with the 101 socket (or the rejection
 * status) so the test can inspect status lines and heartbeat frames.
 * @param {number} port
 * @param {Record<string,string>} headers
 */
function rawUpgrade(port, headers = {}) {
  return new Promise((resolve, reject) => {
    const req = httpRequest({
      hostname: '127.0.0.1',
      port,
      path: '/api/remote.mux',
      headers: {
        Connection: 'Upgrade',
        Upgrade: 'websocket',
        'Sec-WebSocket-Version': '13',
        'Sec-WebSocket-Key': randomBytes(16).toString('base64'),
        ...headers,
      },
    })
    req.on('upgrade', (res, socket, head) => resolve({ status: 101, headers: res.headers, socket, head }))
    req.on('response', (res) => {
      res.resume()
      resolve({ status: res.statusCode ?? 0, headers: res.headers, socket: null, head: null })
    })
    req.on('error', reject)
    req.end()
  })
}

/**
 * Open one browser-style mux socket with the undici client (which negotiates
 * `permessage-deflate`, so frames exercise the codec).
 * @param {number} port
 * @param {string} cookie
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
    ws.addEventListener('open', () => { clearTimeout(timer); resolve(undefined) })
    ws.addEventListener('error', () => { clearTimeout(timer); reject(new Error('mux upgrade failed')) })
  })
  /**
   * @param {(frame: any) => boolean} predicate
   * @param {number} [timeoutMs]
   */
  const waitFor = (predicate, timeoutMs = 15_000) => new Promise((resolve, reject) => {
    const started = Date.now()
    const tick = () => {
      const hit = frames.find(predicate)
      if (hit !== undefined) { resolve(hit); return }
      if (Date.now() - started > timeoutMs) {
        reject(new Error(`frame not seen in ${timeoutMs}ms; frames=${JSON.stringify(frames).slice(0, 800)}`))
        return
      }
      setTimeout(tick, 100)
    }
    tick()
  })
  return {
    ws,
    frames,
    waitFor,
    open: (streamId, endpoint, args = {}) => ws.send(JSON.stringify({ type: 'open', streamId, endpoint, payload: { args } })),
    cancel: (streamId) => { try { ws.send(JSON.stringify({ type: 'cancel', streamId })) } catch { /* closed */ } },
    close: () => { try { ws.close() } catch { /* already closed */ } },
  }
}

/**
 * Open one SSE response and expose a re-readable `waitFor` (the body stream can
 * only be read by one reader, so the buffer is kept here).
 * @param {string} url
 * @param {Record<string,string>} headers
 */
async function openSse(url, headers) {
  const controller = new AbortController()
  const response = await fetch(url, { headers: { accept: 'text/event-stream', ...headers }, signal: controller.signal })
  assert.equal(response.status, 200)
  assert.match(response.headers.get('content-type') ?? '', /text\/event-stream/)
  const reader = response.body.getReader()
  const decoder = new TextDecoder()
  let buffer = ''
  return {
    response,
    get buffer() { return buffer },
    /**
     * @param {(buffer: string) => boolean} predicate
     * @param {number} [timeoutMs]
     */
    async waitFor(predicate, timeoutMs = 6_000) {
      const started = Date.now()
      for (;;) {
        if (predicate(buffer)) return buffer
        const remaining = timeoutMs - (Date.now() - started)
        if (remaining <= 0) throw new Error(`sse predicate not met; buffer=${buffer.slice(0, 500)}`)
        const next = await Promise.race([
          reader.read(),
          new Promise((resolve) => setTimeout(() => resolve({ timeout: true }), Math.max(50, remaining))),
        ])
        if (next.timeout === true) throw new Error(`sse predicate not met; buffer=${buffer.slice(0, 500)}`)
        if (next.done === true) throw new Error(`sse closed; buffer=${buffer.slice(0, 500)}`)
        buffer += decoder.decode(next.value, { stream: true })
      }
    },
    close() {
      controller.abort()
    },
  }
}

/**
 * Wait until `fn()` returns a truthy value.
 * @template T
 * @param {() => T|Promise<T>} fn
 * @param {number} timeoutMs
 * @param {string} label
 * @returns {Promise<T>}
 */
async function waitUntil(fn, timeoutMs, label) {
  const started = Date.now()
  for (;;) {
    const value = await fn()
    if (value) return value
    if (Date.now() - started > timeoutMs) throw new Error(`timed out waiting for ${label}`)
    await sleep(150)
  }
}

/** @param {string} text */
function sha256Base64Url(text) {
  return createHash('sha256').update(text).digest('base64url')
}

const stateDir = mkdtempSync(join(tmpdir(), 'dsh-host-c-state-'))
process.stdout.write(`[c] state ${stateDir}\n`)
let host = await startHost({ stateDir })
let origin = `http://127.0.0.1:${host.port}`
let cookie = await mintCookie(origin)
process.stdout.write(`[c] host(offline) ${origin}\n`)

/** @type {string|null} */
let bootHtml = null
/** @type {any} */
let bootManifest = null
/** @type {string} */
let sessionId = ''
/** @type {string} */
let workspaceId = ''

try {
  await check('startup prints [host] listening with the offline upstream', () => {
    assert.match(host.output(), /\[host\] listening 127\.0\.0\.1:\d+/)
    assert.match(host.output(), /modules \{.*"modules":\d+/)
  })

  // ---------------------------------------------------------------- block 1
  await check('v1 cookie is the official authority-bound dsh-auth-<sha256(authority)> value', async () => {
    const response = await fetch(`${origin}/?token=${encodeURIComponent(TOKEN)}`, { redirect: 'manual' })
    const setCookies = response.headers.getSetCookie()
    const authority = `127.0.0.1:${host.port}`
    const officialName = `dsh-auth-${sha256Base64Url(authority)}`
    const official = setCookies.find((entry) => entry.startsWith(`${officialName}=`))
    assert.ok(official !== undefined, `no ${officialName} cookie in ${setCookies.map((c) => c.split('=')[0]).join(',')}`)
    assert.match(official, /Max-Age=\d+; Path=\/; Expires=.*HttpOnly; SameSite=Strict/)
    const value = official.split(';')[0].slice(officialName.length + 1)
    const parts = value.split('.')
    assert.equal(parts.length, 3)
    assert.equal(parts[0], 'v1')
    const payload = JSON.parse(Buffer.from(parts[1], 'base64url').toString('utf8'))
    assert.equal(payload.version, 1)
    assert.equal(payload.authority, authority)
    assert.ok(payload.expiresAt > Date.now())
    // The compatibility alias is still minted for the Phase-A/B harness.
    assert.ok(setCookies.some((entry) => entry.startsWith('dsh-host-auth=')), 'compat cookie missing')
  })

  await check('GET / composes __DSH_BOOT__ locally (no upstream sync)', async () => {
    const response = await fetch(`${origin}/`, { headers: { cookie } })
    assert.equal(response.status, 200)
    assert.equal(response.headers.get('cache-control'), 'no-store')
    bootHtml = await response.text()
    assert.ok(bootHtml.includes('<base href="./">'), 'no relative base')
    assert.ok(bootHtml.includes('window.__ModuleLoader__'), 'no module-loader queue shim')
    assert.ok(bootHtml.includes('__DSH_BOOT_READY__'), 'no boot-ready script')
    assert.ok(bootHtml.includes('--dsh-boot-bg'), 'no boot background style')
    assert.ok(bootHtml.includes('globalThis["__DSH_CONTACT_CONFIG__"]'), 'no contact config')
    assert.ok(bootHtml.includes('globalThis["__DSH_DEVICES_BOOT__"]'), 'no devices boot config')
    const at = bootHtml.indexOf('globalThis["__DSH_BOOT__"]')
    assert.ok(at > 0, 'no __DSH_BOOT__ assignment')
    bootManifest = JSON.parse(bootHtml.slice(bootHtml.indexOf('=', at) + 1, bootHtml.indexOf('</script>', at)).trim().replace(/;$/, ''))
    assert.equal(typeof bootManifest.rev, 'string')
    assert.ok(Array.isArray(bootManifest.entries) && bootManifest.entries.length >= 50)
    assert.ok(bootManifest.entries.some((entry) => entry.id === '@deepseek-ai/dsh-client-modules'))
    assert.ok(Array.isArray(bootManifest.batches) && bootManifest.batches.length >= 2)
    assert.ok(bootManifest.batches.some((batch) => batch.phase === 'bootstrap'))
    assert.ok(bootManifest.batches.some((batch) => batch.phase === 'application'))
    assert.ok(bootHtml.includes('plugins/??@deepseek-ai/dsh-client-modules/client.js'), 'no bootstrap script URL')
  })

  await check('every boot batch is served by the local client-module registry', async () => {
    assert.ok(bootManifest !== null)
    for (const batch of bootManifest.batches) {
      const response = await fetch(`${origin}/${batch.url}`, { headers: { cookie, 'accept-encoding': 'identity' } })
      assert.equal(response.status, 200, `${batch.phase} batch answered ${response.status}`)
      assert.equal(response.headers.get('x-host-module'), 'registry')
      assert.equal(Number(response.headers.get('x-host-modules')), batch.entries.length)
      assert.match(response.headers.get('content-type') ?? '', /javascript/)
      const body = await response.text()
      assert.ok(body.length > 1_000, `${batch.phase} batch is suspiciously small`)
      for (const id of batch.entries) {
        // Fixture-backed bundles (the four profile plugins) carry the id in
        // single-quoted pretty-printed form; asar-backed ones use backticks.
        assert.ok(body.includes(id), `${batch.phase} batch is missing the registration for ${id}`)
      }
    }
  })

  await check('a single-module combo answers the byte-exact official registration', async () => {
    const id = '@deepseek-ai/dsh-client-ui-sidebar'
    const entry = bootManifest.entries.find((candidate) => candidate.id === id)
    const response = await fetch(`${origin}/plugins/??${id}/client.js&rev=${entry.rev}`, { headers: { cookie, 'accept-encoding': 'identity' } })
    assert.equal(response.status, 200)
    const body = await response.text()
    assert.ok(body.startsWith('\nwindow.__ModuleLoader__.load({id:`' + id + '`'))
    assert.ok(body.endsWith(`//# sourceMappingURL=??${id}/client.js.map&rev=${entry.rev}\n`))
    assert.equal(response.headers.get('cache-control'), 'no-cache')
    assert.match(response.headers.get('etag') ?? '', /^W\//)
  })

  await check('unknown client modules answer 404, never a proxy error', async () => {
    const response = await fetch(`${origin}/plugins/??nope/not-a-module/client.js`, { headers: { cookie } })
    assert.equal(response.status, 404)
    assert.equal(await response.text(), 'client module not found\n')
  })

  await check('/plugins/events is a local SSE HMR channel broadcasting rebuilt/graph', async () => {
    const sse = await openSse(`${origin}/plugins/events`, {})
    try {
      await sse.waitFor((buffer) => buffer.includes('retry:'))
      const rebuilt = await hostJson(origin, cookie, '/__host/hmr/rebuild', { id: '@deepseek-ai/dsh-client-ui-sidebar' })
      assert.equal(rebuilt.ok, true)
      assert.match(rebuilt.rebuilt.rev, /^[0-9a-f]{12}$/)
      const frame = await sse.waitFor((buffer) => buffer.includes('"type":"rebuilt"'))
      assert.ok(frame.includes(`"id":"@deepseek-ai/dsh-client-ui-sidebar"`), 'rebuilt frame names another module')
      assert.ok(frame.includes(`"rev":"${rebuilt.rebuilt.rev}"`), 'rebuilt frame carries another rev')
      assert.ok(rebuilt.clients >= 1)
      const graph = await hostJson(origin, cookie, '/__host/hmr/graph', {})
      assert.equal(graph.ok, true)
      const graphFrame = await sse.waitFor((buffer) => buffer.includes('"type":"graph"'))
      assert.ok(graphFrame.includes('"entries":'), 'graph frame has no module table')
    } finally {
      sse.close()
    }
  })

  await check('/__host/modules exposes the local registry and its 82-entry table', async () => {
    const response = await fetch(`${origin}/__host/modules`, { headers: { cookie } })
    assert.equal(response.status, 200)
    const value = await response.json()
    assert.equal(value.registry.available, true)
    assert.ok(value.registry.modules >= 50)
    assert.equal(value.registry.missing, 0)
    assert.equal(value.registry.fixtureBundles, 4)
    assert.equal(value.boot.entries.length, value.registry.modules)
  })

  // ---------------------------------------------------------------- block 2
  await check('offline session/list is an empty local index, not an error', async () => {
    const value = await apiOk(origin, cookie, 'session/list', { _request: {} })
    assert.deepEqual(value, { items: [] })
  })

  await check('offline session/create belongs to the local turn pipeline', async () => {
    const value = await apiOk(origin, cookie, 'session/create', { request: { cwd: stateDir } })
    assert.equal(typeof value.sessionId, 'string')
    assert.ok(value.sessionId.length > 0)
    assert.equal(value.agentPreset, 'standard')
    sessionId = value.sessionId
    const list = await apiOk(origin, cookie, 'session/list', { _request: {} })
    assert.ok(list.items.some((item) => item.sessionId === sessionId), 'local session is not in the index')
    const state = await apiOk(origin, cookie, 'session/state', { request: { sessionId } })
    assert.deepEqual(state, { cursor: 2, active: true, running: false, queue: [], pendingInput: [] })
  })

  await check('offline session/events replays the three opening policy events', async () => {
    const value = await apiOk(origin, cookie, 'session/events', {
      request: { address: { kind: 'session', sessionId } },
    })
    assert.equal(value.cursor, 2)
    assert.equal(value.records.length, 3)
    assert.deepEqual(value.records.map((record) => record.event.type), ['permission/preset', 'sandbox/mode', 'approval/policy'])
    assert.deepEqual(value.records.map((record) => record.event.seq), [0, 1, 2])
    assert.equal(typeof value.records[0].event.time, 'number')
    const page = await apiOk(origin, cookie, 'session/page', {
      request: { address: { kind: 'session', sessionId }, maxMessages: 1 },
    })
    assert.equal(page.records.length, 1)
    assert.equal(page.records[0].event.type, 'approval/policy')
  })

  await check('offline $events emits api-session/added for a locally created session', async () => {
    const mux = await openMux(host.port, cookie)
    try {
      mux.open('ev', '$events', {})
      const ready = await mux.waitFor((entry) => entry.type === 'item' && entry.streamId === 'ev')
      assert.equal(ready.value.type, 'ready')
      assert.ok(ready.value.clientId.startsWith('events-'))
      const created = await apiOk(origin, cookie, 'session/create', { request: { cwd: stateDir } })
      const emitted = await mux.waitFor((entry) => entry.type === 'item' && entry.value?.type === 'emit' && entry.value?.event === 'api-session/added')
      assert.ok(Array.isArray(emitted.value.args))
      assert.ok(emitted.value.args.some((row) => row.sessionId === created.sessionId))
      mux.cancel('ev')
    } finally {
      mux.close()
    }
  })

  await check('offline session/follow opens a real snapshot (cursor, records, assistantStream)', async () => {
    const mux = await openMux(host.port, cookie)
    try {
      mux.open('follow', 'session/follow', {
        request: { address: { kind: 'session', sessionId }, activate: true, assistantStream: true, maxMessages: 20 },
      })
      const frame = await mux.waitFor((entry) => entry.type === 'item' && entry.streamId === 'follow')
      assert.equal(frame.value.type, 'snapshot')
      assert.equal(frame.value.header.id, sessionId)
      assert.equal(frame.value.header.version, 4)
      assert.equal(typeof frame.value.header.createdAt, 'number')
      assert.equal(frame.value.cursor, 2)
      assert.equal(frame.value.hasMore, false)
      assert.equal(frame.value.records.length, 3)
      assert.equal(frame.value.assistantStream.revision, 0)
      assert.equal(typeof frame.value.projections.values.permissions.currentValue, 'string')
      mux.cancel('follow')
    } finally {
      mux.close()
    }
  })

  await check('offline session/prompt runs a real local turn and streams it', async () => {
    const mux = await openMux(host.port, cookie)
    try {
      mux.open('follow', 'session/follow', {
        request: { address: { kind: 'session', sessionId }, activate: true, assistantStream: true },
      })
      await mux.waitFor((entry) => entry.type === 'item' && entry.streamId === 'follow')
      const accepted = await apiOk(origin, cookie, 'session/prompt', {
        request: {
          requestId: 'c-local-turn',
          sessionId,
          mode: 'queue',
          content: [{ type: 'text', text: '请回复 LOCAL-C-SMOKE-7F2A' }],
          clientTimeZone: 'Asia/Shanghai',
        },
      })
      assert.deepEqual(accepted, { accepted: true })
      const end = await mux.waitFor((entry) => entry.type === 'item' && entry.streamId === 'follow' && entry.value?.type === 'event' && entry.value.event.type === 'turn/end', 15_000)
      assert.deepEqual(end.value.event.data.reason, { kind: 'completed' })
      const events = mux.frames
        .filter((entry) => entry.type === 'item' && entry.streamId === 'follow' && entry.value?.type === 'event')
        .map((entry) => entry.value.event)
      const types = events.map((event) => event.type)
      assert.ok(types.includes('turn/start'))
      assert.ok(types.includes('user/message'))
      assert.ok(types.includes('assistant/message'))
      assert.ok(types.indexOf('turn/start') < types.indexOf('user/message'))
      assert.ok(types.indexOf('user/message') < types.indexOf('assistant/message'))
      assert.ok(types.indexOf('assistant/message') < types.indexOf('turn/end'))
      const seqs = events.map((event) => event.seq)
      assert.deepEqual(seqs, [...seqs].sort((left, right) => left - right), 'event seqs are not monotonic')
      assert.equal(new Set(seqs).size, seqs.length, 'event seqs contain duplicates')
      const user = events.find((event) => event.type === 'user/message')
      const assistant = events.find((event) => event.type === 'assistant/message')
      assert.equal(user.surfaceOp, 'append')
      assert.equal(assistant.surfaceOp, 'append')
      assert.equal(user.data.content[0].text, '请回复 LOCAL-C-SMOKE-7F2A')
      assert.ok(assistant.data.message.content[0].text.includes('LOCAL-C-SMOKE-7F2A'))
      assert.equal(assistant.data.message.role, 'assistant')
      assert.deepEqual(assistant.data.stream, [])
      mux.cancel('follow')
    } finally {
      mux.close()
    }
  })

  await check('offline session/state and session/wait reflect the finished turn', async () => {
    const state = await apiOk(origin, cookie, 'session/state', { request: { sessionId } })
    assert.equal(state.running, false)
    assert.ok(state.cursor >= 10, `cursor did not advance: ${state.cursor}`)
    assert.equal(state.active, true)
    const wait = await apiOk(origin, cookie, 'session/wait', { request: { sessionId, timeoutMs: 5_000, afterSeq: 2 } })
    assert.equal(wait.reason, 'idle')
    assert.equal(wait.state.running, false)
    assert.ok(wait.output.records.some((record) => record.event.type === 'assistant/message'))
  })

  await check('offline session/events replays the local conversation with stable seqs', async () => {
    const value = await apiOk(origin, cookie, 'session/events', {
      request: { address: { kind: 'session', sessionId } },
    })
    const types = value.records.map((record) => record.event.type)
    assert.ok(types.includes('user/message'))
    assert.ok(types.includes('assistant/message'))
    const assistant = value.records.find((record) => record.event.type === 'assistant/message')
    assert.ok(assistant.event.data.message.content[0].text.includes('LOCAL-C-SMOKE-7F2A'))
    const cursor = value.cursor
    const before = await apiOk(origin, cookie, 'session/events', {
      request: { address: { kind: 'session', sessionId }, beforeSeq: cursor },
    })
    assert.ok(before.records.every((record) => record.event.seq < cursor))
    assert.equal(before.hasMore, true)
  })

  await check('offline session/rename and session/cancel answer locally', async () => {
    const renamed = await apiOk(origin, cookie, 'session/rename', { request: { sessionId, title: 'C 本地会话' } })
    assert.equal(renamed.title, 'C 本地会话')
    const list = await apiOk(origin, cookie, 'session/list', { _request: {} })
    const row = list.items.find((item) => item.sessionId === sessionId)
    assert.equal(row.projections.values.title, 'C 本地会话')
    const cancelled = await apiOk(origin, cookie, 'session/cancel', { request: { sessionId } })
    assert.deepEqual(cancelled, { accepted: true })
    const error = await apiError(origin, cookie, 'session/state', { request: { sessionId: 'session-does-not-exist' } })
    assert.equal(error.code, 'session/not-found')
  })

  // ---------------------------------------------------------------- block 3
  await check('workspace/create answers the official shape and emits upsert', async () => {
    const mux = await openMux(host.port, cookie)
    try {
      mux.open('ws', 'workspace/follow', {})
      const baseline = await mux.waitFor((entry) => entry.type === 'item' && entry.streamId === 'ws')
      assert.equal(baseline.value.type, 'baseline')
      const created = await apiOk(origin, cookie, 'workspace/create', { request: { path: stateDir } })
      assert.equal(typeof created.workspace.workspaceId, 'string')
      assert.equal(created.workspace.path, stateDir)
      assert.equal(created.created, true)
      assert.deepEqual(created.workspace.sessionIds, [])
      workspaceId = created.workspace.workspaceId
      const frame = await mux.waitFor((entry) => entry.type === 'item' && entry.streamId === 'ws' && entry.value?.type === 'upsert')
      assert.equal(frame.value.workspace.workspaceId, workspaceId)
      const again = await apiOk(origin, cookie, 'workspace/create', { request: { path: stateDir } })
      assert.equal(again.created, false)
      assert.equal(again.workspace.workspaceId, workspaceId)
      const invalid = await apiError(origin, cookie, 'workspace/create', { request: { path: join(stateDir, 'does-not-exist') } })
      assert.equal(invalid.code, 'workspace/invalid-path')
      mux.cancel('ws')
    } finally {
      mux.close()
    }
  })

  await check('workspace/rename, insertBefore, insertSessionBefore emit their frames', async () => {
    const mux = await openMux(host.port, cookie)
    try {
      mux.open('ws', 'workspace/follow', {})
      await mux.waitFor((entry) => entry.type === 'item' && entry.streamId === 'ws')
      const renamed = await apiOk(origin, cookie, 'workspace/rename', { request: { workspaceId, title: 'C 工作区' } })
      assert.equal(renamed.workspace.title, 'C 工作区')
      const upsert = await mux.waitFor((entry) => entry.type === 'item' && entry.streamId === 'ws' && entry.value?.type === 'upsert' && entry.value.workspace.title === 'C 工作区')
      assert.equal(upsert.value.workspace.workspaceId, workspaceId)
      const secondPath = join(stateDir, 'second-workspace')
      mkdirSync(secondPath, { recursive: true })
      const second = await apiOk(origin, cookie, 'workspace/create', { request: { path: secondPath } })
      const ordered = await apiOk(origin, cookie, 'workspace/insertBefore', { request: { workspaceId: second.workspace.workspaceId, beforeWorkspaceId: workspaceId } })
      assert.equal(ordered.workspaceIds[0], second.workspace.workspaceId)
      assert.equal(ordered.workspaceIds.length, 2)
      const order = await mux.waitFor((entry) => entry.type === 'item' && entry.streamId === 'ws' && entry.value?.type === 'order')
      assert.deepEqual(order.value.workspaceIds, ordered.workspaceIds)
      const inserted = await apiOk(origin, cookie, 'workspace/insertSessionBefore', { request: { workspaceId, sessionId } })
      assert.deepEqual(inserted.workspace.sessionIds, [sessionId])
      const sessionUpsert = await mux.waitFor((entry) => entry.type === 'item' && entry.streamId === 'ws' && entry.value?.type === 'upsert' && entry.value.workspace.sessionIds.includes(sessionId))
      assert.equal(sessionUpsert.value.workspace.workspaceId, workspaceId)
      const missing = await apiError(origin, cookie, 'workspace/insertSessionBefore', { request: { workspaceId: 'workspace-missing', sessionId } })
      assert.equal(missing.code, 'workspace/not-found')
      await apiOk(origin, cookie, 'workspace/delete', { request: { workspaceId: second.workspace.workspaceId } })
      const remove = await mux.waitFor((entry) => entry.type === 'item' && entry.streamId === 'ws' && entry.value?.type === 'remove')
      assert.equal(remove.value.workspaceId, second.workspace.workspaceId)
      mux.cancel('ws')
    } finally {
      mux.close()
    }
  })

  await check('workspace archive/unarchive/pin/unpin answer the id lists and emit frames', async () => {
    const mux = await openMux(host.port, cookie)
    try {
      mux.open('ws', 'workspace/follow', {})
      await mux.waitFor((entry) => entry.type === 'item' && entry.streamId === 'ws')
      const archived = await apiOk(origin, cookie, 'workspace/archiveSession', { request: { sessionId, stopActivity: true } })
      assert.ok(archived.archivedSessionIds.includes(sessionId))
      const archivedFrame = await mux.waitFor((entry) => entry.type === 'item' && entry.streamId === 'ws' && entry.value?.type === 'archived')
      assert.ok(archivedFrame.value.archivedSessionIds.includes(sessionId))
      const pinned = await apiOk(origin, cookie, 'workspace/pinSession', { request: { sessionId } })
      assert.ok(pinned.pinnedSessionIds.includes(sessionId))
      const pinnedFrame = await mux.waitFor((entry) => entry.type === 'item' && entry.streamId === 'ws' && entry.value?.type === 'pinned')
      assert.ok(pinnedFrame.value.pinnedSessionIds.includes(sessionId))
      const unarchived = await apiOk(origin, cookie, 'workspace/unarchiveSession', { request: { sessionId } })
      assert.ok(!unarchived.archivedSessionIds.includes(sessionId))
      const unpinned = await apiOk(origin, cookie, 'workspace/unpinSession', { request: { sessionId } })
      assert.ok(!unpinned.pinnedSessionIds.includes(sessionId))
      const defaults = await apiEnvelope(origin, cookie, 'workspace/initializeDefault', {})
      assert.equal(defaults.result.ok, true)
      assert.equal(defaults.result.value, undefined, 'initializeDefault must be a no-op when the registry is not empty')
      const missing = await apiError(origin, cookie, 'workspace/delete', { request: { workspaceId: 'workspace-missing' } })
      assert.equal(missing.code, 'workspace/not-found')
      mux.cancel('ws')
    } finally {
      mux.close()
    }
  })

  // ---------------------------------------------------------------- block 4
  await check('degraded panels answer valid shapes, never method-unavailable', async () => {
    const commands = await apiOk(origin, cookie, 'commands/list', { agentId: sessionId })
    assert.ok(Array.isArray(commands) && commands.length >= 6)
    assert.ok(commands.every((command) => typeof command.definitionId === 'string' && typeof command.name === 'string' && typeof command.description === 'string'))
    assert.ok(commands.some((command) => command.name === 'compact'))
    const skills = await apiOk(origin, cookie, 'skills/list', { request: { sessionId } })
    assert.ok(Array.isArray(skills.skills) && skills.skills.length >= 8)
    assert.ok(skills.skills.every((skill) => typeof skill.name === 'string' && typeof skill.description === 'string'))
    const providers = await apiOk(origin, cookie, 'llm/listProviders', {})
    assert.ok(Array.isArray(providers) && providers.some((provider) => provider.id === 'deepseek-account'))
    assert.ok(providers.every((provider) => typeof provider.id === 'string' && typeof provider.name === 'string'))
    const configurable = await apiOk(origin, cookie, 'llm/listConfigurableProviders', {})
    assert.ok(Array.isArray(configurable) && configurable.length >= 2)
    assert.ok(configurable.every((provider) => typeof provider.provider === 'string' && typeof provider.settingsNs === 'string'))
    assert.deepEqual(await apiOk(origin, cookie, 'schedule/catalog', {}), [])
    assert.deepEqual(await apiOk(origin, cookie, 'dynamicCordisRunner/inventory', {}), [])
    assert.equal(await apiOk(origin, cookie, 'dynamicCordisRunner/syncInspectManifest', { providers: [] }), null)
    const inventory = await apiOk(origin, cookie, 'pluginInventory/list', {})
    assert.equal(inventory.managementAvailable, true)
    assert.ok(inventory.entries.length >= 50)
    const plugins = await apiOk(origin, cookie, 'pluginManager/listPlugins', {})
    assert.ok(Array.isArray(plugins) && plugins.length >= 50)
    const bundles = await apiOk(origin, cookie, 'pluginManager/listBundles', {})
    assert.equal(bundles.length, 1)
    assert.ok(bundles[0].rows.length >= 50)
    const stats = await (await fetch(`${origin}/__host/stats`, { headers: { cookie } })).json()
    for (const method of ['commands/list', 'skills/list', 'llm/listProviders', 'llm/listConfigurableProviders', 'schedule/catalog', 'dynamicCordisRunner/inventory', 'dynamicCordisRunner/syncInspectManifest', 'pluginInventory/list', 'pluginManager/listPlugins', 'pluginManager/listBundles']) {
      const counter = stats.api[method]
      assert.ok(counter !== undefined, `${method} was never counted`)
      assert.ok((counter.local ?? 0) >= 1, `${method} was not answered locally`)
      assert.equal(counter.blocked ?? 0, 0, `${method} was blocked`)
    }
  })

  await check('degraded panel streams open with whole-set frames', async () => {
    const mux = await openMux(host.port, cookie)
    try {
      mux.open('acct', 'account/watch', {})
      mux.open('term', 'terminal/watch', { sessionId })
      mux.open('jobs', 'job/list', { request: { sessionId } })
      const account = await mux.waitFor((entry) => entry.type === 'item' && entry.streamId === 'acct')
      assert.equal(account.value.type, 'snapshot')
      assert.equal(account.value.state.status, 'signed-out')
      assert.equal(typeof account.value.state.links.usageUrl, 'string')
      assert.equal(account.value.state.attempt, null)
      const terminal = await mux.waitFor((entry) => entry.type === 'item' && entry.streamId === 'term')
      assert.deepEqual(terminal.value, [])
      const jobs = await mux.waitFor((entry) => entry.type === 'item' && entry.streamId === 'jobs')
      assert.deepEqual(jobs.value, { type: 'rows', jobs: [] })
      // The streams are watches: they stay open after their opening frame.
      await sleep(300)
      assert.ok(mux.frames.every((entry) => entry.type !== 'end'), 'a panel watch stream ended on its own')
      mux.cancel('acct')
      mux.cancel('term')
      mux.cancel('jobs')
    } finally {
      mux.close()
    }
  })

  await check('settings/describe and settings/mutate keep the shell chrome state locally', async () => {
    const before = await apiOk(origin, cookie, 'settings/describe', {})
    assert.equal(before.writable, true)
    assert.equal(before.hasDocument, true)
    assert.ok(Array.isArray(before.namespaces))
    const view = await apiOk(origin, cookie, 'settings/mutate', {
      ns: 'ui-settings-general',
      ops: [{ op: 'set', path: ['welcomeNoticeVersion'], value: '2026-09-28.1' }],
    })
    assert.equal(view.ns, 'ui-settings-general')
    assert.equal(view.applies, 'live')
    assert.equal(view.user.welcomeNoticeVersion, '2026-09-28.1')
    assert.ok(view.revision >= 1)
    const after = await apiOk(origin, cookie, 'settings/describe', {})
    const namespace = after.namespaces.find((entry) => entry.ns === 'ui-settings-general')
    assert.ok(namespace !== undefined)
    assert.equal(namespace.user.welcomeNoticeVersion, '2026-09-28.1')
    assert.equal(namespace.revision, view.revision)
  })

  // ---------------------------------------------------------------- block 5
  await check('trust fence rejects a foreign Host, Origin and cross-site request with 403', async () => {
    const body = JSON.stringify({ type: 'client-request', rpcId: 'fence', method: 'session/list', payload: { args: { _request: {} } } })
    const foreignHost = await rawRequest(host.port, {
      method: 'POST',
      path: '/api/session/list',
      headers: { 'content-type': 'application/json', cookie, host: 'evil.example', 'content-length': String(Buffer.byteLength(body)) },
      body,
    })
    assert.equal(foreignHost.status, 403)
    assert.equal(foreignHost.body, 'forbidden')
    const foreignOrigin = await rawRequest(host.port, {
      method: 'POST',
      path: '/api/session/list',
      headers: { 'content-type': 'application/json', cookie, origin: 'http://evil.example', 'content-length': String(Buffer.byteLength(body)) },
      body,
    })
    assert.equal(foreignOrigin.status, 403)
    const crossSite = await rawRequest(host.port, {
      method: 'POST',
      path: '/api/session/list',
      headers: { 'content-type': 'application/json', cookie, 'sec-fetch-site': 'cross-site', 'content-length': String(Buffer.byteLength(body)) },
      body,
    })
    assert.equal(crossSite.status, 403)
    const sameOrigin = await rawRequest(host.port, {
      method: 'POST',
      path: '/api/session/list',
      headers: { 'content-type': 'application/json', cookie, origin, 'content-length': String(Buffer.byteLength(body)) },
      body,
    })
    assert.equal(sameOrigin.status, 200)
    const upgrade = await rawUpgrade(host.port, { cookie, host: 'evil.example' })
    assert.equal(upgrade.status, 403)
  })

  await check('the v1 cookie is bound to its authority (another Host header is 401)', async () => {
    const response = await rawRequest(host.port, { method: 'GET', path: '/', headers: { cookie, host: `127.0.0.1:${host.port + 1}` } })
    assert.equal(response.status, 401)
    assert.match(response.body, /authentication required/i)
    // Both minted cookies (official + compat) must be tampered: one valid cookie
    // is enough to authenticate.
    const tamperedCookie = cookie.split('; ').map((pair) => {
      const eq = pair.indexOf('=')
      const name = pair.slice(0, eq)
      const value = pair.slice(eq + 1)
      return `${name}=${value.slice(0, -1)}${value.endsWith('A') ? 'B' : 'A'}`
    }).join('; ')
    const tampered = await rawRequest(host.port, {
      method: 'GET',
      path: '/',
      headers: { cookie: tamperedCookie },
    })
    assert.equal(tampered.status, 401)
    const accepted = await rawRequest(host.port, { method: 'GET', path: '/', headers: { cookie } })
    assert.equal(accepted.status, 200)
  })

  await check('GET /connect mints a v2 Peer credential and one socket owns it', async () => {
    const response = await fetch(`${origin}/connect?token=${encodeURIComponent(TOKEN)}&interactions=answer`, { redirect: 'manual' })
    assert.equal(response.status, 302)
    assert.equal(response.headers.get('location'), './api/remote.mux')
    const setCookies = response.headers.getSetCookie()
    const authority = `127.0.0.1:${host.port}`
    const officialName = `dsh-auth-${sha256Base64Url(authority)}`
    const official = setCookies.find((entry) => entry.startsWith(`${officialName}=`))
    assert.ok(official !== undefined)
    const value = official.split(';')[0].slice(officialName.length + 1)
    const payload = JSON.parse(Buffer.from(value.split('.')[1], 'base64url').toString('utf8'))
    assert.equal(payload.version, 2)
    assert.match(payload.id, /^peer-/)
    const v2Cookie = setCookies.map((entry) => entry.split(';')[0]).join('; ')
    const list = await apiOk(origin, v2Cookie, 'session/list', { _request: {} })
    assert.ok(Array.isArray(list.items))
    const first = await rawUpgrade(host.port, { cookie: v2Cookie })
    assert.equal(first.status, 101)
    const second = await rawUpgrade(host.port, { cookie: v2Cookie })
    assert.equal(second.status, 409, 'a v2 Peer must not own two mux sockets')
    first.socket?.destroy()
    const bad = await fetch(`${origin}/connect?token=${encodeURIComponent(TOKEN)}&interactions=answer&interactions=none`, { redirect: 'manual' })
    assert.equal(bad.status, 400)
  })

  await check('mux heartbeat pings an idle socket and terminates one that never pongs', async () => {
    const upgrade = await rawUpgrade(host.port, { cookie })
    assert.equal(upgrade.status, 101)
    const socket = upgrade.socket
    assert.ok(socket !== null)
    /** @type {Buffer[]} */
    const received = []
    /** @type {boolean} */
    let closed = false
    socket.on('data', (chunk) => received.push(Buffer.from(chunk)))
    socket.on('close', () => { closed = true })
    const started = Date.now()
    let pinged = false
    while (Date.now() - started < 3_000) {
      const bytes = Buffer.concat(received)
      // Server frames are unmasked: the low nibble of the first byte is the opcode.
      pinged = pinged || bytes.includes(Buffer.from([0x89, 0x00]))
      if (pinged) break
      await sleep(100)
    }
    assert.ok(pinged, 'the Host never sent a WebSocket Ping')
    await waitUntil(() => closed, 8_000, 'heartbeat termination')
    socket.destroy()
  })

  await check('permessage-deflate is negotiated and large frames round-trip', async () => {
    const mux = await openMux(host.port, cookie)
    try {
      assert.match(mux.ws.extensions ?? '', /permessage-deflate/)
      const long = 'X'.repeat(2_400)
      await apiOk(origin, cookie, 'session/prompt', {
        request: { requestId: 'c-long', sessionId, mode: 'queue', content: [{ type: 'text', text: long }] },
      })
      await waitUntil(async () => {
        const value = await apiOk(origin, cookie, 'session/events', { request: { address: { kind: 'session', sessionId } } })
        return value.records.some((record) => record.event.type === 'assistant/message' && record.event.data.message.content[0].text.length > 2_000)
      }, 10_000, 'long local reply')
      mux.open('follow', 'session/follow', { request: { address: { kind: 'session', sessionId }, activate: true, assistantStream: true } })
      const frame = await mux.waitFor((entry) => entry.type === 'item' && entry.streamId === 'follow')
      assert.equal(frame.value.type, 'snapshot')
      assert.ok(frame.value.records.length >= 10)
      assert.ok(JSON.stringify(frame.value).length > 2_400, 'the deflated snapshot was suspiciously small')
      const assistant = frame.value.records.find((record) => record.event.type === 'assistant/message' && record.event.data.message.content[0].text.length > 2_000)
      assert.ok(assistant !== undefined, 'the long assistant record did not survive the deflate codec')
      mux.cancel('follow')
    } finally {
      mux.close()
    }
  })

  await check('static assets support If-None-Match, HEAD, Range and gzip', async () => {
    const html = bootHtml ?? ''
    const assetPath = /src="\.\/(assets\/[^"]+)"/.exec(html)?.[1]
    assert.ok(assetPath !== undefined, 'the composed shell names no asset')
    const first = await fetch(`${origin}/${assetPath}`, { headers: { cookie } })
    assert.equal(first.status, 200)
    assert.equal(first.headers.get('cache-control'), 'no-cache')
    const etag = first.headers.get('etag')
    assert.match(etag ?? '', /^W\//)
    await first.arrayBuffer()
    const conditional = await fetch(`${origin}/${assetPath}`, { headers: { cookie, 'if-none-match': etag } })
    assert.equal(conditional.status, 304)
    const head = await fetch(`${origin}/${assetPath}`, { method: 'HEAD', headers: { cookie } })
    assert.equal(head.status, 200)
    assert.ok(Number(head.headers.get('content-length')) > 0)
    assert.equal((await head.arrayBuffer()).byteLength, 0)
    const range = await fetch(`${origin}/${assetPath}`, { headers: { cookie, range: 'bytes=0-15' } })
    assert.equal(range.status, 206)
    assert.match(range.headers.get('content-range') ?? '', /^bytes 0-15\/\d+$/)
    assert.equal((await range.arrayBuffer()).byteLength, 16)
    const invalid = await fetch(`${origin}/${assetPath}`, { headers: { cookie, range: 'bytes=99999999-' } })
    assert.equal(invalid.status, 416)
    const gzipped = await fetch(`${origin}/${assetPath}`, { headers: { cookie, 'accept-encoding': 'gzip' } })
    assert.equal(gzipped.status, 200)
    assert.equal(gzipped.headers.get('content-encoding'), 'gzip')
    assert.match(gzipped.headers.get('vary') ?? '', /accept-encoding/)
    assert.ok((await gzipped.arrayBuffer()).byteLength > 0)
  })

  await check('unimplemented endpoints still answer gateway/method-unavailable', async () => {
    const error = await apiError(origin, cookie, 'forgePanel/refresh', { request: { sessionId } })
    assert.equal(error.code, 'gateway/method-unavailable')
  })

  await check('the counter table proves local answers, registry bundles and fence hits', async () => {
    const stats = await (await fetch(`${origin}/__host/stats`, { headers: { cookie } })).json()
    writeFileSync(join(repoRoot, 'artifacts', 'host-c-stats.json'), `${JSON.stringify(stats, null, 2)}\n`)
    assert.ok(stats.moduleBundles >= 2, `moduleBundles=${stats.moduleBundles}`)
    assert.ok(stats.moduleBundleEntries >= 50, `moduleBundleEntries=${stats.moduleBundleEntries}`)
    assert.ok(stats.moduleBundleBytes > 1_000_000, `moduleBundleBytes=${stats.moduleBundleBytes}`)
    assert.ok(stats.hmrConnections >= 1)
    assert.ok(stats.fenceRejections >= 4)
    assert.equal(stats.apiPeersMinted, 1)
    assert.ok(stats.api['session/create'].local >= 2, 'session/create was not answered locally')
    assert.equal(stats.api['session/create'].forwarded, 0, 'offline session/create must not be forwarded')
    assert.ok(stats.api['session/prompt'].local >= 1)
    assert.equal(stats.api['session/prompt'].forwarded, 0)
    assert.ok(stats.api['workspace/create'].local >= 1)
    assert.ok(stats.streams['session/follow'].local >= 1)
    assert.ok(stats.streams['account/watch'].local >= 1)
    assert.ok(stats.state.turns >= 2)
    assert.equal(stats.state.shellCached, false, 'the composed shell must not depend on a cached upstream document')
    assert.equal(stats.modules.available, true)
    assert.equal(stats.modules.missing, 0)
  })

  // ------------------------------------------------- restart persistence
  await check('the local conversation survives a Host restart', async () => {
    const eventsBefore = await apiOk(origin, cookie, 'session/events', { request: { address: { kind: 'session', sessionId } } })
    await stopHost(host.child)
    host = await startHost({ stateDir })
    origin = `http://127.0.0.1:${host.port}`
    cookie = await mintCookie(origin)
    const value = await apiOk(origin, cookie, 'session/events', { request: { address: { kind: 'session', sessionId } } })
    assert.equal(value.cursor, eventsBefore.cursor)
    assert.equal(value.records.length, eventsBefore.records.length)
    const assistant = value.records.find((record) => record.event.type === 'assistant/message' && record.event.data.message.content[0].text.includes('LOCAL-C-SMOKE-7F2A'))
    assert.ok(assistant !== undefined, 'the local reply did not survive the restart')
    const list = await apiOk(origin, cookie, 'session/list', { _request: {} })
    assert.ok(list.items.some((item) => item.sessionId === sessionId))
    const mux = await openMux(host.port, cookie)
    try {
      mux.open('ws', 'workspace/follow', {})
      const frame = await mux.waitFor((entry) => entry.type === 'item' && entry.streamId === 'ws')
      assert.ok(frame.value.value.items.some((item) => item.workspaceId === workspaceId))
    } finally {
      mux.close()
    }
    const settings = await apiOk(origin, cookie, 'settings/describe', {})
    const namespace = settings.namespaces.find((entry) => entry.ns === 'ui-settings-general')
    assert.equal(namespace.user.welcomeNoticeVersion, '2026-09-28.1')
  })
} finally {
  await stopHost(host.child)
  if (process.env.DSH_KEEP_STATE !== '1') rmSync(stateDir, { recursive: true, force: true })
}

process.stdout.write(`\n[c] ${passed} passed, ${failed} failed\n`)
if (failed > 0) {
  process.stdout.write('--- last host output ---\n')
  process.stdout.write(host.output())
  process.exit(1)
}
process.exit(0)
