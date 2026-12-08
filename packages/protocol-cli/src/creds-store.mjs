/**
 * Node-side credential-jar persistence for the DSH Host v1 browser credential.
 *
 * `creds.mjs` is the *portable* half (Set-Cookie parsing, URL normalization,
 * Cookie-header composition) and imports nothing; this file is the only place
 * that touches the filesystem, so `src/client.mjs`, `src/commands.mjs` and
 * `src/format.mjs` stay runtime-neutral (a non-Node front end reuses them and
 * supplies its own jar).
 *
 * The jar stores only what `GET /?token=` minted: one or more `dsh-auth-*`
 * cookies (contract section 1). Values are printed nowhere; only names are.
 * The file is created with mode 0600 (POSIX). On Windows, `chmod` can only
 * toggle the read-only bit, so the file relies on the per-user profile ACL
 * there; the 0600 request is still applied so POSIX hosts enforce it.
 */

import { chmodSync, existsSync, mkdirSync, readFileSync, writeFileSync } from 'node:fs'
import { homedir } from 'node:os'
import { join } from 'node:path'

/**
 * Directory that holds `creds.json`.
 * `DSH_PORTS_HOME` relocates it (tests use this to stay hermetic).
 * @returns {string}
 */
export function credsHome() {
  const override = process.env.DSH_PORTS_HOME
  if (typeof override === 'string' && override.trim().length > 0) return override.trim()
  return join(homedir(), '.dsh-ports')
}

/** @returns {string} absolute path of the credential file. */
export function credsFile() {
  return join(credsHome(), 'creds.json')
}

/**
 * Load the saved credential jar.
 * @returns {null | {version: number, baseUrl: string, authority: string, cookies: Array<{name: string, value: string, expiresAt: number}>, updatedAt: string}}
 */
export function loadCreds() {
  const file = credsFile()
  if (!existsSync(file)) return null
  try {
    const parsed = JSON.parse(readFileSync(file, 'utf8'))
    if (!parsed || typeof parsed !== 'object' || !Array.isArray(parsed.cookies) || typeof parsed.baseUrl !== 'string') {
      return null
    }
    return parsed
  } catch {
    return null
  }
}

/**
 * Persist a credential jar with mode 0600.
 * @param {{baseUrl: string, authority: string, cookies: Array<{name: string, value: string, expiresAt: number}>}} input
 * @param {{now?: number, via?: string}} [options]
 * @returns {string} the written path.
 */
export function saveCreds(input, { now = Date.now(), via } = {}) {
  const dir = credsHome()
  mkdirSync(dir, { recursive: true, mode: 0o700 })
  const file = credsFile()
  const payload = {
    version: 1,
    baseUrl: input.baseUrl,
    authority: input.authority,
    ...(via === undefined ? {} : { via }),
    updatedAt: new Date(now).toISOString(),
    cookies: input.cookies.map((cookie) => ({
      name: cookie.name,
      value: cookie.value,
      expiresAt: cookie.expiresAt,
    })),
  }
  writeFileSync(file, `${JSON.stringify(payload, null, 2)}\n`, { mode: 0o600 })
  try {
    chmodSync(file, 0o600)
  } catch {
    // Windows has no POSIX mode bits; the profile ACL already scopes the file.
  }
  return file
}
