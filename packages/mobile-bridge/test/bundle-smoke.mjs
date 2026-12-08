/**
 * Host-half smoke test for the consolidated bundle.
 *
 *   node --test test/bundle-smoke.mjs
 *
 * It mounts the real Cordis entry with a fake context on free loopback ports and
 * checks that the two Host halves the old profile mounted separately are both
 * live, that the shared token reaches both, and that the config is one nested
 * object. It does not need the Electron shell.
 */

import assert from 'node:assert/strict'
import { createServer } from 'node:http'
import { mkdtempSync, rmSync, writeFileSync, mkdirSync, existsSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { after, describe, it } from 'node:test'
import { apply, Config, inject, migrateLegacyData, normalizeConfig } from '../lib/index.js'

const TEMP = []
const TOKEN = 'bundle-smoke-token-3f9a'

function temporaryDirectory() {
  const directory = mkdtempSync(join(tmpdir(), 'mobile-bridge-smoke-'))
  TEMP.push(directory)
  return directory
}

after(() => {
  for (const directory of TEMP) rmSync(directory, { recursive: true, force: true })
})

async function freePort() {
  const server = createServer()
  await new Promise((resolvePromise, reject) => {
    server.once('error', reject)
    server.listen(0, '127.0.0.1', resolvePromise)
  })
  const address = server.address()
  const port = typeof address === 'object' && address !== null ? address.port : 0
  await new Promise((resolvePromise) => server.close(() => resolvePromise(undefined)))
  return port
}

function fakeContext() {
  const disposers = []
  const listeners = []
  const logs = []
  const logger = {
    info: (message) => logs.push(String(message)),
    warn: (message) => logs.push(String(message)),
    error: (message) => logs.push(String(message)),
  }
  const ctx = {
    logger,
    sessionController: {
      follow: async function* follow() {},
      list: async () => ({ items: [] }),
    },
    effect(callback, label) {
      disposers.push({ dispose: callback(), label })
      return () => {}
    },
    on(name, listener) {
      const entry = { name, listener }
      listeners.push(entry)
      return () => {
        const index = listeners.indexOf(entry)
        if (index >= 0) listeners.splice(index, 1)
      }
    },
    get() {
      return undefined
    },
  }
  return { ctx, disposers, listeners, logs }
}

async function waitFor(url, init, timeoutMs = 4000) {
  const deadline = Date.now() + timeoutMs
  let last
  while (Date.now() < deadline) {
    try {
      const response = await fetch(url, init)
      if (response.status !== 404) return response
      last = new Error(`404 at ${url}`)
    } catch (error) {
      last = error
    }
    await new Promise((resolvePromise) => setTimeout(resolvePromise, 40))
  }
  throw last ?? new Error(`${url} never answered`)
}

describe('consolidated bundle', () => {
  it('exposes one nested config schema and the Session controller dependency', () => {
    assert.equal(typeof Config, 'function')
    assert.equal(Config['~standard'].version, 1)
    assert.deepEqual(inject, ['sessionController'])

    const config = Config['~standard'].validate({
      dataDir: './data',
      gateway: { listenPort: '17872', peersListenPort: 17873, peersName: 'yixin' },
      devices: { listenPort: '17874' },
    }).value
    assert.equal(config.gateway.listenPort, 17_872)
    assert.equal(config.devices.listenPort, 17_874)
    assert.equal(config.devices.identityName, 'yixin')
    assert.match(config.dataDir, /data$/u)
    assert.match(config.tokenFile, /data[\\/]token$/u)
    assert.deepEqual(normalizeConfig({}).gateway.listenPort, 17_872)
  })

  it('migrates a legacy token/pairing/devices.json once', () => {
    const root = temporaryDirectory()
    const legacyGateway = join(root, 'mobile-gateway', 'data')
    const legacyDevices = join(root, 'devices', 'data')
    const bridgeData = join(root, 'bridge', 'data')
    mkdirSync(legacyGateway, { recursive: true })
    mkdirSync(legacyDevices, { recursive: true })
    writeFileSync(join(legacyGateway, 'token'), `${TOKEN}\n`)
    writeFileSync(join(legacyGateway, 'pairing.json'), '{"version":1,"devices":{}}')
    writeFileSync(join(legacyDevices, 'devices.json'), '{"version":1,"devices":{}}')

    const copied = migrateLegacyData(
      { dataDir: bridgeData },
      { info() {}, warn() {} },
      root,
    )
    assert.equal(copied.length, 3)
    assert.ok(existsSync(join(bridgeData, 'token')))
    assert.ok(existsSync(join(bridgeData, 'pairing.json')))
    assert.ok(existsSync(join(bridgeData, 'devices.json')))
    // A second run keeps the files that are already there.
    assert.equal(
      migrateLegacyData({ dataDir: bridgeData }, { info() {}, warn() {} }, root).length,
      0,
    )
  })

  it('mounts gateway + devices + identity off, then stops cleanly', async () => {
    const gatewayPort = await freePort()
    const devicesPort = await freePort()
    const dataDir = temporaryDirectory()
    const { ctx, disposers, listeners, logs } = fakeContext()

    apply(ctx, {
      dataDir,
      gateway: {
        listenHost: '127.0.0.1',
        listenPort: gatewayPort,
        token: TOKEN,
        tokenFile: join(dataDir, 'token'),
        desktopUiProxy: false,
        peersListenPort: 0,
        peersName: 'smoke-desktop',
      },
      devices: {
        listenHost: '127.0.0.1',
        listenPort: devicesPort,
        token: TOKEN,
        tokenFile: join(dataDir, 'token'),
        subnet: '10.144.0.0/24',
        devicePort: 17873,
      },
    })

    const gatewayUrl = `http://127.0.0.1:${String(gatewayPort)}`
    const devicesUrl = `http://127.0.0.1:${String(devicesPort)}`
    try {
      const health = await waitFor(`${gatewayUrl}/api/health`)
      assert.equal(health.status, 200)
      assert.equal((await health.json()).ok, true)

      const denied = await waitFor(`${devicesUrl}/mesh/api/health`)
      assert.equal(denied.status, 401)

      const allowed = await waitFor(`${devicesUrl}/mesh/api/health`, {
        headers: { authorization: `Bearer ${TOKEN}` },
      })
      assert.equal(allowed.status, 200)
      const body = await allowed.json()
      assert.equal(body.ok, true)

      // The boot injection the devices panel reads must carry the shared token.
      const injection = listeners.find((entry) => entry.name === 'webserver/index-inject')
      assert.ok(injection, 'devices must subscribe to webserver/index-inject')
      const table = []
      injection.listener(table)
      assert.equal(table.length, 1)
      assert.equal(table[0].value.token, TOKEN)

      assert.ok(!logs.join('\n').includes(TOKEN), 'the token must never be logged')
      assert.ok(logs.some((line) => line.includes('mobile-bridge:gateway')), 'gateway log prefix')
      assert.ok(logs.some((line) => line.includes('[devices]')), 'devices log prefix')
    } finally {
      for (const { dispose } of disposers.reverse()) await dispose?.()
    }

    await assert.rejects(fetch(`${gatewayUrl}/api/health`), /fetch failed|ECONNREFUSED/u)
    await assert.rejects(fetch(`${devicesUrl}/mesh/api/health`), /fetch failed|ECONNREFUSED/u)
  })
})
