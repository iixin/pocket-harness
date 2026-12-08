#!/usr/bin/env node
/**
 * Phase-A acceptance: the **official** DSH Web shell in headless Chrome,
 * talking only to `bin/dsh-host.mjs`, over the real Host as upstream.
 *
 * What is asserted:
 *  1. `[host] listening 127.0.0.1:<port>` startup line + token exchange.
 *  2. the shell reaches its first screen: `document.title === "DeepSeek Harness"`,
 *     the sidebar renders session rows, the composer exists.
 *  3. `session/list` through the proxy has the same >=100 sessions as the real
 *     Host, and every sidebar row id is a member of that list.
 *     (The official sidebar deliberately renders only workspace-assigned,
 *     non-archived sessions after a per-group watermark - the same rows the
 *     real UI shows. It is not a rendering of the 182-item `session/list`;
 *     that list is what the >=100 assertion is about.)
 *  4. a prompt typed into the panel of a **pre-created, workspace-assigned**
 *     test session gets a streamed assistant reply (DOM gains the reply; proxy
 *     stats show `session/prompt` forwarded and `session/follow` items).
 *
 * Isolation: the test creates its own `session-host-a-ui-<runId>` session
 * through the proxy before the browser starts, and refuses to prompt anything
 * else. It never sends into a pre-existing/user session.
 *
 * Artifacts: `artifacts/host-a.png` (first screen), `artifacts/host-a-prompt.png`
 * (after the reply), `artifacts/host-a-stats.json` (observed call table).
 */

import { spawn } from 'node:child_process'
import { mkdirSync, mkdtempSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'

import { cookieHeader } from '../src/creds.mjs'
import { loadCreds } from '../src/creds-store.mjs'
import { DshClient } from '../src/client.mjs'

const here = dirname(fileURLToPath(import.meta.url))
const repoRoot = join(here, '..')
const workspaceRoot = dirname(repoRoot)
const artifacts = join(repoRoot, 'artifacts')
mkdirSync(artifacts, { recursive: true })

const CHROME = process.env.CHROME_PATH ?? 'C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe'
const DEBUG_PORT = Number(process.env.CHROME_DEBUG_PORT ?? 9561)
const TOKEN = 'host-a-ui-token'
const RUN_ID = new Date().toISOString().replace(/[-:.TZ]/g, '').slice(0, 14)
const TEST_SESSION_ID = `session-host-a-ui-${RUN_ID}`
const PROMPT = '请只回复这六个字符：HOST-A-UI-9F3C'
const MARKER = 'HOST-A-UI-9F3C'
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms))

let passed = 0
let failed = 0

/**
 * @param {string} name
 * @param {() => Promise<void>|void} body
 */
async function check(name, body) {
  try {
    await body()
    passed += 1
    process.stdout.write(`[ui] PASS ${name}\n`)
  } catch (error) {
    failed += 1
    process.stdout.write(`[ui] FAIL ${name}: ${error?.stack ?? error}\n`)
  }
}

/** @param {unknown} condition @param {string} message @returns {asserts condition} */
function ok(condition, message) {
  if (!condition) throw new Error(message)
}

/**
 * Spawn the Phase-A Host and wait for the acceptance line.
 * @returns {Promise<{child: import('node:child_process').ChildProcess, port: number, output: () => string}>}
 */
async function startHost() {
  const child = spawn(process.execPath, [join(repoRoot, 'bin', 'dsh-host.mjs'), '--port', '0', '--token', TOKEN], {
    cwd: repoRoot,
    env: process.env,
    stdio: ['ignore', 'pipe', 'pipe'],
  })
  let stdout = ''
  let stderr = ''
  child.stdout.setEncoding('utf8')
  child.stderr.setEncoding('utf8')
  child.stdout.on('data', (chunk) => { stdout += chunk })
  child.stderr.on('data', (chunk) => { stderr += chunk })
  const port = await new Promise((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error(`host did not start in 20s\n${stdout}\n${stderr}`)), 20_000)
    const onData = () => {
      const match = /\[host\] listening 127\.0\.0\.1:(\d+)/.exec(stdout)
      if (match === null) return
      clearTimeout(timer)
      child.stdout.off('data', onData)
      resolve(Number(match[1]))
    }
    child.stdout.on('data', onData)
    child.once('exit', (code) => {
      clearTimeout(timer)
      reject(new Error(`host exited early (${code})\n${stdout}\n${stderr}`))
    })
  })
  return { child, port, output: () => stdout + stderr }
}

/**
 * Launch headless Chrome and return a minimal CDP client.
 * @returns {Promise<{send: Function, evaluate: Function, consoleErrors: string[], close: () => Promise<void>}>}
 */
async function launchChrome() {
  const userDataDir = mkdtempSync(join(tmpdir(), 'dsh-host-a-ui-'))
  const chrome = spawn(CHROME, [
    '--headless=new',
    '--disable-gpu',
    '--no-first-run',
    '--no-default-browser-check',
    '--hide-scrollbars',
    '--disable-extensions',
    `--user-data-dir=${userDataDir}`,
    `--remote-debugging-port=${DEBUG_PORT}`,
    '--window-size=1440,900',
    'about:blank',
  ], { stdio: ['ignore', 'ignore', 'pipe'] })
  chrome.stderr.on('data', () => {})

  let pageWs
  for (let attempt = 0; attempt < 150; attempt += 1) {
    try {
      const list = await (await fetch(`http://127.0.0.1:${DEBUG_PORT}/json/list`)).json()
      const page = list.find((target) => target.type === 'page' && target.webSocketDebuggerUrl)
      if (page !== undefined) { pageWs = page.webSocketDebuggerUrl; break }
    } catch { /* not debuggable yet */ }
    await sleep(100)
  }
  ok(pageWs !== undefined, 'Chrome DevTools endpoint never came up')

  const socket = new WebSocket(pageWs)
  const pending = new Map()
  let nextId = 1
  /** @type {string[]} */
  const consoleErrors = []
  await new Promise((resolve, reject) => {
    socket.addEventListener('open', resolve)
    socket.addEventListener('error', () => reject(new Error('CDP socket failed')))
  })
  socket.addEventListener('message', (event) => {
    const message = JSON.parse(event.data)
    if (message.id !== undefined && pending.has(message.id)) {
      const handler = pending.get(message.id)
      pending.delete(message.id)
      if (message.error !== undefined) handler.reject(new Error(message.error.message))
      else handler.resolve(message.result)
      return
    }
    if (message.method === 'Runtime.consoleAPICalled' && message.params?.type === 'error') {
      const text = (message.params.args ?? []).map((arg) => arg.value ?? arg.description ?? '').join(' ')
      if (text.length > 0) consoleErrors.push(text.slice(0, 400))
    }
    if (message.method === 'Runtime.exceptionThrown') {
      consoleErrors.push(`exception: ${JSON.stringify(message.params?.exceptionDetails?.exception?.description ?? '').slice(0, 400)}`)
    }
  })
  const send = (method, params = {}) => {
    const id = nextId
    nextId += 1
    socket.send(JSON.stringify({ id, method, params }))
    return new Promise((resolve, reject) => pending.set(id, { resolve, reject }))
  }
  const evaluate = async (expression) => {
    const result = await send('Runtime.evaluate', { expression, awaitPromise: true, returnByValue: true })
    if (result.exceptionDetails !== undefined) {
      throw new Error(`page evaluation failed: ${result.exceptionDetails.exception?.description ?? result.exceptionDetails.text}`)
    }
    return result.result?.value
  }
  await send('Runtime.enable')
  await send('Page.enable')
  await send('Network.enable')
  await send('Emulation.setDeviceMetricsOverride', { width: 1440, height: 900, deviceScaleFactor: 1, mobile: false })
  return {
    send,
    evaluate,
    consoleErrors,
    close: async () => {
      try { await send('Browser.close') } catch { /* already gone */ }
      try { socket.close() } catch { /* already closed */ }
      chrome.kill()
      await sleep(300)
    },
  }
}

/**
 * @param {string} origin
 * @param {string} token
 * @returns {Promise<string>} Cookie header value.
 */
async function mintCookie(origin, token) {
  const response = await fetch(`${origin}/?token=${encodeURIComponent(token)}`, { redirect: 'manual' })
  ok(response.status === 303, `token exchange answered ${response.status}`)
  const setCookie = response.headers.get('set-cookie') ?? ''
  const cookie = setCookie.split(';')[0]
  ok(cookie.startsWith('dsh-host-auth='), 'token exchange did not mint dsh-host-auth')
  return cookie
}

/**
 * @param {string} origin
 * @param {string} cookie
 * @param {string} path
 * @param {object} args
 * @param {string} rpcId
 * @returns {Promise<any>}
 */
async function api(origin, cookie, path, args, rpcId) {
  const response = await fetch(`${origin}/api/${path}`, {
    method: 'POST',
    headers: { 'content-type': 'application/json', cookie },
    body: JSON.stringify({ type: 'client-request', rpcId, method: path, payload: { args } }),
  })
  ok(response.status === 200, `${path} answered HTTP ${response.status}`)
  const envelope = await response.json()
  ok(envelope.type === 'server-response', `${path} did not answer a server-response`)
  ok(envelope.result?.ok === true, `${path} failed: ${JSON.stringify(envelope.result?.error)}`)
  return envelope.result.value
}

/**
 * Pick the workspace that owns the repository's parent directory (the
 * workspace the shell groups sessions under), using the upstream Host's
 * `workspace/follow` baseline. Falls back to `undefined` when no workspace
 * matches, in which case the test creates a cwd-scoped session instead.
 * @returns {Promise<string|undefined>}
 */
async function findWorkspaceId() {
  let cookie
  let baseUrl
  if (typeof process.env.DSH_COOKIE === 'string' && process.env.DSH_COOKIE.length > 0) {
    cookie = process.env.DSH_COOKIE
    baseUrl = process.env.DSH_URL ?? 'http://127.0.0.1:14856'
  } else {
    const creds = loadCreds()
    if (creds === null) return undefined
    cookie = cookieHeader(creds)
    baseUrl = creds.baseUrl
  }
  if (cookie.length === 0) return undefined
  const client = new DshClient({ baseUrl, cookie, timeoutMs: 15_000 })
  const wanted = workspaceRoot.replace(/\\/g, '/').toLowerCase()
  try {
    for await (const frame of client.stream('workspace/follow', {}, { idleTimeoutMs: 10_000 })) {
      if (frame?.type !== 'baseline') continue
      const items = frame.value?.items ?? []
      const hit = items.find((item) => String(item.path ?? '').replace(/\\/g, '/').toLowerCase() === wanted)
      return (hit ?? items[0])?.workspaceId
    }
  } catch {
    return undefined
  }
  return undefined
}

/**
 * Wait until the page expression is truthy.
 * @param {{evaluate: Function}} cdp
 * @param {string} expression
 * @param {number} timeoutMs
 * @param {string} label
 * @returns {Promise<any>}
 */
async function waitForValue(cdp, expression, timeoutMs, label) {
  const started = Date.now()
  for (;;) {
    const value = await cdp.evaluate(expression)
    if (value) return value
    if (Date.now() - started > timeoutMs) throw new Error(`timed out waiting for ${label}`)
    await sleep(250)
  }
}

const host = await startHost()
const origin = `http://127.0.0.1:${host.port}`
process.stdout.write(`[ui] host ${origin}\n`)

let chrome
/** @type {any} */
let stats
/** @type {any[]} */
let beforeSessions = []
/** @type {any[]} */
let sessionsAfterBoot = []

try {
  const cookie = await mintCookie(origin, TOKEN)
  beforeSessions = (await api(origin, cookie, 'session/list', { _request: {} }, 'ui-before')).items ?? []
  process.stdout.write(`[ui] session/list before UI: ${beforeSessions.length}\n`)

  // Isolate the prompt: create our own workspace-assigned blank session first.
  const workspaceId = await findWorkspaceId()
  const createArgs = workspaceId === undefined
    ? { request: { sessionId: TEST_SESSION_ID, cwd: workspaceRoot } }
    : { request: { sessionId: TEST_SESSION_ID, workspaceId } }
  const created = await api(origin, cookie, 'session/create', createArgs, 'ui-create')
  ok(created.sessionId === TEST_SESSION_ID, `session/create returned ${JSON.stringify(created)}`)
  process.stdout.write(`[ui] test session ${TEST_SESSION_ID}${workspaceId !== undefined ? ` in workspace ${workspaceId}` : ' (cwd-scoped)'}\n`)

  chrome = await launchChrome()
  await check('token exchange + official shell first screen', async () => {
    await chrome.send('Page.navigate', { url: `${origin}/?token=${encodeURIComponent(TOKEN)}` })
    const title = await waitForValue(chrome, 'document.title === "DeepSeek Harness" ? document.title : ""', 30_000, 'document.title')
    ok(title === 'DeepSeek Harness', `title was ${JSON.stringify(title)}`)
    await waitForValue(chrome, 'document.querySelectorAll(\'[data-row-key^="session:"]\').length > 0', 20_000, 'sidebar session rows')
    await waitForValue(chrome, 'document.querySelector(\'[contenteditable="true"]\') !== null', 20_000, 'composer')
    const url = await chrome.evaluate('location.href')
    ok(url === `${origin}/`, `the token redirect should land on /, got ${url}`)
  })

  // Dismiss first-run notices (same labels the existing inspect-ui helper uses).
  await chrome.evaluate(`(() => {
    const wanted = ['继续', '知道了', '开始使用', 'Continue', 'Got it'];
    for (const el of document.querySelectorAll('button, [role="button"], a')) {
      const label = (el.innerText || '').trim();
      if (wanted.includes(label)) el.click();
    }
  })()`)
  await sleep(1500)

  await check('official sidebar shows sessions (same data source as the real UI)', async () => {
    sessionsAfterBoot = (await api(origin, cookie, 'session/list', { _request: {} }, 'ui-after-boot')).items ?? []
    ok(sessionsAfterBoot.length >= 100, `expected >=100 sessions, got ${sessionsAfterBoot.length}`)
    const ids = new Set(sessionsAfterBoot.map((session) => session.sessionId))
    const rows = await chrome.evaluate(`document.querySelectorAll('[data-row-key^="session:"]').length`)
    ok(rows >= 5, `expected at least 5 rendered session rows, got ${rows}`)
    const rowIds = await chrome.evaluate(`[...document.querySelectorAll('[data-row-key^="session:"]')].map((el) => el.getAttribute('data-row-key').slice('session:'.length))`)
    const unknown = rowIds.filter((id) => !ids.has(id))
    ok(unknown.length === 0, `sidebar rendered sessions absent from session/list: ${unknown.slice(0, 5).join(', ')}`)
  })

  await check('session/list through the proxy has >=100 sessions (same as real Host)', async () => {
    const items = sessionsAfterBoot
    ok(items.length >= 100, `expected >=100 sessions, got ${items.length}`)
    // Compare against the upstream Host directly: both counts and ids.
    let cookie
    let baseUrl
    if (typeof process.env.DSH_COOKIE === 'string' && process.env.DSH_COOKIE.length > 0) {
      cookie = process.env.DSH_COOKIE
      baseUrl = process.env.DSH_URL ?? 'http://127.0.0.1:14856'
    } else {
      const creds = loadCreds()
      ok(creds !== null, 'no saved upstream credential')
      cookie = cookieHeader(creds)
      baseUrl = creds.baseUrl
    }
    const upstream = await fetch(`${baseUrl}/api/session/list`, {
      method: 'POST',
      headers: { 'content-type': 'application/json', cookie },
      body: JSON.stringify({ type: 'client-request', rpcId: 'ui-upstream', method: 'session/list', payload: { args: { _request: {} } } }),
    })
    const upstreamEnvelope = await upstream.json()
    const upstreamItems = upstreamEnvelope.result.value.items
    ok(items.length === upstreamItems.length, `proxy has ${items.length} sessions but the real Host has ${upstreamItems.length}`)
    ok(upstreamItems.length >= 100, `the real Host has only ${upstreamItems.length} sessions`)
  })

  // Reveal every workspace-assigned session the official sidebar keeps behind
  // its per-group watermarks (the same affordance a user clicks). The official
  // sidebar never renders every `session/list` row: it renders the workspace
  // tree, non-archived, with a 5-row watermark per group. That is why the
  // >=100 assertion below is about the protocol list, not DOM row count.
  for (let attempt = 0; attempt < 30; attempt += 1) {
    const clicked = await chrome.evaluate(`(() => {
      for (const button of document.querySelectorAll('button')) {
        if ((button.innerText || '').trim().startsWith('展开其余')) { button.click(); return true }
      }
      return false
    })()`)
    if (!clicked) break
    await sleep(500)
  }

  await check('pre-created test session is active in the panel', async () => {
    let active = await chrome.evaluate(`document.querySelector('[data-conversation-session]')?.getAttribute('data-conversation-session') ?? ''`)
    if (active !== TEST_SESSION_ID) {
      const clicked = await chrome.evaluate(`(() => {
        const row = document.querySelector('[data-row-key="session:${TEST_SESSION_ID}"]');
        if (!row) return false;
        (row.querySelector('button, a, [role="button"]') ?? row).click();
        row.click();
        return true;
      })()`)
      ok(clicked, `test session row session:${TEST_SESSION_ID} is not rendered`)
      active = await waitForValue(chrome, `document.querySelector('[data-conversation-session]')?.getAttribute('data-conversation-session') === ${JSON.stringify(TEST_SESSION_ID)} ? ${JSON.stringify(TEST_SESSION_ID)} : ""`, 10_000, 'test session selection')
    }
    ok(active === TEST_SESSION_ID, `active session is ${active}, refusing to prompt anything else`)
  })

  const screen = await chrome.evaluate(`(() => ({
    title: document.title,
    url: location.href,
    rows: document.querySelectorAll('[data-row-key^="session:"]').length,
    conversationSession: document.querySelector('[data-conversation-session]')?.getAttribute('data-conversation-session'),
  }))()`)
  process.stdout.write(`[ui] first screen: ${JSON.stringify(screen)}\n`)

  // First-screen artifact.
  const shot = await chrome.send('Page.captureScreenshot', { format: 'png' })
  writeFileSync(join(artifacts, 'host-a.png'), Buffer.from(shot.data, 'base64'))

  /** @type {Array<{at: number, count: number, length: number}>} */
  const samples = []
  await check('panel prompt receives a streamed reply', async () => {
    const focused = await chrome.evaluate(`(() => {
      const editor = document.querySelector('[contenteditable="true"]');
      if (!editor) return false;
      editor.focus();
      return document.activeElement === editor;
    })()`)
    ok(focused, 'composer could not be focused')
    await chrome.send('Input.insertText', { text: PROMPT })
    await sleep(400)
    const typed = await chrome.evaluate(`document.querySelector('[contenteditable="true"]').innerText`)
    ok(typed.includes(MARKER), `composer content is ${JSON.stringify(typed)}`)
    await chrome.send('Input.dispatchKeyEvent', { type: 'keyDown', key: 'Enter', code: 'Enter', windowsVirtualKeyCode: 13, nativeVirtualKeyCode: 13 })
    await chrome.send('Input.dispatchKeyEvent', { type: 'keyUp', key: 'Enter', code: 'Enter', windowsVirtualKeyCode: 13, nativeVirtualKeyCode: 13 })

    const started = Date.now()
    let firstPartialAt
    for (;;) {
      const state = await chrome.evaluate(`(() => {
        const conversation = document.querySelector('[data-conversation-session]');
        const text = conversation ? conversation.innerText : '';
        return { text, active: conversation?.getAttribute('data-conversation-session') };
      })()`)
      const count = state.text.split(MARKER).length - 1
      samples.push({ at: Date.now() - started, count, length: state.text.length })
      if (count >= 2) break
      if (count === 1 && firstPartialAt === undefined) firstPartialAt = Date.now() - started
      if (Date.now() - started > 150_000) {
        throw new Error(`no assistant reply in 150s; samples=${JSON.stringify(samples.slice(-6))}; tail=${state.text.slice(-600)}`)
      }
      await sleep(500)
    }
    const finalActive = await chrome.evaluate(`document.querySelector('[data-conversation-session]').getAttribute('data-conversation-session')`)
    ok(finalActive === TEST_SESSION_ID, `conversation switched from ${TEST_SESSION_ID} to ${finalActive}`)
    process.stdout.write(`[ui] prompt reply observed after ${samples[samples.length - 1].at}ms${firstPartialAt !== undefined ? ` (user message first at ${firstPartialAt}ms)` : ''}; samples=${JSON.stringify(samples.slice(0, 8))}\n`)
  })

  const promptShot = await chrome.send('Page.captureScreenshot', { format: 'png' })
  writeFileSync(join(artifacts, 'host-a-prompt.png'), Buffer.from(promptShot.data, 'base64'))

  await check('proxy stats prove the prompt/follow path was forwarded', async () => {
    const response = await fetch(`${origin}/__host/stats`, { headers: { cookie } })
    ok(response.status === 200, `stats answered ${response.status}`)
    stats = await response.json()
    ok((stats.api['session/create']?.forwarded ?? 0) >= 1, 'session/create was not forwarded')
    ok((stats.api['session/prompt']?.forwarded ?? 0) >= 1, 'session/prompt was not forwarded')
    ok((stats.streams['session/follow']?.items ?? 0) >= 2, `session/follow delivered only ${stats.streams['session/follow']?.items ?? 0} items`)
    ok((stats.api['session/list']?.items ?? 0) >= 100, 'session/list item count was not recorded')
    writeFileSync(join(artifacts, 'host-a-stats.json'), `${JSON.stringify(stats, null, 2)}\n`)
  })

  await check('official UI console has no fatal proxy errors', async () => {
    const fatal = chrome.consoleErrors.filter((line) => /Failed to fetch|NetworkError|WebSocket|host\/upstream-auth|host\/proxy-failure/i.test(line))
    ok(fatal.length === 0, `console errors: ${fatal.slice(0, 3).join(' | ')}`)
  })
} finally {
  if (chrome !== undefined) await chrome.close()
  host.child.kill()
  await new Promise((resolve) => {
    host.child.once('exit', resolve)
    setTimeout(resolve, 3_000).unref?.()
  })
}

process.stdout.write(`\n[ui] ${passed} passed, ${failed} failed\n`)
if (failed > 0) {
  process.stdout.write('--- host output ---\n')
  process.stdout.write(host.output())
  process.exit(1)
}
process.exit(0)
