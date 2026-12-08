/**
 * This desktop's peers identity, used to exclude itself from discovery.
 *
 * The identity listener the phone scans (`GET /api/device` on port 17873) is
 * owned by the mobile-gateway package, not by this one. It derives the id with
 * `peersIdentityId(name)` in `mobile-gateway/src/peers-identity.js`:
 *
 *   desktop-<slugged hostname>-<sha1(hostname)[0..6]>
 *
 * Discovery scans the same /24 from this machine, so the first result is this
 * desktop's own identity (10.144.0.2 on the mesh). The id is the reliable key:
 * unlike the phone, the desktop's identity is the only listener on that port,
 * so matching it is exact. `identityName`/`identityId` in the profile row are
 * the escape hatch when the gateway's `peersName` is not the hostname.
 *
 * Keep this function byte-compatible with the gateway's; `test/identity.test.mjs`
 * compares both implementations while the sources sit side by side.
 */

import { createHash } from 'node:crypto'
import { hostname } from 'node:os'

/** Stable, readable device id (`desktop-<hostname>-<hash>`), independent of the port. */
export function peersIdentityId(name = hostname()) {
  const safe = String(name)
    .toLowerCase()
    .replace(/[^a-z0-9]+/gu, '-')
    .replace(/^-+|-+$/gu, '')
    .slice(0, 40)
  const digest = createHash('sha1').update(String(name)).digest('hex').slice(0, 6)
  return `desktop-${safe || 'host'}-${digest}`
}

/**
 * Resolve the id this plugin must never list as a device.
 *
 * @param {{identityId?: string, identityName?: string}} config normalized config
 * @param {string} [defaultName] hostname (tests pass a fixed value)
 * @returns {string}
 */
export function resolveSelfId(config = {}, defaultName = hostname()) {
  const explicit = typeof config.identityId === 'string' ? config.identityId.trim() : ''
  if (explicit) return explicit
  const name = typeof config.identityName === 'string' && config.identityName.trim()
    ? config.identityName.trim()
    : defaultName
  return peersIdentityId(name)
}

export default { peersIdentityId, resolveSelfId }
