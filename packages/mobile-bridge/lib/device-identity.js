/**
 * This desktop's **permanent** device identity: `<dataDir>/identity.json`.
 *
 * Why this file exists
 * --------------------
 * The id used to be derived from the advertised display name:
 *
 *   id = `desktop-${slug(name)}-${sha1(name).slice(0, 6)}`
 *
 * That made the id a *property of the name*, with two consequences that are
 * both user-visible bugs:
 *
 * 1. Two machines with the same name advertise the same id, and the phone
 *    (`crates/host/src/peers.rs`) keys discovery by id, so it collapses them
 *    into a single row. The distributed bundle even hardcoded
 *    `peersName: yixin`, so *every* installation called itself "yixin".
 * 2. Renaming a machine minted a new id: the same physical desktop became a
 *    "new device", and every prior pairing (keyed by id) was lost.
 *
 * So the id is now a random UUID v4 generated exactly once on first start and
 * never derived from anything. `name` is display only and may be changed (or
 * overridden by `peersName`) without touching the id. The address a scan
 * reports is not identity either: it changes with the mesh/DHCP.
 *
 * The id is only meaningful together with the data directory that holds it:
 * two instances with different `dataDir` are two devices even when they run on
 * one machine with one hostname. Delete/restore `identity.json` carefully — a
 * fresh id means every phone must pair again.
 *
 * Legacy migration
 * ----------------
 * A row persisted under the old `desktop-<name>-<hash>` id is remapped to the
 * new UUID by name + address (see `migrateIdentityRecords`), keeping tokens.
 * A legacy-looking row that cannot be attributed to this machine is reported
 * as "needs re-pairing" instead of being dropped silently.
 */

import { existsSync, mkdirSync, readFileSync, renameSync, writeFileSync } from 'node:fs'
import { createHash, randomUUID } from 'node:crypto'
import { hostname, networkInterfaces } from 'node:os'
import { dirname, isAbsolute, join, resolve } from 'node:path'

import { PRIVATE_FILE_MODE, hardenFileModeSync } from './platform.js'

/** File name inside the shared data directory. */
export const IDENTITY_FILE = 'identity.json'
/** File schema version. */
export const IDENTITY_VERSION = 1
/** Files whose `devices` map may still hold a legacy desktop id. */
const LEGACY_RECORD_FILES = ['pairing.json', 'devices.json', 'peers.json']
/** Anything the old derivation could have produced. */
const LEGACY_ID_PATTERN = /^desktop-[a-z0-9-]+-[0-9a-f]{6}$/u

/**
 * The old, name-derived id. Kept only to recognise and migrate persisted rows
 * and for callers that still import it; never use it as the device id again.
 *
 * @param {string} [name] advertised name (default: hostname)
 * @returns {string} `desktop-<slug>-<sha1[0..6]>`
 */
export function legacyPeersIdentityId(name = hostname()) {
  const safe = String(name)
    .toLowerCase()
    .replace(/[^a-z0-9]+/gu, '-')
    .replace(/^-+|-+$/gu, '')
    .slice(0, 40)
  const digest = createHash('sha1').update(String(name)).digest('hex').slice(0, 6)
  return `desktop-${safe || 'host'}-${digest}`
}

/** True for an id produced by the old name derivation (never a UUID). */
export function isLegacyDesktopId(id) {
  return typeof id === 'string' && LEGACY_ID_PATTERN.test(id)
}

/** True for a value that is a canonical UUID (our new id shape). */
export function isUuid(value) {
  return typeof value === 'string'
    && /^[0-9a-f]{8}-[0-9a-f]{4}-[1-5][0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/iu.test(value)
}

/** Absolute path of the identity file, or '' when there is no data directory. */
export function identityPath(dataDir) {
  if (typeof dataDir !== 'string' || !dataDir.trim()) return ''
  return join(dataDir, IDENTITY_FILE)
}

/** Read the identity document; `null` when absent, unreadable or malformed. */
export function readDeviceIdentity(dataDir) {
  const file = identityPath(dataDir)
  if (!file || !existsSync(file)) return null
  try {
    const parsed = JSON.parse(readFileSync(file, 'utf8'))
    if (parsed === null || typeof parsed !== 'object') return null
    const id = typeof parsed.id === 'string' ? parsed.id.trim() : ''
    if (!id) return null
    return {
      version: Number.isFinite(parsed.version) ? Number(parsed.version) : 0,
      id,
      name: typeof parsed.name === 'string' ? parsed.name.trim() : '',
      createdAt: Number.isFinite(parsed.createdAt) ? Number(parsed.createdAt) : 0,
    }
  } catch {
    return null
  }
}

/** Atomic JSON write with owner-only permissions. */
function writeJsonAtomic(file, value) {
  mkdirSync(dirname(file), { recursive: true })
  const temporary = `${file}.tmp-${String(process.pid)}`
  writeFileSync(temporary, `${JSON.stringify(value, null, 2)}\n`, { mode: PRIVATE_FILE_MODE })
  hardenFileModeSync(temporary)
  renameSync(temporary, file)
  hardenFileModeSync(file)
}

/**
 * Create `identity.json` for a fresh installation.
 *
 * `flag: 'wx'` makes the create race-safe: two processes mounting the bundle at
 * the same moment (the gateway and the devices halves) cannot mint two ids;
 * the loser reads the winner's file.
 */
function createDeviceIdentity(dataDir, id, name) {
  const file = identityPath(dataDir)
  const document = {
    version: IDENTITY_VERSION,
    id,
    name,
    createdAt: Date.now(),
  }
  mkdirSync(dirname(file), { recursive: true })
  try {
    writeFileSync(file, `${JSON.stringify(document, null, 2)}\n`, {
      mode: PRIVATE_FILE_MODE,
      flag: 'wx',
      encoding: 'utf8',
    })
    hardenFileModeSync(file)
    return document
  } catch (error) {
    if (error?.code === 'EEXIST') return readDeviceIdentity(dataDir)
    throw error
  }
}

/**
 * Read the persistent identity, creating it on first start.
 *
 * @param {object} [options]
 * @param {string} [options.dataDir] shared data directory ('' = memory only)
 * @param {string} [options.name] display-name hint (config `peersName`)
 * @param {string} [options.id] explicit id override (config `identityId`)
 * @param {object} [options.logger]
 * @returns {{id:string, name:string, file:string, created:boolean}}
 */
export function loadOrCreateDeviceIdentity(options = {}) {
  const logger = options.logger ?? console
  const dataDir = typeof options.dataDir === 'string' ? options.dataDir.trim() : ''
  const overrideId = typeof options.id === 'string' ? options.id.trim() : ''
  const configName = typeof options.name === 'string' ? options.name.trim() : ''
  const stored = readDeviceIdentity(dataDir)
  const file = identityPath(dataDir)
  let id
  let name
  let created = false
  if (stored !== null) {
    id = stored.id
    name = stored.name
  } else {
    id = randomUUID()
    name = configName || hostname()
    if (dataDir) {
      try {
        const document = createDeviceIdentity(dataDir, id, name)
        // Another process may have won the race; adopt its document verbatim.
        if (document && document.id !== id) {
          id = document.id
          name = document.name
        } else {
          created = true
          logger.info?.(`[identity] created persistent device identity at ${file} (id=${id}, name=${name})`)
        }
      } catch (error) {
        logger.warn?.(`[identity] cannot persist ${IDENTITY_FILE} in ${dataDir}: ${error?.message ?? error}; id is ephemeral for this process`)
      }
    }
  }
  if (overrideId) id = overrideId
  const displayName = configName || name || hostname()
  return { id, name: displayName, file, created }
}

/** Shared instances keyed by absolute data directory (one per process). */
const SHARED = new Map()

/**
 * One identity per data directory, shared by the gateway, the identity listener
 * and the 「设备」 panel so the id they advertise and the id they refuse to list
 * as a peer are always the same value.
 *
 * The first call for a directory also migrates legacy id rows, which must
 * happen **before** `PairingStore`/`DeviceStore` load their files (they would
 * otherwise keep the old keys in memory and rewrite them on the next save).
 *
 * @param {object} [options] `{dataDir, name, id, logger}`
 * @returns {{id:string, name:string, file:string, created:boolean}}
 */
export function sharedDeviceIdentity(options = {}) {
  const dataDir = typeof options.dataDir === 'string' && options.dataDir.trim()
    ? resolve(options.dataDir)
    : ''
  const key = dataDir
  const existing = SHARED.get(key)
  if (existing !== undefined) return existing
  const identity = loadOrCreateDeviceIdentity({ ...options, dataDir })
  SHARED.set(key, identity)
  if (dataDir) {
    try {
      migrateIdentityRecords({ dataDir, identity, logger: options.logger ?? console })
    } catch (error) {
      options.logger?.warn?.(`[identity] legacy id migration failed: ${error?.message ?? error}`)
    }
  }
  return identity
}

/** Drop the process cache (tests create many temporary data directories). */
export function resetSharedIdentities() {
  SHARED.clear()
}

// --------------------------------------------------------------- migration

/** Host part of `http://host:port/...` ('' when it is not an http URL). */
function hostOf(baseUrl) {
  const match = /^https?:\/\/(\[[^\]]+\]|[^/:]+)(?::\d+)?/iu.exec(String(baseUrl ?? ''))
  if (!match) return ''
  return match[1].replace(/^\[|\]$/gu, '')
}

/**
 * The peer address a persisted row carries, whichever field the row uses:
 * `baseUrl`/`base_url` are HTTP URLs (`devices.json`/`peers.json`), while the
 * desktop pairing store records the bare TCP source (`peerAddress`).
 */
function addressOfRecord(row) {
  const baseUrl = row.baseUrl ?? row.base_url
  if (typeof baseUrl === 'string' && baseUrl.trim()) {
    const host = hostOf(baseUrl)
    if (host) return host.toLowerCase()
  }
  const peer = typeof row.peerAddress === 'string' ? row.peerAddress.trim() : ''
  if (!peer) return ''
  let text = peer.toLowerCase()
  if (text.startsWith('::ffff:')) text = text.slice('::ffff:'.length)
  const bracketed = /^\[([^\]]+)\](?::\d+)?$/u.exec(text)
  if (bracketed) return bracketed[1]
  const withPort = /^([^:]+):\d+$/u.exec(text)
  return withPort ? withPort[1] : text
}

/** Non-internal IPv4 addresses of this machine (loopback included). */
function localAddresses() {
  const addresses = new Set(['127.0.0.1', '::1'])
  try {
    for (const entries of Object.values(networkInterfaces())) {
      for (const entry of entries ?? []) {
        if (entry && typeof entry.address === 'string') addresses.add(entry.address)
      }
    }
  } catch {
    // networkInterfaces can throw in unusual sandboxes; the loopback entries win.
  }
  return addresses
}

function sameName(left, right) {
  return typeof left === 'string' && typeof right === 'string'
    && left.trim().toLowerCase() === right.trim().toLowerCase()
}

/**
 * Remap persisted rows that were keyed by the old name-derived id.
 *
 * Matching is "name + address", exactly the two facts an upgrade still has:
 * a row is attributed to this machine when its name equals one of ours and its
 * address is one of our addresses (or empty), and its key is one of the legacy
 * ids our current/previous names produce. The row keeps its token/secret; only
 * the key changes. The original file is backed up first.
 *
 * @param {object} options
 * @param {string} options.dataDir
 * @param {{id:string, name:string}} options.identity
 * @param {string[]} [options.legacyNames] extra names this machine was known by
 * @param {object} [options.logger]
 * @returns {{remapped: object[], needsRepair: object[], files: string[]}}
 */
export function migrateIdentityRecords({ dataDir, identity, legacyNames = [], logger = console } = {}) {
  const result = { remapped: [], needsRepair: [], files: [] }
  if (!dataDir || !identity?.id) return result
  const names = [identity.name, ...(Array.isArray(legacyNames) ? legacyNames : []), hostname()]
    .map((name) => (typeof name === 'string' ? name.trim() : ''))
    .filter((name, index, list) => name.length > 0 && list.indexOf(name) === index)
  const legacyIds = new Set(names.map((name) => legacyPeersIdentityId(name)))
  const local = localAddresses()

  for (const file of LEGACY_RECORD_FILES) {
    const path = join(dataDir, file)
    if (!existsSync(path)) continue
    let document
    try {
      document = JSON.parse(readFileSync(path, 'utf8'))
    } catch {
      continue
    }
    if (document === null || typeof document !== 'object') continue
    const devices = document.devices
    if (devices === null || typeof devices !== 'object' || Array.isArray(devices)) continue
    let changed = false

    for (const [key, row] of Object.entries(devices)) {
      if (!row || typeof row !== 'object') continue
      const id = typeof row.id === 'string' && row.id.trim() ? row.id.trim() : key
      if (!isLegacyDesktopId(id)) continue
      const rowName = typeof row.name === 'string' ? row.name : ''
      const address = addressOfRecord(row)
      const nameHit = names.some((name) => sameName(name, rowName))
      const exactId = legacyIds.has(id)
      const addressHit = address !== '' && local.has(address)
      // Never adopt another machine's row: a legacy id that is not ours and a
      // name that is not ours stays untouched (that is a different desktop).
      if (!exactId && !(nameHit && (addressHit || address === ''))) {
        if (nameHit) {
          result.needsRepair.push({ file, id, name: rowName, reason: 'name-matches-but-address-does-not' })
          logger.warn?.(
            `[identity] ${file}: legacy device "${rowName}" (${id}) could not be mapped to this device ` +
            `(${address || 'no address'}); 需要重新配对 / needs re-pairing`,
          )
        }
        continue
      }
      if (id === identity.id) continue
      const existing = devices[identity.id]
      if (existing && typeof existing === 'object') {
        // Keep the current row's newest secret; only fill its blanks from the
        // legacy row so a re-pair made after the upgrade is never downgraded.
        if (typeof existing.token === 'string' && existing.token) {
          // Newer token wins.
        } else if (typeof row.token === 'string' && row.token) {
          existing.token = row.token
        }
        if (typeof existing.tokenSha256 === 'string' && existing.tokenSha256) {
          // Newer digest wins.
        } else if (typeof row.tokenSha256 === 'string' && row.tokenSha256) {
          existing.tokenSha256 = row.tokenSha256
        }
        if (!existing.baseUrl && row.baseUrl) existing.baseUrl = row.baseUrl
        if (!existing.base_url && row.base_url) existing.base_url = row.base_url
        if (!existing.name && row.name) existing.name = row.name
        if (!existing.peerAddress && row.peerAddress) existing.peerAddress = row.peerAddress
        if (!existing.port && row.port) existing.port = row.port
        logger.info?.(
          `[identity] ${file}: folded legacy id ${id} ("${rowName}") into existing ${identity.id}`,
        )
      } else {
        devices[identity.id] = { ...row, id: identity.id }
        logger.info?.(
          `[identity] ${file}: mapped legacy id ${id} ("${rowName}" @ ${address || 'unknown'}) ` +
          `to persistent id ${identity.id}`,
        )
      }
      delete devices[key]
      result.remapped.push({ file, from: id, to: identity.id, name: rowName, address })
      changed = true
    }

    if (changed) {
      const backup = `${path}.bak-identity-${String(Date.now())}`
      try {
        writeFileSync(backup, readFileSync(path), { mode: PRIVATE_FILE_MODE })
        hardenFileModeSync(backup)
        writeJsonAtomic(path, document)
        result.files.push(path)
      } catch (error) {
        logger.warn?.(`[identity] cannot rewrite ${path}: ${error?.message ?? error}`)
      }
    }
  }
  return result
}

/** Resolve a possibly relative data directory against a module root. */
export function resolveDataDirPath(dataDir, root = '') {
  if (typeof dataDir !== 'string' || !dataDir.trim()) return ''
  return isAbsolute(dataDir) ? dataDir : resolve(root, dataDir)
}

export default {
  IDENTITY_FILE,
  IDENTITY_VERSION,
  isLegacyDesktopId,
  isUuid,
  identityPath,
  legacyPeersIdentityId,
  loadOrCreateDeviceIdentity,
  migrateIdentityRecords,
  readDeviceIdentity,
  resetSharedIdentities,
  sharedDeviceIdentity,
}
