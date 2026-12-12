/**
 * LAN discovery for nearby-agent phones.
 *
 * A device answers `GET /api/device` on port 17873 without a token, which is
 * exactly the one unauthenticated fact this feature needs. Every host of the
 * /24 is probed concurrently with a short deadline: one silent host must not
 * stretch the scan (300 ms x 254 hosts would be 76 s sequentially).
 */

import { DEFAULT_DEVICE_PORT } from './config.js'

/** IPv4 text to an unsigned 32-bit integer. */
function parseIpv4(text) {
  const parts = text.split('.')
  if (parts.length !== 4) return undefined
  let value = 0
  for (const part of parts) {
    if (!/^\d{1,3}$/.test(part)) return undefined
    const octet = Number(part)
    if (octet > 255) return undefined
    value = (value * 256) + octet
  }
  return value >>> 0
}

/** Unsigned 32-bit integer to IPv4 text. */
function formatIpv4(value) {
  return [24, 16, 8, 0].map((shift) => (value >>> shift) & 0xff).join('.')
}

/**
 * Enumerate the probe targets of one IPv4 CIDR.
 *
 * Network and broadcast addresses are skipped for prefixes of /30 and wider,
 * because they never host a device. The list is capped so a typo like /8 cannot
 * turn one button press into a 16-million-address scan.
 *
 * @param {string} cidr e.g. `10.144.0.0/24`
 * @param {number} [cap] maximum number of hosts
 * @returns {string[]} host addresses in ascending order
 */
export function hostsForSubnet(cidr, cap = 1024) {
  const [address, prefixText] = String(cidr).split('/')
  const base = parseIpv4(address)
  const prefix = Number(prefixText)
  if (base === undefined) throw new Error(`invalid subnet address: ${address}`)
  if (!Number.isInteger(prefix) || prefix < 1 || prefix > 32) {
    throw new Error(`invalid subnet prefix: ${prefixText}`)
  }
  const size = 2 ** (32 - prefix)
  if (size > cap) {
    throw new Error(`subnet ${cidr} has ${size} addresses; the scan cap is ${cap}`)
  }
  const first = prefix <= 30 ? 1 : 0
  const last = prefix <= 30 ? size - 2 : size - 1
  const hosts = []
  for (let offset = first; offset <= last; offset += 1) {
    hosts.push(formatIpv4((base + offset) >>> 0))
  }
  return hosts
}

/** Run `worker` over `items` with at most `limit` in flight. */
export async function mapPool(items, limit, worker) {
  const results = new Array(items.length)
  let cursor = 0
  const runners = Array.from({ length: Math.max(1, Math.min(limit, items.length)) }, async () => {
    while (cursor < items.length) {
      const index = cursor
      cursor += 1
      results[index] = await worker(items[index], index)
    }
  })
  await Promise.all(runners)
  return results
}

/**
 * Probe one host's `/api/device`.
 * @returns {Promise<object | undefined>} discovered device, or undefined
 */
export async function probeDevice({ host, port = DEFAULT_DEVICE_PORT, timeoutMs = 300, fetchImpl = fetch }) {
  const baseUrl = `http://${host}:${String(port)}`
  let response
  try {
    response = await fetchImpl(`${baseUrl}/api/device`, {
      method: 'GET',
      headers: { accept: 'application/json' },
      signal: AbortSignal.timeout(timeoutMs),
    })
  } catch {
    // Timeout, refused, unreachable: all mean "not a device we can use".
    return undefined
  }
  let data
  try {
    const text = await response.text()
    if (!response.ok || !text) return undefined
    data = JSON.parse(text)
  } catch {
    return undefined
  }
  if (data === null || typeof data !== 'object' || typeof data.id !== 'string' || !data.id) {
    return undefined
  }
  const advertisedPort = Number(data.port)
  const resolvedPort = Number.isInteger(advertisedPort) && advertisedPort > 0 && advertisedPort <= 65_535
    ? advertisedPort
    : port
  return {
    id: data.id,
    name: typeof data.name === 'string' && data.name.trim() ? data.name.trim() : data.id,
    reportedPaired: data.paired === true,
    version: typeof data.version === 'string' ? data.version : '',
    host,
    port: resolvedPort,
    baseUrl: `http://${host}:${String(resolvedPort)}`,
  }
}

/**
 * Annotate discovery results with the two identity conflicts the panel shows.
 *
 * - one id at several addresses → `identityConflict` (a cloned `identity.json`,
 *   or an old build that derived the id from the hostname);
 * - several ids at one address → `addressConflict` (two live processes, or — far
 *   more often — a machine whose persisted id changed once, which
 *   `mergeSameAddressStore` repairs before the panel sees it), also reported as
 *   `identityConflict` so an older panel keeps both rows.
 *
 * Every row carries `addressKey = id@host:port`, which stays unique even when an
 * id or an address repeats.
 *
 * @param {object[]} devices discovery results, annotated in place
 * @returns {object[]} the same array
 */
export function markIdentityConflicts(devices) {
  const addressesById = new Map()
  const idsByAddress = new Map()
  for (const device of devices) {
    const address = `${device.host}:${String(device.port)}`
    const addresses = addressesById.get(device.id) ?? new Set()
    addresses.add(address)
    addressesById.set(device.id, addresses)
    const ids = idsByAddress.get(address) ?? new Set()
    ids.add(device.id)
    idsByAddress.set(address, ids)
  }
  for (const device of devices) {
    const address = `${device.host}:${String(device.port)}`
    device.addressKey = `${device.id}@${address}`
    device.addressConflict = (idsByAddress.get(address)?.size ?? 1) > 1
    device.identityConflict = (addressesById.get(device.id)?.size ?? 1) > 1
      || device.addressConflict
  }
  return devices
}

/**
 * Probe a whole target list.
 *
 * Results are keyed by **identity id**, never by address: an address is where a
 * device happens to answer right now (mesh IP, loopback, adb forward), an id is
 * who it is. Two machines that still advertise one id at two different
 * addresses (a clone of `identity.json`, an old build that derived the id from
 * the hostname) are nevertheless **two** devices: each row then carries
 * `addressKey = id@host:port` and `identityConflict: true`, so the panel (and
 * the phone) can render both instead of collapsing them into one row.
 *
 * @returns {Promise<{devices: object[], attempted: number, durationMs: number, scannedAt: number, errors: object[]}>}
 */
export async function scanSubnet({
  hosts,
  port = DEFAULT_DEVICE_PORT,
  timeoutMs = 300,
  concurrency = 64,
  selfIds = [],
  fetchImpl = fetch,
  now = Date.now,
}) {
  const startedAt = now()
  // The identity listener on this desktop answers the same scan it runs, so
  // one of the /24 results is ourselves. Drop it before it reaches the panel.
  const self = new Set(
    (Array.isArray(selfIds) ? selfIds : [])
      .map((id) => (typeof id === 'string' ? id.trim() : ''))
      .filter((id) => id.length > 0),
  )
  const found = await mapPool(hosts, concurrency, async (host) => {
    const device = await probeDevice({ host, port, timeoutMs, fetchImpl })
    return device
  })
  const devices = found.filter((device) => device !== undefined && !self.has(device.id))
  markIdentityConflicts(devices)
  devices.sort((left, right) => left.host.localeCompare(right.host))
  return {
    devices,
    attempted: hosts.length,
    durationMs: now() - startedAt,
    scannedAt: startedAt,
    errors: [],
  }
}
