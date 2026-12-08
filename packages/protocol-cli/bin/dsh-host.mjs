#!/usr/bin/env node
/**
 * Compatible Host (Phase A proxy surface + Phase B native hot path + Phase C
 * self-composed shell and local conversation pipeline).
 *
 *   node bin/dsh-host.mjs [--port 17901] [--upstream http://127.0.0.1:14856]
 *                         [--token <launch token>] [--state-dir <dir>] [--no-sync]
 *                         [--fixture <client-modules.json>]
 *                         [--trusted-host <authority>]... [--no-heartbeat]
 *                         [--no-deflate] [--quiet]
 *
 * The upstream Host cookie comes from `DSH_HOST_UPSTREAM_COOKIE` /
 * `DSH_COOKIE`, or from the normal dsh-cli credential jar
 * (`~/.dsh-ports/creds.json`, written by `node bin/dsh-cli.mjs auth`). Phase C
 * no longer needs the upstream for the first screen: `__DSH_BOOT__` is composed
 * from `fixtures/host-c/client-modules.json` and the official install.
 *
 * Startup prints exactly one line the acceptance test greps for:
 *   [host] listening 127.0.0.1:17901
 * followed by the authenticated URL to open in a browser.
 */

import { appendFileSync } from 'node:fs'
import { cookieHeader } from '../src/creds.mjs'
import { loadCreds } from '../src/creds-store.mjs'
import { DEFAULT_PORT, DEFAULT_UPSTREAM, createHostServer } from '../src/host/server.mjs'

/**
 * Optional JSONL call trace (`DSH_HOST_TRACE_FILE`), used by Phase-B probes to
 * learn which arguments the official shell really sends. Never enabled by
 * default; contains request arguments (prompts included), so treat it as a
 * debug artifact.
 * @param {NodeJS.ProcessEnv} env
 * @returns {(record: object) => void}
 */
function makeTracer(env) {
  const file = env.DSH_HOST_TRACE_FILE
  if (typeof file !== 'string' || file.length === 0) return () => {}
  const TRIMMED_KEYS = new Set(['content', 'text', 'prompt'])
  /**
   * @param {unknown} value
   * @param {number} depth
   * @returns {unknown}
   */
  const clip = (value, depth) => {
    if (typeof value === 'string') return value.length > 400 ? `${value.slice(0, 400)}…` : value
    if (value === null || typeof value !== 'object' || depth > 6) return value
    if (Array.isArray(value)) return value.slice(0, 8).map((entry) => clip(entry, depth + 1))
    /** @type {Record<string, unknown>} */
    const out = {}
    for (const [key, entry] of Object.entries(value)) {
      out[key] = TRIMMED_KEYS.has(key) ? clip(entry, depth + 1) : clip(entry, depth + 1)
    }
    return out
  }
  return (record) => {
    try {
      appendFileSync(file, `${JSON.stringify({ ...record, args: clip(record.args, 0) })}\n`)
    } catch {
      // tracing must never break the Host
    }
  }
}

/**
 * @param {string[]} argv
 * @returns {{port: number, host: string, upstreamUrl: string, token: string|undefined, upstreamCookie: string|undefined, distDir: string|undefined, asarPath: string|undefined, stateDir: string|undefined, fixturePath: string|undefined, trustedHosts: string[], heartbeatMs: number, deflate: boolean, sync: boolean, quiet: boolean, help: boolean}}
 */
function parseArgs(argv) {
  const env = process.env
  const options = {
    port: Number(env.DSH_HOST_PORT ?? env.DSH_PORT ?? DEFAULT_PORT),
    host: env.DSH_HOST_BIND ?? '127.0.0.1',
    upstreamUrl: env.DSH_UPSTREAM ?? env.DSH_URL ?? DEFAULT_UPSTREAM,
    token: env.DSH_HOST_TOKEN ?? undefined,
    upstreamCookie: env.DSH_HOST_UPSTREAM_COOKIE ?? env.DSH_COOKIE ?? undefined,
    distDir: env.DSH_WEB_DIST_DIR ?? undefined,
    asarPath: env.DSH_ASAR ?? undefined,
    stateDir: env.DSH_HOST_STATE_DIR ?? undefined,
    fixturePath: env.DSH_HOST_MODULES_FIXTURE ?? undefined,
    trustedHosts: (env.DSH_HOST_TRUSTED_HOSTS ?? '').split(',').map((entry) => entry.trim()).filter((entry) => entry.length > 0),
    heartbeatMs: Number(env.DSH_HOST_HEARTBEAT_MS ?? 2_000),
    deflate: env.DSH_HOST_DEFLATE !== '0',
    sync: true,
    quiet: false,
    help: false,
  }
  for (let index = 0; index < argv.length; index += 1) {
    const arg = argv[index]
    const next = () => {
      index += 1
      if (index >= argv.length) throw new Error(`${arg} needs a value`)
      return argv[index]
    }
    switch (arg) {
      case '--port': options.port = Number(next()); break
      case '--host': options.host = next(); break
      case '--upstream': options.upstreamUrl = next(); break
      case '--token': options.token = next(); break
      case '--upstream-cookie': options.upstreamCookie = next(); break
      case '--dist-dir': options.distDir = next(); break
      case '--asar': options.asarPath = next(); break
      case '--state-dir': options.stateDir = next(); break
      case '--fixture': options.fixturePath = next(); break
      case '--trusted-host': options.trustedHosts.push(next()); break
      case '--no-heartbeat': options.heartbeatMs = 0; break
      case '--no-deflate': options.deflate = false; break
      case '--no-sync': options.sync = false; break
      case '--quiet': options.quiet = true; break
      case '--help':
      case '-h': options.help = true; break
      default:
        throw new Error(`unknown argument ${JSON.stringify(arg)}`)
    }
  }
  if (!Number.isInteger(options.port) || options.port < 0 || options.port > 65535) {
    throw new Error(`invalid --port ${JSON.stringify(options.port)}`)
  }
  return options
}

/** @param {string} message */
function usage(message) {
  if (message) process.stderr.write(`dsh-host: ${message}\n`)
  process.stderr.write(
    'usage: node bin/dsh-host.mjs [--port <n>] [--host <addr>] [--upstream <origin>]\n'
    + '                             [--token <launch token>] [--upstream-cookie <cookie>]\n'
    + '                             [--dist-dir <dir> | --asar <app.asar>]\n'
    + '                             [--state-dir <dir>] [--fixture <client-modules.json>]\n'
    + '                             [--trusted-host <host[:port]>]... [--no-heartbeat] [--no-deflate]\n'
    + '                             [--no-sync] [--quiet]\n',
  )
  process.exit(2)
}

/**
 * Resolve the upstream cookie: explicit value first, then the dsh-cli jar.
 * @param {{upstreamCookie: string|undefined, upstreamUrl: string}} options
 * @returns {{cookie: string, source: string, warning?: string}}
 */
function resolveUpstreamCookie(options) {
  if (typeof options.upstreamCookie === 'string' && options.upstreamCookie.length > 0) {
    return { cookie: options.upstreamCookie, source: 'explicit' }
  }
  let creds
  try {
    creds = loadCreds()
  } catch {
    creds = null
  }
  if (creds === null) return { cookie: '', source: 'none', warning: 'no saved cookie; run `node bin/dsh-cli.mjs auth` first' }
  /** @type {string} */
  const cookie = cookieHeader(creds)
  if (cookie.length === 0) {
    return { cookie: '', source: 'jar', warning: `saved cookies in the jar are expired (${creds.baseUrl})` }
  }
  const warning = creds.baseUrl !== new URL(options.upstreamUrl).origin
    ? `saved cookie was minted for ${creds.baseUrl}, not ${new URL(options.upstreamUrl).origin}`
    : undefined
  return { cookie, source: 'jar', warning }
}

const rawArgs = process.argv.slice(2)
let options
try {
  options = parseArgs(rawArgs)
} catch (error) {
  usage(error instanceof Error ? error.message : String(error))
}
if (options.help) { usage('') }

const upstream = resolveUpstreamCookie(options)

/** @type {string[]} */
const buffered = []
let ready = false
/** @param {string} line */
const log = (line) => {
  if (ready) process.stdout.write(`${line}\n`)
  else buffered.push(line)
}

const hostServer = createHostServer({
  port: options.port,
  host: options.host,
  upstreamUrl: options.upstreamUrl,
  upstreamCookie: upstream.cookie,
  token: options.token,
  distDir: options.distDir,
  asarPath: options.asarPath,
  stateDir: options.stateDir,
  fixturePath: options.fixturePath,
  trustedHosts: options.trustedHosts,
  heartbeatMs: options.heartbeatMs,
  deflate: options.deflate,
  log,
  trace: makeTracer(process.env),
  quiet: options.quiet,
})

let address
try {
  address = await hostServer.start({ sync: options.sync })
} catch (cause) {
  process.stderr.write(`[host] cannot listen on ${options.host}:${options.port}: ${cause?.message ?? cause}\n`)
  process.exit(1)
}

// Acceptance line, printed before any other startup chatter.
process.stdout.write(`[host] listening ${address.host}:${address.port}\n`)
ready = true
for (const line of buffered) process.stdout.write(`${line}\n`)

const token = address.token
const url = `http://${address.host}:${address.port}/?token=${encodeURIComponent(token)}`
process.stdout.write(`[host] token ${token}\n`)
process.stdout.write(`[host] open ${url}\n`)
process.stdout.write(`[host] upstream cookie: ${upstream.source}${upstream.warning !== undefined ? ` (${upstream.warning})` : ''}\n`)

if (upstream.warning !== undefined) {
  process.stderr.write(`[host] warning: ${upstream.warning}\n`)
  if (upstream.source === 'jar') {
    process.stderr.write('[host] warning: refresh it with `node bin/dsh-cli.mjs auth`; calls will answer host/upstream-auth until then\n')
  }
}

// Report the one-shot sync when it settles (it runs in the background, so a dead
// upstream never delays the acceptance line).
if (address.sync !== undefined) {
  void address.sync.then(() => {
    const state = hostServer.state.snapshot()
    process.stdout.write(
      `[host] local state sessions=${state.sessions} workspaces=${state.workspaces}`
      + ` workspaceSessions=${state.workspaceSessions} enums=${state.enums}`
      + ` shell=${state.shellCached ? 'cached' : 'none'}\n`,
    )
  })
}

let stopping = false
/** @param {string} signal */
async function shutdown(signal) {
  if (stopping) return
  stopping = true
  process.stdout.write(`[host] ${signal} received, stopping\n`)
  try {
    await hostServer.stop()
  } finally {
    process.exit(0)
  }
}
process.on('SIGINT', () => { void shutdown('SIGINT') })
process.on('SIGTERM', () => { void shutdown('SIGTERM') })
process.on('uncaughtException', (error) => {
  process.stderr.write(`[host] uncaught: ${error?.stack ?? error}\n`)
})
process.on('unhandledRejection', (error) => {
  process.stderr.write(`[host] unhandled rejection: ${error?.stack ?? error}\n`)
})
