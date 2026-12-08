// Embeds the phone-side `dsh-plugin-peers` browser bundle into the Rust Host's
// checked-in client-module table.
//
// The official shell boots its client plugins from `__DSH_BOOT__` (the table)
// plus `/plugins/??…` combo bundles. Profile plugins that are not part of the
// desktop install (phone-bridge, voice-stream, session-link, ...) are embedded
// in that table as base64 under `bundles`, and listed by id in a batch. The
// desktop-only `dsh-plugin-devices` browser half is replaced by the phone's
// peers panel: its Host half does not exist on the phone, so that entry only
// ever showed a "missing boot data" error there.
//
// Usage:
//   node tools/embed.mjs [--table <path>] [--bundle <path>]
//
// Idempotent: running it twice produces the same table.

import { createHash } from 'node:crypto'
import { readFileSync, writeFileSync } from 'node:fs'
import { dirname, join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

const here = dirname(fileURLToPath(import.meta.url))
const repoRoot = resolve(here, '..')

const args = process.argv.slice(2)
function arg(name, fallback) {
  const at = args.indexOf(name)
  return at >= 0 && at + 1 < args.length ? args[at + 1] : fallback
}

const tablePath = resolve(arg('--table', join(repoRoot, '..', '..', 'crates', 'crates', 'host', 'assets', 'client-modules.json')))
const bundlePath = resolve(arg('--bundle', join(repoRoot, 'lib', 'client.js')))

const NEW_ID = 'dsh-plugin-peers'
const OLD_ID = 'dsh-plugin-devices'

const table = JSON.parse(readFileSync(tablePath, 'utf8'))
const bundle = readFileSync(bundlePath)
const encoded = bundle.toString('base64')

const batches = table?.boot?.batches
if (!Array.isArray(batches)) throw new Error(`no boot.batches in ${tablePath}`)

function revOf(url) {
  return createHash('sha1').update(url).digest('hex').slice(0, 12)
}

/** Drop the trailing `&rev=…` from a combo URL. */
function withoutRev(url) {
  return url.replace(/&rev=[^,]*$/, '')
}

let replaced = 0
for (const batch of batches) {
  if (!Array.isArray(batch.entries) || typeof batch.url !== 'string') continue
  if (!batch.entries.includes(OLD_ID) && !batch.entries.includes(NEW_ID)) continue
  const oldAt = batch.entries.indexOf(OLD_ID)
  if (oldAt >= 0) {
    batch.entries[oldAt] = NEW_ID
    replaced += 1
  }
  const url = withoutRev(batch.url).split(`${OLD_ID}/client.js`).join(`${NEW_ID}/client.js`)
  const rev = revOf(url)
  batch.url = `${url}&rev=${rev}`
  batch.rev = rev
}

if (replaced === 0 && !batches.some((batch) => Array.isArray(batch.entries) && batch.entries.includes(NEW_ID))) {
  const target = [...batches].reverse().find((batch) => batch.phase === 'application' && typeof batch.url === 'string')
  if (!target) throw new Error('no application batch to extend')
  target.entries.push(NEW_ID)
  const url = `${withoutRev(target.url)},${NEW_ID}/client.js`
  const rev = revOf(url)
  target.url = `${url}&rev=${rev}`
  target.rev = rev
}

// Replace the desktop-only bundle with the phone panel bundle.
delete table.bundles[OLD_ID]
table.bundles[NEW_ID] = encoded

// Keep `boot.entries` in sync: it is the module metadata the shell uses for the
// boot graph, so a stale `dsh-plugin-devices` row would make the loader request
// a bundle that no longer exists.
const bootEntries = Array.isArray(table?.boot?.entries) ? table.boot.entries : []
const entryRev = revOf(encoded)
// Always retarget the boot entry at the freshly embedded content hash: the URL
// is the browser's module cache key, and reusing a stale `rev` after editing
// `client.js` can keep an old bundle in the WebView.
const existingEntry = bootEntries.find((entry) => entry.id === OLD_ID || entry.id === NEW_ID)
if (existingEntry) {
  existingEntry.id = NEW_ID
  existingEntry.rev = entryRev
  existingEntry.url = `plugins/??${NEW_ID}/client.js&rev=${entryRev}`
} else {
  bootEntries.push({ id: NEW_ID, url: `plugins/??${NEW_ID}/client.js&rev=${entryRev}`, rev: entryRev, inject: [] })
}

// The captured `devicesBoot` config carries the desktop devices plugin's
// loopback token; the phone panel never reads it, so drop it instead of
// injecting a foreign token into the phone page.
if (table.configs && Object.prototype.hasOwnProperty.call(table.configs, 'devicesBoot')) {
  delete table.configs.devicesBoot
}

writeFileSync(tablePath, `${JSON.stringify(table, null, 2)}\n`, 'utf8')

const entryCount = batches.reduce((sum, batch) => sum + (Array.isArray(batch.entries) ? batch.entries.length : 0), 0)
console.log(`table   : ${tablePath}`)
console.log(`bundle  : ${bundlePath} (${bundle.length} B -> ${encoded.length} B base64)`)
console.log(`batch entries: ${entryCount}; ${NEW_ID} embedded; ${OLD_ID} removed`)
