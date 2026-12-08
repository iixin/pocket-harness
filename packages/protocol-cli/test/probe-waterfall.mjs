#!/usr/bin/env node
/**
 * Manual live-Host probe for the `$events` waterfall uplink (`$events/result`).
 *
 * WHY THIS IS NOT PART OF `npm run smoke`: observing a forwarded waterfall
 * requires the Host to actually dispatch one, and on this build the only two
 * forwarded waterfalls are `approval/request` and `user-questions/request`
 * (`dsh-api-remotes/src/remote-events.ts:27-59`). `approval/request` is never
 * dispatched when the Session's approval policy is `never`, which is what the
 * desktop preset writes into every new Session (`approval/policy` = `never`).
 * That leaves `user-questions/request`, which needs an Agent (an LLM) to call
 * `ask_user_question` - a real turn, a real model call and real latency, so it
 * can never be a deterministic smoke assertion. A fake Host covers the wire
 * mechanism deterministically (`test/mock-mux-host.mjs`
 * `startMockEventsHost`); this script covers the *live* Host.
 *
 * What it does:
 *   1. spawns `dsh-cli events feed --answer reject ...` and waits for its
 *      `{type:'ready'}` frame, so the owner event stream is settled *before*
 *      the question can be asked;
 *   2. creates a fresh Session (`dsh-cli waterfall probe <timestamp>`) and
 *      prompts it to call `ask_user_question` once;
 *   3. prints every `$events` frame and the `(answered ...)` note, then reads
 *      the Session history tail to show what the Host settled.
 *
 * Verdict: exit 0 when a waterfall was observed and answered, exit 7 with
 * `未观测到 watercall` when it was not (the documented fallback).
 *
 * Credentials: the saved jar (`~/.dsh-ports/creds.json`) unless DSH_TOKEN is
 * set, in which case `auth --token` runs first. Env: DSH_URL, DSH_TOKEN,
 * DSH_PROBE_TIMEOUT_MS (default 180000).
 */

import { spawn } from 'node:child_process'
import { dirname, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

import { DshClient } from '../src/client.mjs'
import { cookieHeader } from '../src/creds.mjs'
import { loadCreds } from '../src/creds-store.mjs'
import { createSession, renameSession, sendPrompt } from '../src/commands.mjs'

const HERE = dirname(fileURLToPath(import.meta.url))
const CLI = resolve(HERE, '..', 'bin', 'dsh-cli.mjs')
const HOST = process.env.DSH_URL ?? 'http://127.0.0.1:14856'
const WORKSPACE = resolve(HERE, '..')
const TIMEOUT_MS = Number(process.env.DSH_PROBE_TIMEOUT_MS ?? 180_000)

/**
 * Await a delay.
 *
 * NOTE: this MUST be the async form. Blocking the thread with `Atomics.wait`
 * would stop the event loop, so the child's `stdout`/`stderr` pipe events
 * could never fire and every wait on them would time out. (The smoke test's
 * `sleepSync` is only for `spawnSync` children, where no pipe needs pumping.)
 * @param {number} milliseconds
 */
function sleep(milliseconds) {
  return new Promise((resolveSleep) => setTimeout(resolveSleep, milliseconds))
}

function runCli(args, { timeout = 60_000 } = {}) {
  return new Promise((resolvePromise) => {
    const child = spawn(process.execPath, [CLI, ...args], { env: process.env, windowsHide: true })
    let stdout = ''
    let stderr = ''
    child.stdout.setEncoding('utf8')
    child.stderr.setEncoding('utf8')
    child.stdout.on('data', (chunk) => { stdout += chunk })
    child.stderr.on('data', (chunk) => { stderr += chunk })
    const timer = setTimeout(() => child.kill('SIGKILL'), timeout)
    child.on('close', (code) => {
      clearTimeout(timer)
      resolvePromise({ status: code ?? -1, stdout, stderr })
    })
  })
}

console.log(`dsh-cli waterfall probe: Host=${HOST}`)

// 1. Credential: DSH_TOKEN wins (hermetic-ish), otherwise the saved jar.
if (typeof process.env.DSH_TOKEN === 'string' && process.env.DSH_TOKEN.length > 0) {
  const auth = await runCli(['auth', '--url', HOST, '--token', process.env.DSH_TOKEN, '--json'])
  if (auth.status !== 0) {
    console.error(`auth failed (${auth.status}): ${auth.stderr}`)
    process.exitCode = 3
    process.exit()
  }
}
const creds = loadCreds()
if (creds === null || cookieHeader(creds).length === 0) {
  console.error(`no credential jar; run \`node bin/dsh-cli.mjs auth --token <launchToken>\` first`)
  process.exitCode = 3
  process.exit()
}
const client = new DshClient({ baseUrl: HOST, cookie: cookieHeader(creds) })

// 2. Start the `$events` consumer with an answering policy.
const feed = spawn(process.execPath, [
  CLI, 'events', 'feed', '--url', HOST,
  '--answer', 'reject',
  '--code', 'dsh-cli/waterfall-probe',
  '--message', 'rejected by the dsh-cli waterfall probe (automated protocol check)',
  '--jsonl', '--max-frames', '40', '--idle-timeout', '170',
], { env: process.env, windowsHide: true })
let feedOut = ''
let feedErr = ''
feed.stdout.setEncoding('utf8')
feed.stderr.setEncoding('utf8')
feed.stdout.on('data', (chunk) => { feedOut += chunk })
feed.stderr.on('data', (chunk) => { feedErr += chunk })

const feedClosed = new Promise((resolveClose) => feed.on('close', resolveClose))

// Wait for the ready frame: the stream must exist before the question is asked.
const readyDeadline = Date.now() + 30_000
while (Date.now() < readyDeadline && !feedOut.includes('"type":"ready"')) await sleep(200)
if (!feedOut.includes('"type":"ready"')) {
  console.error(`the $events stream never became ready:\n${feedErr}`)
  feed.kill('SIGKILL')
  process.exitCode = 8
  process.exit()
}
console.log(`$events ready: ${feedOut.split(/\r?\n/).find((line) => line.includes('"type":"ready"'))}`)

// 3. Create a fresh Session and ask the Agent to call `ask_user_question`.
const created = await createSession({ client, cwd: WORKSPACE })
const sessionId = created.sessionId
const title = `dsh-cli waterfall probe ${new Date().toISOString()}`
await renameSession({ client, sessionId, title })
console.log(`session: ${sessionId} "${title}"`)

const prompt = [
  'Call the ask_user_question tool exactly once, then stop.',
  "Ask: header 'dsh-cli probe', question 'dsh-cli waterfall probe: pick one', options 'alpha' and 'beta'.",
  'This is an automated protocol probe; do not use any other tool.',
].join(' ')
const accepted = await sendPrompt({ client, sessionId, text: prompt })
console.log(`prompt accepted: requestId=${accepted.requestId}`)

// 4. Wait for the waterfall frame and its answer.
const deadline = Date.now() + TIMEOUT_MS
let observed = false
while (Date.now() < deadline) {
  if (feedOut.includes('"type":"waterfall"') && feedErr.includes('(answered ')) {
    observed = true
    break
  }
  if (feed.exitCode !== null) break
  await sleep(500)
}

if (feed.exitCode === null) feed.kill('SIGKILL')
await feedClosed

const frames = feedOut.split(/\r?\n/).filter((line) => line.length > 0)
const waterfalls = frames.filter((line) => line.includes('"type":"waterfall"'))
const answered = feedErr.split(/\r?\n/).filter((line) => line.startsWith('(answered '))

console.log(`\n--- $events frames (${frames.length}) ---`)
for (const line of frames) {
  try {
    const frame = JSON.parse(line)
    if (frame.type === 'waterfall') {
      console.log(JSON.stringify({
        type: frame.type,
        event: frame.event,
        eventId: frame.eventId,
        agentId: frame.agentId,
        requestKeys: Object.keys(frame.request ?? {}),
      }))
    } else {
      console.log(JSON.stringify(frame))
    }
  } catch {
    console.log(line)
  }
}
console.log(`\n--- answers (${answered.length}) ---`)
for (const line of answered) console.log(line)

// 5. Show what the Host settled for that Session (tool call + result).
await new Promise((resolveSleep) => setTimeout(resolveSleep, 3000))
const page = await client.request('session/events', { request: { address: { kind: 'session', sessionId }, maxMessages: 30 } })
const records = Array.isArray(page?.records) ? page.records : []
const toolEvents = records.filter((record) => /^(tool\/call|tool\/result|user\/questions|approval\/)/.test(String(record?.event?.type ?? '')))
console.log(`\n--- session history after the probe (${toolEvents.length} tool/approval record(s)) ---`)
for (const record of toolEvents) {
  console.log(`${record.event.seq} ${record.event.type} ${JSON.stringify(record.event.data).slice(0, 320)}`)
}

if (!observed) {
  console.log('\n未观测到 watercall: the Agent did not call ask_user_question within the window, ' +
    'so no forwarded waterfall reached $events. The `$events/result` path itself is covered ' +
    'deterministically against test/mock-mux-host.mjs.')
  process.exitCode = 7
} else {
  console.log(`\nOBSERVED ${waterfalls.length} waterfall frame(s) and ${answered.length} $events/result answer(s) on the live Host.`)
  process.exitCode = 0
}
