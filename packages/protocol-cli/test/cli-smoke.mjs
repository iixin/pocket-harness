#!/usr/bin/env node
/**
 * Repeatable end-to-end smoke test for `dsh-cli`.
 *
 * It talks to a live local Host (default http://127.0.0.1:14856), creates NEW
 * sessions titled `dsh-cli smoke ...`, sends one prompt into one of them, then
 * exercises every command in both output modes. It never touches or deletes an
 * existing session.
 *
 * Two behaviours cannot be produced by a live Host on demand and are covered
 * against an in-process fake Host (`test/mock-mux-host.mjs`) instead:
 *   - a mux socket that dies mid-stream, to prove `follow` reconnects, resumes
 *     from its cursor and never duplicates or drops a seq;
 *   - the `session/wait` backfill page used by that resume.
 * SIGINT-on-a-live-stream is proven with a real `SIGINT` event on the CLI
 * process (platform independent; see the wrapper this test writes).
 *
 * Credential sources, in order:
 *   1. $DSH_TOKEN                     -> `auth --token`
 *   2. local mobile-gateway token file -> `auth --gateway ...` (bridge mode)
 *   3. otherwise the test exits 2 with instructions.
 *
 * The jar lives in a throwaway DSH_PORTS_HOME so a real user credential is not
 * overwritten.
 *
 * Usage: node test/cli-smoke.mjs [--soak]
 *   --soak   also hold `events watch` open for DSH_SMOKE_SOAK_MS (default 60000)
 *            and assert it is still streaming; adds ~1 minute.
 * Env:   DSH_URL, DSH_TOKEN, DSH_GATEWAY_URL, DSH_GATEWAY_TOKEN_FILE,
 *        DSH_SMOKE_TIMEOUT_MS (default 90000), DSH_SMOKE_SOAK_MS (default 60000)
 */

import { spawn, spawnSync } from 'node:child_process'
import { createServer } from 'node:http'
import { existsSync, mkdtempSync, readFileSync, rmSync, statSync, writeFileSync } from 'node:fs'
import { homedir, tmpdir } from 'node:os'
import { dirname, join, resolve } from 'node:path'
import { fileURLToPath, pathToFileURL } from 'node:url'

import { DshClient } from '../src/client.mjs'
import { cookieHeader } from '../src/creds.mjs'
import { credsFile, loadCreds } from '../src/creds-store.mjs'
import { createSession, renameSession } from '../src/commands.mjs'
import { startMockEventsHost, startMockMuxHost } from './mock-mux-host.mjs'

const HERE = dirname(fileURLToPath(import.meta.url))
const CLI = resolve(HERE, '..', 'bin', 'dsh-cli.mjs')
const WORKSPACE = resolve(HERE, '..', '..')
const HOST = process.env.DSH_URL ?? 'http://127.0.0.1:14856'
const GATEWAY = process.env.DSH_GATEWAY_URL ?? 'http://127.0.0.1:17872'
const GATEWAY_TOKEN_FILE = process.env.DSH_GATEWAY_TOKEN_FILE
  ?? join(homedir(), '.dsh', 'profiles', 'desktop', 'plugins', 'mobile-gateway', 'data', 'token')
const TURN_TIMEOUT_MS = Number(process.env.DSH_SMOKE_TIMEOUT_MS ?? 90_000)
const SOAK = process.argv.includes('--soak')
const SOAK_MS = Number(process.env.DSH_SMOKE_SOAK_MS ?? 60_000)

const scratch = mkdtempSync(join(tmpdir(), 'dsh-cli-smoke-'))
const home = join(scratch, 'home')   // credential jar for the main flow
const badHome = join(scratch, 'bad') // credential jar for the negative auth case
process.env.DSH_PORTS_HOME = home
const env = {
  ...process.env,
  DSH_PORTS_HOME: home,
  DSH_URL: HOST,
  DSH_GATEWAY_URL: GATEWAY,
  DSH_GATEWAY_TOKEN_FILE: GATEWAY_TOKEN_FILE,
}

/** Block the test thread without spawning a child process. */
function sleepSync(milliseconds) {
  Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, milliseconds)
}

let passed = 0
const failures = []

/** @param {string} name */
function ok(name) {
  passed += 1
  console.log(`  PASS  ${name}`)
}

/** @param {string} name @param {string} detail */
function fail(name, detail) {
  failures.push({ name, detail })
  console.log(`  FAIL  ${name}\n        ${detail.replace(/\n/g, '\n        ')}`)
}

/**
 * @param {string[]} args
 * @param {{env?: NodeJS.ProcessEnv, timeout?: number}} [options]
 * @returns {{status: number, stdout: string, stderr: string}}
 */
function cli(args, options = {}) {
  const result = spawnSync(process.execPath, [CLI, ...args], {
    env: { ...env, ...(options.env ?? {}) },
    encoding: 'utf8',
    timeout: options.timeout ?? 60_000,
    maxBuffer: 32 * 1024 * 1024,
    windowsHide: true,
  })
  return {
    status: result.status ?? -1,
    stdout: result.stdout ?? '',
    stderr: result.stderr ?? '',
  }
}

/**
 * Async variant of {@link cli}. Needed whenever the CLI must reach a mock
 * server that lives in this test process: `spawnSync` would block the event
 * loop and the fake Host could never answer.
 *
 * @param {string[]} args
 * @param {{env?: NodeJS.ProcessEnv, timeout?: number, script?: string}} [options]
 * @returns {Promise<{status: number, stdout: string, stderr: string}>}
 */
function cliAsync(args, options = {}) {
  return new Promise((resolvePromise) => {
    const child = spawn(process.execPath, [options.script ?? CLI, ...args], {
      env: { ...env, ...(options.env ?? {}) },
      windowsHide: true,
    })
    let stdout = ''
    let stderr = ''
    child.stdout.setEncoding('utf8')
    child.stderr.setEncoding('utf8')
    child.stdout.on('data', (chunk) => { stdout += chunk })
    child.stderr.on('data', (chunk) => { stderr += chunk })
    const timer = setTimeout(() => child.kill('SIGKILL'), options.timeout ?? 60_000)
    child.on('error', (error) => {
      clearTimeout(timer)
      resolvePromise({ status: -1, stdout, stderr: `${stderr}${String(error)}` })
    })
    child.on('close', (code) => {
      clearTimeout(timer)
      resolvePromise({ status: code ?? -1, stdout, stderr })
    })
  })
}

/**
 * @param {string} label
 * @param {() => void} body
 */
function check(label, body) {
  try {
    body()
    ok(label)
  } catch (error) {
    fail(label, String(error?.message ?? error))
  }
}

/**
 * @param {unknown} condition
 * @param {string} message
 */
function assert(condition, message) {
  if (!condition) throw new Error(message)
}

/**
 * @param {string} text
 * @param {string} name
 */
function parseJsonLine(text, name) {
  try {
    return JSON.parse(text)
  } catch (cause) {
    throw new Error(`${name}: expected JSON on stdout, got ${JSON.stringify(text.slice(0, 300))}`)
  }
}

console.log(`dsh-cli smoke: Host=${HOST} workspace=${WORKSPACE}`)
console.log(`credential jar: ${home}`)

try {
  // ---------------------------------------------------------------- auth ----
  const authArgs = process.env.DSH_TOKEN
    ? ['auth', '--url', HOST, '--token', process.env.DSH_TOKEN, '--json']
    : existsSync(GATEWAY_TOKEN_FILE)
      ? ['auth', '--url', HOST, '--gateway', GATEWAY, '--gateway-token-file', GATEWAY_TOKEN_FILE, '--json']
      : null
  if (authArgs === null) {
    console.error(
      'cannot authenticate: set DSH_TOKEN, or provide the local gateway token file at\n' +
      `  ${GATEWAY_TOKEN_FILE}\n` +
      'and run the local gateway on ' + GATEWAY,
    )
    process.exitCode = 2
    throw new Error('no credential source')
  }

  const authRun = cli(authArgs)
  check('auth --json exits 0 and reports cookie names only', () => {
    assert(authRun.status === 0, `exit ${authRun.status}\nstdout: ${authRun.stdout}\nstderr: ${authRun.stderr}`)
    const body = parseJsonLine(authRun.stdout, 'auth --json')
    assert(body.ok === true, 'ok !== true')
    assert(Array.isArray(body.cookies) && body.cookies.length > 0, 'no cookies reported')
    assert(body.cookies.every((cookie) => typeof cookie.name === 'string' && cookie.name.startsWith('dsh-auth-')), 'cookie name is not dsh-auth-*')
    assert(body.cookies.every((cookie) => cookie.value === undefined), 'cookie value leaked into output')
    assert(existsSync(credsFile()), `creds file missing at ${credsFile()}`)
    const jar = JSON.parse(readFileSync(credsFile(), 'utf8'))
    assert(Array.isArray(jar.cookies) && jar.cookies.length > 0, 'jar has no cookies')
    assert(jar.cookies.every((cookie) => !authRun.stdout.includes(cookie.value)), 'cookie value leaked into stdout')
  })

  const authHuman = cli(authArgs.filter((arg) => arg !== '--json'))
  check('auth human output names the cookie and the jar', () => {
    assert(authHuman.status === 0, `exit ${authHuman.status}\nstderr: ${authHuman.stderr}`)
    assert(authHuman.stdout.includes('cookie dsh-auth-'), 'no cookie name in output')
    assert(authHuman.stdout.includes('creds '), 'no creds path in output')
  })

  // ------------------------------------------------------------- sessions ---
  const listRun = cli(['sessions', 'list', '--json'])
  let sessions = []
  check('sessions list --json returns {items:[...]}', () => {
    assert(listRun.status === 0, `exit ${listRun.status}\nstderr: ${listRun.stderr}`)
    const value = parseJsonLine(listRun.stdout, 'sessions list --json')
    assert(Array.isArray(value.items), 'items is not an array')
    sessions = value.items
  })

  const listHuman = cli(['sessions', 'list'])
  check('sessions list human output is a table', () => {
    assert(listHuman.status === 0, `exit ${listHuman.status}\nstderr: ${listHuman.stderr}`)
    assert(listHuman.stdout.includes('ID') && listHuman.stdout.includes('TITLE'), 'table header missing')
    assert(listHuman.stdout.includes('RUNNING') && listHuman.stdout.includes('UPDATED'), 'table header missing columns')
  })

  // ------------------------------------------ create a fresh test session ---
  const creds = loadCreds()
  assert(creds !== null, 'no credentials after auth')
  const client = new DshClient({ baseUrl: HOST, cookie: cookieHeader(creds) })
  const created = await createSession({ client, cwd: WORKSPACE })
  const sessionId = created.sessionId
  const title = `dsh-cli smoke ${new Date().toISOString()}`
  await renameSession({ client, sessionId, title })
  ok(`session/create + session/rename made a new session (${sessionId})`)

  check('the new session appears in sessions list', () => {
    const list = cli(['sessions', 'list', '--json'])
    assert(list.status === 0, `exit ${list.status}`)
    const value = parseJsonLine(list.stdout, 'sessions list --json')
    const row = value.items.find((item) => item.sessionId === sessionId)
    assert(row !== undefined, 'new session not listed')
    assert(row.projections?.values?.title === title, `title mismatch: ${JSON.stringify(row.projections?.values?.title)}`)
  })

  // -------------------------------------------------------------- history ---
  const historyRun = cli(['history', sessionId, '--limit', '5', '--json'])
  check('history --json returns {records,hasMore,cursor}', () => {
    assert(historyRun.status === 0, `exit ${historyRun.status}\nstderr: ${historyRun.stderr}`)
    const value = parseJsonLine(historyRun.stdout, 'history --json')
    assert(Array.isArray(value.records), 'records is not an array')
    assert(typeof value.hasMore === 'boolean', 'hasMore is not a boolean')
    assert(typeof value.cursor === 'number', 'cursor is not a number')
  })

  const historyHuman = cli(['history', sessionId, '--limit', '5'])
  check('history human output is a message table', () => {
    assert(historyHuman.status === 0, `exit ${historyHuman.status}\nstderr: ${historyHuman.stderr}`)
    assert(historyHuman.stdout.includes(`session ${sessionId}`), 'header missing')
  })

  // --------------------------------------------------------------- prompt ---
  const promptText = 'Reply with exactly: dsh-cli smoke ok. Do not use any tools.'
  const promptRun = cli(['prompt', sessionId, '--text', promptText, '--json'])
  check('prompt --json answers accepted', () => {
    assert(promptRun.status === 0, `exit ${promptRun.status}\nstderr: ${promptRun.stderr}`)
    const value = parseJsonLine(promptRun.stdout, 'prompt --json')
    assert(value.accepted === true, 'accepted !== true')
    assert(typeof value.requestId === 'string' && value.requestId.length > 0, 'missing requestId')
  })

  const promptHuman = cli(['prompt', sessionId, '--text', 'Second smoke prompt; answer with one word.'])
  check('prompt human output reports the receipt', () => {
    assert(promptHuman.status === 0, `exit ${promptHuman.status}\nstderr: ${promptHuman.stderr}`)
    assert(promptHuman.stdout.includes('accepted requestId='), 'no receipt line')
  })

  // Wait for the assistant answer to land in history.
  const deadline = Date.now() + TURN_TIMEOUT_MS
  let answered = false
  let lastHistory = ''
  while (Date.now() < deadline) {
    const poll = cli(['history', sessionId, '--limit', '40', '--json'])
    lastHistory = poll.stdout || poll.stderr
    if (poll.status === 0) {
      let value
      try {
        value = JSON.parse(poll.stdout)
      } catch {
        value = undefined
      }
      const records = Array.isArray(value?.records) ? value.records : []
      const assistant = records.filter((record) => record?.type === 'event' && record.event?.type === 'assistant/message')
      if (assistant.length > 0) {
        answered = true
        break
      }
    }
    sleepSync(1500)
  }
  check('the prompted turn produced an assistant/message in history', () => {
    assert(answered, `no assistant/message within ${TURN_TIMEOUT_MS}ms; last history:\n${lastHistory.slice(0, 1200)}`)
  })

  // --------------------------------------------------------------- follow ---
  const followJson = cli(['follow', sessionId, '--max-frames', '1', '--timeout', '10', '--json'])
  check('follow --json prints the opening snapshot frame', () => {
    assert(followJson.status === 0, `exit ${followJson.status}\nstderr: ${followJson.stderr}`)
    const lines = followJson.stdout.trim().split(/\r?\n/).filter((line) => line.length > 0)
    assert(lines.length >= 1, 'no frames printed')
    const first = parseJsonLine(lines[0], 'follow --json first frame')
    assert(first.type === 'snapshot', `first frame type is ${JSON.stringify(first.type)}`)
    assert(first.header?.id === sessionId, 'snapshot header id mismatch')
    assert(first.cursor === undefined || typeof first.cursor === 'number', 'snapshot cursor is not a number')
  })

  const followHuman = cli(['follow', sessionId, '--max-frames', '1', '--timeout', '10'])
  check('follow human output prints snapshot/seq+type lines', () => {
    assert(followHuman.status === 0, `exit ${followHuman.status}\nstderr: ${followHuman.stderr}`)
    assert(followHuman.stdout.includes('snapshot cursor='), 'no snapshot line')
  })

  // ------------------------------------------ §8 step 6: sessions create ---
  const createTitle = `dsh-cli smoke create ${new Date().toISOString()}`
  const createRun = cli(['sessions', 'create', '--cwd', WORKSPACE, '--title', createTitle, '--json'])
  let createdId = ''
  check('sessions create --json creates a titled session and prints its id', () => {
    assert(createRun.status === 0, `exit ${createRun.status}\nstderr: ${createRun.stderr}`)
    const body = parseJsonLine(createRun.stdout, 'sessions create --json')
    assert(body.ok === true, 'ok !== true')
    assert(typeof body.sessionId === 'string' && body.sessionId.length > 0, 'no sessionId')
    assert(body.title === createTitle, `title is ${JSON.stringify(body.title)}`)
    assert(body.cwd === WORKSPACE, `cwd is ${JSON.stringify(body.cwd)}`)
    assert(typeof body.agentPreset === 'string' && body.agentPreset.length > 0, 'no agentPreset echoed')
    createdId = body.sessionId
  })

  const createHumanTitle = `dsh-cli smoke human ${new Date().toISOString()}`
  const createHuman = cli(['sessions', 'create', '--cwd', WORKSPACE, '--title', createHumanTitle])
  check('sessions create human output is exactly one sessionId line', () => {
    assert(createHuman.status === 0, `exit ${createHuman.status}\nstderr: ${createHuman.stderr}`)
    const lines = createHuman.stdout.trim().split(/\r?\n/)
    assert(lines.length === 1, `expected one line, got ${lines.length}: ${JSON.stringify(createHuman.stdout)}`)
    assert(/^[A-Za-z0-9:_-]+$/.test(lines[0]), `not a session id: ${JSON.stringify(lines[0])}`)
    const list = cli(['sessions', 'list', '--json'])
    assert(list.status === 0, `sessions list exit ${list.status}`)
    const value = parseJsonLine(list.stdout, 'sessions list --json')
    const titles = value.items.map((item) => item?.projections?.values?.title)
    assert(titles.includes(createTitle), 'the --json create title is not listed')
    assert(titles.includes(createHumanTitle), 'the human create title is not listed')
  })

  // -------------------------------------- §8 step 10: session/state, cancel ---
  const stateRun = cli(['state', createdId, '--json'])
  check('state --json returns the SessionState shape', () => {
    assert(stateRun.status === 0, `exit ${stateRun.status}\nstderr: ${stateRun.stderr}`)
    const value = parseJsonLine(stateRun.stdout, 'state --json')
    assert(typeof value.cursor === 'number', 'cursor is not a number')
    assert(typeof value.active === 'boolean', 'active is not a boolean')
    assert(typeof value.running === 'boolean', 'running is not a boolean')
    assert(value.queue === null || Array.isArray(value.queue), 'queue is neither null nor an array')
    assert(Array.isArray(value.pendingInput), 'pendingInput is not an array')
  })

  const stateHuman = cli(['state', createdId])
  check('state human output prints cursor/active/running', () => {
    assert(stateHuman.status === 0, `exit ${stateHuman.status}\nstderr: ${stateHuman.stderr}`)
    assert(stateHuman.stdout.includes(`session ${createdId} cursor=`), 'no state line')
    assert(stateHuman.stdout.includes('running='), 'no running field')
  })

  const cancelRun = cli(['cancel', createdId, '--json'])
  check('cancel --json answers {accepted:true}', () => {
    assert(cancelRun.status === 0, `exit ${cancelRun.status}\nstderr: ${cancelRun.stderr}`)
    const value = parseJsonLine(cancelRun.stdout, 'cancel --json')
    assert(value.accepted === true, 'accepted !== true')
    assert(value.sessionId === createdId, 'sessionId missing from the answer')
  })

  // ------------------------------------------------- §8 step 10: session/wait ---
  const waitRun = cli(['wait', createdId, '--timeout', '10', '--json'])
  check('wait --json returns {reason,state,output}', () => {
    assert(waitRun.status === 0, `exit ${waitRun.status}\nstderr: ${waitRun.stderr}`)
    const value = parseJsonLine(waitRun.stdout, 'wait --json')
    assert(typeof value.reason === 'string', 'reason is not a string')
    assert(typeof value.state?.cursor === 'number', 'state.cursor missing')
    assert(Array.isArray(value.output?.records), 'output.records is not an array')
    assert(typeof value.output?.truncated === 'boolean', 'output.truncated is not a boolean')
  })

  const waitHuman = cli(['wait', createdId])
  check('wait human output prints the reason and the state', () => {
    assert(waitHuman.status === 0, `exit ${waitHuman.status}\nstderr: ${waitHuman.stderr}`)
    assert(waitHuman.stdout.includes('reason='), 'no reason in output')
    assert(waitHuman.stdout.includes('pendingInput='), 'no pendingInput in output')
  })

  // ----------------------------------------- §8 step 10: session/modelCatalog ---
  const modelsRun = cli(['models', '--json'])
  check('models --json returns the ModelCatalog groups', () => {
    assert(modelsRun.status === 0, `exit ${modelsRun.status}\nstderr: ${modelsRun.stderr}`)
    const value = parseJsonLine(modelsRun.stdout, 'models --json')
    assert(Array.isArray(value.groups) && value.groups.length > 0, 'groups is empty')
    assert(value.default?.provider !== undefined && value.default?.model !== undefined, 'default selection missing')
    assert(value.groups.every((group) => Array.isArray(group.models)), 'a group has no models array')
  })

  const modelsHuman = cli(['models'])
  check('models human output is a provider/model table', () => {
    assert(modelsHuman.status === 0, `exit ${modelsHuman.status}\nstderr: ${modelsHuman.stderr}`)
    assert(modelsHuman.stdout.includes('PROVIDER') && modelsHuman.stdout.includes('MODEL'), 'no table header')
    assert(/^default \S+\/\S+/m.test(modelsHuman.stdout), 'no default line')
  })

  // -------------------------------------------------- host facts ($events) ---
  const hostRun = cli(['host', 'info', '--json'])
  check('host info --json reports host.home from the $events ready frame', () => {
    assert(hostRun.status === 0, `exit ${hostRun.status}\nstderr: ${hostRun.stderr}`)
    const value = parseJsonLine(hostRun.stdout, 'host info --json')
    assert(value.ok === true, 'ok !== true')
    assert(value.baseUrl === HOST, `baseUrl ${value.baseUrl} != ${HOST}`)
    assert(typeof value.clientId === 'string' && value.clientId.length > 0, 'no clientId')
    assert(typeof value.host?.home === 'string' && value.host.home.length > 0, 'no host.home')
  })

  const hostHuman = cli(['host', 'info'])
  check('host info human output prints host/home/clientId', () => {
    assert(hostHuman.status === 0, `exit ${hostHuman.status}\nstderr: ${hostHuman.stderr}`)
    assert(hostHuman.stdout.includes(`host ${HOST}`), 'no host line')
    assert(/^home \S/m.test(hostHuman.stdout), 'no home line')
    assert(hostHuman.stdout.includes('clientId '), 'no clientId line')
  })

  // --------------------------------------------------- raw: universal fallback ---
  const rawList = cli(['raw', '--list'])
  check('raw --list prints the 224-endpoint inventory', () => {
    assert(rawList.status === 0, `exit ${rawList.status}\nstderr: ${rawList.stderr}`)
    const lines = rawList.stdout.trim().split(/\r?\n/)
    assert(lines[0].startsWith('ENDPOINT'), `no header: ${lines[0]}`)
    assert(lines.length === 225, `expected header + 224 endpoints, got ${lines.length} lines`)
    assert(rawList.stdout.includes('session/list'), 'session/list is not listed')
    assert(rawList.stdout.includes('$events') === false, 'the inventory must not invent a $events namespace')
  })

  const rawNamespace = cli(['raw', '--list', '--ns', 'workspace', '--json'])
  check('raw --list --ns filters by namespace', () => {
    assert(rawNamespace.status === 0, `exit ${rawNamespace.status}\nstderr: ${rawNamespace.stderr}`)
    const value = parseJsonLine(rawNamespace.stdout, 'raw --list --ns workspace --json')
    assert(value.count === 11, `expected 11 workspace endpoints, got ${value.count}`)
    assert(value.total === 224, `total is ${value.total}`)
    assert(value.endpoints.every((row) => row.endpoint.startsWith('workspace/')), 'a non-workspace endpoint leaked in')
    assert(value.endpoints.some((row) => row.endpoint === 'workspace/follow'), 'workspace/follow is missing')
  })

  const rawUnary = cli(['raw', 'session/list', '--args', '{"_request":{}}', '--json'])
  check('raw <ns>/<method> --args calls any unary endpoint', () => {
    assert(rawUnary.status === 0, `exit ${rawUnary.status}\nstderr: ${rawUnary.stderr}`)
    const value = parseJsonLine(rawUnary.stdout, 'raw session/list --json')
    assert(Array.isArray(value.items), 'items is not an array')
    assert(value.items.length > 0, 'the Host lists no sessions at all')
  })

  const rawStateArgs = cli(['raw', 'session/state', '--args', JSON.stringify({ request: { sessionId } }), '--json'])
  check('raw reaches an endpoint the CLI has no dedicated command shape for', () => {
    assert(rawStateArgs.status === 0, `exit ${rawStateArgs.status}\nstderr: ${rawStateArgs.stderr}`)
    const value = parseJsonLine(rawStateArgs.stdout, 'raw session/state --json')
    assert(typeof value.cursor === 'number', 'cursor is not a number')
    assert(typeof value.running === 'boolean', 'running is not a boolean')
    assert(value.sessionId === undefined, 'the raw value was rewrapped instead of passed through')
  })

  const rawHuman = cli(['raw', 'session/state', '--args', JSON.stringify({ request: { sessionId } })])
  check('raw human output is the endpoint name plus the raw JSON value', () => {
    assert(rawHuman.status === 0, `exit ${rawHuman.status}\nstderr: ${rawHuman.stderr}`)
    assert(rawHuman.stdout.startsWith('session/state ok\n'), `unexpected first line: ${rawHuman.stdout.split(/\r?\n/)[0]}`)
    assert(rawHuman.stdout.includes('"cursor"'), 'no pretty-printed value')
  })

  const rawArgsFile = join(scratch, 'state-args.json')
  writeFileSync(rawArgsFile, JSON.stringify({ request: { sessionId } }))
  const rawAtFile = cli(['raw', 'session/state', '--args', `@${rawArgsFile}`, '--json'])
  check('raw --args @<file> reads the payload from disk', () => {
    assert(rawAtFile.status === 0, `exit ${rawAtFile.status}\nstderr: ${rawAtFile.stderr}`)
    const value = parseJsonLine(rawAtFile.stdout, 'raw @file --json')
    assert(typeof value.cursor === 'number', 'cursor is not a number')
  })

  const rawWatchArgs = JSON.stringify({ request: { address: { kind: 'session', sessionId } } })
  const rawWatch = cli(['raw', 'session/follow', '--watch', '--args', rawWatchArgs, '--jsonl', '--max-frames', '1', '--idle-timeout', '20'])
  check('raw --watch opens any streaming endpoint on the mux', () => {
    assert(rawWatch.status === 0, `exit ${rawWatch.status}\nstderr: ${rawWatch.stderr}`)
    const frames = rawWatch.stdout.trim().split(/\r?\n/).filter(Boolean)
    assert(frames.length === 1, `expected 1 frame, got ${frames.length}`)
    const frame = parseJsonLine(frames[0], 'raw --watch frame')
    assert(frame.type === 'snapshot', `frame type is ${JSON.stringify(frame.type)}`)
    assert(frame.header?.id === sessionId, 'snapshot header id mismatch')
    assert(rawWatch.stderr.includes('raw session/follow: finished after 1 frame(s)'), `no stream note: ${rawWatch.stderr}`)
  })

  const rawUnknown = cli(['raw', 'no-such-namespace/nothing', '--json'])
  check('raw maps an unrouted endpoint to the not-found exit code', () => {
    assert(rawUnknown.status === 4, `exit ${rawUnknown.status}, stderr: ${rawUnknown.stderr}`)
    const error = parseJsonLine(rawUnknown.stderr, 'raw unknown endpoint error')
    assert(error.ok === false && error.error.code === 'gateway/not-found', 'unexpected error envelope')
  })

  const rawBadArgs = cli(['raw', 'session/list', '--args', '{"_request":', '--json'])
  check('raw rejects malformed --args as a usage error', () => {
    assert(rawBadArgs.status === 2, `exit ${rawBadArgs.status}, stderr: ${rawBadArgs.stderr}`)
    assert(rawBadArgs.stderr.includes('--args is not JSON'), 'no JSON diagnostic')
  })

  const rawBadEndpoint = cli(['raw', 'not-an-endpoint'])
  check('raw rejects an endpoint that cannot be an /api route', () => {
    assert(rawBadEndpoint.status === 2, `exit ${rawBadEndpoint.status}, stderr: ${rawBadEndpoint.stderr}`)
    assert(rawBadEndpoint.stderr.includes('<namespace>/<method>'), 'no endpoint-shape hint')
  })

  // -------------------------------------- §8 step 7: session/control (watch) ---
  const watchJsonl = cli(['events', 'watch', '--jsonl', '--max-frames', '1', '--idle-timeout', '15'])
  check('events watch --jsonl emits the baseline frame first', () => {
    assert(watchJsonl.status === 0, `exit ${watchJsonl.status}\nstderr: ${watchJsonl.stderr}`)
    const lines = watchJsonl.stdout.trim().split(/\r?\n/).filter((line) => line.length > 0)
    assert(lines.length === 1, `expected exactly one frame, got ${lines.length}`)
    const frame = parseJsonLine(lines[0], 'events watch --jsonl first frame')
    assert(frame.type === 'baseline', `first frame type is ${JSON.stringify(frame.type)}`)
    assert(frame.value !== null && typeof frame.value?.projections === 'object', 'baseline has no projections object')
  })

  const watchHuman = cli(['events', 'watch', '--max-frames', '1', '--idle-timeout', '15'])
  check('events watch human output prints a baseline line', () => {
    assert(watchHuman.status === 0, `exit ${watchHuman.status}\nstderr: ${watchHuman.stderr}`)
    assert(/^baseline sessions=\d+$/m.test(watchHuman.stdout), `no baseline line: ${watchHuman.stdout}`)
  })

  const watchIdle = cli(['events', 'watch', '--idle-timeout', '2', '--jsonl'])
  check('events watch --idle-timeout exits 7 when the stream goes quiet', () => {
    assert(watchIdle.status === 7, `exit ${watchIdle.status}, stderr: ${watchIdle.stderr}`)
    assert(watchIdle.stderr.includes('cli/timeout'), `stderr has no cli/timeout: ${watchIdle.stderr}`)
  })

  // ------------------------------------------ §8 step 11: remoteAccess/follow ---
  const accessRun = cli(['access', 'watch', '--jsonl', '--max-frames', '1', '--idle-timeout', '15'])
  check('access watch --jsonl emits the remoteAccess/follow baseline', () => {
    assert(accessRun.status === 0, `exit ${accessRun.status}\nstderr: ${accessRun.stderr}`)
    const lines = accessRun.stdout.trim().split(/\r?\n/).filter((line) => line.length > 0)
    assert(lines.length === 1, `expected one frame, got ${lines.length}`)
    const frame = parseJsonLine(lines[0], 'access watch --jsonl first frame')
    assert(frame.type === 'baseline', `first frame type is ${JSON.stringify(frame.type)}`)
    assert(typeof frame.owner === 'boolean', 'baseline has no boolean owner')
  })

  // ----------------------------------------- workspace read surface (workspace/*) ---
  const workspacesRun = cli(['workspaces', '--json'])
  check('workspaces reads the workspace/follow baseline as the workspace list', () => {
    assert(workspacesRun.status === 0, `exit ${workspacesRun.status}\nstderr: ${workspacesRun.stderr}`)
    const value = parseJsonLine(workspacesRun.stdout, 'workspaces --json')
    assert(Array.isArray(value.items), 'items is not an array')
    assert(value.items.length > 0, 'the Host has no workspaces')
    assert(value.items.every((item) => typeof item.workspaceId === 'string' && typeof item.path === 'string'), 'bad WorkspaceView')
    assert(value.items.every((item) => Array.isArray(item.sessionIds)), 'a workspace has no sessionIds array')
    assert(Array.isArray(value.archivedSessionIds), 'archivedSessionIds is not an array')
    assert(Array.isArray(value.pinnedSessionIds), 'pinnedSessionIds is not an array')
  })

  const workspacesHuman = cli(['workspaces'])
  check('workspaces human output is a workspace table', () => {
    assert(workspacesHuman.status === 0, `exit ${workspacesHuman.status}\nstderr: ${workspacesHuman.stderr}`)
    assert(/^workspaces \d+ archived=\d+ pinned=\d+$/m.test(workspacesHuman.stdout), `no header: ${workspacesHuman.stdout}`)
    assert(workspacesHuman.stdout.includes('SESSIONS') && workspacesHuman.stdout.includes('PATH'), 'no table headers')
  })

  const workspacesWatch = cli(['workspaces', 'watch', '--jsonl', '--max-frames', '1', '--idle-timeout', '15'])
  check('workspaces watch streams workspace/follow frames', () => {
    assert(workspacesWatch.status === 0, `exit ${workspacesWatch.status}\nstderr: ${workspacesWatch.stderr}`)
    const frames = workspacesWatch.stdout.trim().split(/\r?\n/).filter(Boolean)
    assert(frames.length === 1, `expected 1 frame, got ${frames.length}`)
    const frame = parseJsonLine(frames[0], 'workspaces watch frame')
    assert(frame.type === 'baseline', `frame type is ${JSON.stringify(frame.type)}`)
    assert(Array.isArray(frame.value?.items), 'baseline.value.items is not an array')
    assert(Array.isArray(frame.value?.archivedSessionIds), 'baseline has no archivedSessionIds')
  })

  // ------------------------------------- observes*: session/observe{State,Projections,Event} ---
  const stateWatch = cli(['state', 'watch', sessionId, '--jsonl', '--max-frames', '1', '--idle-timeout', '15'])
  check('state watch streams session/observeState full-state frames', () => {
    assert(stateWatch.status === 0, `exit ${stateWatch.status}\nstderr: ${stateWatch.stderr}`)
    const frames = stateWatch.stdout.trim().split(/\r?\n/).filter(Boolean)
    assert(frames.length === 1, `expected 1 frame, got ${frames.length}`)
    const frame = parseJsonLine(frames[0], 'state watch frame')
    // A raw SessionState carries no `type`; it is a complete replacement value.
    assert(frame.type === undefined, `unexpected discriminator ${JSON.stringify(frame.type)}`)
    assert(typeof frame.cursor === 'number', 'cursor is not a number')
    assert(typeof frame.active === 'boolean' && typeof frame.running === 'boolean', 'state flags missing')
    assert(Array.isArray(frame.pendingInput), 'pendingInput is not an array')
  })

  const stateWatchHuman = cli(['state', 'watch', sessionId, '--max-frames', '1', '--idle-timeout', '15'])
  check('state watch human output is one state line per session', () => {
    assert(stateWatchHuman.status === 0, `exit ${stateWatchHuman.status}\nstderr: ${stateWatchHuman.stderr}`)
    assert(stateWatchHuman.stdout.includes(`${sessionId} cursor=`), `no annotated state line: ${stateWatchHuman.stdout}`)
    assert(stateWatchHuman.stdout.includes('running='), 'no running field')
  })

  const projectionsWatch = cli(['projections', 'watch', sessionId, '--jsonl', '--max-frames', '1', '--idle-timeout', '15'])
  check('projections watch streams session/observeProjections from a ready frame', () => {
    assert(projectionsWatch.status === 0, `exit ${projectionsWatch.status}\nstderr: ${projectionsWatch.stderr}`)
    const frames = projectionsWatch.stdout.trim().split(/\r?\n/).filter(Boolean)
    assert(frames.length === 1, `expected 1 frame, got ${frames.length}`)
    const frame = parseJsonLine(frames[0], 'projections watch frame')
    assert(frame.type === 'ready', `frame type is ${JSON.stringify(frame.type)}`)
  })

  const eventsObserve = cli(['events', 'observe', sessionId, '--jsonl', '--max-frames', '1', '--idle-timeout', '15'])
  check('events observe streams session/observeEvent without a snapshot', () => {
    assert(eventsObserve.status === 0, `exit ${eventsObserve.status}\nstderr: ${eventsObserve.stderr}`)
    const frames = eventsObserve.stdout.trim().split(/\r?\n/).filter(Boolean)
    assert(frames.length === 1, `expected 1 frame, got ${frames.length}`)
    const frame = parseJsonLine(frames[0], 'events observe frame')
    assert(frame.type === 'ready', `frame type is ${JSON.stringify(frame.type)}, expected ready (no snapshot)`)
  })

  const observeAliases = cli(['session.observeState', sessionId, '--jsonl', '--max-frames', '1', '--idle-timeout', '15'])
  check('the session.observeState alias reaches the same stream', () => {
    assert(observeAliases.status === 0, `exit ${observeAliases.status}\nstderr: ${observeAliases.stderr}`)
    const frame = parseJsonLine(observeAliases.stdout.trim().split(/\r?\n/).filter(Boolean)[0], 'session.observeState frame')
    assert(typeof frame.cursor === 'number', 'cursor is not a number')
  })

  // ------------------------------------------------ $events consumer (events feed) ---
  const eventsFeed = cli(['events', 'feed', '--jsonl', '--max-frames', '1', '--idle-timeout', '15'])
  check('events feed emits the $events ready frame with clientId and host.home', () => {
    assert(eventsFeed.status === 0, `exit ${eventsFeed.status}\nstderr: ${eventsFeed.stderr}`)
    const frame = parseJsonLine(eventsFeed.stdout.trim().split(/\r?\n/).filter(Boolean)[0], 'events feed frame')
    assert(frame.type === 'ready', `frame type is ${JSON.stringify(frame.type)}`)
    assert(typeof frame.clientId === 'string' && frame.clientId.length > 0, 'no clientId')
    assert(typeof frame.host?.home === 'string' && frame.host.home.length > 0, 'no host.home')
    assert(eventsFeed.stderr.includes('$events read-only'), 'the read-only note is missing')
  })

  // ------------------------------------------- follow: activate + jsonl sink ---
  const followActivate = cli(['follow', sessionId, '--activate', '--max-frames', '1', '--idle-timeout', '15', '--json'])
  check('follow --activate (default) opens on a snapshot', () => {
    assert(followActivate.status === 0, `exit ${followActivate.status}\nstderr: ${followActivate.stderr}`)
    const frame = parseJsonLine(followActivate.stdout.trim().split(/\r?\n/)[0], 'follow --activate first frame')
    assert(frame.type === 'snapshot', `first frame type is ${JSON.stringify(frame.type)}`)
    assert(frame.header?.id === sessionId, 'snapshot header id mismatch')
  })

  const followNoActivate = cli(['follow', sessionId, '--no-activate', '--max-frames', '1', '--idle-timeout', '15'])
  check('follow --no-activate still streams and says so', () => {
    assert(followNoActivate.status === 0, `exit ${followNoActivate.status}\nstderr: ${followNoActivate.stderr}`)
    assert(followNoActivate.stdout.includes('snapshot cursor='), 'no snapshot line')
  })

  const jsonlFile = join(scratch, 'follow.jsonl')
  const followOut = cli(['follow', sessionId, '--jsonl', '--out', jsonlFile, '--max-frames', '1', '--idle-timeout', '15'])
  check('follow --jsonl --out appends one JSON line per frame to disk', () => {
    assert(followOut.status === 0, `exit ${followOut.status}\nstderr: ${followOut.stderr}`)
    assert(existsSync(jsonlFile), `no JSONL file at ${jsonlFile}`)
    const lines = readFileSync(jsonlFile, 'utf8').trim().split(/\r?\n/)
    assert(lines.length === 1, `expected one JSONL line, got ${lines.length}`)
    const frame = parseJsonLine(lines[0], 'follow --jsonl file line')
    assert(frame.type === 'snapshot', `file frame type is ${JSON.stringify(frame.type)}`)
    assert(followOut.stderr.includes('jsonl ->'), 'no JSONL note on stderr')
  })

  // --------------------------- one socket, several Sessions (mux multiplexing) ---
  // The second Session is an EXISTING one, followed read-only (`--no-activate`),
  // so the probe never writes to it. It must not be a previous smoke session,
  // otherwise the isolation marker below could appear in its own history.
  const foreign = sessions.find((item) => item.sessionId !== sessionId
    && !String(item?.projections?.values?.title ?? '').startsWith('dsh-cli smoke'))
  assert(foreign !== undefined, 'no pre-existing non-smoke session to follow read-only')
  const marker = 'dsh-cli smoke ok'

  const muxCli = cli([
    'follow', sessionId, foreign.sessionId, '--no-activate', '--limit', '100',
    '--max-frames', '2', '--idle-timeout', '20', '--jsonl',
  ])
  check('follow <a> <b> multiplexes two Sessions over one mux socket, tagged by streamId', () => {
    assert(muxCli.status === 0, `exit ${muxCli.status}\nstdout: ${muxCli.stdout}\nstderr: ${muxCli.stderr}`)
    const frames = muxCli.stdout.trim().split(/\r?\n/).filter(Boolean).map((line) => parseJsonLine(line, 'mux frame'))
    assert(frames.length === 2, `expected 2 frames (one snapshot per Session), got ${frames.length}`)
    const tagged = frames.map((frame) => frame.sessionId)
    assert(tagged.includes(sessionId) && tagged.includes(foreign.sessionId), `frames are tagged ${JSON.stringify(tagged)}`)
    const streamIds = frames.map((frame) => frame.streamId)
    assert(streamIds.every((id) => typeof id === 'string' && id.startsWith('stream-')), `bad streamIds ${JSON.stringify(streamIds)}`)
    assert(new Set(streamIds).size === 2, `streamIds are not distinct: ${JSON.stringify(streamIds)}`)
    for (const frame of frames) {
      assert(frame.type === 'snapshot', `unexpected frame type ${JSON.stringify(frame.type)}`)
      assert(frame.header?.id === frame.sessionId, `crosstalk: snapshot ${frame.header?.id} was tagged ${frame.sessionId}`)
    }
    assert(muxCli.stderr.includes('multiplexing 2 sessions over one mux socket'), 'no multiplex note')
    assert(muxCli.stderr.includes(`(attach ${sessionId} -> stream-`), 'no attach note for the first Session')
    assert(muxCli.stderr.includes(`(attach ${foreign.sessionId} -> stream-`), 'no attach note for the second Session')
  })

  check('the multiplexed frames do not cross-contaminate the two Sessions', () => {
    const frames = muxCli.stdout.trim().split(/\r?\n/).filter(Boolean).map((line) => parseJsonLine(line, 'mux frame'))
    const bySession = new Map(frames.map((frame) => [frame.sessionId, JSON.stringify(frame)]))
    assert(bySession.get(sessionId)?.includes(marker), 'the smoke Session snapshot lost its own marker prompt')
    assert(bySession.get(foreign.sessionId)?.includes(marker) === false, 'the foreign Session snapshot carries the other Session marker')
  })

  const muxSessions = cli([
    'follow', '--sessions', `${sessionId},${foreign.sessionId}`, '--no-activate', '--limit', '50',
    '--max-frames', '2', '--idle-timeout', '20',
  ])
  check('follow --sessions a,b prints annotated human lines for both Sessions', () => {
    assert(muxSessions.status === 0, `exit ${muxSessions.status}\nstderr: ${muxSessions.stderr}`)
    const lines = muxSessions.stdout.trim().split(/\r?\n/).filter(Boolean)
    assert(lines.length === 2, `expected 2 annotated lines, got ${lines.length}`)
    assert(lines.every((line) => /^\[session-[^\]]+\] snapshot cursor=\d+/.test(line)), `unexpected lines: ${JSON.stringify(lines)}`)
  })

  // Proof, at the transport seam, that the two logical streams really shared ONE
  // WebSocket: the wrapper counts every `new WebSocket` the CLI performs.
  const muxProbe = join(scratch, 'mux-probe.mjs')
  writeFileSync(muxProbe, [
    `import { writeFileSync } from 'node:fs'`,
    `const Real = globalThis.WebSocket`,
    `let sockets = 0`,
    `globalThis.WebSocket = class CountingSocket extends Real {`,
    `  constructor(url, init) { super(url, init); sockets += 1 }`,
    `}`,
    `const out = process.env.MUX_PROBE_OUT`,
    `process.argv = [process.execPath, ${JSON.stringify(CLI)}, ...JSON.parse(process.env.MUX_PROBE_ARGS)]`,
    `process.on('exit', () => { writeFileSync(out, JSON.stringify({ sockets })) })`,
    `await import(${JSON.stringify(pathToFileURL(CLI).href)})`,
    '',
  ].join('\n'))
  const socketCountFile = join(scratch, 'mux-sockets.json')
  const socketProbe = await cliAsync([], {
    script: muxProbe,
    env: {
      MUX_PROBE_OUT: socketCountFile,
      MUX_PROBE_ARGS: JSON.stringify([
        'follow', sessionId, foreign.sessionId, '--no-activate', '--limit', '20',
        '--max-frames', '2', '--idle-timeout', '20', '--jsonl',
      ]),
    },
    timeout: 60_000,
  })
  check('two multiplexed Session streams open exactly one WebSocket', () => {
    assert(socketProbe.status === 0, `exit ${socketProbe.status}\nstdout: ${socketProbe.stdout}\nstderr: ${socketProbe.stderr}`)
    assert(existsSync(socketCountFile), 'the socket counter did not run')
    const counted = JSON.parse(readFileSync(socketCountFile, 'utf8'))
    assert(counted.sockets === 1, `expected 1 WebSocket for 2 streams, got ${counted.sockets}`)
    const frames = socketProbe.stdout.trim().split(/\r?\n/).filter(Boolean).map((line) => parseJsonLine(line, 'socket-probe frame'))
    assert(frames.length === 2, `expected 2 frames through one socket, got ${frames.length}`)
    assert(new Set(frames.map((frame) => frame.streamId)).size === 2, 'the two streams did not use distinct streamIds')
  })

  // --------------------------------------- SIGINT: graceful stream shutdown ---
  // A real Ctrl+C cannot be delivered to a child process on Windows via
  // `child.kill` (it terminates instead), so the wrapper raises the same
  // `SIGINT` event Node would emit for a console interrupt. The handler under
  // test - cancel frame, socket close, exit 0 - is the production one.
  const sigintWrapper = join(scratch, 'sigint-wrapper.mjs')
  writeFileSync(sigintWrapper, [
    `const cli = ${JSON.stringify(CLI)}`,
    `process.argv = [process.execPath, cli, 'events', 'watch', '--jsonl', '--idle-timeout', '20']`,
    `setTimeout(() => { process.emit('SIGINT') }, 2500)`,
    `await import(${JSON.stringify(pathToFileURL(CLI).href)})`,
    '',
  ].join('\n'))
  const sigintRun = await cliAsync([], { script: sigintWrapper, timeout: 40_000 })
  check('SIGINT stops a live stream gracefully with exit 0', () => {
    assert(sigintRun.status === 0, `exit ${sigintRun.status}\nstdout: ${sigintRun.stdout}\nstderr: ${sigintRun.stderr}`)
    assert(sigintRun.stdout.includes('"type":"baseline"'), 'no baseline frame before the interrupt')
    assert(sigintRun.stderr.includes('stopped on SIGINT'), `no graceful-stop note: ${sigintRun.stderr}`)
  })

  // -------------------------------- follow reconnect: dropped mux socket ------
  // A fresh fake Host per case: the fake drops the first mux socket abruptly and
  // then serves the resumed stream, so `follow` must reconnect, backfill through
  // `session/wait` and emit seqs 1..6 exactly once.
  const mock = await startMockMuxHost({ sessionId: 'mock-session' })
  const mockEnv = {
    DSH_COOKIE: 'dsh-auth-mock=fixture',
    DSH_PORTS_HOME: join(scratch, 'mock-home'),
  }
  try {
    const resumed = await cliAsync(
      ['follow', 'mock-session', '--url', mock.url, '--jsonl', '--max-frames', '5', '--idle-timeout', '20'],
      { env: mockEnv, timeout: 40_000 },
    )
    check('follow reconnects a dropped mux socket and resumes without gaps or duplicates', () => {
      assert(resumed.status === 0, `exit ${resumed.status}\nstdout: ${resumed.stdout}\nstderr: ${resumed.stderr}`)
      const frames = resumed.stdout.trim().split(/\r?\n/).filter(Boolean).map((line) => parseJsonLine(line, 'mock follow frame'))
      const seqs = []
      let resumedSnapshots = 0
      for (const frame of frames) {
        if (frame.type === 'snapshot') {
          if (typeof frame.resumedFrom === 'number') resumedSnapshots += 1
          for (const record of frame.records ?? []) seqs.push(record.event.seq)
        } else if (frame.type === 'event') {
          seqs.push(frame.event.seq)
        }
      }
      assert(JSON.stringify(seqs) === JSON.stringify([1, 2, 3, 4, 5, 6]), `seqs are ${JSON.stringify(seqs)}`)
      assert(resumedSnapshots === 1, `expected one resumed snapshot, got ${resumedSnapshots}`)
      assert(resumed.stderr.includes('reconnect 1 in 1000ms'), `no backoff note: ${resumed.stderr}`)
      assert(resumed.stderr.includes('1 reconnect(s)'), 'the frame summary does not count the reconnect')
      assert(mock.state.connections === 2, `expected 2 mux connections, got ${mock.state.connections}`)
      assert(mock.state.waitCalls.length === 1, `expected 1 session/wait backfill, got ${mock.state.waitCalls.length}`)
      assert(mock.state.waitCalls[0]?.request?.afterSeq === 3, `backfill afterSeq is ${JSON.stringify(mock.state.waitCalls[0])}`)
      assert(mock.state.cancels >= 1, 'no cancel frame was sent when the CLI stopped')
      assert(mock.state.opens.every((open) => open.endpoint === 'session/follow'), 'wrong endpoint opened')
      assert(mock.state.opens.every((open) => open.args?.request?.activate === true), 'activate was not sent')
    })

    // Same fixture, reconnect disabled: the drop must surface as exit 8.
    const mock2 = await startMockMuxHost({ sessionId: 'mock-session' })
    try {
      const dropped = await cliAsync(
        ['follow', 'mock-session', '--url', mock2.url, '--jsonl', '--max-frames', '10', '--no-reconnect'],
        { env: mockEnv, timeout: 30_000 },
      )
      check('follow --no-reconnect surfaces a dropped socket as exit 8', () => {
        assert(dropped.status === 8, `exit ${dropped.status}\nstdout: ${dropped.stdout}\nstderr: ${dropped.stderr}`)
        assert(dropped.stderr.includes('"code":"cli/network"'), `unexpected error code: ${dropped.stderr}`)
        assert(dropped.stderr.includes('mux socket'), `unexpected stderr: ${dropped.stderr}`)
        assert(mock2.state.connections === 1, `expected 1 connection, got ${mock2.state.connections}`)
      })
    } finally {
      await mock2.close()
    }

    // Backoff schedule and the give-up path: every socket is dropped, so the
    // CLI must walk 1s -> 2s -> 4s and then fail with exit 8 after --max-retries.
    const mock3 = await startMockMuxHost({ sessionId: 'mock-session', alwaysDrop: true })
    try {
      const backoff = await cliAsync(
        ['follow', 'mock-session', '--url', mock3.url, '--jsonl', '--max-retries', '3'],
        { env: mockEnv, timeout: 40_000 },
      )
      check('follow backs off 1s→2s→4s and gives up after --max-retries', () => {
        assert(backoff.status === 8, `exit ${backoff.status}\nstdout: ${backoff.stdout}\nstderr: ${backoff.stderr}`)
        for (const needle of ['reconnect 1 in 1000ms', 'reconnect 2 in 2000ms', 'reconnect 3 in 4000ms']) {
          assert(backoff.stderr.includes(needle), `missing "${needle}" in stderr: ${backoff.stderr}`)
        }
        assert(mock3.state.connections === 4, `expected 4 connections (1 + 3 retries), got ${mock3.state.connections}`)
        assert(backoff.stderr.includes('mux socket'), 'the give-up error does not name the socket')
      })
    } finally {
      await mock3.close()
    }
  } finally {
    await mock.close()
  }

  // ------------------------------- $events uplink ($events/result) against a mock ---
  // A live Host forwards a waterfall only when an Agent happens to ask a question
  // or request approval (see test/probe-waterfall.mjs for the live probe), so the
  // wire mechanism is proven here deterministically: the fake Host plays a
  // scripted waterfall and strictly validates the answer payload the real gateway
  // would parse (api-gateway/src/index.ts:1251-1259).
  const eventsEnv = {
    DSH_COOKIE: 'dsh-auth-mock=fixture',
    DSH_PORTS_HOME: join(scratch, 'events-home'),
  }

  const approvalMock = await startMockEventsHost({ shape: 'approval' })
  try {
    const answered = await cliAsync(
      ['events', 'feed', '--url', approvalMock.url, '--answer', 'allow', '--jsonl', '--max-frames', '3', '--idle-timeout', '20'],
      { env: eventsEnv, timeout: 40_000 },
    )
    check('events feed --answer allow settles approval/request through $events/result', () => {
      assert(answered.status === 0, `exit ${answered.status}\nstdout: ${answered.stdout}\nstderr: ${answered.stderr}`)
      const frames = answered.stdout.trim().split(/\r?\n/).filter(Boolean).map((line) => parseJsonLine(line, 'feed frame'))
      assert(frames.length === 3, `expected ready+emit+waterfall, got ${frames.length}`)
      assert(frames[0].type === 'ready' && frames[0].clientId === 'mock-client-1', 'no ready frame')
      assert(frames[1].type === 'emit' && frames[1].event === 'mock/hello', 'no emit frame')
      assert(frames[2].type === 'waterfall' && frames[2].event === 'approval/request', 'no waterfall frame')
      assert(frames[2].eventId === 'evt-mock-a1', `eventId is ${JSON.stringify(frames[2].eventId)}`)
      assert(answered.stderr.includes('(answered approval/request eventId=evt-mock-a1'), `no answer note: ${answered.stderr}`)
      assert(answered.stderr.includes('{"kind":"result","value":"allowed-once"}'), 'the approval outcome is not allowed-once')

      assert(approvalMock.state.opens.length === 1, `expected 1 open frame, got ${approvalMock.state.opens.length}`)
      assert(approvalMock.state.opens[0].endpoint === '$events', `opened ${approvalMock.state.opens[0].endpoint}`)
      assert(JSON.stringify(approvalMock.state.opens[0].args) === '{}', `$events payload.args must be {}: ${JSON.stringify(approvalMock.state.opens[0].args)}`)
      assert(approvalMock.state.results.length === 1, `expected 1 $events/result call, got ${approvalMock.state.results.length}`)
      const payload = approvalMock.state.results[0]
      assert(JSON.stringify(Object.keys(payload)) === '["args"]', `payload has no lone args field: ${JSON.stringify(payload)}`)
      assert(payload.args.clientId === 'mock-client-1', `clientId is ${JSON.stringify(payload.args.clientId)}`)
      assert(payload.args.eventId === 'evt-mock-a1', `eventId is ${JSON.stringify(payload.args.eventId)}`)
      assert(payload.args.outcome.kind === 'result' && payload.args.outcome.value === 'allowed-once', 'wrong outcome')
      assert(approvalMock.state.verdicts[0]?.ok === true, `the fake gateway rejected the payload: ${approvalMock.state.verdicts[0]?.error}`)
      assert(approvalMock.state.cancels >= 1, 'the CLI never sent the mux cancel frame')
    })
  } finally {
    await approvalMock.close()
  }

  const questionMock = await startMockEventsHost({ shape: 'question' })
  try {
    const answerValue = '{"answers":[{"id":"q1","selected":["yes"]}]}'
    const answered = await cliAsync(
      ['events', 'feed', '--url', questionMock.url, '--answer', 'result', '--value', answerValue, '--jsonl', '--max-frames', '3', '--idle-timeout', '20'],
      { env: eventsEnv, timeout: 40_000 },
    )
    check('events feed --answer result --value settles a user question with a JSON value', () => {
      assert(answered.status === 0, `exit ${answered.status}\nstdout: ${answered.stdout}\nstderr: ${answered.stderr}`)
      const payload = questionMock.state.results[0]
      assert(payload !== undefined, 'no $events/result call')
      assert(payload.args.eventId === 'evt-mock-q1', `eventId is ${JSON.stringify(payload.args.eventId)}`)
      assert(payload.args.outcome.kind === 'result', 'outcome.kind is not result')
      assert(JSON.stringify(payload.args.outcome.value) === answerValue, `value is ${JSON.stringify(payload.args.outcome.value)}`)
      assert(questionMock.state.verdicts[0]?.ok === true, 'the fake gateway rejected the payload')
    })

    const nextOutcome = await cliAsync(
      ['events', 'feed', '--url', questionMock.url, '--answer', 'next', '--jsonl', '--max-frames', '3', '--idle-timeout', '20'],
      { env: eventsEnv, timeout: 40_000 },
    )
    check('events feed --answer next delegates with {kind:"next"}', () => {
      assert(nextOutcome.status === 0, `exit ${nextOutcome.status}\nstderr: ${nextOutcome.stderr}`)
      const payload = questionMock.state.results[1]
      assert(payload !== undefined, 'no second $events/result call')
      assert(JSON.stringify(payload.args.outcome) === '{"kind":"next"}', `outcome is ${JSON.stringify(payload.args.outcome)}`)
      assert(nextOutcome.stderr.includes('{"kind":"next"}'), 'no delegated-outcome note')
    })

    const rejected = await cliAsync(
      ['events', 'feed', '--url', questionMock.url, '--answer', 'reject', '--code', 'dsh-cli/probe', '--message', 'nope', '--jsonl', '--max-frames', '3', '--idle-timeout', '20'],
      { env: eventsEnv, timeout: 40_000 },
    )
    check('events feed --answer reject posts a {kind:"rejected",error} outcome', () => {
      assert(rejected.status === 0, `exit ${rejected.status}\nstderr: ${rejected.stderr}`)
      const payload = questionMock.state.results[2]
      assert(payload !== undefined, 'no third $events/result call')
      assert(payload.args.outcome.kind === 'rejected', 'outcome.kind is not rejected')
      assert(payload.args.outcome.error.code === 'dsh-cli/probe', `error.code is ${JSON.stringify(payload.args.outcome.error.code)}`)
      assert(payload.args.outcome.error.message === 'nope', `error.message is ${JSON.stringify(payload.args.outcome.error.message)}`)
      assert(questionMock.state.verdicts[2]?.ok === true, 'the fake gateway rejected the rejection envelope')
    })

    const readOnly = await cliAsync(
      ['events', 'feed', '--url', questionMock.url, '--jsonl', '--max-frames', '3', '--idle-timeout', '20'],
      { env: eventsEnv, timeout: 40_000 },
    )
    check('events feed without --answer stays read-only and posts no result', () => {
      assert(readOnly.status === 0, `exit ${readOnly.status}\nstderr: ${readOnly.stderr}`)
      assert(readOnly.stdout.includes('"type":"waterfall"'), 'the waterfall frame was not printed')
      assert(readOnly.stderr.includes('$events read-only'), 'no read-only note')
      assert(questionMock.state.results.length === 3, `a read-only run posted a result: ${questionMock.state.results.length}`)
    })
  } finally {
    await questionMock.close()
  }

  const rawResultMock = await startMockEventsHost({ shape: 'approval' })
  try {
    const resultArgs = JSON.stringify({
      clientId: 'mock-client-1',
      eventId: 'evt-mock-a1',
      outcome: { kind: 'result', value: 'allowed-once' },
    })
    const rawResult = await cliAsync(
      ['raw', '$events/result', '--url', rawResultMock.url, '--args', resultArgs, '--json'],
      { env: eventsEnv, timeout: 30_000 },
    )
    check('raw can answer a waterfall too ($events/result is an ordinary unary endpoint)', () => {
      assert(rawResult.status === 0, `exit ${rawResult.status}\nstdout: ${rawResult.stdout}\nstderr: ${rawResult.stderr}`)
      assert(rawResultMock.state.results.length === 1, 'the fake Host saw no result call')
      assert(rawResultMock.state.verdicts[0]?.ok === true, `payload rejected: ${rawResultMock.state.verdicts[0]?.error}`)
      assert(rawResult.stdout.trim() === 'null', `the empty value should print as null, got ${JSON.stringify(rawResult.stdout)}`)
    })
  } finally {
    await rawResultMock.close()
  }

  const badAnswer = cli(['events', 'feed', '--answer', 'maybe', '--max-frames', '1'])
  check('events feed rejects an unknown --answer mode as usage', () => {
    assert(badAnswer.status === 2, `exit ${badAnswer.status}, stderr: ${badAnswer.stderr}`)
    assert(badAnswer.stderr.includes('--answer must be one of'), 'no --answer hint')
  })

  // ------------------------------------------------- keepalive soak (opt-in) ---
  if (SOAK) {
    const soak = spawn(process.execPath, [CLI, 'events', 'watch', '--jsonl'], {
      env,
      windowsHide: true,
    })
    let soakOut = ''
    soak.stdout.setEncoding('utf8')
    soak.stdout.on('data', (chunk) => { soakOut += chunk })
    const started = Date.now()
    await new Promise((resolveSleep) => setTimeout(resolveSleep, SOAK_MS))
    const aliveAfter = Date.now() - started
    const stillRunning = soak.exitCode === null && soak.signalCode === null
    const closed = new Promise((resolveExit) => soak.on('close', resolveExit))
    soak.kill('SIGKILL')
    await closed
    check(`events watch stays connected for ${Math.round(aliveAfter / 1000)}s (session/control must not end)`, () => {
      assert(stillRunning, 'the stream ended before the soak window elapsed')
      assert(soakOut.includes('"type":"baseline"'), 'no baseline frame arrived')
      assert(aliveAfter >= SOAK_MS - 1000, `soak window was only ${aliveAfter}ms`)
    })
  }

  // ----------------------------------------------------- error/exit codes ---
  const badToken = cli(['auth', '--url', HOST, '--token', 'definitely-not-the-token'], { env: { DSH_PORTS_HOME: badHome } })
  check('a rejected launch token exits 3', () => {
    assert(badToken.status === 3, `exit ${badToken.status}, stderr: ${badToken.stderr}`)
    assert(badToken.stderr.includes('401'), `stderr does not mention 401: ${badToken.stderr}`)
  })

  const noCreds = cli(['sessions', 'list'], { env: { DSH_PORTS_HOME: join(scratch, 'empty') } })
  check('a missing credential exits 3', () => {
    assert(noCreds.status === 3, `exit ${noCreds.status}, stderr: ${noCreds.stderr}`)
    assert(noCreds.stderr.includes('auth'), `stderr has no auth hint: ${noCreds.stderr}`)
  })

  const unknown = cli(['definitely-not-a-command'])
  check('an unknown command exits 2', () => {
    assert(unknown.status === 2, `exit ${unknown.status}, stderr: ${unknown.stderr}`)
  })

  // -------------------------------- auth --token against a local fake Host ---
  const fakeHost = createServer((request, response) => {
    const url = new URL(request.url ?? '/', 'http://fake')
    const token = url.searchParams.get('token')
    if (request.method === 'GET' && url.pathname === '/' && token === 'good-token') {
      response.writeHead(303, {
        location: './',
        'cache-control': 'no-store',
        'set-cookie': 'dsh-auth-fake=v1.payload.sig; Max-Age=3600; Path=/; HttpOnly; SameSite=Strict',
      })
      response.end()
      return
    }
    response.writeHead(401, { 'content-type': 'text/plain' })
    response.end('dsh web authentication required\n')
  })
  await new Promise((resolve) => fakeHost.listen(0, '127.0.0.1', resolve))
  const fakeUrl = `http://127.0.0.1:${fakeHost.address().port}`
  try {
    const tokenHome = join(scratch, 'token-home')
    const tokenRun = await cliAsync(['auth', '--url', fakeUrl, '--token', 'good-token', '--json'], { env: { DSH_PORTS_HOME: tokenHome } })
    check('auth --token stores the 303 Set-Cookie', () => {
      assert(tokenRun.status === 0, `exit ${tokenRun.status}\nstderr: ${tokenRun.stderr}`)
      const body = parseJsonLine(tokenRun.stdout, 'auth --token --json')
      assert(body.via === 'token', `via is ${JSON.stringify(body.via)}`)
      assert(body.cookies.some((cookie) => cookie.name === 'dsh-auth-fake'), 'expected dsh-auth-fake cookie')
      const jar = JSON.parse(readFileSync(join(tokenHome, 'creds.json'), 'utf8'))
      assert(jar.baseUrl === fakeUrl, `jar baseUrl ${jar.baseUrl} != ${fakeUrl}`)
      assert(jar.cookies[0].name === 'dsh-auth-fake', 'jar cookie name mismatch')
    })

    const tokenBad = await cliAsync(['auth', '--url', fakeUrl, '--token', 'bad-token', '--json'], { env: { DSH_PORTS_HOME: join(scratch, 'token-bad') } })
    check('auth --token maps a 401 to exit 3', () => {
      assert(tokenBad.status === 3, `exit ${tokenBad.status}, stderr: ${tokenBad.stderr}`)
      const error = parseJsonLine(tokenBad.stderr, 'auth error --json')
      assert(error.ok === false && error.error.code === 'cli/auth', 'unexpected error envelope')
    })
  } finally {
    await new Promise((resolve) => fakeHost.close(resolve))
  }

  // --------------------------------------------------------------- report ---
  const credStat = statSync(credsFile())
  console.log(`\nsmoke: ${passed} passed, ${failures.length} failed`)
  console.log(`creds: ${credsFile()} (${credStat.size} bytes)`)
  console.log(`session: ${sessionId} "${title}"`)
  if (failures.length > 0) {
    for (const failure of failures) console.log(`  - ${failure.name}`)
    process.exitCode = 1
  }
} catch (error) {
  console.error(`smoke aborted: ${error?.stack ?? error}`)
  process.exitCode = 1
} finally {
  try {
    rmSync(scratch, { recursive: true, force: true })
  } catch {
    // best-effort
  }
}
