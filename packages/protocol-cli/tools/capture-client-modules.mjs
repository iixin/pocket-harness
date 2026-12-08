#!/usr/bin/env node
/**
 * Pre-build the **client-module registry fixture** for Phase C.
 *
 * The official shell cannot start without `__DSH_BOOT__`, the `client.js`
 * registration list it names, and the HMR SSE channel. Phase B got those from
 * one upstream sync. Phase C composes the boot document itself from a **local
 * registry**: this tool records the registry's module table (the boot object the
 * official Host produced: `rev`, `release`, `entries`, `batches`) plus the few
 * plugin bundles that are not part of the official install, under
 * `fixtures/host-c/`.
 *
 * Sources, in preference order:
 *   1. `--state-dir <dir>` / `DSH_HOST_STATE_DIR` - a Phase-B/Phase-C state
 *      directory whose `shell/index.html` (boot document) and
 *      `shell/plugins/*.json` (client bundles) are already cached. Works fully
 *      offline.
 *   2. `--upstream <origin>` + `DSH_COOKIE` / the dsh-cli jar - fetch `/` and the
 *      missing bundles from a live Host.
 *
 * Bundles for packages that exist inside the official install are **not**
 * copied: the runtime reads `<id>/lib/client.js` (or `lib/client.browser.js`)
 * straight out of `app.asar`, so a DSH upgrade updates the bundles
 * automatically. Only bundles whose package is not installed there (today: the
 * four profile plugins) are embedded base64 in the fixture.
 *
 * Usage:
 *   node tools/capture-client-modules.mjs [--state-dir <dir>] [--upstream <origin>]
 *                                         [--out <file>]
 */

import { createHash } from 'node:crypto'
import { existsSync, mkdirSync, readFileSync, readdirSync, writeFileSync } from 'node:fs'
import { homedir } from 'node:os'
import { dirname, join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

import { cookieHeader } from '../src/creds.mjs'
import { loadCreds } from '../src/creds-store.mjs'
import { AsarArchive, candidateAsarPaths } from '../src/host/dist.mjs'

const here = dirname(fileURLToPath(import.meta.url))
const repoRoot = join(here, '..')
const DEFAULT_OUT = join(repoRoot, 'fixtures', 'host-c', 'client-modules.json')

/** The `__DSH_*` boot globals the official Host injects (observed on the wire). */
const CONFIG_GLOBALS = Object.freeze({
  contact: '__DSH_CONTACT_CONFIG__',
  accountNotifications: '__DSH_ACCOUNT_NOTIFICATIONS_CONFIG__',
  shortcuts: '__DSH_SHORTCUTS_CONFIG__',
  documentPreview: '__DSH_DOCUMENT_PREVIEW_CONFIG__',
  modelsOnboarding: '__DSH_MODELS_ONBOARDING__',
  connectionRecovery: '__DSH_CONNECTION_RECOVERY__',
  devicesBoot: '__DSH_DEVICES_BOOT__',
})

/** Where a client bundle lives inside the official install. */
const ASAR_CANDIDATES = Object.freeze([
  (id) => `dsh/node_modules/${id}/lib/client.js`,
  (id) => `dsh/node_modules/${id}/lib/client.browser.js`,
  (id) => `node_modules/${id}/lib/client.js`,
  (id) => `node_modules/${id}/lib/client.browser.js`,
])

/** @param {string[]} argv */
function parseArgs(argv) {
  const options = {
    stateDir: process.env.DSH_HOST_STATE_DIR ?? join(process.env.DSH_PORTS_HOME ?? join(homedir(), '.dsh-ports'), 'host-b'),
    upstream: process.env.DSH_UPSTREAM ?? process.env.DSH_URL ?? 'http://127.0.0.1:14856',
    out: DEFAULT_OUT,
    live: false,
  }
  for (let index = 0; index < argv.length; index += 1) {
    const arg = argv[index]
    const next = () => {
      index += 1
      if (index >= argv.length) throw new Error(`${arg} needs a value`)
      return argv[index]
    }
    switch (arg) {
      case '--state-dir': options.stateDir = next(); break
      case '--upstream': options.upstream = next(); break
      case '--out': options.out = next(); break
      case '--live': options.live = true; break
      case '--help':
      case '-h':
        process.stdout.write('usage: node tools/capture-client-modules.mjs [--state-dir <dir>] [--upstream <origin>] [--live] [--out <file>]\n')
        process.exit(0)
        break
      default:
        throw new Error(`unknown argument ${JSON.stringify(arg)}`)
    }
  }
  return options
}

/**
 * Parse the boot object out of a shell document.
 * @param {string} html
 * @returns {any}
 */
function parseBoot(html) {
  const marker = 'globalThis["__DSH_BOOT__"]'
  const at = html.indexOf(marker)
  if (at < 0) throw new Error('shell document has no __DSH_BOOT__ injection')
  const start = html.indexOf('=', at) + 1
  const end = html.indexOf('</script>', start)
  return JSON.parse(html.slice(start, end).trim().replace(/;$/, ''))
}

/**
 * Parse one injected `globalThis["__DSH_*__"] = <json>` line.
 * @param {string} html
 * @param {string} name
 * @returns {unknown|undefined}
 */
function parseConfig(html, name) {
  const marker = `globalThis["${name}"]`
  const at = html.indexOf(marker)
  if (at < 0) return undefined
  const start = html.indexOf('=', at) + 1
  const end = html.indexOf('</script>', start)
  const body = html.slice(start, end).trim()
  try {
    return JSON.parse(body)
  } catch {
    // The value may be a JS literal with trailing semicolons or single quotes.
    try {
      const quote = body.startsWith("'") ? "'" : '"'
      return JSON.parse(body.replace(/^[^'"]*/, '').replace(/'/g, '"').replace(/;$/, ''))
    } catch {
      return undefined
    }
  }
}

/**
 * Find the cached `/plugins/...` response for one module id.
 * @param {Array<{url: string, contentType: string, body: Buffer}>} cache
 * @param {string} id
 * @param {string} rev
 */
function cachedBundle(cache, id, rev) {
  const exact = cache.find((entry) => entry.url === `/plugins/??${id}/client.js&rev=${rev}`)
  const loose = exact ?? cache.find((entry) => entry.url.startsWith(`/plugins/??${id}/client.js`))
  return loose?.body
}

/** @param {string} file */
function loadPluginCache(file) {
  if (!existsSync(file)) return []
  /** @type {any[]} */
  const entries = []
  for (const name of readdirSync(dirname(file))) {
    if (!name.endsWith('.json')) continue
    try {
      const parsed = JSON.parse(readFileSync(join(dirname(file), name), 'utf8'))
      if (typeof parsed?.url !== 'string' || typeof parsed?.body !== 'string') continue
      entries.push({
        url: parsed.url,
        contentType: typeof parsed.contentType === 'string' ? parsed.contentType : 'text/javascript; charset=utf-8',
        body: Buffer.from(parsed.body, 'base64'),
      })
    } catch {
      // ignore a corrupt cache file
    }
  }
  return entries
}

/**
 * Read one upstream URL as a Buffer.
 * @param {string} url
 * @param {string} cookie
 * @returns {Promise<{status: number, contentType: string, body: Buffer}|null>}
 */
async function fetchUpstream(url, cookie) {
  try {
    const response = await fetch(url, {
      headers: cookie.length > 0 ? { cookie } : {},
      redirect: 'manual',
      signal: AbortSignal.timeout(20_000),
    })
    if (!response.ok) return null
    return {
      status: response.status,
      contentType: response.headers.get('content-type') ?? 'text/javascript; charset=utf-8',
      body: Buffer.from(await response.arrayBuffer()),
    }
  } catch {
    return null
  }
}

const options = parseArgs(process.argv.slice(2))
const shellFile = join(options.stateDir, 'shell', 'index.html')
let html = !options.live && existsSync(shellFile) ? readFileSync(shellFile, 'utf8') : null
let source = `state-dir ${options.stateDir}`
if (html === null) {
  // No cached shell: ask a live Host (needs a cookie).
  let cookie = process.env.DSH_COOKIE ?? ''
  if (cookie.length === 0) {
    try {
      const creds = loadCreds()
      if (creds !== null) cookie = cookieHeader(creds)
    } catch {
      // no jar
    }
  }
  const fetched = await fetchUpstream(`${options.upstream.replace(/\/$/, '')}/`, cookie)
  if (fetched === null) {
    process.stderr.write(`capture: no cached shell under ${shellFile} and cannot reach ${options.upstream}\n`)
    process.exit(1)
  }
  html = fetched.body.toString('utf8')
  source = options.upstream
}

const boot = parseBoot(html)
const plugins = loadPluginCache(join(options.stateDir, 'shell', 'plugins', 'index.html'))

const asarFile = candidateAsarPaths().find((candidate) => existsSync(candidate))
let archive = null
if (asarFile !== undefined) {
  try {
    archive = new AsarArchive(asarFile)
  } catch (error) {
    process.stderr.write(`capture: cannot parse ${asarFile}: ${error?.message ?? error}\n`)
  }
}

/** @type {Record<string, string>} */
const bundles = {}
/** @type {Record<string, {source: string, file?: string, rev: string, bytes?: number}>} */
const entries = {}
let liveCookie = process.env.DSH_COOKIE ?? ''
if (liveCookie.length === 0) {
  try {
    const creds = loadCreds()
    if (creds !== null) liveCookie = cookieHeader(creds)
  } catch {
    // no jar
  }
}

for (const entry of boot.entries) {
  const id = String(entry.id)
  /** @type {string|undefined} */
  let file
  if (archive !== null) {
    for (const candidate of ASAR_CANDIDATES) {
      const key = candidate(id)
      if (archive.entries.has(key)) { file = key; break }
    }
  }
  if (file !== undefined) {
    entries[id] = { source: 'asar', file, rev: String(entry.rev ?? '') }
    continue
  }
  const cached = cachedBundle(plugins, id, String(entry.rev ?? ''))
  if (cached !== undefined) {
    bundles[id] = cached.toString('base64')
    entries[id] = { source: 'fixture', rev: String(entry.rev ?? ''), bytes: cached.length }
    continue
  }
  // Last resort: fetch it from the live Host.
  const fetched = await fetchUpstream(`${options.upstream.replace(/\/$/, '')}/plugins/??${id}/client.js&rev=${entry.rev}`, liveCookie)
  if (fetched !== null) {
    bundles[id] = fetched.body.toString('base64')
    entries[id] = { source: 'fixture', rev: String(entry.rev ?? ''), bytes: fetched.body.length }
    continue
  }
  process.stderr.write(`capture: no bundle for ${id} (entry kept; the registry will answer 404 for it)\n`)
  entries[id] = { source: 'missing', rev: String(entry.rev ?? '') }
}

/** @type {Record<string, unknown>} */
const configs = {}
for (const [key, name] of Object.entries(CONFIG_GLOBALS)) {
  const value = parseConfig(html, name)
  if (value !== undefined) configs[key] = value
}
const remoteAccess = parseConfig(html, '__DSH_REMOTE_ACCESS__')
if (remoteAccess !== undefined) configs.remoteAccess = remoteAccess

const fixture = {
  version: 1,
  capturedAt: new Date().toISOString(),
  source,
  boot,
  configs,
  entries,
  bundles,
}

mkdirSync(dirname(resolve(options.out)), { recursive: true })
writeFileSync(resolve(options.out), `${JSON.stringify(fixture, null, 2)}\n`)

const fromAsar = Object.values(entries).filter((entry) => entry.source === 'asar').length
const fromFixture = Object.values(entries).filter((entry) => entry.source === 'fixture').length
const missing = Object.values(entries).filter((entry) => entry.source === 'missing').length
const digest = createHash('sha256').update(JSON.stringify(fixture.boot)).digest('hex').slice(0, 12)
process.stdout.write(
  `capture: ${resolve(options.out)}\n`
  + `capture: boot rev=${boot.rev} entries=${boot.entries.length} batches=${boot.batches?.length ?? 0} digest=${digest}\n`
  + `capture: bundles asar=${fromAsar} fixture=${fromFixture} missing=${missing} bytes=${Object.values(bundles).reduce((sum, value) => sum + value.length, 0)}\n`,
)
if (archive !== null) archive.close()
