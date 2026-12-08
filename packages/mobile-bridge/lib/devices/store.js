/**
 * Paired-device store: `data/devices.json`.
 *
 * Only devices this desktop has actually paired live here, because only they
 * carry a token. Discovery results are kept in memory by the server: persisting
 * every phone seen on the LAN would leak the local network map to disk for no
 * benefit.
 *
 * Tokens never leave this module through `list()`; the public projection drops
 * the `token` field and exposes `hasToken` instead.
 */

import { existsSync, mkdirSync, readFileSync, renameSync, writeFileSync } from 'node:fs'
import { dirname } from 'node:path'

import { PRIVATE_FILE_MODE, hardenFileModeSync } from '../platform.js'

const EMPTY = () => ({ version: 1, devices: {} })

/** @returns {{version:number, devices: Record<string, object>}} */
function readStore(file, logger) {
  if (!existsSync(file)) return EMPTY()
  let parsed
  try {
    parsed = JSON.parse(readFileSync(file, 'utf8'))
  } catch (error) {
    logger.warn?.(`[devices] ${file} is not valid JSON (${error?.message ?? error}); starting empty`)
    return EMPTY()
  }
  if (parsed === null || typeof parsed !== 'object' || parsed.devices === null || typeof parsed.devices !== 'object') {
    logger.warn?.(`[devices] ${file} has an unexpected shape; starting empty`)
    return EMPTY()
  }
  const devices = {}
  for (const [id, row] of Object.entries(parsed.devices)) {
    if (row === null || typeof row !== 'object') continue
    if (typeof row.token !== 'string' || !row.token) continue
    devices[id] = {
      id,
      name: typeof row.name === 'string' && row.name.trim() ? row.name : id,
      baseUrl: typeof row.baseUrl === 'string' ? row.baseUrl : '',
      token: row.token,
      pairedAt: typeof row.pairedAt === 'string' ? row.pairedAt : '',
    }
  }
  return { version: 1, devices }
}

/**
 * @param {{file: string, logger?: object}} options
 */
export function createDeviceStore({ file, logger = console }) {
  let state = readStore(file, logger)

  function save() {
    mkdirSync(dirname(file), { recursive: true })
    const temporary = `${file}.tmp`
    writeFileSync(temporary, `${JSON.stringify(state, null, 2)}\n`, { mode: PRIVATE_FILE_MODE })
    renameSync(temporary, file)
    hardenFileModeSync(file)
  }

  return {
    /** Absolute path of the backing file (for logs and tests). */
    file,

    /**
     * Public projection: no token.
     * @returns {Array<{id:string,name:string,baseUrl:string,pairedAt:string,hasToken:boolean}>}
     */
    list() {
      return Object.values(state.devices).map(({ token, ...rest }) => ({
        ...rest,
        hasToken: typeof token === 'string' && token.length > 0,
      }))
    },

    /** Internal row, token included; `undefined` when unknown. */
    get(id) {
      return state.devices[id]
    },

    /** Remember (or refresh) one paired device. */
    upsert({ id, name, baseUrl, token }) {
      state.devices[id] = {
        id,
        name: typeof name === 'string' && name.trim() ? name.trim() : id,
        baseUrl: typeof baseUrl === 'string' ? baseUrl : '',
        token,
        pairedAt: new Date().toISOString(),
      }
      save()
      return this.get(id)
    },

    /** Forget one pairing (used by tests and manual cleanup). */
    remove(id) {
      if (state.devices[id] === undefined) return false
      delete state.devices[id]
      save()
      return true
    },
  }
}
