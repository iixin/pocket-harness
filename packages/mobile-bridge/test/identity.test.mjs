/**
 * Device identity is a persistent UUID, not a name-derived string.
 *
 * Regression guard for the shipped bug: the bundle hardcoded
 * `peersName: yixin`, and the id was `desktop-<slug(name)>-<sha1(name)[0..6]>`,
 * so *every* installation advertised the same id and the phone collapsed the
 * two desktops into one row (it keys discovery by id). Renaming a machine also
 * minted a new id and lost its pairing.
 *
 *   node --test test/identity.test.mjs
 */

import assert from 'node:assert/strict'
import { mkdtempSync, readFileSync, rmSync, statSync, writeFileSync } from 'node:fs'
import { tmpdir, hostname } from 'node:os'
import { join } from 'node:path'
import test, { after } from 'node:test'

import {
  IDENTITY_FILE,
  loadOrCreateDeviceIdentity,
  legacyPeersIdentityId,
  migrateIdentityRecords,
  resetSharedIdentities,
} from '../lib/device-identity.js'
import { createPeersIdentityServer } from '../lib/peers-identity.js'
import { resolveSelfId } from '../lib/devices/identity.js'
import { scanSubnet } from '../lib/devices/scan.js'
import { createMeshServer } from '../lib/devices/server.js'
import { createDeviceStore } from '../lib/devices/store.js'
import { normalizeConfig as devicesConfig } from '../lib/devices/config.js'

const UUID_V4 = /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/iu
const silent = { info() {}, warn() {}, error() {} }
const TEMP = []

function temporaryDirectory() {
  const directory = mkdtempSync(join(tmpdir(), 'mobile-bridge-identity-'))
  TEMP.push(directory)
  return directory
}

after(() => {
  resetSharedIdentities()
  for (const directory of TEMP) rmSync(directory, { recursive: true, force: true })
})

function readIdentity(dataDir) {
  return JSON.parse(readFileSync(join(dataDir, IDENTITY_FILE), 'utf8'))
}

test('generates one UUID and keeps it across starts and renames', () => {
  const dataDir = temporaryDirectory()
  const first = loadOrCreateDeviceIdentity({ dataDir, name: 'yixin', logger: silent })
  assert.match(first.id, UUID_V4, 'the id must be a random UUID v4')
  assert.equal(first.created, true)
  assert.equal(first.name, 'yixin')

  const document = readIdentity(dataDir)
  assert.equal(document.id, first.id)
  assert.equal(document.name, 'yixin')
  if (process.platform !== 'win32') {
    assert.equal(
      statSync(join(dataDir, IDENTITY_FILE)).mode & 0o777,
      0o600,
      'identity.json must be owner-only (0600)',
    )
  }

  // A config name is display-only: it never changes the id.
  const renamed = loadOrCreateDeviceIdentity({ dataDir, name: 'another-name', logger: silent })
  assert.equal(renamed.id, first.id)
  assert.equal(renamed.name, 'another-name')

  // Editing the persisted name (no config override) keeps the id too.
  writeFileSync(join(dataDir, IDENTITY_FILE), `${JSON.stringify({ ...document, name: 'edited' })}\n`)
  const third = loadOrCreateDeviceIdentity({ dataDir, logger: silent })
  assert.equal(third.id, first.id, 'renaming must not mint a new device id')
  assert.equal(third.name, 'edited')
})

test('two bundle instances with one display name are two devices (distribution regression)', async () => {
  const firstDir = temporaryDirectory()
  const secondDir = temporaryDirectory()
  // Same advertised name ("yixin", the name the shipped patch used to hardcode),
  // same hostname, same bundle: only the data directory differs.
  const first = createPeersIdentityServer({ dataDir: firstDir, name: 'yixin', host: '127.0.0.1', port: 0, logger: silent })
  const second = createPeersIdentityServer({ dataDir: secondDir, name: 'yixin', host: '127.0.0.1', port: 0, logger: silent })
  const firstInfo = await first.start()
  const secondInfo = await second.start()
  try {
    assert.notEqual(firstInfo.id, secondInfo.id, 'same name must not produce same id')
    const firstDevice = await (await fetch(firstInfo.url)).json()
    const secondDevice = await (await fetch(secondInfo.url)).json()
    assert.notEqual(firstDevice.id, secondDevice.id)
    assert.equal(firstDevice.name, 'yixin')
    assert.equal(secondDevice.name, 'yixin')
    // `/api/device` shape is unchanged (five identity fields + paired).
    assert.deepEqual(
      Object.keys(firstDevice).sort(),
      ['capabilities', 'id', 'name', 'paired', 'port', 'version'],
    )
    assert.equal(firstDevice.id, readIdentity(firstDir).id)
    assert.equal(secondDevice.id, readIdentity(secondDir).id)

    // The 「设备」 panel's self-exclusion uses the persisted id, not a name guess.
    assert.equal(resolveSelfId({ dataDir: firstDir }, hostname()), firstDevice.id)
    assert.equal(resolveSelfId({ dataDir: firstDir, identityId: 'explicit-id' }, hostname()), 'explicit-id')
  } finally {
    await first.stop()
    await second.stop()
  }
})

test('the distributed bundle patch does not hardcode a display name', () => {
  const text = readFileSync(new URL('../cordis.patch.yml', import.meta.url), 'utf8')
  const match = /^\s*peersName:[ \t]*(.*)$/mu.exec(text)
  assert.ok(match, 'the peersName row must stay documented')
  const value = match[1].trim()
  assert.ok(
    value === "''" || value === '""',
    `peersName must default to the hostname (empty), not "${value}": a shipped name makes every install the same device`,
  )
})

test('scan keys by id and treats one id at two addresses as two devices', async () => {
  const id = legacyPeersIdentityId('yixin')
  const device = (host) => ({
    id,
    name: 'yixin',
    port: 17873,
    version: '0.1.0',
    capabilities: [],
    paired: true,
    host,
  })
  const table = new Map([['10.144.0.2', device('10.144.0.2')], ['10.144.0.3', device('10.144.0.3')]])
  const fetchImpl = async (url) => {
    const host = new URL(url).hostname
    return { ok: true, status: 200, text: async () => JSON.stringify(table.get(host)) }
  }

  const result = await scanSubnet({ hosts: [...table.keys()], fetchImpl, selfIds: [] })
  assert.equal(result.devices.length, 2, 'both addresses must survive one id')
  for (const row of result.devices) {
    assert.equal(row.identityConflict, true)
    assert.equal(row.addressKey, `${id}@${row.host}:17873`)
  }
  assert.deepEqual(
    result.devices.map((row) => row.addressKey).sort(),
    [`${id}@10.144.0.2:17873`, `${id}@10.144.0.3:17873`],
  )

  // A single address keeps the plain id key.
  const single = await scanSubnet({ hosts: ['10.144.0.2'], fetchImpl, selfIds: [] })
  assert.equal(single.devices[0].identityConflict, false)
  assert.equal(single.devices[0].addressKey, `${id}@10.144.0.2:17873`)
})

test('scan still excludes this desktop by its persistent id', async () => {
  const selfId = '5f0c2a5e-0b7d-4a4e-8f3a-0d8b6f1c2e34'
  const table = new Map([
    ['10.144.0.2', { id: selfId, name: 'yixin', port: 17873 }],
    ['10.144.0.3', { id: '9a1b2c3d-4e5f-4a6b-8c7d-9e0f1a2b3c4d', name: 'PLK110', port: 17873 }],
  ])
  const fetchImpl = async (url) => {
    const host = new URL(url).hostname
    return { ok: true, status: 200, text: async () => JSON.stringify(table.get(host)) }
  }
  const result = await scanSubnet({ hosts: [...table.keys()], fetchImpl, selfIds: [selfId] })
  assert.equal(result.devices.length, 1)
  assert.equal(result.devices[0].name, 'PLK110')
})

test('the desktop 「设备」 panel keeps two rows for one id at two addresses', async () => {
  const dataDir = temporaryDirectory()
  const config = devicesConfig({
    dataDir,
    listenHost: '127.0.0.1',
    listenPort: 0,
    scanHosts: ['10.144.0.2', '10.144.0.3'],
    devicePort: 17873,
  })
  const store = createDeviceStore({ file: join(dataDir, 'devices.json'), logger: silent })
  const id = legacyPeersIdentityId('yixin')
  const fetchImpl = async (url) => {
    const host = new URL(url).hostname
    const rows = {
      '10.144.0.2': { id, name: 'yixin', port: 17873, version: '0.1.0', capabilities: [], paired: false },
      '10.144.0.3': { id, name: 'yixin', port: 17873, version: '0.1.0', capabilities: [], paired: false },
    }
    if (rows[host] === undefined) throw new Error(`unreachable ${host}`)
    return { ok: true, status: 200, text: async () => JSON.stringify(rows[host]) }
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
    // The panel's 刷新 button is `POST /mesh/api/scan`; it returns the merged rows.
    const response = await fetch(`${info.url}/mesh/api/scan`, {
      method: 'POST',
      headers: {
        authorization: 'Bearer panel-test-token',
        'content-type': 'application/json',
      },
      body: '{}',
    })
    assert.equal(response.status, 200)
    const body = await response.json()
    assert.equal(body.devices.length, 2, `the panel collapsed the two rows: ${JSON.stringify(body)}`)
    for (const row of body.devices) {
      assert.equal(row.id, id)
      assert.equal(row.identityConflict, true)
      assert.equal(row.online, true)
      assert.equal(row.addressKey, `${id}@${new URL(row.baseUrl).hostname}:17873`)
    }
    assert.deepEqual(
      body.devices.map((row) => row.addressKey).sort(),
      [`${id}@10.144.0.2:17873`, `${id}@10.144.0.3:17873`],
    )
  } finally {
    await mesh.stop()
  }
})

test('legacy desktop-* rows are remapped to the UUID by name + address, keeping tokens', () => {
  const dataDir = temporaryDirectory()
  const legacyId = legacyPeersIdentityId('yixin')
  assert.equal(legacyId, 'desktop-yixin-72ac43', 'the shipped id this migration must recognise')
  writeFileSync(join(dataDir, 'devices.json'), `${JSON.stringify({
    version: 1,
    devices: {
      [legacyId]: { id: legacyId, name: 'yixin', baseUrl: 'http://10.144.0.2:17873', token: 'ours', pairedAt: 'x' },
      'desktop-otherpc-abcdef': { id: 'desktop-otherpc-abcdef', name: 'other-pc', baseUrl: 'http://10.144.0.7:17873', token: 'theirs' },
    },
  })}\n`)

  const identity = loadOrCreateDeviceIdentity({ dataDir, name: 'yixin', logger: silent })
  const report = migrateIdentityRecords({ dataDir, identity, logger: silent })
  assert.equal(report.remapped.length, 1, JSON.stringify(report))
  assert.equal(report.remapped[0].from, legacyId)
  assert.equal(report.remapped[0].to, identity.id)

  const migrated = JSON.parse(readFileSync(join(dataDir, 'devices.json'), 'utf8'))
  assert.equal(migrated.devices[legacyId], undefined, 'the legacy key must be gone')
  assert.equal(migrated.devices[identity.id].token, 'ours', 'the pairing token must survive')
  assert.equal(migrated.devices[identity.id].baseUrl, 'http://10.144.0.2:17873')
  assert.equal(
    migrated.devices['desktop-otherpc-abcdef'].token,
    'theirs',
    "another machine's row must not be touched",
  )

  // Idempotent: a second start finds nothing left to move.
  const again = migrateIdentityRecords({ dataDir, identity, logger: silent })
  assert.equal(again.remapped.length, 0)
})

test('an unmappable legacy row is reported as needing re-pairing, never dropped', () => {
  const dataDir = temporaryDirectory()
  // The hash does not match this machine's name, and the recorded address is
  // not one of ours, so the row cannot be attributed with confidence.
  const legacyId = 'desktop-yixin-deadbe'
  writeFileSync(join(dataDir, 'pairing.json'), `${JSON.stringify({
    version: 1,
    devices: { [legacyId]: { id: legacyId, name: 'yixin', tokenSha256: 'a'.repeat(64), peerAddress: '10.144.0.99' } },
  })}\n`)

  const identity = loadOrCreateDeviceIdentity({ dataDir, name: 'yixin', logger: silent })
  const warnings = []
  const report = migrateIdentityRecords({
    dataDir,
    identity,
    logger: { info() {}, warn: (line) => warnings.push(String(line)) },
  })
  assert.equal(report.remapped.length, 0)
  assert.equal(report.needsRepair.length, 1)
  assert.equal(report.needsRepair[0].id, legacyId)
  assert.ok(
    warnings.some((line) => line.includes('需要重新配对') || line.includes('needs re-pairing')),
    `the operator must be told to re-pair: ${warnings.join(' | ')}`,
  )
  const preserved = JSON.parse(readFileSync(join(dataDir, 'pairing.json'), 'utf8'))
  assert.ok(preserved.devices[legacyId], 'the unmappable row must stay on disk for inspection')
})
