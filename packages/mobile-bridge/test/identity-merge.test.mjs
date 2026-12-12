/**
 * One machine, two identities: the old pairing row must be folded, not listed.
 *
 * The shipped symptom: the Mac's persisted UUID changed once
 * (`80426693-…` → `bfac0b3b-…`), so the phone (and this panel) listed the same
 * `host:port` twice — one dead paired row holding the token, one live unpaired
 * row. Address is the only remaining proof that both rows are one machine, so
 * the token moves onto the id that answers and only that row survives.
 *
 * The two cases that must *not* be merged are covered too: two live identities at
 * one address (a cloned identity.json) and a row whose name contradicts the
 * identity that owns the address (cannot be attributed → needsRepair, kept).
 *
 *   node --test test/identity-merge.test.mjs
 */

import assert from 'node:assert/strict'
import { mkdtempSync, readFileSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import test, { after } from 'node:test'

import { createDeviceStore } from '../lib/devices/store.js'
import { normalizeConfig as devicesConfig } from '../lib/devices/config.js'
import { createMeshServer } from '../lib/devices/server.js'
import { markIdentityConflicts } from '../lib/devices/scan.js'
import {
  addressOfBaseUrl,
  mergeSameAddressStore,
} from '../lib/devices/identity-merge.js'

const OLD_ID = '80426693-ab66-402b-b70a-3b4c122d11d6'
const NEW_ID = 'bfac0b3b-4c88-4e23-8bc9-16d8c25b2147'
const MAC_NAME = 'MSXs-MacBook-Air.local'
const MAC_ADDRESS = '10.144.0.250:17873'
const MAC_URL = 'http://10.144.0.250:17873'
const silent = { info() {}, warn() {}, error() {} }
const TEMP = []

function temporaryDirectory() {
  const directory = mkdtempSync(join(tmpdir(), 'mobile-bridge-identity-merge-'))
  TEMP.push(directory)
  return directory
}

function captureLogger(lines) {
  return {
    info: (line) => lines.push(String(line)),
    warn: (line) => lines.push(String(line)),
    error: (line) => lines.push(String(line)),
  }
}

/** The persisted store shape `data/devices.json` uses (token included). */
function seedStore(file, rows) {
  const store = createDeviceStore({ file, logger: silent })
  for (const row of rows) store.upsert(row)
  return store
}

after(() => {
  for (const directory of TEMP) rmSync(directory, { recursive: true, force: true })
})

test('one identity answering at an address adopts the old row at that address', () => {
  const dataDir = temporaryDirectory()
  const file = join(dataDir, 'devices.json')
  const store = seedStore(file, [
    { id: OLD_ID, name: MAC_NAME, baseUrl: MAC_URL, token: 'mac-token' },
  ])
  const lines = []

  const result = mergeSameAddressStore({
    store,
    discovered: [{ id: NEW_ID, name: MAC_NAME, host: '10.144.0.250', port: 17873, baseUrl: MAC_URL }],
    logger: captureLogger(lines),
  })

  assert.equal(result.remapped.length, 1, JSON.stringify(result))
  assert.deepEqual(
    { from: result.remapped[0].from, to: result.remapped[0].to, address: result.remapped[0].address },
    { from: OLD_ID, to: NEW_ID, address: MAC_ADDRESS },
  )
  assert.deepEqual(result.needsRepair, [])
  assert.equal(store.get(OLD_ID), undefined, 'the dead identity must be gone')
  const migrated = store.get(NEW_ID)
  assert.equal(migrated.token, 'mac-token', 'the pairing token must survive')
  assert.equal(migrated.name, MAC_NAME)
  assert.equal(migrated.baseUrl, MAC_URL)
  // Persisted (`data/devices.json`), so the next start needs no scan to stay paired.
  const onDisk = JSON.parse(readFileSync(file, 'utf8')).devices
  assert.equal(onDisk[OLD_ID], undefined)
  assert.equal(onDisk[NEW_ID].token, 'mac-token')
  assert.ok(
    lines.some((line) => line.includes(`[peers] identity migrated id=${OLD_ID}→${NEW_ID} addr=${MAC_ADDRESS}`)),
    `the migration must be logged: ${lines.join(' | ')}`,
  )
})

test('a row that already exists under the live id keeps its own (newer) token', () => {
  const dataDir = temporaryDirectory()
  const store = seedStore(join(dataDir, 'devices.json'), [
    { id: OLD_ID, name: MAC_NAME, baseUrl: MAC_URL, token: 'stale-token' },
    { id: NEW_ID, name: MAC_NAME, baseUrl: MAC_URL, token: 'fresh-token' },
  ])
  const result = mergeSameAddressStore({
    store,
    discovered: [{ id: NEW_ID, name: MAC_NAME, host: '10.144.0.250', port: 17873, baseUrl: MAC_URL }],
    logger: silent,
  })
  assert.equal(result.remapped.length, 1)
  assert.equal(store.get(NEW_ID).token, 'fresh-token', 'a pair made after the change wins')
  assert.equal(store.get(OLD_ID), undefined)
})

test('two live identities at one address are a conflict, never a token guess', () => {
  const dataDir = temporaryDirectory()
  const store = seedStore(join(dataDir, 'devices.json'), [
    { id: OLD_ID, name: MAC_NAME, baseUrl: MAC_URL, token: 'mac-token' },
  ])
  const result = mergeSameAddressStore({
    store,
    discovered: [
      { id: OLD_ID, name: MAC_NAME, host: '10.144.0.250', port: 17873, baseUrl: MAC_URL },
      { id: NEW_ID, name: MAC_NAME, host: '10.144.0.250', port: 17873, baseUrl: MAC_URL },
    ],
    logger: silent,
  })
  assert.deepEqual(result.addressConflicts, [MAC_ADDRESS])
  assert.deepEqual(result.remapped, [], 'nothing may move while both are answering')
  assert.equal(store.get(OLD_ID).token, 'mac-token', 'the stored row must be untouched')
})

test('a row that cannot be attributed is kept and reported, not deleted', () => {
  const dataDir = temporaryDirectory()
  const store = seedStore(join(dataDir, 'devices.json'), [
    { id: OLD_ID, name: 'some-other-laptop', baseUrl: MAC_URL, token: 'old-token' },
  ])
  const lines = []
  const result = mergeSameAddressStore({
    store,
    discovered: [{ id: NEW_ID, name: MAC_NAME, host: '10.144.0.250', port: 17873, baseUrl: MAC_URL }],
    logger: captureLogger(lines),
  })
  assert.deepEqual(result.remapped, [])
  assert.equal(result.needsRepair.length, 1)
  assert.equal(result.needsRepair[0].id, OLD_ID)
  assert.equal(result.needsRepair[0].reason.includes('needs re-pairing'), true)
  assert.equal(store.get(OLD_ID).token, 'old-token', 'the row must survive for the user')
  assert.ok(
    lines.some((line) => line.includes('needs re-pairing')),
    `the operator must be told: ${lines.join(' | ')}`,
  )
})

test('scan flags several ids at one address as an address conflict', () => {
  const devices = markIdentityConflicts([
    { id: NEW_ID, name: MAC_NAME, host: '10.144.0.250', port: 17873 },
    { id: OLD_ID, name: MAC_NAME, host: '10.144.0.250', port: 17873 },
  ])
  assert.equal(devices.length, 2)
  for (const device of devices) {
    assert.equal(device.addressConflict, true)
    assert.equal(device.identityConflict, true)
    assert.equal(device.addressKey, `${device.id}@${MAC_ADDRESS}`)
  }
  // The existing one-id-two-addresses behaviour is unchanged.
  const sameId = markIdentityConflicts([
    { id: NEW_ID, name: MAC_NAME, host: '10.144.0.250', port: 17873 },
    { id: NEW_ID, name: MAC_NAME, host: '127.0.0.1', port: 17973 },
  ])
  for (const device of sameId) {
    assert.equal(device.identityConflict, true)
    assert.equal(device.addressConflict, false, 'two addresses of one id are not an address conflict')
  }
  // One address, one id: no conflict at all.
  const single = markIdentityConflicts([{ id: NEW_ID, name: MAC_NAME, host: '10.144.0.250', port: 17873 }])
  assert.equal(single[0].identityConflict, false)
  assert.equal(single[0].addressConflict, false)
})

test('the desktop panel lists the machine once and stays paired', async () => {
  const dataDir = temporaryDirectory()
  const config = devicesConfig({
    dataDir,
    listenHost: '127.0.0.1',
    listenPort: 0,
    scanHosts: ['10.144.0.250'],
    devicePort: 17873,
  })
  const file = join(dataDir, 'devices.json')
  const store = seedStore(file, [
    { id: OLD_ID, name: MAC_NAME, baseUrl: MAC_URL, token: 'mac-token' },
  ])
  const fetchImpl = async (url) => {
    const host = new URL(url).hostname
    if (host !== '10.144.0.250') throw new Error(`unreachable ${host}`)
    return {
      ok: true,
      status: 200,
      text: async () => JSON.stringify({
        id: NEW_ID,
        name: MAC_NAME,
        port: 17873,
        version: '0.1.0',
        capabilities: [],
        paired: false,
      }),
    }
  }
  const mesh = createMeshServer({
    config,
    token: 'panel-test-token',
    store,
    logger: silent,
    fetchImpl,
    now: () => 1_000,
  })
  const info = await mesh.start()
  try {
    const headers = { authorization: 'Bearer panel-test-token', 'content-type': 'application/json' }
    const scan = await fetch(`${info.url}/mesh/api/scan`, { method: 'POST', headers, body: '{}' })
    assert.equal(scan.status, 200)
    const scanBody = await scan.json()
    // The click that scans is the moment the old identity is folded.
    assert.deepEqual(scanBody.identityMigration.needsRepair, [])
    assert.equal(scanBody.identityMigration.remapped[0].from, OLD_ID)
    assert.equal(scanBody.identityMigration.remapped[0].to, NEW_ID)
    assert.equal(scanBody.identityMigration.remapped[0].address, MAC_ADDRESS)
    assert.equal(scanBody.devices.length, 1, `the scan showed the machine twice: ${JSON.stringify(scanBody)}`)
    const list = await fetch(`${info.url}/mesh/api/devices`, { headers })
    assert.equal(list.status, 200)
    const body = await list.json()
    assert.equal(body.devices.length, 1, `the panel showed the machine twice: ${JSON.stringify(body)}`)
    const [row] = body.devices
    assert.equal(row.id, NEW_ID)
    assert.equal(row.online, true)
    assert.equal(row.paired, true, 'the migrated token must keep the machine paired')
    assert.equal(row.addressKey, `${NEW_ID}@${MAC_ADDRESS}`)
    assert.deepEqual(body.identityMigration.needsRepair, [])
    // Idempotent: the second listing has nothing left to move.
    assert.deepEqual(body.identityMigration.remapped, [])
    const onDisk = JSON.parse(readFileSync(file, 'utf8')).devices
    assert.equal(onDisk[OLD_ID], undefined, 'the dead identity must be gone from disk')
    assert.equal(onDisk[NEW_ID].token, 'mac-token')
  } finally {
    await mesh.stop()
  }
})

test('addresses are compared as host:port, not as whole URLs', () => {
  assert.equal(addressOfBaseUrl('http://10.144.0.250:17873'), MAC_ADDRESS)
  assert.equal(addressOfBaseUrl('http://10.144.0.250:17873/api/device'), MAC_ADDRESS)
  // Same text shape `addressOfDevice`/the Rust Host produce for a bare host.
  assert.equal(addressOfBaseUrl('http://[::1]:17873'), '::1:17873')
  assert.equal(addressOfBaseUrl('not-a-url'), '')
  assert.equal(addressOfBaseUrl(undefined), '')
})
