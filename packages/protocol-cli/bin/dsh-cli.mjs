#!/usr/bin/env node
/**
 * `dsh-cli` - thin CLI front end over `src/`.
 *
 * This file owns argument parsing, credential loading, human/JSON output,
 * process signals and process exit codes. It contains no protocol logic:
 * everything wire-facing is in `src/client.mjs` and `src/commands.mjs`, so
 * another front end (TUI, bot, test harness) can reuse the client and commands
 * unchanged.
 *
 * Exit codes (see src/errors.mjs and README.md):
 *   0 ok · 1 error · 2 usage/bad-request · 3 auth · 4 not-found · 5 conflict
 *   6 forbidden · 7 timeout · 8 network/protocol · 9 method-unavailable
 */

import { createWriteStream, existsSync, readFileSync } from 'node:fs'
import { homedir } from 'node:os'
import { join } from 'node:path'

import { DshClient } from '../src/client.mjs'
import {
  DEFAULT_BASE_URL,
  cookieHeader,
  describeCookies,
  normalizeBaseUrl,
} from '../src/creds.mjs'
import { loadCreds, saveCreds } from '../src/creds-store.mjs'
import {
  EVENT_ANSWER_MODES,
  FOLLOW_MAX_RETRIES,
  cancelSession,
  controlWatch,
  createSession,
  eventFeed,
  exchangeToken,
  follow,
  followMany,
  history,
  hostInfo,
  listSessions,
  listWorkspaces,
  modelCatalog,
  observeEvent,
  observeProjections,
  observeState,
  rawCall,
  rawWatch,
  remoteAccessWatch,
  renameSession,
  sendPrompt,
  sessionState,
  waitSession,
  workspaceWatch,
} from '../src/commands.mjs'
import { HOST_ENDPOINT_COUNT, HOST_ENDPOINTS } from '../src/endpoints.mjs'
import { EXIT, DshPortsError, UsageError } from '../src/errors.mjs'
import {
  clip,
  formatTime,
  frameLine,
  modelRows,
  modelSelection,
  stateLine,
  table,
} from '../src/format.mjs'
import { gatewayLaunchCookie, readGatewayToken } from '../src/gateway-bridge.mjs'

const USAGE = `dsh-cli - standalone client for the DSH Host protocol

Usage:
  dsh-cli auth [--token <launchToken>] [--url <origin>]
               [--gateway <url>] [--gateway-token-file <path>] [--gateway-token <t>]
  dsh-cli sessions list [--json]
  dsh-cli sessions create --cwd <path> [--title <title>] [--preset <preset>] [--json]
  dsh-cli history <sessionId> [--before <seq>] [--limit <n>] [--json]
  dsh-cli prompt <sessionId> --text <text> [--mode queue|steer] [--timezone <tz>] [--json]
  dsh-cli state <sessionId> [--json]
  dsh-cli state watch <sessionId> [--idle-timeout <s>] [--max-frames <n>] [--jsonl] [--out <path>]
  dsh-cli projections watch <sessionId> [--idle-timeout <s>] [--max-frames <n>] [--jsonl] [--out <path>]
  dsh-cli cancel <sessionId> [--json]
  dsh-cli wait <sessionId> [--timeout <seconds>] [--after <seq>] [--max-messages <n>] [--json]
  dsh-cli models [--json]
  dsh-cli host info [--json]
  dsh-cli workspaces [--json]
  dsh-cli workspaces watch [--idle-timeout <s>] [--max-frames <n>] [--jsonl] [--out <path>]
  dsh-cli follow <sessionId> [<sessionId> ...] [--sessions a,b,c] [--limit <n>]
                [--activate|--no-activate] [--assistant-stream]
                [--after <seq>] [--no-reconnect] [--max-retries <n>]
                [--idle-timeout <seconds>] [--max-frames <n>]
                [--jsonl] [--out <path>] [--json]
  dsh-cli events watch [--idle-timeout <seconds>] [--max-frames <n>] [--jsonl] [--out <path>]
  dsh-cli events observe <sessionId> [--idle-timeout <s>] [--max-frames <n>] [--jsonl] [--out <path>]
  dsh-cli events feed [--answer none|next|allow|deny|result|reject] [--value <json>]
                      [--code <code>] [--message <text>]
                      [--idle-timeout <seconds>] [--max-frames <n>] [--jsonl] [--out <path>]
  dsh-cli access watch [--idle-timeout <seconds>] [--max-frames <n>] [--jsonl] [--out <path>]
  dsh-cli raw <namespace>/<method> [--args <json>|@file] [--args-file <path>]
                [--watch] [--json] [--jsonl] [--out <path>]
                [--idle-timeout <s>] [--max-frames <n>]
  dsh-cli raw --list [--ns <namespace>] [--json]

Streams (follow / events watch / events observe / events feed / workspaces watch /
state watch / projections watch / access watch / raw --watch):
  --jsonl            one JSON value per line on stdout (same bytes as --json)
  --out <path>       also append those JSON lines to <path> (JSONL, flushed on exit)
  --idle-timeout <s> stop with exit 7 when no frame arrives for <s> seconds (0/omitted: wait forever)
  --max-frames <n>   stop after <n> frames (0/omitted: run until the Host ends the stream)
  SIGINT/SIGTERM     graceful stop: cancel frame, close socket, exit 0

follow only:
  --activate / --no-activate   follow's \`activate\` flag (default: on)
  --assistant-stream / --no-assistant-stream  assistant-stream frames (default: off)
  --after <seq>      suppress frames already seen up to <seq> (resume cursor)
  --no-reconnect     do not reconnect when the socket drops (default: reconnect)
  --max-retries <n>  total reconnect budget per session (default: ${FOLLOW_MAX_RETRIES})
  --timeout <s>      legacy alias of --idle-timeout

Several sessions (follow a b c / --sessions a,b,c) share ONE /api/remote.mux
socket: each Session keeps its own streamId, snapshot and resume cursor, and
every emitted frame is tagged with sessionId + streamId. --max-frames is then one
budget across all Sessions.

events feed only:
  --answer <mode>    answer every waterfall with $events/result: none (read-only,
                     default), next (delegate to the Host chain), allow/deny
                     (approval/request -> 'allowed-once' / 'rejected'), result
                     (--value), reject (--code/--message)
  --value <json>     value of answer=result; parsed as JSON, else taken literally
  --code / --message  rejection code/message for answer=reject

raw only:
  --args <json>      wire arguments (payload.args); '@<path>' reads a file
  --args-file <path> same as --args @<path>
  --watch            open the endpoint as a mux stream instead of a unary call
  --list             print the ${HOST_ENDPOINT_COUNT}-endpoint inventory (--ns filters it)

Global:
  --url <origin>   Host origin (default: saved jar, $DSH_URL, or ${DEFAULT_BASE_URL})
  --json           machine-readable output (stream frames are one JSON value per line)
  -h, --help       this text

Environment:
  DSH_URL                 default Host origin
  DSH_TOKEN               launch token for \`auth\` when --token is omitted
  DSH_COOKIE              Cookie header override for every command (skips the jar)
  DSH_PORTS_HOME          directory holding creds.json (default: ~/.dsh-ports)
  DSH_GATEWAY_URL         local gateway for \`auth\` bridge mode (default http://127.0.0.1:17872)
  DSH_GATEWAY_TOKEN_FILE  mobile-gateway token file used by the bridge

Exit codes: 0 ok, 1 error, 2 usage, 3 auth, 4 not-found, 5 conflict,
            6 forbidden, 7 timeout, 8 network/protocol, 9 unavailable
`

/**
 * Parse `--flag value`, `--flag=value`, `--json`, and positionals.
 * @param {string[]} argv
 * @returns {{flags: Record<string, string|true>, positional: string[]}}
 */
function parseArgs(argv) {
  const flags = {}
  const positional = []
  for (let index = 0; index < argv.length; index += 1) {
    const token = argv[index]
    if (token === '--') {
      positional.push(...argv.slice(index + 1))
      break
    }
    if (!token.startsWith('--')) {
      positional.push(token)
      continue
    }
    const eq = token.indexOf('=')
    if (eq !== -1) {
      flags[token.slice(2, eq)] = token.slice(eq + 1)
      continue
    }
    const name = token.slice(2)
    const next = argv[index + 1]
    if (next === undefined || next.startsWith('--')) {
      flags[name] = true
      continue
    }
    flags[name] = next
    index += 1
  }
  return { flags, positional }
}

/**
 * Parse an optional non-negative integer flag.
 * @param {Record<string, string|true>} flags
 * @param {string} name
 * @param {{min?: number, max?: number}} [bounds]
 * @returns {number|undefined}
 */
function numberFlag(flags, name, { min = 0, max = Number.MAX_SAFE_INTEGER } = {}) {
  if (flags[name] === undefined) return undefined
  const raw = String(flags[name])
  if (!/^\d+$/.test(raw)) throw new UsageError(`--${name} must be a non-negative integer, got ${JSON.stringify(raw)}`)
  const value = Number(raw)
  if (!Number.isSafeInteger(value) || value < min || value > max) {
    throw new UsageError(`--${name} must be between ${min} and ${max}, got ${raw}`)
  }
  return value
}

/**
 * Interpret one flag value as a boolean (`--x=false`, `--x 0`, `--x off`).
 * @param {string|true} raw
 * @returns {boolean}
 */
function toBool(raw) {
  if (raw === true) return true
  const text = String(raw).toLowerCase()
  return !(text === 'false' || text === '0' || text === 'no' || text === 'off')
}

/**
 * Read an optional boolean flag pair (`--thing` / `--no-thing`).
 * @param {Record<string, string|true>} flags
 * @param {string} name
 * @param {boolean} fallback
 * @returns {boolean}
 */
function booleanFlag(flags, name, fallback) {
  const negated = flags[`no-${name}`]
  if (negated !== undefined) return !toBool(negated)
  const raw = flags[name]
  return raw === undefined ? fallback : toBool(raw)
}

/**
 * @param {any} value
 * @returns {string}
 */
function asText(value) {
  if (value === undefined) return ''
  return typeof value === 'string' ? value : String(value)
}

/**
 * Read the text of a `--flag <literal>` or `--flag @<path>` value.
 * `@` is the file convention used by `raw --args` and `events feed --value`.
 * @param {string} value
 * @returns {{text: string, source: string}}
 */
function readLiteralOrFile(value) {
  if (value.startsWith('@')) {
    const file = value.slice(1)
    if (file.length === 0) throw new UsageError('--args @ needs a file path after the "@"')
    try {
      return { text: readFileSync(file, 'utf8'), source: file }
    } catch (cause) {
      throw new UsageError(`cannot read ${file}: ${cause?.message ?? cause}`)
    }
  }
  return { text: value, source: 'command line' }
}

/**
 * Parse `--args` / `--args-file` into one JSON object (`payload.args`).
 * Absent means `{}` - a unary call with no arguments.
 * @param {Record<string, string|true>} flags
 * @returns {Record<string, unknown>}
 */
function readArgsFlag(flags) {
  const inline = flags.args
  const file = flags['args-file']
  if (inline !== undefined && file !== undefined) {
    throw new UsageError('use either --args or --args-file, not both')
  }
  let text
  let source = 'command line'
  if (file !== undefined) {
    if (file === true) throw new UsageError('--args-file needs a path')
    try {
      text = readFileSync(String(file), 'utf8')
      source = String(file)
    } catch (cause) {
      throw new UsageError(`cannot read ${String(file)}: ${cause?.message ?? cause}`)
    }
  } else if (inline !== undefined) {
    if (inline === true) throw new UsageError('--args needs JSON or @<file>')
    const read = readLiteralOrFile(String(inline))
    text = read.text
    source = read.source
  } else {
    return {}
  }
  let parsed
  try {
    parsed = JSON.parse(text)
  } catch (cause) {
    throw new UsageError(`--args is not JSON (${source}): ${cause?.message ?? cause}`)
  }
  if (parsed === null || typeof parsed !== 'object' || Array.isArray(parsed)) {
    throw new UsageError(`--args must be a JSON object (payload.args), got ${Array.isArray(parsed) ? 'an array' : typeof parsed}`)
  }
  return parsed
}

/**
 * Parse `--value` for `events feed --answer result`.
 *
 * JSON wins when the text parses (`{"answers":[...]}`, `5`, `true`, `"x"`);
 * otherwise the text is used as a literal string, so an approval outcome can be
 * written without shell quoting gymnastics (`--value allowed-once`).
 * @param {Record<string, string|true>} flags
 * @returns {unknown}
 */
function readValueFlag(flags) {
  const raw = flags.value
  if (raw === undefined) return undefined
  if (raw === true) throw new UsageError('--value needs JSON, a literal string, or @<file>')
  const { text } = readLiteralOrFile(String(raw))
  try {
    return JSON.parse(text)
  } catch {
    return text
  }
}

/**
 * Resolve the Session id list of `follow`: positionals (`follow a b c`) and/or
 * one comma-separated `--sessions a,b,c`, in that order, de-duplicated.
 * @param {string[]} positional
 * @param {Record<string, string|true>} flags
 * @returns {string[]}
 */
function collectSessions(positional, flags) {
  const ids = positional.slice(1)
  const listed = flags.sessions
  if (listed !== undefined) {
    if (listed === true) throw new UsageError('--sessions needs a comma-separated list of session ids')
    for (const id of String(listed).split(',')) ids.push(id.trim())
  }
  return [...new Set(ids.filter((id) => id.length > 0))]
}

/**
 * Render one raw unary value for humans: pretty JSON (no summarising, since
 * `raw` exists precisely to show what the Host answered).
 * @param {unknown} value
 * @returns {string}
 */
function prettyValue(value) {
  if (value === undefined) return '-'
  try {
    return JSON.stringify(value, null, 2)
  } catch {
    return String(value)
  }
}

/**
 * Resolve the Host origin for this invocation and the cookie to use.
 * @param {Record<string, string|true>} flags
 * @returns {{baseUrl: string, cookie: string, creds: ReturnType<typeof loadCreds>}}
 */
function resolveConnection(flags) {
  const creds = loadCreds()
  const requested = flags.url ?? process.env.DSH_URL ?? creds?.baseUrl ?? DEFAULT_BASE_URL
  const { baseUrl } = normalizeBaseUrl(asText(requested))
  const envCookie = typeof process.env.DSH_COOKIE === 'string' ? process.env.DSH_COOKIE.trim() : ''
  if (envCookie.length > 0) {
    // An explicit cookie override is self-contained: it may target an origin the
    // jar has never seen (a mock Host in tests, a second Host on the same box).
    return { baseUrl, cookie: envCookie, creds }
  }
  if (creds !== null && creds.baseUrl !== baseUrl) {
    throw new DshPortsError(
      `saved credentials belong to ${creds.baseUrl}, not ${baseUrl}; run \`dsh-cli auth --url ${baseUrl}\``,
      { code: 'cli/auth', exitCode: 3 },
    )
  }
  const cookie = cookieHeader(creds)
  if (creds === null) {
    throw new DshPortsError(
      'no saved credentials; run `dsh-cli auth --token <launchToken>` (or the local bridge) first',
      { code: 'cli/auth', exitCode: 3 },
    )
  }
  if (cookie.length === 0) {
    throw new DshPortsError(
      'saved credentials have expired; run `dsh-cli auth` again',
      { code: 'cli/auth', exitCode: 3 },
    )
  }
  return { baseUrl, cookie, creds }
}

/** @param {Record<string, string|true>} flags */
function clientFor(flags) {
  const { baseUrl, cookie } = resolveConnection(flags)
  return new DshClient({ baseUrl, cookie })
}

/**
 * Default mobile-gateway token file used by bridge mode.
 * @returns {string}
 */
function defaultGatewayTokenFile() {
  return join(homedir(), '.dsh', 'profiles', 'desktop', 'plugins', 'mobile-gateway', 'data', 'token')
}

/**
 * `auth`: exchange a launch token (or the local bridge) for a v1 cookie and
 * persist the jar. Only cookie *names* are printed, never values.
 * @param {Record<string, string|true>} flags
 * @returns {Promise<{json: object, lines: string[]}>}
 */
async function runAuth(flags) {
  const creds = loadCreds()
  const requested = flags.url ?? process.env.DSH_URL ?? creds?.baseUrl ?? DEFAULT_BASE_URL
  const connection = normalizeBaseUrl(asText(requested))

  const token = flags.token ?? process.env.DSH_TOKEN
  let exchanged
  if (typeof token === 'string' && token.length > 0) {
    exchanged = await exchangeToken({ baseUrl: connection.baseUrl, token })
  } else {
    const explicitBridge = flags.gateway !== undefined
      || flags['gateway-token-file'] !== undefined
      || flags['gateway-token'] !== undefined
    const gatewayTokenFile = asText(flags['gateway-token-file'] ?? process.env.DSH_GATEWAY_TOKEN_FILE ?? defaultGatewayTokenFile())
    if (!explicitBridge && !existsSync(gatewayTokenFile)) {
      throw new UsageError(
        'auth needs a credential source: `--token <launchToken>`, or `--gateway <url> --gateway-token-file <path>` ' +
        `(no default bridge token file at ${gatewayTokenFile})`,
      )
    }
    const gatewayUrl = asText(flags.gateway ?? process.env.DSH_GATEWAY_URL ?? 'http://127.0.0.1:17872')
    const gatewayToken = typeof flags['gateway-token'] === 'string'
      ? flags['gateway-token']
      : readGatewayToken(gatewayTokenFile)
    const bridged = await gatewayLaunchCookie({
      gatewayUrl,
      gatewayToken,
      hostAuthority: connection.authority,
    })
    exchanged = { cookies: bridged.cookies, status: 303, via: 'gateway-bridge' }
  }

  const credsPath = saveCreds({
    baseUrl: connection.baseUrl,
    authority: connection.authority,
    cookies: exchanged.cookies,
  }, { via: exchanged.via })

  const described = describeCookies(exchanged.cookies)
  const json = {
    ok: true,
    baseUrl: connection.baseUrl,
    authority: connection.authority,
    via: exchanged.via,
    cookies: described,
    credsPath,
  }
  const lines = [
    `authenticated ${connection.baseUrl} (via ${exchanged.via})`,
    ...described.map((cookie) => `cookie ${cookie.name} expires ${formatTime(cookie.expiresAt)}`),
    `creds ${credsPath}`,
  ]
  return { json, lines }
}

/**
 * Install SIGINT/SIGTERM handlers that abort an in-flight stream once.
 * A second signal is ignored (the first abort already closed the socket).
 * @returns {{controller: AbortController, state: {interrupted: boolean, signal: string}, dispose: () => void}}
 */
function installStopHandlers() {
  const controller = new AbortController()
  const state = { interrupted: false, signal: '' }
  const stop = (name) => () => {
    if (state.interrupted) return
    state.interrupted = true
    state.signal = name
    controller.abort()
  }
  const onInterrupt = stop('SIGINT')
  const onTerminate = stop('SIGTERM')
  process.on('SIGINT', onInterrupt)
  process.on('SIGTERM', onTerminate)
  return {
    controller,
    state,
    dispose() {
      process.off('SIGINT', onInterrupt)
      process.off('SIGTERM', onTerminate)
    },
  }
}

/**
 * Optional JSONL tee: `--out <path>` appends every frame, one JSON value per
 * line, in the same order stdout sees it. Appending keeps a follow log across
 * restarts instead of truncating the previous run.
 * @param {Record<string, string|true>} flags
 * @returns {{file: string|undefined, write: (line: string) => void, close: () => Promise<void>}}
 */
function openJsonlSink(flags) {
  const file = typeof flags.out === 'string' && flags.out.length > 0 ? flags.out : undefined
  if (file === undefined) {
    return { file, write() {}, close: async () => {} }
  }
  const stream = createWriteStream(file, { flags: 'a', encoding: 'utf8' })
  let closed = false
  stream.on('error', (error) => {
    process.stderr.write(`warning: cannot write --out ${file}: ${error?.message ?? error}\n`)
  })
  return {
    file,
    write(line) {
      if (!closed) stream.write(`${line}\n`)
    },
    close() {
      return new Promise((resolveClose) => {
        if (closed) return resolveClose()
        closed = true
        stream.end(resolveClose)
      })
    },
  }
}

/**
 * Run one long-lived stream command with shared output, JSONL tee, signal
 * handling and exit-code policy.
 *
 * @param {object} options
 * @param {Record<string, string|true>} options.flags
 * @param {boolean} options.json - JSON-lines on stdout.
 * @param {string} options.label - command name for the stderr note.
 * @param {(value: any) => string} [options.annotate] - human line; defaults to {@link frameLine}.
 * @param {string} [options.note] - one stderr line printed before the stream opens.
 * @param {(context: {signal: AbortSignal, onFrame: (value: any) => void, onRetry: (info: any) => void, onWarning: (message: string) => void}) => Promise<{frames?: number, reconnects?: number}>} options.run
 * @returns {Promise<number>} exit code.
 */
async function runStreamCommand({ flags, json, label, annotate, note, run }) {
  const sink = openJsonlSink(flags)
  const stops = installStopHandlers()
  let frames = 0
  let reconnects = 0
  const humanLine = annotate ?? frameLine
  const onFrame = (value) => {
    frames += 1
    const line = JSON.stringify(value)
    sink.write(line)
    process.stdout.write(json ? `${line}\n` : `${humanLine(value)}\n`)
  }
  const onRetry = (info) => {
    reconnects = info.attempt
    const whose = info.sessionId === undefined ? '' : `${info.sessionId} `
    process.stderr.write(
      `(reconnect ${info.attempt} in ${info.delayMs}ms after ${whose}${info.error?.code ?? 'cli/error'}` +
      `${info.lastSeq === undefined ? '' : `, resuming after seq ${info.lastSeq}`})\n`,
    )
  }
  const onWarning = (message) => process.stderr.write(`(warning: ${message})\n`)

  if (note !== undefined) process.stderr.write(`(${label}: ${note})\n`)
  try {
    const result = await run({
      signal: stops.controller.signal,
      onFrame,
      onRetry,
      onWarning,
    })
    if (typeof result?.reconnects === 'number') reconnects = result.reconnects
  } catch (error) {
    if (!stops.state.interrupted) throw error
  } finally {
    stops.dispose()
    await sink.close()
  }

  if (stops.state.interrupted) {
    process.stderr.write(`(${label}: stopped on ${stops.state.signal} after ${frames} frame(s))\n`)
    return EXIT.OK
  }
  const reconnectNote = reconnects > 0 ? `, ${reconnects} reconnect(s)` : ''
  const outNote = sink.file === undefined ? '' : `, jsonl -> ${sink.file}`
  process.stderr.write(`(${label}: finished after ${frames} frame(s)${reconnectNote}${outNote})\n`)
  return EXIT.OK
}

/**
 * Parse the `--idle-timeout` seconds flag (with `--timeout` as a legacy alias).
 * @param {Record<string, string|true>} flags
 * @returns {number} milliseconds; 0 disables the guard.
 */
function idleTimeoutMs(flags) {
  const seconds = numberFlag(flags, 'idle-timeout', { min: 1 }) ?? numberFlag(flags, 'timeout', { min: 1 })
  return seconds === undefined ? 0 : seconds * 1000
}

/**
 * Dispatch one parsed invocation.
 * @param {string[]} argv
 * @returns {Promise<number>} exit code.
 */
async function main(argv) {
  const { flags, positional } = parseArgs(argv)
  if (flags.help === true || positional.length === 0 && Object.keys(flags).length === 0) {
    process.stdout.write(USAGE)
    return 0
  }
  if (flags.version === true) {
    process.stdout.write('dsh-cli 0.3.0\n')
    return 0
  }
  const json = flags.json === true || flags.jsonl === true
  const command = positional[0]

  if (command === 'auth') {
    const result = await runAuth(flags)
    if (json) process.stdout.write(`${JSON.stringify(result.json)}\n`)
    else process.stdout.write(`${result.lines.join('\n')}\n`)
    return 0
  }

  if (command === 'sessions' || command === 'session') {
    const sub = positional[1]
    if (sub === 'list') {
      const client = clientFor(flags)
      const { value, rows } = await listSessions({ client })
      if (json) {
        process.stdout.write(`${JSON.stringify(value)}\n`)
        return 0
      }
      if (rows.length === 0) {
        process.stdout.write('no sessions\n')
        return 0
      }
      const lines = table(
        ['ID', 'TITLE', 'RUNNING', 'UPDATED'],
        rows.map((row) => [row.sessionId, clip(row.title, 48), row.running ? 'yes' : 'no', formatTime(row.updatedAt)]),
      )
      process.stdout.write(`${lines.join('\n')}\n`)
      return 0
    }
    if (sub === 'create') {
      const cwd = asText(flags.cwd)
      if (cwd.length === 0) {
        throw new UsageError('sessions create needs --cwd <path> (the workspace directory the new Session runs in)')
      }
      const title = asText(flags.title)
      const preset = asText(flags.preset)
      const client = clientFor(flags)
      const created = await createSession({
        client,
        cwd,
        agentPreset: preset.length === 0 ? undefined : preset,
      })
      // `session/create` accepts but ignores `title` on the live Host, so a
      // requested title is applied with the separate `session/rename` call.
      let renamed
      if (title.length > 0) {
        try {
          renamed = await renameSession({ client, sessionId: created.sessionId, title })
        } catch (error) {
          // The session exists either way: name it so a script can still use it.
          process.stderr.write(
            `note: session ${created.sessionId} was created but could not be titled (${error?.code ?? 'cli/error'})\n`,
          )
          throw error
        }
      }
      const value = {
        ok: true,
        sessionId: created.sessionId,
        ...(created.agentPreset === undefined ? {} : { agentPreset: created.agentPreset }),
        cwd,
        ...(renamed === undefined ? {} : { title: renamed.title, seq: renamed.seq }),
      }
      process.stdout.write(json ? `${JSON.stringify(value)}\n` : `${created.sessionId}\n`)
      return 0
    }
    throw new UsageError(`unknown subcommand ${JSON.stringify(sub ?? '')}; expected \`sessions list\` or \`sessions create --cwd <path>\``)
  }

  if (command === 'history') {
    const sessionId = positional[1]
    if (sessionId === undefined) throw new UsageError('history needs a <sessionId>')
    const before = numberFlag(flags, 'before', { min: 0 })
    const limit = numberFlag(flags, 'limit', { min: 1 })
    const client = clientFor(flags)
    const { value, rows } = await history({ client, sessionId, before, limit })
    if (json) {
      process.stdout.write(`${JSON.stringify(value)}\n`)
      return 0
    }
    const header = `session ${sessionId} cursor=${value.cursor ?? '?'} hasMore=${value.hasMore} records=${value.records.length}`
    if (rows.length === 0) {
      process.stdout.write(`${header}\n(no message events in this page)\n`)
      return 0
    }
    const lines = table(
      ['SEQ', 'ROLE', 'TEXT'],
      rows.map((row) => [String(row.seq), row.role, clip(row.text, 110)]),
    )
    process.stdout.write(`${header}\n${lines.join('\n')}\n`)
    return 0
  }

  if (command === 'prompt') {
    const sessionId = positional[1]
    if (sessionId === undefined) throw new UsageError('prompt needs a <sessionId>')
    const text = asText(flags.text)
    if (text.trim().length === 0) throw new UsageError('prompt needs --text "<message>"')
    const mode = asText(flags.mode) === '' ? 'queue' : asText(flags.mode)
    const timeZone = typeof flags.timezone === 'string' ? flags.timezone : Intl.DateTimeFormat().resolvedOptions().timeZone
    const client = clientFor(flags)
    const { value, requestId } = await sendPrompt({ client, sessionId, text, mode, timeZone })
    if (json) {
      process.stdout.write(`${JSON.stringify({ ...value, requestId, sessionId, mode })}\n`)
      return 0
    }
    process.stdout.write(`accepted requestId=${requestId} session=${sessionId} mode=${mode}\n`)
    return 0
  }

  if (command === 'state' || command === 'session.state' || command === 'session.observeState') {
    const watch = command === 'session.observeState' || positional[1] === 'watch'
    if (watch) {
      const sessionId = command === 'session.observeState' ? positional[1] : positional[2]
      if (sessionId === undefined) throw new UsageError('state watch needs a <sessionId>')
      const maxFrames = numberFlag(flags, 'max-frames', { min: 1 }) ?? 0
      const client = clientFor(flags)
      return await runStreamCommand({
        flags,
        json,
        label: 'state watch',
        annotate: (frame) => `${sessionId} ${frameLine(frame)}`,
        run: ({ signal, onFrame }) => observeState({
          client,
          sessionId,
          idleTimeoutMs: idleTimeoutMs(flags),
          maxFrames,
          signal,
          onFrame,
        }),
      })
    }
    const sessionId = positional[1]
    if (sessionId === undefined) throw new UsageError('state needs a <sessionId>')
    const client = clientFor(flags)
    const { value } = await sessionState({ client, sessionId })
    if (json) {
      process.stdout.write(`${JSON.stringify(value)}\n`)
      return 0
    }
    const lines = [`session ${sessionId} ${stateLine(value)}`]
    if (Array.isArray(value.queue) && value.queue.length > 0) {
      lines.push(table(
        ['Q#', 'KIND', 'ITEM'],
        value.queue.map((item, index) => [
          String(index),
          String(item?.kind ?? item?.type ?? 'queued'),
          clip(JSON.stringify(item?.content ?? item?.text ?? item), 100),
        ]),
      ).join('\n'))
    }
    process.stdout.write(`${lines.join('\n')}\n`)
    return 0
  }

  if (command === 'cancel' || command === 'session.cancel') {
    const sessionId = positional[1]
    if (sessionId === undefined) throw new UsageError('cancel needs a <sessionId>')
    const client = clientFor(flags)
    const { value } = await cancelSession({ client, sessionId })
    process.stdout.write(json
      ? `${JSON.stringify({ ...value, sessionId })}\n`
      : `cancelled session ${sessionId} (accepted)\n`)
    return 0
  }

  if (command === 'wait' || command === 'session.wait') {
    const sessionId = positional[1]
    if (sessionId === undefined) throw new UsageError('wait needs a <sessionId>')
    const seconds = numberFlag(flags, 'timeout', { min: 1 })
    const afterSeq = numberFlag(flags, 'after', { min: 0 })
    const maxMessages = numberFlag(flags, 'max-messages', { min: 1 })
    const client = clientFor(flags)
    const { value, rows } = await waitSession({
      client,
      sessionId,
      timeoutMs: seconds === undefined ? undefined : seconds * 1000,
      afterSeq,
      maxMessages,
    })
    if (json) {
      process.stdout.write(`${JSON.stringify(value)}\n`)
    } else {
      const lines = [`session ${sessionId} reason=${value.reason} ${stateLine(value.state)}`]
      if (rows.length > 0) {
        lines.push(table(
          ['SEQ', 'ROLE', 'TEXT'],
          rows.map((row) => [String(row.seq), row.role, clip(row.text, 110)]),
        ).join('\n'))
      }
      if (value.output.truncated === true) lines.push('(output truncated by the Host)')
      process.stdout.write(`${lines.join('\n')}\n`)
    }
    // A bounded wait that elapsed is the contract's `session/wait-timeout`:
    // still a normal result, but the shell should be able to branch on it.
    return value.reason === 'timeout' ? EXIT.TIMEOUT : 0
  }

  if (command === 'models' || command === 'session.models') {
    const client = clientFor(flags)
    const { value } = await modelCatalog({ client })
    if (json) {
      process.stdout.write(`${JSON.stringify(value)}\n`)
      return 0
    }
    const rows = modelRows(value)
    const providers = Array.isArray(value.routableProviders) ? value.routableProviders.join(',') : '-'
    const lines = [`default ${modelSelection(value.default)}  providers=${providers}`]
    if (rows.length > 0) {
      lines.push(table(
        ['PROVIDER', 'MODEL', 'NAME', 'EFFORTS', 'DEFAULT'],
        rows.map((row) => [row.provider, row.model, clip(row.name, 28), row.efforts === '' ? '-' : row.efforts, row.defaultEffort]),
      ).join('\n'))
    }
    if (Array.isArray(value.failures) && value.failures.length > 0) {
      lines.push(`failures: ${clip(JSON.stringify(value.failures), 160)}`)
    }
    process.stdout.write(`${lines.join('\n')}\n`)
    return 0
  }

  if (command === 'host' || command === 'host.info') {
    if (command === 'host' && positional[1] !== 'info') {
      throw new UsageError(`unknown subcommand ${JSON.stringify(positional[1] ?? '')}; expected \`host info\``)
    }
    const client = clientFor(flags)
    const { value } = await hostInfo({ client })
    if (json) {
      process.stdout.write(`${JSON.stringify({ ok: true, baseUrl: client.baseUrl, ...value })}\n`)
      return 0
    }
    const home = value.host?.home ?? '-'
    process.stdout.write(`host ${client.baseUrl}\nhome ${home}\nclientId ${value.clientId}\n`)
    return 0
  }

  if (command === 'follow') {
    const sessionIds = collectSessions(positional, flags)
    if (sessionIds.length === 0) throw new UsageError('follow needs a <sessionId> (or --sessions a,b,c)')
    const limit = numberFlag(flags, 'limit', { min: 1 })
    const maxFrames = numberFlag(flags, 'max-frames', { min: 1 }) ?? 0
    const afterSeq = numberFlag(flags, 'after', { min: 0 })
    const maxRetries = numberFlag(flags, 'max-retries', { min: 0 }) ?? FOLLOW_MAX_RETRIES
    const activate = booleanFlag(flags, 'activate', true)
    const assistantStream = booleanFlag(flags, 'assistant-stream', false)
    const reconnect = booleanFlag(flags, 'reconnect', true)
    const client = clientFor(flags)
    if (sessionIds.length > 1) {
      // One socket, N logical streams: tag every frame so the two Sessions can
      // never be confused, and report the streamId each attach used.
      return await runStreamCommand({
        flags,
        json,
        label: 'follow',
        note: `multiplexing ${sessionIds.length} sessions over one mux socket`,
        annotate: (frame) => `[${frame.sessionId}] ${frameLine(frame)}`,
        run: ({ signal, onFrame, onRetry, onWarning }) => followMany({
          client,
          sessionIds,
          limit,
          activate,
          assistantStream,
          idleTimeoutMs: idleTimeoutMs(flags),
          maxFrames,
          afterSeq,
          reconnect,
          maxRetries,
          signal,
          onFrame,
          onRetry,
          onWarning,
          onStream: ({ sessionId, streamId }) => process.stderr.write(
            `(attach ${sessionId} -> ${streamId})\n`,
          ),
        }),
      })
    }
    const [sessionId] = sessionIds
    return await runStreamCommand({
      flags,
      json,
      label: 'follow',
      run: ({ signal, onFrame, onRetry, onWarning }) => follow({
        client,
        sessionId,
        limit,
        activate,
        assistantStream,
        idleTimeoutMs: idleTimeoutMs(flags),
        maxFrames,
        afterSeq,
        reconnect,
        maxRetries,
        signal,
        onFrame,
        onRetry,
        onWarning,
      }),
    })
  }

  if (command === 'events' || command === 'events.watch' || command === 'events.observe' || command === 'events.feed'
    || command === 'session.observeEvent' || command === '$events') {
    const aliasCommand = command === 'events.observe' || command === 'session.observeEvent'
    const sub = aliasCommand
      ? 'observe'
      : command === 'events.watch'
        ? 'watch'
        : command === 'events.feed' || command === '$events'
          ? 'feed'
          : positional[1]

    if (sub === 'observe') {
      const sessionId = aliasCommand ? positional[1] : positional[2]
      if (sessionId === undefined) throw new UsageError('events observe needs a <sessionId>')
      const maxFrames = numberFlag(flags, 'max-frames', { min: 1 }) ?? 0
      const client = clientFor(flags)
      return await runStreamCommand({
        flags,
        json,
        label: 'events observe',
        annotate: (frame) => `${sessionId} ${frameLine(frame)}`,
        run: ({ signal, onFrame }) => observeEvent({
          client,
          sessionId,
          idleTimeoutMs: idleTimeoutMs(flags),
          maxFrames,
          signal,
          onFrame,
        }),
      })
    }

    if (sub === 'feed') {
      const answer = asText(flags.answer) === '' ? 'none' : asText(flags.answer)
      if (!EVENT_ANSWER_MODES.includes(answer)) {
        throw new UsageError(`--answer must be one of ${EVENT_ANSWER_MODES.join('|')}, got ${JSON.stringify(answer)}`)
      }
      const value = answer === 'result' ? readValueFlag(flags) : undefined
      const message = asText(flags.message)
      const code = asText(flags.code)
      const maxFrames = numberFlag(flags, 'max-frames', { min: 1 }) ?? 0
      const client = clientFor(flags)
      return await runStreamCommand({
        flags,
        json,
        label: 'events feed',
        note: answer === 'none'
          ? '$events read-only (no waterfall answers)'
          : `answering every waterfall with outcome ${answer} via $events/result`,
        run: ({ signal, onFrame }) => eventFeed({
          client,
          answer,
          value,
          code: code.length === 0 ? undefined : code,
          message: message.length === 0 ? undefined : message,
          idleTimeoutMs: idleTimeoutMs(flags),
          maxFrames,
          signal,
          onFrame,
          onAnswer: (record) => process.stderr.write(
            `(answered ${record.event} eventId=${record.eventId} outcome=${JSON.stringify(record.outcome)})\n`,
          ),
        }),
      })
    }

    if (sub !== 'watch') {
      throw new UsageError(
        `unknown subcommand ${JSON.stringify(sub ?? '')}; expected \`events watch\`, \`events observe <sessionId>\` or \`events feed\``,
      )
    }
    const maxFrames = numberFlag(flags, 'max-frames', { min: 1 }) ?? 0
    const client = clientFor(flags)
    return await runStreamCommand({
      flags,
      json,
      label: 'events watch',
      run: ({ signal, onFrame }) => controlWatch({
        client,
        idleTimeoutMs: idleTimeoutMs(flags),
        maxFrames,
        signal,
        onFrame,
      }),
    })
  }

  if (command === 'projections' || command === 'session.observeProjections') {
    const aliasCommand = command === 'session.observeProjections'
    if (!aliasCommand && positional[1] !== 'watch') {
      throw new UsageError(`unknown subcommand ${JSON.stringify(positional[1] ?? '')}; expected \`projections watch <sessionId>\``)
    }
    const sessionId = aliasCommand ? positional[1] : positional[2]
    if (sessionId === undefined) throw new UsageError('projections watch needs a <sessionId>')
    const maxFrames = numberFlag(flags, 'max-frames', { min: 1 }) ?? 0
    const client = clientFor(flags)
    return await runStreamCommand({
      flags,
      json,
      label: 'projections watch',
      annotate: (frame) => `${sessionId} ${frameLine(frame)}`,
      run: ({ signal, onFrame }) => observeProjections({
        client,
        sessionId,
        idleTimeoutMs: idleTimeoutMs(flags),
        maxFrames,
        signal,
        onFrame,
      }),
    })
  }

  if (command === 'workspaces' || command === 'workspace' || command === 'workspace.list' || command === 'workspaces.watch') {
    const sub = command === 'workspaces' || command === 'workspace' ? positional[1] : undefined
    if (sub !== undefined && sub !== 'watch' && sub !== 'list') {
      throw new UsageError(`unknown subcommand ${JSON.stringify(sub)}; expected \`workspaces\`, \`workspaces list\` or \`workspaces watch\``)
    }
    const client = clientFor(flags)
    if (command === 'workspaces.watch' || sub === 'watch') {
      const maxFrames = numberFlag(flags, 'max-frames', { min: 1 }) ?? 0
      return await runStreamCommand({
        flags,
        json,
        label: 'workspaces watch',
        run: ({ signal, onFrame }) => workspaceWatch({
          client,
          idleTimeoutMs: idleTimeoutMs(flags),
          maxFrames,
          signal,
          onFrame,
        }),
      })
    }
    const { value, rows } = await listWorkspaces({ client })
    if (json) {
      process.stdout.write(`${JSON.stringify(value)}\n`)
      return 0
    }
    const header = `workspaces ${rows.length} archived=${value.archivedSessionIds.length} pinned=${value.pinnedSessionIds.length}`
    if (rows.length === 0) {
      process.stdout.write(`${header}\n(no workspaces)\n`)
      return 0
    }
    const lines = table(
      ['ID', 'TITLE', 'SESSIONS', 'PATH', 'UPDATED'],
      rows.map((row) => [row.workspaceId, clip(row.title, 40), String(row.sessions), clip(row.path, 60), row.updatedAt === '' ? '-' : row.updatedAt]),
    )
    process.stdout.write(`${header}\n${lines.join('\n')}\n`)
    return 0
  }

  if (command === 'raw') {
    if (booleanFlag(flags, 'list', false)) {
      const namespace = asText(flags.ns ?? flags.namespace)
      const rows = namespace.length === 0
        ? HOST_ENDPOINTS
        : HOST_ENDPOINTS.filter((row) => row.endpoint.split('/')[0] === namespace)
      if (json) {
        process.stdout.write(`${JSON.stringify({ count: rows.length, total: HOST_ENDPOINT_COUNT, endpoints: rows })}\n`)
        return 0
      }
      if (rows.length === 0) {
        process.stdout.write(`no endpoints in namespace ${JSON.stringify(namespace)}\n`)
        return 0
      }
      const lines = table(
        ['ENDPOINT', 'PARAMS'],
        rows.map((row) => [row.endpoint, row.params.length === 0 ? '-' : row.params]),
      )
      process.stdout.write(`${lines.join('\n')}\n`)
      return 0
    }
    const endpoint = positional[1]
    if (endpoint === undefined) {
      throw new UsageError('raw needs an endpoint of the form <namespace>/<method>, or --list')
    }
    const args = readArgsFlag(flags)
    const client = clientFor(flags)
    if (booleanFlag(flags, 'watch', false)) {
      const maxFrames = numberFlag(flags, 'max-frames', { min: 1 }) ?? 0
      return await runStreamCommand({
        flags,
        json,
        label: `raw ${endpoint}`,
        run: ({ signal, onFrame }) => rawWatch({
          client,
          endpoint,
          args,
          idleTimeoutMs: idleTimeoutMs(flags),
          maxFrames,
          signal,
          onFrame,
        }),
      })
    }
    const timeoutSeconds = numberFlag(flags, 'timeout', { min: 1 })
    const { value } = await rawCall({
      client,
      endpoint,
      args,
      timeoutMs: timeoutSeconds === undefined ? undefined : timeoutSeconds * 1000,
    })
    if (json) {
      process.stdout.write(`${JSON.stringify(value === undefined ? null : value)}\n`)
      return 0
    }
    process.stdout.write(`${endpoint} ok\n${prettyValue(value)}\n`)
    return 0
  }

  if (command === 'access' || command === 'access.watch' || command === 'remoteAccess.follow') {
    if (command === 'access' && positional[1] !== 'watch') {
      throw new UsageError(`unknown subcommand ${JSON.stringify(positional[1] ?? '')}; expected \`access watch\``)
    }
    const maxFrames = numberFlag(flags, 'max-frames', { min: 1 }) ?? 0
    const client = clientFor(flags)
    return await runStreamCommand({
      flags,
      json,
      label: 'access watch',
      run: ({ signal, onFrame }) => remoteAccessWatch({
        client,
        idleTimeoutMs: idleTimeoutMs(flags),
        maxFrames,
        signal,
        onFrame,
      }),
    })
  }

  // Internal helper verbs for tests and scripted setup; intentionally undocumented.
  if (command === 'session.create') {
    const client = clientFor(flags)
    const value = await createSession({
      client,
      cwd: typeof flags.cwd === 'string' ? flags.cwd : undefined,
      sessionId: typeof flags['session-id'] === 'string' ? flags['session-id'] : undefined,
      agentPreset: typeof flags.preset === 'string' ? flags.preset : undefined,
    })
    process.stdout.write(json ? `${JSON.stringify(value)}\n` : `${value.sessionId}\n`)
    return 0
  }
  if (command === 'session.rename') {
    const sessionId = positional[1]
    if (sessionId === undefined) throw new UsageError('session.rename needs a <sessionId>')
    const title = asText(flags.title)
    if (title.length === 0) throw new UsageError('session.rename needs --title')
    const client = clientFor(flags)
    const value = await renameSession({ client, sessionId, title })
    process.stdout.write(json ? `${JSON.stringify(value)}\n` : `${value.title}\n`)
    return 0
  }

  throw new UsageError(`unknown command ${JSON.stringify(command)}`)
}

try {
  process.exitCode = await main(process.argv.slice(2))
} catch (error) {
  if (error instanceof DshPortsError) {
    if (process.argv.includes('--json') || process.argv.includes('--jsonl')) {
      process.stderr.write(`${JSON.stringify({ ok: false, error: error.toJSON() })}\n`)
    } else {
      process.stderr.write(`error: ${error.code}: ${error.message}\n`)
    }
    process.exitCode = error.exitCode
  } else {
    process.stderr.write(`error: cli/error: ${error?.stack ?? String(error)}\n`)
    process.exitCode = 1
  }
}
