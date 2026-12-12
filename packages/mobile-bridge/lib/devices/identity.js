/**
 * This desktop's peers identity, used to exclude itself from discovery.
 *
 * The identity the phone scans (`GET /api/device` on port 17873) is owned by
 * the gateway half, but both halves resolve it through the **same** persisted
 * document, `<dataDir>/identity.json` (see `../device-identity.js`):
 *
 *   id = random UUID v4, generated once on first start, then read-only
 *
 * Discovery scans the same /24 from this machine, so one result is ourselves.
 * Matching is exact on that persistent id. The old name-derived id
 * (`desktop-<slug(hostname)>-<sha1[0..6]>`) must never be used for exclusion:
 * it made two same-named machines share an id (the phone then showed one), and
 * a rename silently changed the identity.
 *
 * `identityId` in the profile row stays an explicit override for unusual
 * deployments; `identityName` is display metadata only and no longer influences
 * the id.
 */

import { legacyPeersIdentityId, sharedDeviceIdentity } from '../device-identity.js'

/** @deprecated The old name-derived id; kept for migration callers/tests. */
export const peersIdentityId = legacyPeersIdentityId

/**
 * Resolve the id this plugin must never list as a device.
 *
 * @param {{identityId?: string, identityName?: string, dataDir?: string, logger?: object}} config
 * @param {string} [defaultName] hostname (tests pass a fixed value)
 * @returns {string}
 */
export function resolveSelfId(config = {}, defaultName = '') {
  const explicit = typeof config.identityId === 'string' ? config.identityId.trim() : ''
  if (explicit) return explicit
  const name = typeof config.identityName === 'string' && config.identityName.trim()
    ? config.identityName.trim()
    : defaultName
  return sharedDeviceIdentity({
    dataDir: typeof config.dataDir === 'string' ? config.dataDir : '',
    name,
    logger: config.logger,
  }).id
}

export default { resolveSelfId }
