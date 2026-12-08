/**
 * Desktop token revocation: a token minted by `/api/pair/claim` must be dead
 * immediately after `revoke(id)` / `revokeAll()`, for both the RPC surface and
 * the static/dist gate, and a re-pair must mint a working replacement.
 *
 * The HTTP half runs a real gateway listener on an ephemeral loopback port, so
 * the assertion is about the actual request path (`authorizedRequest` in
 * `gateway.js`), not a mocked helper.
 */

import assert from 'node:assert/strict'
import { mkdtempSync, readFileSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import test from 'node:test'

import { PairingStore } from '../lib/pairing.js'
import { createGateway } from '../lib/gateway.js'

const NOW = 1_750_000_000_000
const silent = { info() {}, warn() {}, error() {} }

function tempDir(tag) {
  return mkdtempSync(join(tmpdir(), `dsh-pairing-${tag}-`))
}

test('revoke(id) kills exactly one token', () => {
  const directory = tempDir('one')
  try {
    const store = new PairingStore({ dataDir: directory, now: () => NOW, logger: silent })
    const first = store.claim({ code: store.current().code, deviceId: 'phone-a', deviceName: 'A' })
    const second = store.claim({ code: store.current().code, deviceId: 'phone-b', deviceName: 'B' })
    assert.equal(first.ok, true)
    assert.equal(second.ok, true)
    assert.equal(store.hasToken(first.token), true)
    assert.equal(store.hasToken(second.token), true)

    assert.equal(store.revoke('phone-a'), true)
    assert.equal(store.hasToken(first.token), false)
    assert.equal(store.hasToken(second.token), true)
    assert.equal(store.revoke('phone-a'), false)
  } finally {
    rmSync(directory, { recursive: true, force: true })
  }
})

test('revokeAll clears every token, rotates the code and survives a reload', () => {
  const directory = tempDir('all')
  try {
    const store = new PairingStore({ dataDir: directory, now: () => NOW, logger: silent })
    const first = store.claim({ code: store.current().code, deviceId: 'phone-a' })
    const second = store.claim({ code: store.current().code, deviceId: 'phone-b' })
    const oldCode = store.current().code
    assert.equal(store.pairedCount(), 2)

    const result = store.revokeAll()
    assert.equal(result.revoked, 2)
    assert.equal(store.pairedCount(), 0)
    assert.equal(store.isPaired(), false)
    assert.equal(store.hasToken(first.token), false)
    assert.equal(store.hasToken(second.token), false)
    assert.notEqual(store.current().code, oldCode, 'revokeAll must rotate the pairing code')

    const persisted = JSON.parse(readFileSync(join(directory, 'pairing.json'), 'utf8'))
    assert.deepEqual(persisted.devices, {})
    assert.equal(persisted.code, store.current().code)

    const reloaded = new PairingStore({ dataDir: directory, now: () => NOW + 1, logger: silent })
    assert.equal(reloaded.pairedCount(), 0)
    assert.equal(reloaded.hasToken(first.token), false)
    assert.equal(reloaded.current().code, store.current().code)
  } finally {
    rmSync(directory, { recursive: true, force: true })
  }
})

test('HTTP: pair -> 200, revoke -> 401 on /api and /dist, re-pair -> 200', async () => {
  const directory = tempDir('http')
  const store = new PairingStore({ dataDir: directory, now: () => NOW, logger: silent })
  const gateway = createGateway({
    dataDir: directory,
    tokenFile: join(directory, 'token'),
    listenPort: 0,
    listenHost: '127.0.0.1',
    logger: silent,
    pairing: store,
    source: {
      open: async () => ({ close() {} }),
      listSessions: async () => [],
    },
  })
  let started
  try {
    started = await gateway.start()
    const base = `http://127.0.0.1:${started.port}`
    const first = store.claim({ code: store.current().code, deviceId: 'phone-1', deviceName: 'phone' })
    assert.equal(first.ok, true)
    const auth = { authorization: `Bearer ${first.token}` }

    const before = await fetch(`${base}/api/diagnostics`, { headers: auth })
    assert.equal(before.status, 200, 'a freshly minted token must authenticate')

    // `/dist/*` is behind the same bearer gate. This bundle may not ship an SPA
    // (404 here), but it must never be 401 while the token is live.
    const distBefore = await fetch(`${base}/dist/bundle.tgz`, { headers: auth })
    assert.notEqual(distBefore.status, 401)

    const page = await fetch(`${base}/pair`)
    assert.equal(page.status, 200)
    assert.match(await page.text(), /id="revoke-all"/)

    const revoke = await fetch(`${base}/pair/revoke`, { method: 'POST' })
    assert.equal(revoke.status, 200)
    const revoked = await revoke.json()
    assert.equal(revoked.ok, true)
    assert.equal(revoked.value.revoked, 1)

    const afterApi = await fetch(`${base}/api/diagnostics`, { headers: auth })
    assert.equal(afterApi.status, 401, 'the revoked token must be rejected by /api/*')
    const afterDist = await fetch(`${base}/dist/bundle.tgz`, { headers: auth })
    assert.equal(afterDist.status, 401, 'the revoked token must be rejected by /dist/*')

    const fresh = store.claim({ code: store.current().code, deviceId: 'phone-1' })
    assert.equal(fresh.ok, true)
    assert.notEqual(fresh.token, first.token)
    const rePaired = await fetch(`${base}/api/diagnostics`, {
      headers: { authorization: `Bearer ${fresh.token}` },
    })
    assert.equal(rePaired.status, 200, 'a re-paired token must work again')
  } finally {
    await gateway.stop().catch(() => {})
    rmSync(directory, { recursive: true, force: true })
  }
})

test('HTTP: /api/pair/revoke {all:true} is the same revocation', async () => {
  const directory = tempDir('http-all')
  const store = new PairingStore({ dataDir: directory, now: () => NOW, logger: silent })
  const gateway = createGateway({
    dataDir: directory,
    tokenFile: join(directory, 'token'),
    listenPort: 0,
    logger: silent,
    pairing: store,
    source: { open: async () => ({ close() {} }), listSessions: async () => [] },
  })
  try {
    const started = await gateway.start()
    const base = `http://127.0.0.1:${started.port}`
    const token = store.claim({ code: store.current().code, deviceId: 'phone-1' }).token
    const response = await fetch(`${base}/api/pair/revoke`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ all: true }),
    })
    assert.equal(response.status, 200)
    const body = await response.json()
    assert.equal(body.value.revoked, 1)
    assert.equal(store.hasToken(token), false)
    const after = await fetch(`${base}/api/diagnostics`, {
      headers: { authorization: `Bearer ${token}` },
    })
    assert.equal(after.status, 401)
  } finally {
    await gateway.stop().catch(() => {})
    rmSync(directory, { recursive: true, force: true })
  }
})
