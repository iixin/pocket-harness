#!/usr/bin/env node
/**
 * Phase-B shape probe: dump the *real* Host's answers for the methods Phase B
 * wants to localize, so the local implementation is written against observed
 * data instead of guesses.
 *
 *   node test/probe-host-b.mjs [--out <dir>] [--upstream <origin>]
 *
 * Reads the normal dsh-cli credential jar (or `DSH_COOKIE`). Writes one JSON
 * file per probe under `artifacts/b-probe/` (git-ignored noise, not a product
 * artifact) and prints a one-line shape summary per probe.
 *
 * Probes, in Phase-B order:
 *   1. the six boot-enumeration unaries (also with the `{request:{}}` wrapper,
 *      to detect which argument shape the Host actually reads);
 *   2. `workspace/follow` baseline (the registry we will persist);
 *   3. `session/list` (the local session index we will persist);
 *   4. `session/control` baseline + `session/follow` snapshot (frame shape);
 *   5. `$events` ready frame.
 */

import { mkdirSync, writeFileSync } from 'node:fs'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'

import { DshClient } from '../src/client.mjs'
import { cookieHeader } from '../src/creds.mjs'
import { loadCreds } from '../src/creds-store.mjs'

const here = dirname(fileURLToPath(import.meta.url))
const repoRoot = join(here, '..')

/** @param {string[]} argv */
function parseArgs(argv) {
  const options = { out: join(repoRoot, 'artifacts', 'b-probe'), upstream: undefined }
  for (let index = 0; index < argv.length; index += 1) {
    if (argv[index] === '--out') { index += 1; options.out = argv[index] }
    else if (argv[index] === '--upstream') { index += 1; options.upstream = argv[index] }
    else throw new Error(`unknown argument ${argv[index]}`)
  }
  return options
}

const options = parseArgs(process.argv.slice(2))
mkdirSync(options.out, { recursive: true })

let cookie = ''
let baseUrl = options.upstream ?? 'http://127.0.0.1:14856'
if (typeof process.env.DSH_COOKIE === 'string' && process.env.DSH_COOKIE.length > 0) {
  cookie = process.env.DSH_COOKIE
  baseUrl = options.upstream ?? process.env.DSH_URL ?? baseUrl
} else {
  const creds = loadCreds()
  if (creds === null) {
    process.stderr.write('[probe] no credential: run `node bin/dsh-cli.mjs auth` or set DSH_COOKIE\n')
    process.exit(3)
  }
  cookie = cookieHeader(creds)
  baseUrl = options.upstream ?? creds.baseUrl
}
const client = new DshClient({ baseUrl, cookie, timeoutMs: 20_000 })

/**
 * @param {string} name
 * @param {unknown} value
 */
function dump(name, value) {
  const text = `${JSON.stringify(value, null, 2)}\n`
  writeFileSync(join(options.out, `${name.replace(/\//g, '_')}.json`), text)
  const bytes = Buffer.byteLength(text)
  let shape = ''
  if (value !== null && typeof value === 'object' && !Array.isArray(value)) {
    shape = Object.keys(/** @type {object} */ (value)).join(',')
  } else if (Array.isArray(value)) {
    shape = `array(${value.length})`
  }
  process.stdout.write(`[probe] ${name} ${bytes}B ${shape}\n`)
}

/** @param {string} method @param {Record<string, unknown>} args */
async function unary(method, args) {
  const value = await client.request(method, args)
  dump(method, value)
  return value
}

/**
 * Read exactly one frame from a mux stream, then cancel.
 * @param {string} endpoint
 * @param {Record<string, unknown>} args
 * @returns {Promise<unknown>}
 */
async function firstFrame(endpoint, args) {
  const iterator = client.stream(endpoint, args)[Symbol.asyncIterator]()
  try {
    const next = await iterator.next()
    return next.done === true ? null : next.value
  } finally {
    await iterator.return?.()
  }
}

// 1. boot enumeration unaries. Argument shapes were traced from the real shell
//    (`DSH_HOST_TRACE_FILE` on the Phase-A proxy): only `credentials/describe`
//    takes an argument (`refs`), and `settings/describe` **rejects** a
//    `{request:{}}` wrapper, which the probe also records.
const ENUMS = [
  ['settings/describe', {}],
  ['agentPresets/list', {}],
  ['credentials/describe', { refs: ['DEEPSEEK_API_KEY'] }],
  ['web/listProviders', {}],
  ['session/modelCatalog', {}],
  ['permissionPresets/catalog', {}],
]
for (const [method, args] of ENUMS) {
  try {
    await unary(method, args)
    if (method === 'settings/describe') {
      // The real Host validates arguments strictly: a `{request:{}}` wrapper is
      // rejected, which is why the local cache is filled with `{}`.
      try {
        await client.request(method, { request: {} })
        process.stdout.write(`[probe] ${method} accepts a {request} wrapper\n`)
      } catch (cause) {
        const error = /** @type {any} */ (cause)
        process.stdout.write(`[probe] ${method} rejects a {request} wrapper: ${error?.code}\n`)
      }
    }
  } catch (cause) {
    const error = /** @type {any} */ (cause)
    process.stdout.write(`[probe] ${method} FAILED ${error?.code ?? error?.name}: ${error?.message}\n`)
    dump(`FAILED_${method}`, { code: error?.code, message: error?.message, details: error?.details })
  }
}

// 2. workspace/follow baseline.
try {
  const baseline = await firstFrame('workspace/follow', {})
  dump('workspace_follow_baseline', baseline)
  const value = /** @type {any} */ (baseline)?.value ?? {}
  process.stdout.write(
    `[probe] workspace/follow items=${value.items?.length ?? 0}`
    + ` archived=${value.archivedSessionIds?.length ?? 0} pinned=${value.pinnedSessionIds?.length ?? 0}`
    + ` keys=${Object.keys(value).join(',')}\n`,
  )
  dump('workspace_follow_first_item', value.items?.[0] ?? null)
  const sessionFields = new Set()
  for (const workspace of value.items ?? []) {
    for (const session of workspace.sessions ?? []) {
      for (const key of Object.keys(session)) sessionFields.add(key)
      break
    }
  }
  dump('workspace_follow_session_field_names', [...sessionFields].sort())
} catch (cause) {
  const error = /** @type {any} */ (cause)
  process.stdout.write(`[probe] workspace/follow FAILED ${error?.code ?? error?.name}: ${error?.message}\n`)
}

// 3. session/list.
try {
  const list = /** @type {any} */ (await unary('session/list', { _request: {} }))
  const items = Array.isArray(list?.items) ? list.items : []
  dump('session_list_first_item', items[0] ?? null)
  dump('session_list_ids', items.map((item) => item.sessionId))
  const fields = new Set()
  for (const item of items) for (const key of Object.keys(item)) fields.add(key)
  dump('session_list_field_names', [...fields].sort())
  process.stdout.write(`[probe] session/list items=${items.length} fields=${[...fields].sort().join(',')}\n`)
  dump('session_list_keys', Object.keys(list))
} catch (cause) {
  const error = /** @type {any} */ (cause)
  process.stdout.write(`[probe] session/list FAILED ${error?.code ?? error?.name}: ${error?.message}\n`)
}

// 4. session/control baseline + session/follow snapshot.
try {
  dump('session_control_baseline', await firstFrame('session/control', {}))
} catch (cause) {
  const error = /** @type {any} */ (cause)
  process.stdout.write(`[probe] session/control FAILED ${error?.code ?? error?.name}: ${error?.message}\n`)
}
try {
  const list = /** @type {any} */ (await client.request('session/list', { _request: {} }))
  const items = Array.isArray(list?.items) ? list.items : []
  const target = items.find((item) => item.blank !== true && item.parentSessionId === undefined) ?? items[0]
  if (target !== undefined) {
    process.stdout.write(`[probe] following ${target.sessionId}\n`)
    const snapshot = await firstFrame('session/follow', {
      request: { address: { kind: 'session', sessionId: target.sessionId }, activate: false, maxMessages: 5 },
    })
    dump('session_follow_snapshot', snapshot)
    const value = /** @type {any} */ (snapshot)?.value ?? {}
    process.stdout.write(`[probe] session/follow snapshot keys=${Object.keys(value).join(',')} headerKeys=${Object.keys(value.header ?? {}).join(',')}\n`)
  }
} catch (cause) {
  const error = /** @type {any} */ (cause)
  process.stdout.write(`[probe] session/follow FAILED ${error?.code ?? error?.name}: ${error?.message}\n`)
}

// 5. $events ready.
try {
  dump('dollar_events_ready', await firstFrame('$events', {}))
} catch (cause) {
  const error = /** @type {any} */ (cause)
  process.stdout.write(`[probe] $events FAILED ${error?.code ?? error?.name}: ${error?.message}\n`)
}

process.stdout.write(`[probe] wrote ${options.out}\n`)
process.exit(0)
