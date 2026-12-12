/**
 * Control grant is independent of pairing.
 *
 * `POST /api/pair/claim` exchanges a token and grants **nothing**. The desktop
 * operator flips a per-device switch (`POST /api/pair/allow`) which is what
 * `GET /peers/api/self` reports to the phone (`youMayControl`). Turning it off
 * must not revoke the token, and revoking the token must be a separate action.
 *
 * The HTTP half runs a real gateway listener on an ephemeral loopback port.
 */

import assert from 'node:assert/strict'
import { mkdtempSync, readFileSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import test from 'node:test'

import { PairingStore } from '../lib/pairing.js'
import { createGateway } from '../lib/gateway.js'
import { createMeshServer } from '../lib/devices/server.js'
import { createDeviceStore } from '../lib/devices/store.js'
import { normalizeConfig as devicesConfig } from '../lib/devices/config.js'
import { sharedPairingStore } from '../lib/pairing.js'

const NOW = 1_750_000_000_000
const silent = { info() {}, warn() {}, error() {} }

/** POST one JSON-RPC call the way the phone's Host does. */
function rpc(base, token, method, body = {}) {
  return fetch(`${base}/api/${method}`, {
    method: 'POST',
    headers: { authorization: `Bearer ${token}`, 'content-type': 'application/json' },
    body: JSON.stringify(body),
  })
}

test('a fresh pairing denies control until the desktop allows it', () => {
  const directory = mkdtempSync(join(tmpdir(), 'dsh-grant-store-'))
  try {
    const store = new PairingStore({ dataDir: directory, now: () => NOW, logger: silent })
    const claimed = store.claim({ code: store.current().code, deviceId: 'phone-a', deviceName: 'phone' })
    assert.equal(claimed.ok, true)
    assert.equal(store.allowInbound('phone-a'), false, 'pairing must not grant control')
    assert.equal(store.deviceRows()[0].allowInbound, false)

    assert.deepEqual(store.setAllowInbound('phone-a', true), { id: 'phone-a', allowInbound: true })
    assert.equal(store.allowInbound('phone-a'), true)
    assert.equal(store.hasToken(claimed.token), true, 'a grant toggle must not touch the token')

    assert.deepEqual(store.setAllowInbound('phone-a', false), { id: 'phone-a', allowInbound: false })
    assert.equal(store.allowInbound('phone-a'), false)
    assert.equal(store.hasToken(claimed.token), true)

    // The grant survives a reload together with the token.
    store.setAllowInbound('phone-a', true)
    const reloaded = new PairingStore({ dataDir: directory, now: () => NOW + 1, logger: silent })
    assert.equal(reloaded.allowInbound('phone-a'), true)
    assert.equal(reloaded.hasToken(claimed.token), true)
    assert.equal(reloaded.setAllowInbound('phone-unknown', true), null)
  } finally {
    rmSync(directory, { recursive: true, force: true })
  }
})

test('HTTP: /peers/api/self reports the caller grant, not another device\'s', async () => {
  const directory = mkdtempSync(join(tmpdir(), 'dsh-grant-http-'))
  const store = new PairingStore({ dataDir: directory, now: () => NOW, logger: silent })
  const gateway = createGateway({
    dataDir: directory,
    tokenFile: join(directory, 'token'),
    listenPort: 0,
    listenHost: '127.0.0.1',
    logger: silent,
    pairing: store,
    peersName: 'yixin',
    source: {
      open: async () => ({ close() {} }),
      listSessions: async () => [],
    },
  })
  try {
    const started = await gateway.start()
    const base = `http://127.0.0.1:${started.port}`
    const phone = store.claim({ code: store.current().code, deviceId: 'phone-a', deviceName: 'PLK110' })
    const auth = { authorization: `Bearer ${phone.token}` }

    const off = await fetch(`${base}/peers/api/self`, { headers: auth })
    assert.equal(off.status, 200)
    const offBody = await off.json()
    assert.equal(offBody.name, 'yixin')
    assert.equal(offBody.paired, true)
    assert.equal(offBody.youMayControl, false)
    // The id is the persistent UUID from `<dataDir>/identity.json`, not a
    // name-derived string: see test/identity.test.mjs.
    assert.match(offBody.id, /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/iu)
    const identity = JSON.parse(readFileSync(join(directory, 'identity.json'), 'utf8'))
    assert.equal(offBody.id, identity.id, '/peers/api/self must agree with identity.json')

    // Pairing alone is not control: session RPCs are refused with 403 until the
    // desktop switches the grant on. `/peers/api/self` and diagnostics stay
    // reachable so the phone can *display* "paired, not allowed".
    assert.equal((await rpc(base, phone.token, 'session.list')).status, 403)
    assert.equal((await fetch(`${base}/api/diagnostics`, { headers: auth })).status, 200)

    const allow = await fetch(`${base}/api/pair/allow`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ id: 'phone-a', allow: true }),
    })
    assert.equal(allow.status, 200)
    const on = await (await fetch(`${base}/peers/api/self`, { headers: auth })).json()
    assert.equal(on.youMayControl, true)
    assert.equal(on.paired, true)
    assert.equal((await rpc(base, phone.token, 'session.list')).status, 200)

    // Off again: the self answer flips immediately and the next control call is
    // 403, while the token itself is still valid (diagnostics 200).
    const deny = await fetch(`${base}/api/pair/allow`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ id: 'phone-a', allow: false }),
    })
    assert.equal(deny.status, 200)
    const back = await (await fetch(`${base}/peers/api/self`, { headers: auth })).json()
    assert.equal(back.youMayControl, false)
    assert.equal((await rpc(base, phone.token, 'session.list')).status, 403)
    assert.equal((await fetch(`${base}/api/diagnostics`, { headers: auth })).status, 200)

    const unknown = await fetch(`${base}/api/pair/allow`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ id: 'ghost', allow: true }),
    })
    assert.equal(unknown.status, 404)

    const page = await fetch(`${base}/pair`)
    assert.match(await page.text(), /data-allow="phone-a"/)
  } finally {
    await gateway.stop().catch(() => {})
    rmSync(directory, { recursive: true, force: true })
  }
})

test('HTTP: the 设备 panel routes share the gateway pairing store', async () => {
  const directory = mkdtempSync(join(tmpdir(), 'dsh-grant-panel-'))
  const store = sharedPairingStore({ dataDir: directory, logger: silent })
  store.claim({
    code: store.current().code,
    deviceId: 'dsh-android-x',
    deviceName: 'dsh-android',
    peerAddress: '::ffff:10.144.0.3',
  })
  const devices = createDeviceStore({ file: join(directory, 'devices.json'), logger: silent })
  devices.upsert({
    id: 'phone-mesh',
    name: 'PLK110',
    baseUrl: 'http://10.144.0.3:17873',
    token: 'phone-mesh-token',
  })
  const mesh = createMeshServer({
    config: devicesConfig({ listenPort: 0, listenHost: '127.0.0.1' }),
    token: 'panel-token',
    store: devices,
    pairing: store,
    logger: silent,
    // The peer contract the relay targets; the real phone build may still
    // answer 404 here, which the route reports as `unknown`.
    fetchImpl: async (url) => {
      assert.match(String(url), /:17873\/peers\/api\/self$/u)
      return new Response(JSON.stringify({
        id: 'dsh-android-x',
        name: 'dsh-android',
        paired: true,
        youMayControl: true,
      }), { status: 200, headers: { 'content-type': 'application/json' } })
    },
  })
  const started = await mesh.start()
  const base = `http://127.0.0.1:${started.port}`
  const auth = { authorization: 'Bearer panel-token' }
  const postJson = (path, body) => fetch(`${base}${path}`, {
    method: 'POST',
    headers: { ...auth, 'content-type': 'application/json' },
    body: JSON.stringify(body),
  })
  try {
    const state = await (await fetch(`${base}/mesh/api/pairing`, { headers: auth })).json()
    assert.equal(state.ok, true)
    assert.equal(state.pairing.code.length, 6)
    assert.equal(state.pairing.deviceRows[0].id, 'dsh-android-x')
    assert.equal(state.pairing.deviceRows[0].peerAddress, '10.144.0.3')
    assert.equal(state.pairing.deviceRows[0].allowInbound, false)

    const peer = await (await fetch(`${base}/mesh/api/peer?id=phone-mesh`, { headers: auth })).json()
    assert.equal(peer.state, 'yes')
    assert.equal(peer.peerId, 'dsh-android-x')

    const allow = await (await postJson('/mesh/api/pair/allow', { id: 'dsh-android-x', allow: true })).json()
    assert.equal(allow.ok, true)
    assert.equal(allow.allowInbound, true)
    assert.equal(allow.pairing.deviceRows[0].allowInbound, true)
    // Same instance and same file as the gateway would use.
    assert.equal(store.allowInbound('dsh-android-x'), true)

    const revoked = await (await postJson('/mesh/api/pair/revoke', { id: 'dsh-android-x' })).json()
    assert.equal(revoked.removed, true)
    assert.equal(revoked.pairing.deviceRows.length, 0)

    assert.equal((await fetch(`${base}/mesh/api/pairing`)).status, 401)
  } finally {
    await mesh.stop()
    rmSync(directory, { recursive: true, force: true })
  }
})
