/**
 * Desktop-side pairing: a short-lived 6-digit code -> long-lived device token.
 *
 * The phone's Rust Host discovers this desktop through the token-free
 * `GET /api/device`, but discovery alone cannot open the desktop UI: the
 * gateway's bearer token is the trust boundary. Pairing fills that gap without
 * ever putting the gateway's main token on the wire:
 *
 *   desktop UI (http://127.0.0.1:<gateway>/pair)   shows 123 456 + countdown
 *   phone      POST http://<desktop>:17873/api/pair/claim {code,device}
 *   desktop    -> one random token per paired device, persisted here
 *   phone      stores that token, sends `Authorization: Bearer <token>` on the
 *              proxied desktop UI
 *
 * Properties:
 *   - the code is random, 6 digits, single-use, and expires (default 10 min);
 *   - a code is persisted across restarts until it expires, so a desktop restart
 *     during pairing does not strand the user;
 *   - each claim mints an independent 24-byte token; the file stores only its
 *     SHA-256, so a copied `pairing.json` contains no usable credential;
 *   - tokens and the code are never logged or echoed outside the claim response;
 *   - wrong codes are rate limited in memory (not persisted: a restart also
 *     resets the lockout, which is acceptable because the code space is
 *     1e6 and each attempt costs a fresh TCP round trip).
 */

import { createHash, randomBytes, randomInt, timingSafeEqual } from 'node:crypto'
import { appendFileSync, existsSync, mkdirSync, readFileSync, renameSync, writeFileSync } from 'node:fs'
import { dirname, join } from 'node:path'

import { PRIVATE_FILE_MODE, hardenFileModeSync } from './platform.js'

/** File name inside the gateway data directory. */
export const PAIRING_FILE = 'pairing.json'
/** File schema version. */
export const PAIRING_VERSION = 1
/** Code lifetime (10 minutes). */
export const DEFAULT_TTL_MS = 10 * 60 * 1000
/** Wrong-code attempts allowed inside one window. */
export const DEFAULT_MAX_FAILURES = 8
/** Failure window. */
export const DEFAULT_FAILURE_WINDOW_MS = 60 * 1000
/** Number of digits in a pairing code. */
export const CODE_LENGTH = 6
/** Per-claim persisted device limit (defensive). */
export const MAX_PAIRED_DEVICES = 32

const CODE_PATTERN = new RegExp(`^\\d{${CODE_LENGTH}}$`, 'u')

/** Constant-time string compare that never throws. */
export function constantTimeEqual(expected, candidate) {
  if (typeof expected !== 'string' || typeof candidate !== 'string') return false
  if (expected.length !== candidate.length) return false
  try {
    return timingSafeEqual(Buffer.from(expected), Buffer.from(candidate))
  } catch {
    return false
  }
}

/** `123456` / `123 456` / ` 123456 ` -> `123456`; anything else -> ''. */
export function normalizePairingCode(input) {
  if (typeof input !== 'string' && typeof input !== 'number') return ''
  const text = String(input).replace(/[\s-]/gu, '')
  return CODE_PATTERN.test(text) ? text : ''
}

/** Store only a digest of the device token, never the token itself. */
function digestToken(token) {
  return createHash('sha256').update(String(token)).digest('hex')
}

/**
 * Normalize the TCP source address recorded at claim time.
 *
 * The desktop's peers-identity listener sees the phone's EasyTier address
 * (`10.144.0.3`) or, after `adb forward`, loopback. Storing it lets the 「设备」
 * panel match a discovery row (whose `baseUrl` carries the same IP) to the
 * gateway pairing row without inventing an id mapping. Pure display metadata:
 * it is never a credential, and an empty/unknown value is allowed.
 */
export function normalizePeerAddress(value) {
  if (typeof value !== 'string') return ''
  let text = value.trim()
  if (!text) return ''
  // Dual-stack sockets report IPv4 peers as `::ffff:10.144.0.3`.
  if (text.toLowerCase().startsWith('::ffff:')) text = text.slice('::ffff:'.length)
  return text.slice(0, 80)
}

function readState(path) {
  try {
    if (!existsSync(path)) return null
    const parsed = JSON.parse(readFileSync(path, 'utf8'))
    if (!parsed || typeof parsed !== 'object') return null
    return parsed
  } catch {
    return null
  }
}

/**
 * In-memory pairing state with an atomic JSON file behind it.
 *
 * The file shape is for operators/tests only:
 * `{version, code, expiresAt, devices: {<id>: {id,name,tokenSha256,pairedAt}}}`
 * (no plaintext token, no log output).
 */
export class PairingStore {
  /**
   * @param {object} [options]
   * @param {string} [options.dataDir] directory for `pairing.json` ('' = memory only)
   * @param {number} [options.ttlMs] code lifetime
   * @param {number} [options.maxFailures] wrong attempts per window
   * @param {number} [options.failureWindowMs] failure window
   * @param {() => number} [options.now] clock injection (tests)
   * @param {object} [options.logger]
   */
  constructor(options = {}) {
    this.dataDir = typeof options.dataDir === 'string' ? options.dataDir : ''
    this.file = this.dataDir ? join(this.dataDir, PAIRING_FILE) : ''
    /** Operator-facing audit trail (no codes, no tokens). */
    this.auditFile = this.dataDir ? join(this.dataDir, 'pairing.log') : ''
    this.ttlMs = Number.isFinite(options.ttlMs) && options.ttlMs > 0
      ? Math.floor(options.ttlMs)
      : DEFAULT_TTL_MS
    this.maxFailures = Number.isInteger(options.maxFailures) && options.maxFailures > 0
      ? options.maxFailures
      : DEFAULT_MAX_FAILURES
    this.failureWindowMs = Number.isFinite(options.failureWindowMs) && options.failureWindowMs > 0
      ? Math.floor(options.failureWindowMs)
      : DEFAULT_FAILURE_WINDOW_MS
    this.now = typeof options.now === 'function' ? options.now : () => Date.now()
    this.logger = options.logger ?? console
    this.code = ''
    this.expiresAt = 0
    this.devices = new Map()
    this.failures = []
    this.#load()
    this.ensureCode()
  }

  #load() {
    const state = readState(this.file)
    if (!state || state.version !== PAIRING_VERSION) {
      if (this.file && existsSync(this.file)) {
        this.logger.warn?.(`[mobile-gateway] ignoring unreadable pairing state at ${this.file}`)
      }
    } else {
      if (typeof state.code === 'string' && CODE_PATTERN.test(state.code)) this.code = state.code
      if (Number.isFinite(state.expiresAt)) this.expiresAt = Number(state.expiresAt)
      if (state.devices && typeof state.devices === 'object') {
        for (const [id, row] of Object.entries(state.devices)) {
          if (!row || typeof row !== 'object') continue
          if (typeof row.tokenSha256 !== 'string' || row.tokenSha256.length !== 64) continue
          this.devices.set(id, {
            id,
            name: typeof row.name === 'string' ? row.name : id,
            tokenSha256: row.tokenSha256,
            pairedAt: Number.isFinite(row.pairedAt) ? Number(row.pairedAt) : 0,
            // Pairing is not permission: old documents (and migrated rows) read
            // as "not allowed" until the desktop operator flips the switch.
            allowInbound: row.allowInbound === true,
            // Set on claims made after this field existed; the panel uses it to
            // match its discovery rows. Missing on older rows.
            peerAddress: normalizePeerAddress(row.peerAddress),
          })
        }
      }
    }
  }

  #persist() {
    if (!this.file) return
    const devices = {}
    for (const [id, row] of this.devices) {
      devices[id] = {
        id: row.id,
        name: row.name,
        tokenSha256: row.tokenSha256,
        pairedAt: row.pairedAt,
        allowInbound: row.allowInbound === true,
        peerAddress: row.peerAddress ?? '',
      }
    }
    const payload = {
      version: PAIRING_VERSION,
      code: this.code,
      expiresAt: this.expiresAt,
      devices,
    }
    try {
      mkdirSync(dirname(this.file), { recursive: true })
      const temporary = `${this.file}.tmp`
      writeFileSync(temporary, `${JSON.stringify(payload, null, 2)}\n`, { mode: PRIVATE_FILE_MODE })
      renameSync(temporary, this.file)
      // `mode` only applies when the temp file is created. A pairing.json
      // copied in from an older install can be 0644, so tighten it explicitly
      // (a no-op on Windows, where ACLs come from the parent directory).
      hardenFileModeSync(this.file)
    } catch (error) {
      this.logger.warn?.(`[mobile-gateway] cannot persist pairing state: ${error?.message ?? error}`)
    }
  }

  /** Append one line to `pairing.log`; never includes a code or a token. */
  #audit(message) {
    if (!this.auditFile) return
    try {
      appendFileSync(this.auditFile, `${new Date(this.now()).toISOString()} ${message}\n`, { mode: PRIVATE_FILE_MODE })
      hardenFileModeSync(this.auditFile)
    } catch {
      // Auditing must never break pairing.
    }
  }

  #newCode(now) {
    let code = ''
    do {
      code = String(randomInt(0, 10 ** CODE_LENGTH)).padStart(CODE_LENGTH, '0')
    } while (code === this.code)
    this.code = code
    this.expiresAt = now + this.ttlMs
    this.#audit('code generated')
  }

  /**
   * Return the live code, rotating an absent/expired one.
   * Never throws: an internal failure still yields a usable in-memory code.
   */
  ensureCode() {
    const now = this.now()
    const expired = !this.code || !this.expiresAt || now >= this.expiresAt
    if (!expired) return this.current()
    this.#newCode(now)
    this.#persist()
    return this.current()
  }

  /** Snapshot for the desktop UI and `/api/pair/state`. */
  current() {
    const now = this.now()
    const expiresAt = this.expiresAt
    return {
      code: this.code,
      expiresAt,
      ttlMs: this.ttlMs,
      remainingMs: Math.max(0, expiresAt - now),
      expired: expiresAt <= now,
      paired: this.devices.size > 0,
      devices: this.devices.size,
    }
  }

  /** Rotate the code (desktop "换一个" button). */
  regenerate() {
    this.#newCode(this.now())
    this.failures = []
    this.#persist()
    return this.current()
  }

  /** True when at least one device has claimed a token. */
  isPaired() {
    return this.devices.size > 0
  }

  /** Number of paired devices (safe to expose: no identifiers). */
  pairedCount() {
    return this.devices.size
  }

  /** Device rows without any token material. */
  deviceRows() {
    return [...this.devices.values()]
      .map((row) => ({
        id: row.id,
        name: row.name,
        pairedAt: row.pairedAt,
        allowInbound: row.allowInbound === true,
        // LAN/EasyTier address the claim arrived from ('' when unknown).
        peerAddress: row.peerAddress ?? '',
      }))
      .sort((left, right) => left.pairedAt - right.pairedAt)
  }

  /**
   * Which paired device holds this token? `null` when no row matches.
   *
   * Only the digest is stored, so the comparison is per-device constant-time.
   */
  deviceForToken(token) {
    if (typeof token !== 'string' || token.length === 0) return null
    const digest = digestToken(token)
    for (const row of this.devices.values()) {
      if (constantTimeEqual(row.tokenSha256, digest)) return row.id
    }
    return null
  }

  /** Whether one paired device may control this desktop right now. */
  allowInbound(id) {
    const row = this.devices.get(String(id))
    return row !== undefined && row.allowInbound === true
  }

  /**
   * Set one device's inbound grant. This is independent of its token: the
   * token stays valid, only control requests are refused while it is off.
   */
  setAllowInbound(id, allow) {
    const row = this.devices.get(String(id))
    if (row === undefined) return null
    row.allowInbound = allow === true
    this.#persist()
    this.#audit(`allow inbound id=${String(id)} allow=${row.allowInbound ? 'true' : 'false'}`)
    return { id: row.id, allowInbound: row.allowInbound }
  }

  /** Check a bearer/cookie token without revealing which device matched. */
  hasToken(token) {
    if (typeof token !== 'string' || token.length === 0) return false
    const digest = digestToken(token)
    for (const row of this.devices.values()) {
      if (constantTimeEqual(row.tokenSha256, digest)) return true
    }
    return false
  }

  /** Forget one paired device (desktop revoke); its token stops working. */
  revoke(id) {
    const removed = this.devices.delete(String(id))
    if (removed) {
      this.#persist()
      this.#audit(`revoked device id=${String(id)}`)
    }
    return removed
  }

  /**
   * Revoke every paired device and rotate the code, so neither an issued token
   * nor a code captured before the click can be replayed.
   *
   * @returns {{revoked:number, code:string, devices:number}} audit-friendly
   *   summary (no token material)
   */
  revokeAll() {
    const revoked = this.devices.size
    this.devices.clear()
    this.#newCode(this.now())
    this.failures = []
    this.#persist()
    this.logger.info?.(`[mobile-gateway] revoked all paired devices: ${String(revoked)}`)
    this.#audit(`revoked all devices count=${String(revoked)} code-rotated`)
    return { revoked, code: this.code, devices: 0 }
  }

  #failureWindow() {
    const cutoff = this.now() - this.failureWindowMs
    this.failures = this.failures.filter((at) => at > cutoff)
    return this.failures
  }

  /**
   * Consume a code and mint a per-device token.
   *
   * @param {object} request
   * @param {string} request.code raw 6-digit code (spaces allowed)
   * @param {string} [request.deviceId] caller identity, for the device row
   * @param {string} [request.deviceName] display name
   * @returns {{ok:true, token:string, deviceId:string, name:string, expiresAt:number}
   *   | {ok:false, status:number, code:string, message:string}}
   */
  claim(request = {}) {
    const failures = this.#failureWindow()
    if (failures.length >= this.maxFailures) {
      this.#audit('claim rejected: too many attempts')
      return {
        ok: false,
        status: 429,
        code: 'too-many-attempts',
        message: 'too many wrong pairing codes; wait a minute and retry',
      }
    }
    const supplied = normalizePairingCode(request.code)
    if (!supplied) {
      return { ok: false, status: 400, code: 'invalid-code', message: 'a 6-digit pairing code is required' }
    }
    const state = this.ensureCode()
    if (state.expired) {
      return { ok: false, status: 410, code: 'code-expired', message: 'the pairing code expired; read a fresh one on the desktop' }
    }
    if (!constantTimeEqual(this.code, supplied)) {
      failures.push(this.now())
      this.#audit('claim rejected: wrong code')
      return { ok: false, status: 403, code: 'invalid-code', message: 'the pairing code is wrong' }
    }
    if (this.devices.size >= MAX_PAIRED_DEVICES) {
      return { ok: false, status: 409, code: 'too-many-devices', message: 'too many paired devices; revoke one on the desktop first' }
    }
    const token = randomBytes(24).toString('hex')
    const deviceId = String(request.deviceId ?? '').trim().slice(0, 120)
      || `paired-${digestToken(token).slice(0, 12)}`
    const name = String(request.deviceName ?? '').trim().slice(0, 120) || deviceId
    const now = this.now()
    this.devices.set(deviceId, {
      id: deviceId,
      name,
      tokenSha256: digestToken(token),
      pairedAt: now,
      peerAddress: normalizePeerAddress(request.peerAddress),
      // A successful pairing exchanges tokens only; control stays denied until
      // the desktop operator turns the switch on.
      allowInbound: false,
    })
    // The code is single-use: rotating now means a captured code cannot enroll a
    // second device, and the desktop page immediately shows the next one.
    this.#newCode(now)
    this.failures = []
    this.#persist()
    this.logger.info?.(`[mobile-gateway] device paired: ${name}`)
    this.#audit(`paired device id=${deviceId} name=${name}`)
    return { ok: true, token, deviceId, name, codeExpiresAt: this.expiresAt }
  }
}

/** One store per data directory; see `sharedPairingStore`. */
const SHARED_STORES = new Map()

/**
 * One `PairingStore` per data directory, shared by the gateway and the
 * 「设备」 panel's host half in this process.
 *
 * The panel must show the *same* rows the `/pair` page writes: two stores on one
 * `pairing.json` would overwrite each other's switches and the running gateway
 * would never see a panel grant. The key is the absolute directory, so two
 * different profiles (or tests with distinct temp dirs) still get separate
 * stores; an empty dir (memory-only) shares one process-wide store.
 *
 * @param {{dataDir?: string, logger?: object, create?: boolean}} [options]
 * @returns {PairingStore | undefined} `undefined` only with `create: false` and
 *   no existing store (the devices half must not invent a pairing file when the
 *   gateway is not mounted).
 */
export function sharedPairingStore({ dataDir = '', logger, create = true } = {}) {
  const key = dataDir || ''
  const existing = SHARED_STORES.get(key)
  if (existing !== undefined) return existing
  if (create === false) return undefined
  const store = new PairingStore({ dataDir, logger })
  SHARED_STORES.set(key, store)
  return store
}

export default { PairingStore, normalizePairingCode, normalizePeerAddress, constantTimeEqual }

