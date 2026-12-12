/**
 * Configuration, on-disk paths and the shared local token.
 *
 * The listener is fixed by contract at 127.0.0.1:17874; every field can still
 * be overridden from the profile row (tests use `listenPort: 0`).
 *
 * The bearer token is deliberately the **mobile-gateway** token: both desktop
 * side services are loopback-only halves of the same phone feature, and one
 * token means the phone/desktop operators rotate one secret. When that file is
 * absent (mobile-gateway not installed) the plugin falls back to its own
 * `data/token`, generating one on first start.
 */

import { existsSync, mkdirSync, readFileSync, writeFileSync } from 'node:fs'
import { randomBytes } from 'node:crypto'
import { dirname, join, resolve } from 'node:path'

import { PRIVATE_FILE_MODE, hardenFileModeSync } from '../platform.js'

export const VERSION = '0.1.0'
export const DEFAULT_LISTEN_HOST = '127.0.0.1'
export const DEFAULT_LISTEN_PORT = 17874
export const DEFAULT_SUBNET = '10.144.0.0/24'
export const DEFAULT_DEVICE_PORT = 17873
export const DEFAULT_SCAN_TIMEOUT_MS = 300
export const DEFAULT_SCAN_CONCURRENCY = 64
export const DEFAULT_SCAN_CACHE_MS = 30_000
export const DEFAULT_PAIR_TIMEOUT_MS = 5_000
export const DEFAULT_SESSIONS_TIMEOUT_MS = 5_000
export const DEFAULT_SESSIONS_COUNT_TIMEOUT_MS = 1_500
export const DEFAULT_HISTORY_TIMEOUT_MS = 20_000
export const DEFAULT_HISTORY_CACHE_MS = 30_000
export const DEFAULT_HISTORY_PAGE_LIMIT = 50
export const DEFAULT_PROMPT_TIMEOUT_MS = 10_000
export const DEFAULT_PROMPT_MAX_CHARS = 32_000
export const DEFAULT_STATE_TIMEOUT_MS = 5_000
export const DEFAULT_PEER_SELF_TIMEOUT_MS = 3_000
export const DEFAULT_SSE_HEARTBEAT_MS = 15_000
export const DEFAULT_BODY_LIMIT_BYTES = 64 * 1024

const OCTET = String.raw`(?:25[0-5]|2[0-4]\d|1\d\d|[1-9]?\d)`
const SUBNET_PATTERN = new RegExp(
  String.raw`^${OCTET}(?:\.${OCTET}){3}/(?:3[0-2]|[12]?\d)$`,
  'u',
)

/** Normalize the profile row; never throws on absent or malformed fields. */
export function normalizeConfig(raw = {}) {
  const value = raw && typeof raw === 'object' ? raw : {}
  const text = (candidate, fallback = '') =>
    typeof candidate === 'string' ? candidate.trim() : fallback
  const integer = (candidate, fallback, minimum, maximum) => {
    const number = Number(candidate)
    if (!Number.isFinite(number)) return fallback
    return Math.min(maximum, Math.max(minimum, Math.floor(number)))
  }
  const requestedSubnet = text(value.subnet, DEFAULT_SUBNET)
  const subnet = SUBNET_PATTERN.test(requestedSubnet) ? requestedSubnet : DEFAULT_SUBNET
  const rawHosts = value.scanHosts
  const scanHosts = (Array.isArray(rawHosts)
    ? rawHosts
    : typeof rawHosts === 'string' ? rawHosts.split(',') : [])
    .map((host) => (typeof host === 'string' ? host.trim() : ''))
    .filter((host) => host.length > 0)
  return {
    listenHost: text(value.listenHost, DEFAULT_LISTEN_HOST),
    listenPort: integer(value.listenPort, DEFAULT_LISTEN_PORT, 0, 65_535),
    subnet,
    devicePort: integer(value.devicePort, DEFAULT_DEVICE_PORT, 1, 65_535),
    scanHosts,
    scanTimeoutMs: integer(value.scanTimeoutMs, DEFAULT_SCAN_TIMEOUT_MS, 50, 10_000),
    scanConcurrency: integer(value.scanConcurrency, DEFAULT_SCAN_CONCURRENCY, 1, 256),
    scanCacheMs: integer(value.scanCacheMs, DEFAULT_SCAN_CACHE_MS, 0, 600_000),
    pairTimeoutMs: integer(value.pairTimeoutMs, DEFAULT_PAIR_TIMEOUT_MS, 200, 60_000),
    sessionsTimeoutMs: integer(value.sessionsTimeoutMs, DEFAULT_SESSIONS_TIMEOUT_MS, 200, 60_000),
    sessionsCountTimeoutMs: integer(
      value.sessionsCountTimeoutMs,
      DEFAULT_SESSIONS_COUNT_TIMEOUT_MS,
      100,
      30_000,
    ),
    historyTimeoutMs: integer(value.historyTimeoutMs, DEFAULT_HISTORY_TIMEOUT_MS, 500, 120_000),
    historyCacheMs: integer(value.historyCacheMs, DEFAULT_HISTORY_CACHE_MS, 0, 600_000),
    historyPageLimit: integer(value.historyPageLimit, DEFAULT_HISTORY_PAGE_LIMIT, 1, 200),
    promptTimeoutMs: integer(value.promptTimeoutMs, DEFAULT_PROMPT_TIMEOUT_MS, 500, 120_000),
    promptMaxChars: integer(value.promptMaxChars, DEFAULT_PROMPT_MAX_CHARS, 1_000, 200_000),
    stateTimeoutMs: integer(value.stateTimeoutMs, DEFAULT_STATE_TIMEOUT_MS, 200, 60_000),
    peerSelfTimeoutMs: integer(value.peerSelfTimeoutMs, DEFAULT_PEER_SELF_TIMEOUT_MS, 200, 15_000),
    sseHeartbeatMs: integer(value.sseHeartbeatMs, DEFAULT_SSE_HEARTBEAT_MS, 100, 60_000),
    bodyLimitBytes: integer(value.bodyLimitBytes, DEFAULT_BODY_LIMIT_BYTES, 256, 1024 * 1024),
    dataDir: text(value.dataDir),
    tokenFile: text(value.tokenFile),
    token: text(value.token),
    // Self-exclusion for discovery. The id is the persistent UUID shared with
    // the gateway (`<dataDir>/identity.json`), never a name-derived value:
    // `identityName` is display metadata only and `identityId` is an explicit
    // override for unusual deployments.
    identityName: text(value.identityName),
    identityId: text(value.identityId),
    logger: value.logger ?? console,
  }
}

/** Resolve the data directory against the package root (never the process cwd). */
export function resolveDataDir(config, moduleRoot) {
  return config.dataDir ? resolve(moduleRoot, config.dataDir) : join(moduleRoot, 'data')
}

/**
 * Token candidates in contract order: explicit config, the mobile-gateway
 * package next to this one (deployed profile), then the source checkout name
 * used while developing, then this plugin's own data directory.
 */
export function tokenCandidates(config, moduleRoot, dataDir) {
  const candidates = []
  if (config.tokenFile) candidates.push(resolve(moduleRoot, config.tokenFile))
  candidates.push(resolve(moduleRoot, '..', 'mobile-gateway', 'data', 'token'))
  candidates.push(resolve(moduleRoot, '..', 'dsh-mobile-gateway', 'data', 'token'))
  candidates.push(join(dataDir, 'token'))
  return candidates
}

/**
 * Read the shared local token, generating this plugin's own on first start.
 * @returns {{token: string, source: 'config'|'file'|'generated'|'ephemeral', tokenFile: string}}
 */
export function loadToken({ config, moduleRoot, dataDir, logger = console }) {
  if (config.token) return { token: config.token, source: 'config', tokenFile: '' }
  for (const file of tokenCandidates(config, moduleRoot, dataDir)) {
    if (!existsSync(file)) continue
    try {
      const stored = readFileSync(file, 'utf8').trim()
      if (stored) {
        hardenFileModeSync(file)
        return { token: stored, source: 'file', tokenFile: file }
      }
    } catch {
      // unreadable candidate: try the next one
    }
  }
  const token = randomBytes(24).toString('hex')
  const ownFile = join(dataDir, 'token')
  try {
    mkdirSync(dirname(ownFile), { recursive: true })
    writeFileSync(ownFile, `${token}\n`, { mode: PRIVATE_FILE_MODE })
    hardenFileModeSync(ownFile)
    logger.warn?.(`[devices] no shared token found; generated ${ownFile}`)
    return { token, source: 'generated', tokenFile: ownFile }
  } catch (error) {
    logger.warn?.(`[devices] cannot persist a token (${error?.message ?? error}); token is ephemeral`)
    return { token, source: 'ephemeral', tokenFile: '' }
  }
}

/** Constant-time-ish token comparison (length mismatch short-circuits). */
export function tokenMatches(expected, candidate) {
  if (typeof candidate !== 'string' || candidate.length !== expected.length) return false
  let diff = 0
  for (let index = 0; index < expected.length; index += 1) {
    diff |= expected.charCodeAt(index) ^ candidate.charCodeAt(index)
  }
  return diff === 0
}
