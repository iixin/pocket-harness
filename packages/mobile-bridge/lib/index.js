/**
 * `dsh-mobile-bridge` — the desktop half of the nearby-agent mobile features,
 * consolidated into one installable bundle.
 *
 * One Cordis row mounts three previously separate desktop plugins:
 *
 * | former row | capability | port |
 * |---|---|---|
 * | `mobile-gateway` | agentd-compatible HTTP+SSE projection of DSH sessions, `/auth`, pairing, the desktop-UI reverse proxy, and the mesh identity listener | 17872 / 17873 |
 * | `devices` | 「设备」 discovery, pairing and session/dialog forwarding for the sidebar panel | 17874 |
 * | `phone-bridge` | Android WebView composer buttons (client-only) | — |
 * | `session-link` | `?session=<id>` deep link (client-only) | — |
 *
 * The package is self-contained: relative paths only, no npm dependencies, and
 * every Host module is reached through `ctx` (or Node built-ins). The browser
 * half lives in `./client.js`, declared through `package.json` → `dsh.client`.
 *
 * Configuration is one object with three sections, so a profile no longer has
 * to keep four rows in sync:
 *
 * ```yaml
 * config:
 *   dataDir: './data'            # optional; token + pairings + devices.json
 *   gateway: { listenPort: 17872, desktopUiProxy: true, peersListenPort: 17873, ... }
 *   devices: { listenPort: 17874, subnet: '10.144.0.0/24', ... }
 * ```
 *
 * Existing installations keep working without re-pairing: on first start the
 * legacy `mobile-gateway` / `devices` data directories are copied into this
 * bundle's `data/` when present and the new file is still missing.
 */

import { copyFileSync, existsSync, mkdirSync } from 'node:fs'
import { dirname, join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

import { resolveDefaultDataDir } from './platform.js'
import { sharedDeviceIdentity } from './device-identity.js'
import {
  Config as gatewayConfigSchema,
  apply as mountGateway,
} from './gateway-index.js'
import {
  Config as devicesConfigSchema,
  apply as mountDevices,
} from './devices/index.js'

/** Package root (`<bundle>/lib/index.js` → `<bundle>`). */
export const PACKAGE_ROOT = resolve(dirname(fileURLToPath(import.meta.url)), '..')

/**
 * Normalize one profile row into the nested config this bundle consumes.
 *
 * Each section is normalized by the half that owns it, so defaults and bounds
 * stay exactly where their tests expect them. `dataDir` and `tokenFile` are
 * lifted to the top because both halves must share one token and one pairing
 * store.
 *
 * @param {object} raw profile row config
 * @returns {{dataDir: string, tokenFile: string, gateway: object, devices: object}}
 */
export function normalizeConfig(raw = {}) {
  const value = raw && typeof raw === 'object' ? raw : {}
  const dataDirCandidate = typeof value.dataDir === 'string' ? value.dataDir.trim() : ''
  const dataDir = dataDirCandidate
    ? resolve(PACKAGE_ROOT, dataDirCandidate)
    : resolveDefaultDataDir({ bundleRoot: PACKAGE_ROOT })

  const gateway = gatewayConfigSchema(value.gateway ?? {})
  const gatewayTokenFile = typeof gateway.tokenFile === 'string' ? gateway.tokenFile.trim() : ''
  const tokenFile = gatewayTokenFile ? resolve(PACKAGE_ROOT, gatewayTokenFile) : join(dataDir, 'token')

  const devices = devicesConfigSchema(value.devices ?? {})
  return {
    dataDir,
    tokenFile,
    gateway,
    devices: {
      ...devices,
      // Share the identifying name with the mesh identity listener so a scan
      // can never list this desktop as one of its own devices.
      identityName: devices.identityName || gateway.peersName,
    },
  }
}

/** Cordis config schema (Standard Schema v1 + callable/parse aliases). */
export function Config(value = {}) {
  return normalizeConfig(value)
}

/** Older callers and this package's tests use `.parse`. */
Config.parse = normalizeConfig

/** Standard Schema v1 (`~standard`); see https://standardschema.dev. */
Config['~standard'] = {
  version: 1,
  vendor: 'dsh-mobile-bridge',
  /**
   * @param {unknown} value raw config
   * @returns {{ value: object }} normalized config (never async, never throws)
   */
  validate(value) {
    return { value: normalizeConfig(value ?? {}) }
  },
}

/** The Session controller is the one Host service this bundle must have. */
export const inject = ['sessionController']

/** Files a previous split installation stored next to its own package. */
const LEGACY_FILES = [
  { from: ['mobile-gateway', 'dsh-mobile-gateway'], file: 'token' },
  { from: ['mobile-gateway', 'dsh-mobile-gateway'], file: 'pairing.json' },
  { from: ['mobile-gateway', 'dsh-mobile-gateway'], file: 'pairing.log' },
  { from: ['devices'], file: 'devices.json' },
]

/**
 * Copy a legacy installation's token, pairing rows and device store into this
 * bundle's data directory once, so an upgrade does not force every phone to
 * pair again.
 *
 * Only missing destination files are filled; a file the user already has wins.
 *
 * @param {{dataDir: string}} config normalized config
 * @param {{info?: Function, warn?: Function}} [logger]
 * @param {string} [legacyRoot] directory holding the sibling package folders
 *   (defaults to the profile's `plugins` directory; tests pass a fixture)
 * @returns {string[]} paths copied (for tests/diagnostics)
 */
export function migrateLegacyData(config, logger = console, legacyRoot = resolve(PACKAGE_ROOT, '..')) {
  const copied = []
  try {
    mkdirSync(config.dataDir, { recursive: true })
  } catch (error) {
    logger.warn?.(`[mobile-bridge] cannot create dataDir ${config.dataDir}: ${error?.message ?? error}`)
    return copied
  }
  for (const entry of LEGACY_FILES) {
    const target = join(config.dataDir, entry.file)
    if (existsSync(target)) continue
    for (const directory of entry.from) {
      const source = resolve(legacyRoot, directory, 'data', entry.file)
      if (!existsSync(source)) continue
      try {
        copyFileSync(source, target)
        copied.push(source)
        logger.info?.(`[mobile-bridge] migrated legacy ${entry.file} from ${source}`)
      } catch (error) {
        logger.warn?.(`[mobile-bridge] cannot migrate ${source}: ${error?.message ?? error}`)
      }
      break
    }
  }
  return copied
}

/**
 * Mount the gateway and the device service.
 *
 * Failures are contained per half: a busy gateway port must not stop the
 * devices panel from mounting, and a broken device listener must not take the
 * phone's session hub down with it.
 *
 * @param {object} ctx Cordis Context (Electron desktop profile)
 * @param {object} [rawConfig] row config
 * @returns {undefined}
 */
export function apply(ctx, rawConfig = {}) {
  const logger = ctx.logger ?? console
  const config = normalizeConfig(rawConfig)
  migrateLegacyData(config, logger)
  // Resolve (creating on first start) the permanent device identity **before**
  // either half opens its store: the first call also remaps legacy
  // `desktop-<name>-<hash>` rows, and a store that loaded the old keys first
  // would rewrite them on its next save.
  sharedDeviceIdentity({
    dataDir: config.dataDir,
    name: config.gateway.peersName || config.devices.identityName || undefined,
    logger,
  })

  mountGateway(ctx, {
    ...config.gateway,
    dataDir: config.dataDir,
    tokenFile: config.tokenFile,
  })

  mountDevices(ctx, {
    ...config.devices,
    dataDir: config.dataDir,
    tokenFile: config.tokenFile,
  })

  return undefined
}

export default { name: 'mobile-bridge', inject, Config, apply, normalizeConfig }
