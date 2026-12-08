/**
 * Cordis plugin entry: 「设备」 discovery + pairing for the desktop profile.
 *
 * The package is self-contained and relocatable (relative paths only, no npm
 * dependencies). The Cordis contract mirrors dsh-mobile-gateway:
 *
 * - `Config` is a **Standard Schema** (`Config['~standard'].validate`) because
 *   the Loader validates every row through that interface;
 * - `inject` lists only `sessionController` (proven present in this profile);
 *   everything else is read lazily, so a service rename cannot stop the mount;
 * - a `ctx.effect` disposer owns the listener, because Electron calls
 *   `shutdown.shutdown(0)` and then `process.exit()`.
 *
 * The browser half is `lib/client.js`. It receives `baseUrl` + token through a
 * `webserver/index-inject` `global` row (`globalThis.__DSH_DEVICES_BOOT__`):
 * the page is already the authenticated local shell, and the fixed HTTP port
 * is a different origin, so the client needs the bearer token for the
 * cross-origin call. The token is never logged.
 */

import { dirname, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import { createDeviceStore } from './store.js'
import { loadToken, normalizeConfig, resolveDataDir, VERSION } from './config.js'
import { createMeshServer } from './server.js'
import { sharedPairingStore } from '../pairing.js'

const MODULE_ROOT = resolve(dirname(fileURLToPath(import.meta.url)), '..')

/** The Session controller is the profile dependency this row mounts alongside. */
export const inject = ['sessionController']

/**
 * Plugin config (Standard Schema v1 + callable/parse aliases for tests).
 * @param {object} value raw row config from cordis.patch.yml
 */
export function Config(value = {}) {
  return normalizeConfig(value)
}

/** Older callers and this package's tests use `.parse`. */
Config.parse = normalizeConfig

/** Standard Schema v1 (`~standard`); see https://standardschema.dev. */
Config['~standard'] = {
  version: 1,
  vendor: 'dsh-devices',
  /**
   * @param {unknown} value raw config
   * @returns {{ value: object }} normalized config (never async, never throws)
   */
  validate(value) {
    return { value: normalizeConfig(value ?? {}) }
  },
}

/**
 * Mount the discovery service and its boot injection.
 * @param {object} ctx Cordis Context (Electron desktop profile)
 * @param {object} [rawConfig] row config
 * @returns {undefined}
 */
export function apply(ctx, rawConfig = {}) {
  const logger = ctx.logger ?? console
  const config = normalizeConfig(rawConfig)
  const dataDir = resolveDataDir(config, MODULE_ROOT)
  const tokenInfo = loadToken({ config, moduleRoot: MODULE_ROOT, dataDir, logger })
  const store = createDeviceStore({ file: resolve(dataDir, 'devices.json'), logger })
  // Same instance the gateway mounts (same absolute dataDir) so the panel's
  // 「允许它控制我」 writes exactly the rows `/pair` and the gateway enforce on.
  // Lookup only: a devices-only mount must not create a pairing file.
  const pairing = sharedPairingStore({ dataDir, logger, create: false })
  const mesh = createMeshServer({ config, token: tokenInfo.token, store, pairing, logger })

  const startTask = mesh.start().then((info) => {
    logger.info?.(
      `[devices] ready at ${info.url} ` +
      `(subnet=${config.subnet} devicePort=${String(config.devicePort)}, ` +
      `tokenSource=${tokenInfo.source}, dataDir=${dataDir})`,
    )
    logger.info?.(`[devices] paired devices on disk: ${store.list().length}`)
    return info
  }).catch((error) => {
    // A busy port must not take the Host down; the panel reports "未连接".
    logger.error?.(`[devices] failed to start: ${error?.message ?? error}`)
    return undefined
  })

  // The page needs the loopback origin and the bearer token to call this
  // server cross-origin. `webserver/index-inject` rows are rendered into the
  // served index and carried to the Electron document as boot injections.
  ctx.effect?.(() => {
    const off = ctx.on?.('webserver/index-inject', (table) => {
      if (!Array.isArray(table)) return
      table.push({
        kind: 'global',
        name: '__DSH_DEVICES_BOOT__',
        value: { baseUrl: mesh.baseUrl(), token: tokenInfo.token, version: VERSION },
      })
    })
    return () => {
      off?.()
    }
  }, 'devices: boot injection')

  ctx.effect?.(() => {
    let stopped = false
    return async () => {
      if (stopped) return
      stopped = true
      try {
        await startTask
      } catch {
        // start() already logged; nothing to unwind.
      }
      try {
        await mesh.stop()
      } catch (error) {
        logger.warn?.(`[devices] shutdown failed: ${error?.message ?? error}`)
      }
      logger.info?.('[devices] stopped')
    }
  }, 'devices: HTTP listener')

  return undefined
}

export default { name: 'devices', inject, Config, apply }
