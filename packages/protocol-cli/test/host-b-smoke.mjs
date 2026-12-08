#!/usr/bin/env node
/**
 * Phase-B smoke: the hot path answered by *this* Host, with and without an
 * upstream.
 *
 * Two phases over one throwaway state directory:
 *
 *  Phase 1 - upstream online (the real Host, cookie from `DSH_COOKIE` or the
 *  dsh-cli jar):
 *    - the one-shot sync lands the registry, the session index, the six boot
 *      enumerations, the shell document and every plugin bundle;
 *    - each of the six enumerations is answered locally (`stats.api[*].local`,
 *      never `forwarded`) and shape-checked field by field;
 *    - `session/list`'s id set equals the upstream Host's, field-for-field;
 *    - `workspace/follow`'s baseline counts equal the upstream baseline and the
 *      local `upsert`/`remove`/`order`/`archived`/`pinned` frames arrive on the
 *      open stream with the documented shapes;
 *    - `session/control` opens with a `baseline`, `session/follow` with a
 *      `snapshot`, `$events` with a local `ready`.
 *
 *  Phase 2 - the same state directory, `--upstream http://127.0.0.1:1` (closed):
 *    - all six enumerations still answer, from cache;
 *    - `session/list` and the `workspace/follow` baseline still answer, counts
 *      unchanged;
 *    - the shell document is served from cache and one boot plugin bundle comes
 *      back from the plugin cache (`x-host-cache: plugin`);
 *    - every upstream-bound `session/*` call answers `host/upstream-unavailable`
 *      (unary envelope and mux `error` frame), and `$events` still says `ready`.
 *
 * Exits 3 when there is no upstream credential: phase 2 needs a warm cache, so
 * the interesting assertions cannot be made. Pass `--state-dir <dir>` to reuse a
 * warmed directory instead.
 */

import assert from 'node:assert/strict'
import { spawn } from 'node:child_process'
import { mkdtempSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'

import { DshClient } from '../src/client.mjs'
import { cookieHeader } from '../src/creds.mjs'
import { loadCreds } from '../src/creds-store.mjs'

const here = dirname(fileURLToPath(import.meta.url))
const repoRoot = join(here, '..')
const hostBin = join(repoRoot, 'bin', 'dsh-host.mjs')
const DEAD_UPSTREAM = 'http://127.0.0.1:1'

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
    process.stdout.write(`[b] PASS ${name}\n`)
  } catch (error) {
    failed += 1
    process.stdout.write(`[b] FAIL ${name}: ${error?.stack ?? error}\n`)
  }
}

/**
 * Resolve the upstream credential like `bin/dsh-host.mjs` does.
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
 * @param {{token: string, upstream: string, upstreamCookie: string, stateDir: string, sync?: boolean}} options
 * @returns {Promise<{child: any, port: number, output: () => string}>}
 */
async function startHost({ token, upstream, upstreamCookie, stateDir, sync = true }) {
  const args = [hostBin, '--port', '0', '--token', token, '--upstream', upstream, '--state-dir', stateDir]
  if (!sync) args.push('--no-sync')
  const child = spawn(process.execPath, args, {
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

/**
 * @param {any} child
 */
async function stopHost(child) {
  child.kill()
  await new Promise((resolve) => {
    child.once('exit', resolve)
    setTimeout(resolve, 3_000).unref?.()
  })
}

/**
 * @param {string} origin
 * @param {string} token
 * @returns {Promise<string>} cookie header value
 */
async function mintCookie(origin, token) {
  const response = await fetch(`${origin}/?token=${encodeURIComponent(token)}`, { redirect: 'manual' })
  assert.equal(response.status, 303)
  const cookie = (response.headers.get('set-cookie') ?? '').split(';')[0]
  assert.ok(cookie.startsWith('dsh-host-auth='), 'token exchange did not mint dsh-host-auth')
  return cookie
}

/**
 * @param {string} origin
 * @param {string} cookie
 * @param {string} method
 * @param {Record<string, unknown>} args
 * @param {string} [rpcId]
 * @returns {Promise<any>} the raw envelope
 */
async function apiEnvelope(origin, cookie, method, args, rpcId = `b-${Math.random().toString(36).slice(2)}`) {
  const response = await fetch(`${origin}/api/${method}`, {
    method: 'POST',
    headers: { 'content-type': 'application/json', cookie },
    body: JSON.stringify({ type: 'client-request', rpcId, method, payload: { args } }),
  })
  assert.equal(response.status, 200, `${method} answered HTTP ${response.status}`)
  const envelope = await response.json()
  assert.equal(envelope.type, 'server-response')
  assert.equal(envelope.rpcId, rpcId, `${method} did not echo the caller rpcId`)
  return envelope
}

/**
 * @param {string} origin
 * @param {string} cookie
 * @param {string} method
 * @param {Record<string, unknown>} args
 * @param {string} [rpcId]
 * @returns {Promise<any>} the value (asserts ok)
 */
async function apiOk(origin, cookie, method, args, rpcId) {
  const envelope = await apiEnvelope(origin, cookie, method, args, rpcId)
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
 * @param {Record<string, unknown>} body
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
 * Open one browser-style mux socket.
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
    open: (streamId, endpoint, args = {}) => ws.send(JSON.stringify({
      type: 'open',
      streamId,
      endpoint,
      payload: { args },
    })),
    cancel: (streamId) => { try { ws.send(JSON.stringify({ type: 'cancel', streamId })) } catch { /* closed */ } },
    close: () => { try { ws.close() } catch { /* already closed */ } },
  }
}

/**
 * First frame of one upstream stream (read-through comparison).
 * @param {DshClient} client
 * @param {string} endpoint
 * @param {Record<string, unknown>} args
 */
async function upstreamFirstFrame(client, endpoint, args = {}) {
  const iterator = client.stream(endpoint, args)[Symbol.asyncIterator]()
  try {
    const next = await iterator.next()
    return next.done === true ? null : next.value
  } finally {
    await iterator.return?.()
  }
}

const credential = upstreamCredential()
if (credential.cookie.length === 0) {
  process.stderr.write('[b] no upstream cookie: run `node bin/dsh-cli.mjs auth` or set DSH_COOKIE\n')
  process.exit(3)
}

const token = 'host-b-smoke-token'
const stateDir = mkdtempSync(join(tmpdir(), 'dsh-host-b-state-'))
const upstreamClient = new DshClient({ baseUrl: credential.baseUrl, cookie: credential.cookie, timeoutMs: 30_000 })

process.stdout.write(`[b] state ${stateDir}\n`)
let host = await startHost({ token, upstream: credential.baseUrl, upstreamCookie: credential.cookie, stateDir })
let origin = `http://127.0.0.1:${host.port}`
process.stdout.write(`[b] host(online) ${origin}\n`)
let cookie = await mintCookie(origin, token)

/** @type {Record<string, any>} */
const cachedEnums = {}
/** @type {string[]} */
let sessionIds = []
/** @type {{workspaces: number, sessions: number, archived: number}} */
const counts = { workspaces: 0, sessions: 0, archived: 0 }

try {
  await check('startup prints [host] listening', () => {
    assert.match(host.output(), /\[host\] listening 127\.0\.0\.1:\d+/)
  })

  await check('one-shot sync lands sessions, workspaces, enums and shell assets', async () => {
    const result = await hostJson(origin, cookie, '/__host/sync', { assets: true })
    assert.equal(result.ok, true)
    assert.ok(result.state.sessions > 100, `expected >100 indexed sessions, got ${result.state.sessions}`)
    assert.ok(result.state.workspaces >= 1, 'no workspace landed in the registry')
    assert.ok(result.state.enums >= 6, `expected the six boot enumerations cached, got ${result.state.enums}`)
    assert.equal(result.state.shellCached, true, 'the shell document was not cached')
    assert.ok(result.report.shell.startsWith('ok'), `shell sync: ${result.report.shell}`)
    assert.match(result.report.shell, /plugins=(\d+)/)
  })

  for (const [method, args] of [
    ['settings/describe', {}],
    ['agentPresets/list', {}],
    ['credentials/describe', { refs: ['DEEPSEEK_API_KEY'] }],
    ['web/listProviders', {}],
    ['session/modelCatalog', {}],
    ['permissionPresets/catalog', {}],
  ]) {
    await check(`local ${method} answers with the real shape`, async () => {
      const value = await apiOk(origin, cookie, method, args)
      cachedEnums[method] = value
      if (method === 'settings/describe') {
        assert.equal(typeof value.writable, 'boolean')
        assert.equal(typeof value.hasDocument, 'boolean')
        assert.ok(Array.isArray(value.namespaces) && value.namespaces.length >= 1)
        assert.ok(value.namespaces.every((ns) => typeof ns.ns === 'string' && typeof ns.revision === 'number'))
      }
      if (method === 'agentPresets/list') {
        assert.ok(Array.isArray(value.presets) && value.presets.length >= 1)
        assert.equal(value.presets.filter((preset) => preset.isDefault === true).length, 1)
      }
      if (method === 'credentials/describe') {
        assert.deepEqual(Object.keys(value), ['DEEPSEEK_API_KEY'])
        const entry = value.DEEPSEEK_API_KEY
        assert.equal(typeof entry.configured, 'boolean')
        assert.equal(typeof entry.writable, 'boolean')
        assert.equal(typeof entry.source, 'string')
        // The cache is scrubbed for disk, so even a warm answer never carries key material.
        assert.equal(entry.masked, null, 'credentials/describe must not persist the masked key')
      }
      if (method === 'web/listProviders') {
        assert.ok(Array.isArray(value.search) && Array.isArray(value.fetch))
        assert.ok(value.search.length >= 1 && value.fetch.length >= 1)
      }
      if (method === 'session/modelCatalog') {
        assert.ok(value.default !== null && typeof value.default.provider === 'string')
        assert.ok(Array.isArray(value.routableProviders))
        assert.ok(Array.isArray(value.groups) && value.groups.length >= 1)
        assert.ok(value.groups.every((group) => typeof group.id === 'string' && Array.isArray(group.models)))
        assert.ok(Array.isArray(value.failures))
      }
      if (method === 'permissionPresets/catalog') {
        assert.ok(Array.isArray(value.options) && value.options.length >= 1)
        assert.ok(value.options.every((option) => typeof option.value === 'string' && typeof option.name === 'string'))
        assert.equal(typeof value.defaultPreset, 'string')
      }
    })
  }

  await check('boot enumerations are served locally (local counter, zero forwards)', async () => {
    const stats = await (await fetch(`${origin}/__host/stats`, { headers: { cookie } })).json()
    for (const method of [
      'settings/describe',
      'agentPresets/list',
      'credentials/describe',
      'web/listProviders',
      'session/modelCatalog',
      'permissionPresets/catalog',
    ]) {
      const counter = stats.api[method]
      assert.ok(counter !== undefined, `${method} was never counted`)
      assert.ok(counter.local >= 1, `${method} was not counted as local: ${JSON.stringify(counter)}`)
      assert.equal(counter.forwarded, 0, `${method} still forwarded upstream: ${JSON.stringify(counter)}`)
    }
  })

  await check('session/list id set and count equal the upstream Host', async () => {
    const local = await apiOk(origin, cookie, 'session/list', { _request: {} })
    sessionIds = local.items.map((item) => item.sessionId)
    assert.ok(local.items.length >= 100, `expected >=100 sessions, got ${local.items.length}`)
    const upstream = await upstreamClient.request('session/list', { _request: {} })
    const upstreamIds = upstream.items.map((item) => item.sessionId).sort()
    assert.equal(local.items.length, upstream.items.length, `local ${local.items.length} vs upstream ${upstream.items.length}`)
    assert.deepEqual([...sessionIds].sort(), upstreamIds, 'session id sets differ from the upstream Host')
  })

  await check('session/list rows carry the upstream field set verbatim', async () => {
    const local = await apiOk(origin, cookie, 'session/list', { _request: {} })
    const upstream = await upstreamClient.request('session/list', { _request: {} })
    const localById = new Map(local.items.map((item) => [item.sessionId, item]))
    for (const row of upstream.items.slice(0, 25)) {
      const ours = localById.get(row.sessionId)
      assert.ok(ours !== undefined, `missing ${row.sessionId}`)
      assert.deepEqual(Object.keys(ours).sort(), Object.keys(row).sort(), `field set differs for ${row.sessionId}`)
      assert.equal(ours.updatedAt, row.updatedAt)
      assert.equal(ours.origin, row.origin)
      assert.equal(ours.cwd, row.cwd)
    }
  })

  await check('workspace/follow baseline counts equal the upstream baseline', async () => {
    const mux = await openMux(host.port, cookie)
    try {
      mux.open('ws', 'workspace/follow', {})
      const frame = await mux.waitFor((entry) => entry.type === 'item' && entry.streamId === 'ws')
      assert.equal(frame.value.type, 'baseline')
      const baseline = frame.value.value
      assert.ok(Array.isArray(baseline.items))
      assert.ok(Array.isArray(baseline.archivedSessionIds))
      assert.ok(Array.isArray(baseline.pinnedSessionIds))
      const upstream = /** @type {any} */ (await upstreamFirstFrame(upstreamClient, 'workspace/follow'))
      assert.equal(baseline.items.length, upstream.value.items.length, 'workspace count differs from upstream')
      const total = (value) => value.items.reduce((sum, item) => sum + item.sessionIds.length, 0)
      assert.equal(total(baseline), total(upstream.value), 'workspace session count differs from upstream')
      assert.equal(baseline.archivedSessionIds.length, upstream.value.archivedSessionIds.length)
      assert.equal(baseline.pinnedSessionIds.length, upstream.value.pinnedSessionIds.length)
      counts.workspaces = baseline.items.length
      counts.sessions = total(baseline)
      counts.archived = baseline.archivedSessionIds.length
      mux.cancel('ws')
    } finally {
      mux.close()
    }
  })

  await check('workspace/follow carries local upsert/remove/order/archived/pinned frames', async () => {
    const mux = await openMux(host.port, cookie)
    try {
      mux.open('ws2', 'workspace/follow', {})
      await mux.waitFor((entry) => entry.type === 'item' && entry.streamId === 'ws2')

      const testSession = 'session-host-b-smoke-archived'
      let result = await hostJson(origin, cookie, '/__host/registry/op', { op: 'archived', sessionId: testSession, value: true })
      assert.equal(result.frame.type, 'archived')
      let frame = await mux.waitFor((entry) => entry.type === 'item' && entry.streamId === 'ws2' && entry.value.type === 'archived')
      assert.ok(frame.value.archivedSessionIds.includes(testSession))

      result = await hostJson(origin, cookie, '/__host/registry/op', { op: 'pinned', sessionId: testSession, value: true })
      assert.equal(result.frame.type, 'pinned')
      frame = await mux.waitFor((entry) => entry.type === 'item' && entry.streamId === 'ws2' && entry.value.type === 'pinned')
      assert.ok(frame.value.pinnedSessionIds.includes(testSession))

      const workspace = {
        workspaceId: 'workspace-host-b-smoke',
        path: 'C:\\tmp\\host-b-smoke',
        title: 'host-b-smoke',
        sessionIds: [],
        createdAt: new Date().toISOString(),
        updatedAt: new Date().toISOString(),
      }
      await hostJson(origin, cookie, '/__host/registry/op', { op: 'upsert', workspace })
      frame = await mux.waitFor((entry) => entry.type === 'item' && entry.streamId === 'ws2' && entry.value.type === 'upsert')
      assert.equal(frame.value.workspace.workspaceId, workspace.workspaceId)

      await hostJson(origin, cookie, '/__host/registry/op', { op: 'order', workspaceIds: [workspace.workspaceId] })
      frame = await mux.waitFor((entry) => entry.type === 'item' && entry.streamId === 'ws2' && entry.value.type === 'order')
      assert.equal(frame.value.workspaceIds[0], workspace.workspaceId, 'order frame did not put the named workspace first')
      assert.equal(frame.value.workspaceIds.length, counts.workspaces + 1, 'order frame must be the complete ordered id list')

      await hostJson(origin, cookie, '/__host/registry/op', { op: 'remove', workspaceId: workspace.workspaceId })
      frame = await mux.waitFor((entry) => entry.type === 'item' && entry.streamId === 'ws2' && entry.value.type === 'remove')
      assert.equal(frame.value.workspaceId, workspace.workspaceId)

      await hostJson(origin, cookie, '/__host/registry/op', { op: 'archived', sessionId: testSession, value: false })
      await hostJson(origin, cookie, '/__host/registry/op', { op: 'pinned', sessionId: testSession, value: false })
      mux.cancel('ws2')
    } finally {
      mux.close()
    }
  })

  await check('session/control opens with a baseline, session/follow with a snapshot, $events with ready', async () => {
    const mux = await openMux(host.port, cookie)
    try {
      mux.open('ctl', 'session/control', {})
      const control = await mux.waitFor((entry) => entry.type === 'item' && entry.streamId === 'ctl')
      assert.equal(control.value.type, 'baseline')
      assert.equal(typeof control.value.value.projections, 'object')

      const target = sessionIds[0]
      mux.open('follow', 'session/follow', {
        request: { address: { kind: 'session', sessionId: target }, activate: false, maxMessages: 3 },
      })
      const snapshot = await mux.waitFor((entry) => entry.type === 'item' && entry.streamId === 'follow')
      assert.equal(snapshot.value.type, 'snapshot')
      assert.equal(snapshot.value.header.id, target)

      mux.open('ev', '$events', {})
      const ready = await mux.waitFor((entry) => entry.type === 'item' && entry.streamId === 'ev')
      assert.equal(ready.value.type, 'ready')
      assert.ok(ready.value.clientId.startsWith('events-'))
      assert.equal(typeof ready.value.host.home, 'string')
      mux.cancel('ctl')
      mux.cancel('follow')
      mux.cancel('ev')
    } finally {
      mux.close()
    }
  })

  await check('A-tier unary still works through the local host', async () => {
    const sessionId = `session-host-b-smoke-${Date.now()}`
    const created = await apiOk(origin, cookie, 'session/create', { request: { sessionId, cwd: process.cwd() } })
    assert.equal(created.sessionId, sessionId)
    const state = await apiOk(origin, cookie, 'session/state', { request: { sessionId } })
    assert.equal(typeof state.cursor, 'number')
    const events = await apiOk(origin, cookie, 'session/events', {
      request: { address: { kind: 'session', sessionId }, maxMessages: 1 },
    })
    assert.ok(Array.isArray(events.records))
    const cancelled = await apiOk(origin, cookie, 'session/cancel', { request: { sessionId } })
    assert.equal(cancelled.accepted, true)
    const listed = await apiOk(origin, cookie, 'session/list', { _request: {} })
    assert.ok(listed.items.some((item) => item.sessionId === sessionId), 'locally created session is not in the index')
  })

  await check('session/create refreshes the local index and emits a workspace upsert', async () => {
    const mux = await openMux(host.port, cookie)
    try {
      mux.open('ws3', 'workspace/follow', {})
      const baselineFrame = await mux.waitFor((entry) => entry.type === 'item' && entry.streamId === 'ws3')
      const workspaceId = baselineFrame.value.value.items[0]?.workspaceId
      assert.ok(typeof workspaceId === 'string', 'no workspace to create into')
      const sessionId = `session-host-b-smoke-ws-${Date.now()}`
      await apiOk(origin, cookie, 'session/create', { request: { sessionId, workspaceId } })
      const upsert = await mux.waitFor((entry) => entry.type === 'item' && entry.streamId === 'ws3' && entry.value.type === 'upsert' && entry.value.workspace.workspaceId === workspaceId)
      assert.ok(upsert.value.workspace.sessionIds.includes(sessionId), 'workspace upsert lacks the new session')
      mux.cancel('ws3')
    } finally {
      mux.close()
    }
  })
  // Evidence artifact: the online counter table (which methods the shell asked
  // for, and which of them this Host answered itself).
  {
    const stats = await (await fetch(`${origin}/__host/stats`, { headers: { cookie } })).json()
    writeFileSync(join(repoRoot, 'artifacts', 'host-b-online-stats.json'), `${JSON.stringify(stats, null, 2)}\n`)
  }
} finally {
  await stopHost(host.child)
}

// Capture the final warm state (the checks above created sessions and mutated
// the registry), so phase 2 compares against what was actually persisted.
{
  const hostForCapture = await startHost({ token, upstream: credential.baseUrl, upstreamCookie: credential.cookie, stateDir, sync: false })
  const captureOrigin = `http://127.0.0.1:${hostForCapture.port}`
  const captureCookie = await mintCookie(captureOrigin, token)
  try {
    const list = await apiOk(captureOrigin, captureCookie, 'session/list', { _request: {} })
    sessionIds = list.items.map((item) => item.sessionId)
    const mux = await openMux(hostForCapture.port, captureCookie)
    try {
      mux.open('ws', 'workspace/follow', {})
      const frame = await mux.waitFor((entry) => entry.type === 'item' && entry.streamId === 'ws', 5_000)
      const baseline = frame.value.value
      counts.workspaces = baseline.items.length
      counts.sessions = baseline.items.reduce((sum, item) => sum + item.sessionIds.length, 0)
      counts.archived = baseline.archivedSessionIds.length
      mux.cancel('ws')
    } finally {
      mux.close()
    }
  } finally {
    await stopHost(hostForCapture.child)
  }
  process.stdout.write(`[b] warm state: sessions=${sessionIds.length} workspaces=${counts.workspaces} workspaceSessions=${counts.sessions}\n`)
}

// ---------------------------------------------------------------------------
// Phase 2: the same warm state directory, upstream port closed.
// ---------------------------------------------------------------------------
process.stdout.write('[b] --- upstream offline ---\n')
host = await startHost({ token, upstream: DEAD_UPSTREAM, upstreamCookie: credential.cookie, stateDir })
origin = `http://127.0.0.1:${host.port}`
process.stdout.write(`[b] host(offline) ${origin}\n`)

try {
  cookie = await mintCookie(origin, token)

  await check('offline: GET / serves a bootable shell and its plugin bundles', async () => {
    const response = await fetch(origin + '/', { headers: { cookie }, redirect: 'manual' })
    assert.equal(response.status, 200)
    const html = await response.text()
    assert.ok(html.includes('__DSH_BOOT__'), 'shell has no boot injection')
    assert.ok(html.includes('<base href="./">'), 'shell has no relative base')
    assert.ok(html.includes('DeepSeek Harness'), 'shell is not the official document')
    const match = /"url":"(plugins\/\?\?[^"]+client\.js[^"]*)"/.exec(html)
    assert.ok(match !== null, 'shell names no plugin client bundle')
    const pluginPath = `/${match[1].replace(/&amp;/g, '&')}`
    const plugin = await fetch(`${origin}${pluginPath}`, { headers: { cookie } })
    assert.equal(plugin.status, 200, `plugin ${pluginPath} was not served`)
    // Phase B answered out of the plugin cache; Phase C answers out of the local
    // client-module registry. Either origin is a valid offline answer.
    const servedFrom = plugin.headers.get('x-host-module') === 'registry' ? 'registry' : plugin.headers.get('x-host-cache')
    assert.ok(servedFrom === 'registry' || servedFrom === 'plugin', `plugin origin was ${servedFrom}`)
    assert.match(plugin.headers.get('content-type') ?? '', /javascript/)
    const body = await plugin.text()
    assert.ok(body.length > 1_000, 'plugin bundle is suspiciously small')
  })

  for (const [method, args] of [
    ['settings/describe', {}],
    ['agentPresets/list', {}],
    ['credentials/describe', { refs: ['DEEPSEEK_API_KEY'] }],
    ['web/listProviders', {}],
    ['session/modelCatalog', {}],
    ['permissionPresets/catalog', {}],
  ]) {
    await check(`offline: ${method} still answers from cache`, async () => {
      const value = await apiOk(origin, cookie, method, args)
      const online = cachedEnums[method]
      if (method === 'credentials/describe') {
        assert.deepEqual(Object.keys(value), Object.keys(online))
        assert.equal(value.DEEPSEEK_API_KEY.configured, true)
        assert.equal(value.DEEPSEEK_API_KEY.masked, null)
      } else {
        assert.deepEqual(value, online, `${method} changed when the upstream went away`)
      }
    })
  }

  await check('offline: session/list still answers from the local index (same ids)', async () => {
    const value = await apiOk(origin, cookie, 'session/list', { _request: {} })
    assert.equal(value.items.length, sessionIds.length, 'offline session count changed')
    assert.deepEqual(value.items.map((item) => item.sessionId).sort(), [...sessionIds].sort())
  })

  await check('offline: workspace/follow baseline still answers with the same counts', async () => {
    const mux = await openMux(host.port, cookie)
    try {
      mux.open('ws', 'workspace/follow', {})
      const frame = await mux.waitFor((entry) => entry.type === 'item' && entry.streamId === 'ws')
      assert.equal(frame.value.type, 'baseline')
      const baseline = frame.value.value
      assert.equal(baseline.items.length, counts.workspaces, 'offline workspace count changed')
      assert.equal(baseline.items.reduce((sum, item) => sum + item.sessionIds.length, 0), counts.sessions)
      assert.equal(baseline.archivedSessionIds.length, counts.archived)
      mux.cancel('ws')
    } finally {
      mux.close()
    }
  })

  await check('offline: $events still says ready (local frame)', async () => {
    const mux = await openMux(host.port, cookie)
    try {
      mux.open('ev', '$events', {})
      const ready = await mux.waitFor((entry) => entry.type === 'item' && entry.streamId === 'ev')
      assert.equal(ready.value.type, 'ready')
      assert.ok(ready.value.clientId.startsWith('events-'))
      mux.cancel('ev')
    } finally {
      mux.close()
    }
  })

  await check('offline: conversation calls are answered by the local turn pipeline (Phase C)', async () => {
    // Phase B answered `host/upstream-unavailable` here. Phase C localizes the
    // same calls: a locally-owned Session is created, prompted and read without
    // an upstream (the reply is the deterministic local echo).
    const created = await apiOk(origin, cookie, 'session/create', { request: { cwd: process.cwd() } })
    assert.equal(typeof created.sessionId, 'string')
    const localSessionId = created.sessionId
    const state = await apiOk(origin, cookie, 'session/state', { request: { sessionId: localSessionId } })
    assert.equal(typeof state.cursor, 'number')
    assert.equal(state.active, true)
    const events = await apiOk(origin, cookie, 'session/events', {
      request: { address: { kind: 'session', sessionId: localSessionId } },
    })
    assert.ok(Array.isArray(events.records))
    const cancelled = await apiOk(origin, cookie, 'session/cancel', { request: { sessionId: localSessionId } })
    assert.equal(cancelled.accepted, true)
    // An index-only Session (created on the real Host during phase 1) can still
    // be opened offline: it starts with an empty local log.
    const indexed = sessionIds[0]
    const indexedState = await apiOk(origin, cookie, 'session/state', { request: { sessionId: indexed } })
    assert.equal(typeof indexedState.cursor, 'number')
    assert.equal(indexedState.active, true)
    // A prompt runs a real local turn: wait for its assistant/message.
    const accepted = await apiOk(origin, cookie, 'session/prompt', {
      request: { requestId: 'b-offline-local', sessionId: indexed, mode: 'queue', content: [{ type: 'text', text: 'OFFLINE-LOCAL-TURN' }] },
    })
    assert.equal(accepted.accepted, true)
    let replied = false
    for (let attempt = 0; attempt < 40 && !replied; attempt += 1) {
      await new Promise((resolve) => setTimeout(resolve, 100))
      const history = await apiOk(origin, cookie, 'session/events', {
        request: { address: { kind: 'session', sessionId: indexed } },
      })
      replied = history.records.some((record) => record.event.type === 'assistant/message'
        && record.event.data.message.content[0].text.includes('OFFLINE-LOCAL-TURN'))
    }
    assert.equal(replied, true, 'the local turn produced no assistant/message')
  })

  await check('offline: session/control and session/follow open local streams, not errors', async () => {
    const mux = await openMux(host.port, cookie)
    try {
      mux.open('ctl', 'session/control', {})
      const control = await mux.waitFor((entry) => entry.type === 'item' && entry.streamId === 'ctl')
      assert.equal(control.value.type, 'baseline')
      assert.equal(typeof control.value.value.projections, 'object')

      mux.open('follow', 'session/follow', {
        request: { address: { kind: 'session', sessionId: sessionIds[0] }, activate: false, assistantStream: true },
      })
      const follow = await mux.waitFor((entry) => entry.type === 'item' && entry.streamId === 'follow')
      assert.equal(follow.value.type, 'snapshot')
      assert.equal(follow.value.header.id, sessionIds[0])
      assert.equal(follow.value.assistantStream.revision, 0)

      // The browser socket must survive both local streams.
      mux.open('ev', '$events', {})
      const ready = await mux.waitFor((entry) => entry.type === 'item' && entry.streamId === 'ev')
      assert.equal(ready.value.type, 'ready')
      mux.cancel('ctl')
      mux.cancel('follow')
      mux.cancel('ev')
    } finally {
      mux.close()
    }
  })

  await check('offline: stats show cached/local answers, no forwards', async () => {
    const stats = await (await fetch(`${origin}/__host/stats`, { headers: { cookie } })).json()
    assert.ok(stats.shellCacheHits >= 1)
    assert.ok(stats.pluginCacheHits >= 1)
    // Phase C answers the offline conversation locally instead of erroring.
    assert.ok((stats.api['session/state']?.local ?? 0) >= 1)
    assert.ok((stats.api['session/prompt']?.local ?? 0) >= 1)
    assert.equal(stats.api['session/prompt']?.forwarded ?? 0, 0)
    assert.equal(stats.state.workspaces, counts.workspaces)
    // Phase B's state directory still holds the synced shell document; Phase C
    // does not need it (the boot document is composed from the local registry).
    assert.equal(stats.state.shellCached, true)
    assert.ok(stats.state.turns >= 1, 'the offline local turn was not persisted')
  })
} finally {
  await stopHost(host.child)
  if (process.env.DSH_KEEP_STATE !== '1') rmSync(stateDir, { recursive: true, force: true })
}

process.stdout.write(`\n[b] ${passed} passed, ${failed} failed\n`)
if (failed > 0) {
  process.stdout.write('--- last host output ---\n')
  process.stdout.write(host.output())
  process.exit(1)
}
process.exit(0)
