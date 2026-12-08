/**
 * Read-only access to the official Web shell's built `dist/` directory.
 *
 * The official Host serves it through `@deepseek-ai/dsh-host-frontend-static`,
 * whose `distIndex` is
 * `<...>/node_modules/@deepseek-ai/dsh-web-frontend/dist/index.html`
 * (`dsh-web-app/lib/index.js:74-82`). On this machine the whole checkout lives
 * inside the Electron `app.asar` archive, so this module parses the asar header
 * once and serves file *bytes straight out of the archive* - no extraction, no
 * copy, and the install directory is never modified.
 *
 * Two backends:
 * - `DSH_WEB_DIST_DIR` names a plain directory (handy for tests or a checkout).
 * - otherwise an `app.asar` is located (env `DSH_ASAR`, then the usual Windows
 *   install paths) and the `dsh-web-frontend/dist` subtree is indexed.
 *
 * Serving mirrors the official static resource: index is `text/html`, every
 * other file is `cache-control: no-cache` + weak SHA-1 ETag, unknown
 * extensions ship as `application/octet-stream`, traversal is rejected (the
 * caller passes a normalized path that cannot escape `dist/`).
 */

import { closeSync, existsSync, openSync, readFileSync, readSync, statSync } from 'node:fs'
import { join, sep } from 'node:path'

/** MIME table mirrored from `dsh-host-frontend-static/lib/index.js`. */
export const MIME = Object.freeze({
  '.html': 'text/html; charset=utf-8',
  '.js': 'text/javascript; charset=utf-8',
  '.mjs': 'text/javascript; charset=utf-8',
  '.css': 'text/css; charset=utf-8',
  '.json': 'application/json',
  '.map': 'application/json',
  '.png': 'image/png',
  '.svg': 'image/svg+xml',
  '.webmanifest': 'application/manifest+json',
  '.ico': 'image/x-icon',
  '.woff2': 'font/woff2',
  '.woff': 'font/woff',
  '.ttf': 'font/ttf',
  '.gif': 'image/gif',
  '.jpg': 'image/jpeg',
  '.jpeg': 'image/jpeg',
  '.webp': 'image/webp',
  '.gz': 'application/gzip',
  '.wasm': 'application/wasm',
})

/**
 * Candidate installation `app.asar` paths, most specific first.
 * @returns {string[]}
 */
export function candidateAsarPaths() {
  /** @type {string[]} */
  const candidates = []
  if (process.env.DSH_ASAR) candidates.push(process.env.DSH_ASAR)
  const localAppData = process.env.LOCALAPPDATA
  if (localAppData) candidates.push(join(localAppData, 'Programs', 'DeepSeek Harness', 'resources', 'app.asar'))
  for (const base of [process.env.ProgramFiles, process.env['ProgramFiles(x86)'], 'C:\\Program Files']) {
    if (base) candidates.push(join(base, 'DeepSeek Harness', 'resources', 'app.asar'))
  }
  return candidates
}

/**
 * Find the asar header JSON end by bracketing the pickle payload.
 * @param {Buffer} buffer
 * @returns {number}
 */
function scanJsonEnd(buffer) {
  let depth = 0
  let inString = false
  let escaped = false
  for (let i = 0; i < buffer.length; i += 1) {
    const byte = buffer[i]
    if (inString) {
      if (escaped) escaped = false
      else if (byte === 0x5c) escaped = true
      else if (byte === 0x22) inString = false
      continue
    }
    if (byte === 0x22) inString = true
    else if (byte === 0x7b || byte === 0x5b) depth += 1
    else if (byte === 0x7d || byte === 0x5d) {
      depth -= 1
      if (depth === 0) return i + 1
    }
  }
  return -1
}

/**
 * Minimal read-only asar index.
 */
export class AsarArchive {
  /**
   * @param {string} file
   */
  constructor(file) {
    this.file = file
    this.fd = openSync(file, 'r')
    const head = Buffer.alloc(16)
    readSync(this.fd, head, 0, 16, 0)
    const chunk = Buffer.alloc(8 * 1024 * 1024)
    const read = readSync(this.fd, chunk, 0, chunk.length, 16)
    const jsonLength = scanJsonEnd(chunk.subarray(0, read))
    if (jsonLength < 0) throw new Error(`asar header scan failed for ${file}`)
    this.header = JSON.parse(chunk.subarray(0, jsonLength).toString('utf8'))
    this.baseOffset = 8 + head.readUInt32LE(4)
    /** @type {Map<string,{size: number, offset: number, unpacked: boolean}>} */
    this.entries = new Map()
    const walk = (node, prefix) => {
      for (const [name, value] of Object.entries(node.files ?? {})) {
        const entryPath = prefix ? `${prefix}/${name}` : name
        if (value.files) walk(value, entryPath)
        else this.entries.set(entryPath, {
          size: value.size ?? 0,
          offset: Number(value.offset ?? 0),
          unpacked: value.unpacked === true,
        })
      }
    }
    walk(this.header, '')
  }

  /**
   * Read one entry into a Buffer.
   * @param {{size: number, offset: number, unpacked: boolean}} entry
   * @param {string} entryPath
   * @returns {Buffer}
   */
  readEntry(entry, entryPath) {
    if (entry.unpacked) return readFileSync(join(this.file, '..', 'app.asar.unpacked', entryPath))
    const buffer = Buffer.alloc(entry.size)
    if (entry.size > 0) readSync(this.fd, buffer, 0, entry.size, this.baseOffset + entry.offset)
    return buffer
  }

  close() {
    try {
      closeSync(this.fd)
    } catch {
      // already closed
    }
  }
}

/**
 * A dist reader backed by a plain directory.
 */
class DirectoryDistReader {
  constructor(root) {
    this.kind = 'directory'
    this.root = root
    this.available = true
  }

  /**
   * @param {string} relativePath - posix-style, no leading slash.
   * @returns {Buffer|null}
   */
  read(relativePath) {
    const target = join(this.root, ...relativePath.split('/'))
    if (target !== this.root && !target.startsWith(this.root + sep)) return null
    try {
      if (!statSync(target).isFile()) return null
      return readFileSync(target)
    } catch {
      return null
    }
  }

  close() {}
}

/**
 * A dist reader backed by the frontend subtree inside an asar.
 */
class AsarDistReader {
  /**
   * @param {AsarArchive} archive
   * @param {string} distPrefix - asar entry prefix ending in `/dist/`.
   */
  constructor(archive, distPrefix) {
    this.kind = 'asar'
    this.archive = archive
    this.available = true
    this.distPrefix = distPrefix
    /** @type {Map<string,{size: number, offset: number, unpacked: boolean}>} */
    this.files = new Map()
    for (const [entryPath, entry] of archive.entries) {
      if (!entryPath.startsWith(distPrefix)) continue
      this.files.set(entryPath.slice(distPrefix.length), entry)
    }
    this.root = `${archive.file}!${distPrefix}`
  }

  /**
   * @param {string} relativePath
   * @returns {Buffer|null}
   */
  read(relativePath) {
    const entry = this.files.get(relativePath)
    if (entry === undefined) return null
    try {
      return this.archive.readEntry(entry, this.distPrefix + relativePath)
    } catch {
      return null
    }
  }

  close() {
    this.archive.close()
  }
}

/**
 * Locate the official shell dist and return a reader.
 *
 * @param {object} [options]
 * @param {string} [options.distDir] - explicit plain directory (overrides env).
 * @param {string} [options.asarPath] - explicit asar path.
 * @param {(message: string) => void} [options.warn]
 * @returns {{kind: string, root: string, available: boolean, read: (relativePath: string) => Buffer|null, close: () => void}}
 */
export function openDist({ distDir, asarPath, warn = () => {} } = {}) {
  const direct = distDir ?? process.env.DSH_WEB_DIST_DIR
  if (typeof direct === 'string' && direct.length > 0) {
    if (existsSync(direct)) return new DirectoryDistReader(direct)
    warn(`dist directory ${direct} does not exist`)
  }

  const candidates = asarPath !== undefined ? [asarPath] : candidateAsarPaths()
  for (const candidate of candidates) {
    if (!existsSync(candidate)) continue
    let archive
    try {
      archive = new AsarArchive(candidate)
    } catch (cause) {
      warn(`cannot parse asar ${candidate}: ${cause?.message ?? cause}`)
      continue
    }
    // Search any `.../@deepseek-ai/dsh-web-frontend/dist/` prefix: the package
    // may sit under `dsh/node_modules/` or plain `node_modules/` in another build.
    /** @type {string|undefined} */
    let prefix
    for (const entryPath of archive.entries.keys()) {
      if (!entryPath.endsWith('@deepseek-ai/dsh-web-frontend/dist/index.html')) continue
      const index = entryPath.lastIndexOf('/dist/index.html')
      if (index < 0) continue
      const candidatePrefix = entryPath.slice(0, index + '/dist/'.length)
      // Prefer the shortest matching prefix (the package's own dist).
      if (prefix === undefined || candidatePrefix.length < prefix.length) prefix = candidatePrefix
    }
    if (prefix === undefined) {
      archive.close()
      warn(`asar ${candidate} has no dsh-web-frontend/dist/index.html`)
      continue
    }
    return new AsarDistReader(archive, prefix)
  }

  warn('official Web shell dist was not found; static assets will be proxied to the upstream Host')
  return {
    kind: 'none',
    root: '',
    available: false,
    read: () => null,
    close: () => {},
  }
}
