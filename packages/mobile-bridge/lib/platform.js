/**
 * Portable filesystem conventions for the desktop bundle.
 *
 * Everything here takes its `platform`/`env`/`home` inputs as parameters so the
 * three target conventions (Windows, macOS, Linux) can be unit-tested on one
 * machine instead of pretending a CI matrix ran. Production callers pass
 * nothing and get the real host values.
 *
 * Defaults:
 *   Windows  `%LOCALAPPDATA%\dsh-mobile-bridge`
 *            (falls back to `%APPDATA%`, then `%USERPROFILE%\AppData\Local`)
 *   macOS    `~/Library/Application Support/dsh-mobile-bridge`
 *   Linux    `$XDG_DATA_HOME/dsh-mobile-bridge` or
 *            `~/.local/share/dsh-mobile-bridge`
 *
 * Backward compatibility: when `<bundle>/data` already exists (the v0.1
 * layout used by this repository's own profile), it wins, so an upgrade never
 * moves `token`/`pairing.json`/`devices.json` out from under a running install.
 * `DSH_MOBILE_BRIDGE_DATA_DIR` overrides both.
 *
 * Windows permissions are inherited ACLs from the per-user directory above;
 * Node's `mode` option is ignored there. POSIX modes are tightened explicitly by
 * `hardenFileModeSync`, including for files that already existed when the file
 * was opened with a looser umask.
 */

import { chmodSync, existsSync } from 'node:fs'
import { homedir } from 'node:os'
import { posix, win32 } from 'node:path'

/** Mode for token/pairing files. Windows has no POSIX mode; see module docs. */
export const PRIVATE_FILE_MODE = 0o600

/**
 * @param {string} platform Node's `process.platform` value.
 * @returns {import('node:path').PlatformPath} the matching path implementation
 */
export function pathForPlatform(platform) {
  return platform === 'win32' ? win32 : posix
}

/**
 * Resolve the default data directory for one platform.
 *
 * @param {object} [options]
 * @param {string} [options.bundleRoot] package root (`<bundle>/data` back-compat)
 * @param {string} [options.platform] `process.platform` value
 * @param {Record<string, string | undefined>} [options.env] environment to read
 * @param {string} [options.home] home directory
 * @param {(path: string) => boolean} [options.exists] existence probe (tests)
 * @returns {string} absolute data directory
 */
export function resolveDefaultDataDir(options = {}) {
  const platform = options.platform ?? process.platform
  const env = options.env ?? process.env
  const home = options.home ?? homedir()
  const bundleRoot = options.bundleRoot ?? ''
  const exists = typeof options.exists === 'function' ? options.exists : existsSync
  const path = pathForPlatform(platform)

  const override = text(env.DSH_MOBILE_BRIDGE_DATA_DIR)
  if (override) return path.resolve(override)

  if (bundleRoot) {
    const legacy = path.join(bundleRoot, 'data')
    if (exists(legacy)) return legacy
  }

  if (platform === 'win32') {
    const base = text(env.LOCALAPPDATA)
      || text(env.APPDATA)
      || path.join(home, 'AppData', 'Local')
    return path.join(base, 'dsh-mobile-bridge')
  }
  if (platform === 'darwin') {
    return path.join(home, 'Library', 'Application Support', 'dsh-mobile-bridge')
  }
  const base = text(env.XDG_DATA_HOME) || path.join(home, '.local', 'share')
  return path.join(base, 'dsh-mobile-bridge')
}

/** Directory a generated file should live in, without resolving it against cwd. */
export function dataFile(dataDir, name, platform = process.platform) {
  return dataDir ? pathForPlatform(platform).join(dataDir, name) : ''
}

/**
 * Tighten an existing file to owner-only on POSIX.
 *
 * Returns `false` on Windows (ACLs are inherited; `chmod` there only toggles the
 * read-only bit and would mislead callers) and when the chmod fails. Callers use
 * the return value for diagnostics only — persistence must never fail because a
 * permission repair did.
 *
 * @param {string} file
 * @param {object} [options]
 * @param {string} [options.platform]
 * @param {number} [options.mode]
 * @returns {boolean} whether a chmod was applied
 */
export function hardenFileModeSync(file, options = {}) {
  const platform = options.platform ?? process.platform
  if (platform === 'win32') return false
  try {
    chmodSync(file, options.mode ?? PRIVATE_FILE_MODE)
    return true
  } catch {
    return false
  }
}

/** True when the string has both CR and LF; generated artifacts stay pure LF. */
export function hasCrlf(text) {
  return typeof text === 'string' && text.includes('\r\n')
}

function text(value) {
  return typeof value === 'string' && value.trim() ? value.trim() : ''
}
