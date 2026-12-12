/**
 * Fold one machine's *earlier identity* into the identity that answers today.
 *
 * The pairing store (`data/devices.json`) is keyed by device id, and a device's
 * id can change without the machine changing: the identity fix minted a new
 * persisted UUID once, so a paired row survived for `80426693-…` while the same
 * `host:port` answered as `bfac0b3b-…`. Discovery alone cannot repair that,
 * because the old id is never advertised again — the panel would list the
 * machine twice, one of the rows dead but still holding the token.
 *
 * The address is the proof of "same machine": one identity answering at an
 * address plus a stored row for a *different* id at that address means the row
 * is another identity of the same machine. The token moves onto the id that
 * answers and the stale row goes away — the user never re-pairs.
 *
 * The two cases that must not be guessed:
 *
 * - two **live** identities at one address are two processes (a cloned
 *   `identity.json`); both rows stay and the panel shows 「地址冲突」;
 * - a row whose name contradicts the identity that owns the address cannot be
 *   attributed to it, so it is kept and flagged `needsRepair` instead of the
 *   token being moved (or the row dropped) on a guess.
 *
 * A desktop/machine whose identity has not changed keeps the `addressKey =
 * id@host:port` behaviour from `scan.js`: one id at several addresses (mesh +
 * loopback, NAT) stays one row per address and is never touched here.
 */

/** Normalise `http://host:port/...` to `host:port` (`''` when not a URL). */
export function addressOfBaseUrl(baseUrl) {
  if (typeof baseUrl !== 'string') return ''
  const match = /^https?:\/\/(\[[^\]]+\]|[^/:]+)(?::(\d+))?/iu.exec(baseUrl.trim())
  if (match === null) return ''
  const host = match[1].replace(/^\[|\]$/gu, '')
  const port = match[2] === undefined ? '80' : match[2]
  return `${host}:${port}`
}

/** The `host:port` a stored row was last reached at (`''` when unreadable). */
export function addressOfRow(row) {
  return addressOfBaseUrl(row?.baseUrl ?? row?.base_url)
}

/** The `host:port` a discovery result answers on. */
export function addressOfDevice(device) {
  const host = typeof device?.host === 'string' ? device.host : ''
  const port = Number(device?.port)
  if (!host || !Number.isInteger(port) || port <= 0) return ''
  return `${host}:${String(port)}`
}

/**
 * Whether a stored row can be the earlier identity of the device that owns its
 * address: the display name is the only fact besides the address, so an empty
 * name — or a name equal to the stored id, as rows written with the id as their
 * name — counts as "unknown", never as a contradiction.
 */
export function sameMachineRow(entry, live) {
  const stored = typeof entry?.name === 'string' ? entry.name.trim() : ''
  const advertised = typeof live?.name === 'string' ? live.name.trim() : ''
  if (!stored || stored === entry?.id) return true
  if (!advertised) return true
  return stored.toLowerCase() === advertised.toLowerCase()
}

/**
 * Move every attributable stored row onto the identity answering at its address.
 *
 * Mutates `store` (upsert/remove, i.e. `data/devices.json`), and never logs a
 * token. Call it **before** the rows are merged for the panel.
 *
 * @param {object} options
 * @param {object} options.store device store (`list`/`get`/`upsert`/`remove`)
 * @param {object[]} [options.discovered] discovery results of the current scan
 * @param {object} [options.logger]
 * @returns {{remapped: object[], needsRepair: object[], addressConflicts: string[]}}
 */
export function mergeSameAddressStore({ store, discovered = [], logger = console } = {}) {
  const result = { remapped: [], needsRepair: [], addressConflicts: [] }
  const stored = typeof store?.list === 'function' ? store.list() : []

  // One entry per address, holding the distinct identities answering there.
  /** @type {Map<string, Map<string, object>>} */
  const online = new Map()
  for (const device of discovered) {
    const id = typeof device?.id === 'string' ? device.id.trim() : ''
    if (!id) continue
    const address = addressOfDevice(device)
    if (!address) continue
    const answering = online.get(address) ?? new Map()
    if (!answering.has(id)) answering.set(id, device)
    online.set(address, answering)
  }

  for (const [address, answering] of online) {
    if (answering.size !== 1) {
      // Two live identities at one address: a real conflict. Never move a token
      // while both are answering — the panel shows both rows instead.
      result.addressConflicts.push(address)
      continue
    }
    const [liveId, live] = [...answering.entries()][0]
    for (const entry of stored) {
      if (entry.id === liveId) continue
      if (addressOfRow(entry) !== address) continue
      if (!sameMachineRow(entry, live)) {
        result.needsRepair.push({
          id: entry.id,
          name: entry.name,
          reason: 'same-address-but-name-differs; needs re-pairing / 需要重新配对',
        })
        logger.warn?.(
          `[peers] identity migration cannot attribute id=${entry.id} ` +
          `(name=${entry.name || entry.id}) at ${address}; 需要重新配对 / needs re-pairing`,
        )
        continue
      }
      const previous = store.get(entry.id) ?? entry
      const existing = store.get(liveId)
      store.upsert({
        id: liveId,
        name: live.name || existing?.name || entry.name,
        baseUrl: live.baseUrl || existing?.baseUrl || entry.baseUrl,
        // A row written under the live id is the newer fact: only fill a blank.
        token: existing?.token || previous.token,
      })
      store.remove(entry.id)
      result.remapped.push({
        from: entry.id,
        to: liveId,
        name: entry.name,
        address,
      })
      logger.info?.(`[peers] identity migrated id=${entry.id}→${liveId} addr=${address}`)
    }
  }
  return result
}

export default { addressOfBaseUrl, addressOfDevice, addressOfRow, mergeSameAddressStore, sameMachineRow }
