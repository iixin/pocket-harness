#!/usr/bin/env node
/**
 * Phase-B acceptance: the **official** shell boots with the upstream port
 * closed.
 *
 * 1. Warm one throwaway state directory once, with the real Host reachable:
 *    `POST /__host/sync` persists the boot-injected shell document, every client
 *    plugin bundle, the workspace registry, the session index and the six boot
 *    enumerations. (That is the documented "read upstream once, then serve
 *    locally" step; without an upstream credential the default state directory
 *    is used when it is already warm.)
 * 2. Start the Host again with `--upstream http://127.0.0.1:1` (closed) on a
 *    fresh port.
 * 3. Drive headless Chrome to `/?token=…` and assert the first screen:
 *    `document.title === "DeepSeek Harness"`, sidebar session rows > 0, the
 *    workspace group labels from the local registry are rendered, and the
 *    composer exists.
 * 4. Assert the enumerations and the session index were served locally, then
 *    capture `artifacts/host-b.png`.
 *
 * Deferred: a prompt in offline mode is *expected* to fail
 * (`host/upstream-unavailable`); the smoke test asserts that code, and
 * `artifacts/host-b-failed-prompt.png` is captured only when
 * `DSH_B_UI_PROMPT=1` so the failure surface can be inspected.
 */

import { spawn } from 'node:child_process'
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'

import { cookieHeader } from '../src/creds.mjs'
import { loadCreds } from '../src/creds-store.mjs'
import { defaultStateDir } from '../src/host/server.mjs'

const here = dirname(fileURLToPath(import.meta.url))
const repoRoot = join(here, '..')
const artifacts = join(repoRoot, 'artifacts')
mkdirSync(artifacts, { recursive: true })

const CHROME = process.env.CHROME_PATH ?? 'C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe'
const DEBUG_PORT = Number(process.env.CHROME_DEBUG_PORT ?? 9562)
const TOKEN = 'host-b-ui-token'
const DEAD_UPSTREAM = 'http://127.0.0.1:1'
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms))

let passed = 0
let failed = 0

/** @param {string} name @param {() => Promise<void>|void} body */
async function check(name, body) {
  try {
    await body()
    passed += 1
    process.stdout.write(`[b-ui] PASS ${name}\n`)
  } catch (error) {
    failed += 1
    process.stdout.write(`[b-ui] FAIL ${name}: ${error?.stack ?? error}\n`)
  }
}

/** @param {unknown} condition @param {string} message @returns {asserts condition} */
function ok(condition, message) {
  if (!condition) throw new Error(message)
}

/**
 * @param {{upstream: string, upstreamCookie: string, stateDir: string, sync: boolean}} options
 * @returns {Promise<{child: any, port: number, output: () => string}>}
 */
async function startHost({ upstream, upstreamCookie, stateDir, sync }) {
  const args = [join(repoRoot, 'bin', 'dsh-host.mjs'), '--port', '0', '--token', TOKEN, '--upstream', upstream, '--state-dir', stateDir]
  if (!sync) args.push('--no-sync')
  const child = spawn(process.execPath, args, {
    cwd: repoRoot,
    env: { ...process.env, DSH_HOST_UPSTREAM_COOKIE: upstreamCookie },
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

/** @param {any} child */
async function stopHost(child) {
  child.kill()
  await new Promise((resolve) => {
    child.once('exit', resolve)
    setTimeout(resolve, 3_000).unref?.()
  })
}

/**
 * Launch headless Chrome and return a minimal CDP client.
 * @param {string} userDataDir
 */
async function launchChrome(userDataDir) {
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

  /** @type {string|undefined} */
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

/** @param {string} origin @param {string} token @returns {Promise<string>} */
async function mintCookie(origin, token) {
  const response = await fetch(`${origin}/?token=${encodeURIComponent(token)}`, { redirect: 'manual' })
  ok(response.status === 303, `token exchange answered ${response.status}`)
  const cookie = (response.headers.get('set-cookie') ?? '').split(';')[0]
  ok(cookie.startsWith('dsh-host-auth='), 'token exchange did not mint dsh-host-auth')
  return cookie
}

/** @param {any} cdp @param {string} expression @param {number} timeoutMs @param {string} label */
async function waitForValue(cdp, expression, timeoutMs, label) {
  const started = Date.now()
  for (;;) {
    const value = await cdp.evaluate(expression)
    if (value) return value
    if (Date.now() - started > timeoutMs) throw new Error(`timed out waiting for ${label}`)
    await sleep(250)
  }
}

/** @returns {{cookie: string, baseUrl: string}} */
function upstreamCredential() {
  if (typeof process.env.DSH_COOKIE === 'string' && process.env.DSH_COOKIE.length > 0) {
    return { cookie: process.env.DSH_COOKIE, baseUrl: process.env.DSH_URL ?? 'http://127.0.0.1:14856' }
  }
  const creds = loadCreds()
  if (creds === null) return { cookie: '', baseUrl: '' }
  return { cookie: cookieHeader(creds), baseUrl: creds.baseUrl }
}

// ---------------------------------------------------------------------------
// Stage 1: warm a state directory (online) — or accept the default one.
// ---------------------------------------------------------------------------
const credential = upstreamCredential()
/** @type {string|undefined} */
let tempStateDir
/** @type {string} */
let stateDir
/** @type {string} */
let warmReport = '(pre-warmed default state dir)'

if (credential.cookie.length > 0) {
  tempStateDir = mkdtempSync(join(tmpdir(), 'dsh-host-b-ui-state-'))
  stateDir = tempStateDir
  const warmHost = await startHost({ upstream: credential.baseUrl, upstreamCookie: credential.cookie, stateDir, sync: false })
  const warmOrigin = `http://127.0.0.1:${warmHost.port}`
  try {
    const cookie = await mintCookie(warmOrigin, TOKEN)
    const response = await fetch(`${warmOrigin}/__host/sync`, {
      method: 'POST',
      headers: { 'content-type': 'application/json', cookie },
      body: JSON.stringify({ assets: true }),
    })
    ok(response.status === 200, `/__host/sync answered ${response.status}`)
    const result = await response.json()
    ok(result.ok === true, `sync failed: ${JSON.stringify(result)}`)
    ok(result.state.shellCached === true, 'the shell document was not cached')
    ok(result.state.sessions >= 1, 'no sessions landed in the index')
    ok(result.state.workspaces >= 1, 'no workspaces landed in the registry')
    warmReport = `sessions=${result.state.sessions} workspaces=${result.state.workspaces} enums=${result.state.enums} shell=${result.report.shell}`
  } finally {
    await stopHost(warmHost.child)
  }
} else {
  stateDir = process.env.DSH_HOST_STATE_DIR ?? defaultStateDir()
  warmReport = `(default state dir ${stateDir}; no upstream credential)`
}
process.stdout.write(`[b-ui] warm ${warmReport}\n`)

// ---------------------------------------------------------------------------
// Stage 2: the offline Host over that state directory.
// ---------------------------------------------------------------------------
const host = await startHost({ upstream: DEAD_UPSTREAM, upstreamCookie: credential.cookie, stateDir, sync: true })
const origin = `http://127.0.0.1:${host.port}`
process.stdout.write(`[b-ui] host(offline) ${origin}\n`)

let chrome
/** @type {any} */
let stats
const chromeUserData = mkdtempSync(join(tmpdir(), 'dsh-host-b-ui-chrome-'))

try {
  const cookie = await mintCookie(origin, TOKEN)

  chrome = await launchChrome(chromeUserData)

  await check('offline first screen: official title, composer and the workspace tree', async () => {
    await chrome.send('Page.navigate', { url: `${origin}/?token=${encodeURIComponent(TOKEN)}` })
    const title = await waitForValue(chrome, 'document.title === "DeepSeek Harness" ? document.title : ""', 45_000, 'document.title')
    ok(title === 'DeepSeek Harness', `title was ${JSON.stringify(title)}`)
    const groups = await waitForValue(chrome, 'document.querySelectorAll(\'[data-row-key^="workspace:"]\').length', 30_000, 'workspace rows')
    ok(groups > 0, `expected workspace rows from the local registry, got ${groups}`)
    // With no current session the composer is a placeholder editor, not the
    // contenteditable rich editor: accept either form (the box the user types in).
    const composer = await waitForValue(chrome, `(() => {
      const rich = document.querySelector('[contenteditable="true"]');
      if (rich) return 'contenteditable';
      const area = document.querySelector('textarea, [role="textbox"]');
      if (area) return 'textarea';
      return document.body.innerText.includes('选择一个工作区开始') || document.body.innerText.includes('选择工作区') ? 'placeholder' : '';
    })()`, 20_000, 'composer')
    ok(typeof composer === 'string' && composer.length > 0, `composer not found (${composer})`)
    process.stdout.write(`[b-ui] composer form: ${composer}\n`)
    const url = await chrome.evaluate('location.href')
    ok(url === `${origin}/`, `the token redirect should land on /, got ${url}`)
  })

  await check('offline first screen: expanding a workspace reveals its session rows', async () => {
    // The official sidebar keeps groups collapsed until the user opens one; the
    // rows behind the disclosure come from the local index + registry.
    const clicked = await chrome.evaluate(`(() => {
      const rows = [...document.querySelectorAll('[data-row-key^="workspace:"]')];
      for (const row of rows) row.click();
      return rows.length;
    })()`)
    ok(clicked > 0, 'no workspace row to expand')
    await sleep(1_000)
    let count = await chrome.evaluate(`document.querySelectorAll('[data-row-key^="session:"]').length`)
    if (count === 0) {
      // A second pass: some builds put the disclosure on the label, not the row.
      await chrome.evaluate(`(() => {
        for (const row of document.querySelectorAll('[data-row-key^="workspace:"]')) {
          const label = [...row.querySelectorAll('span, div')].find((el) => (el.innerText || '').trim().length > 0 && el.querySelectorAll('*').length === 0);
          (label ?? row).click();
        }
        return true;
      })()`)
      await sleep(1_000)
      count = await chrome.evaluate(`document.querySelectorAll('[data-row-key^="session:"]').length`)
    }
    ok(count > 0, `expected session rows after expanding the workspace tree, got ${count}`)
    const rowIds = await chrome.evaluate(`[...document.querySelectorAll('[data-row-key^="session:"]')].map((el) => el.getAttribute('data-row-key').slice('session:'.length))`)
    const list = await (await fetch(`${origin}/api/session/list`, {
      method: 'POST',
      headers: { 'content-type': 'application/json', cookie },
      body: JSON.stringify({ type: 'client-request', rpcId: 'b-ui-list', method: 'session/list', payload: { args: { _request: {} } } }),
    })).json()
    const ids = new Set((list.result.value.items ?? []).map((item) => item.sessionId))
    const unknown = rowIds.filter((id) => !ids.has(id))
    ok(unknown.length === 0, `sidebar rendered sessions absent from the local index: ${unknown.slice(0, 5).join(', ')}`)
  })

  await check('offline first screen: enumerations and the index were served locally', async () => {
    const response = await fetch(`${origin}/__host/stats`, { headers: { cookie } })
    ok(response.status === 200, `stats answered ${response.status}`)
    stats = await response.json()
    for (const method of [
      'settings/describe',
      'agentPresets/list',
      'credentials/describe',
      'web/listProviders',
      'session/modelCatalog',
      'permissionPresets/catalog',
    ]) {
      const counter = stats.api[method]
      ok(counter !== undefined, `${method} was never called by the official shell`)
      ok((counter.local ?? 0) >= 1, `${method} was not answered locally: ${JSON.stringify(counter)}`)
      ok((counter.forwarded ?? 0) === 0, `${method} forwarded upstream: ${JSON.stringify(counter)}`)
    }
    ok((stats.api['session/list']?.local ?? 0) >= 1, 'session/list was not served locally')
    ok((stats.api['session/list']?.items ?? 0) >= 1, 'session/list returned no items')
    ok(stats.shellCacheHits >= 1, 'the shell document was not served from cache')
    ok(stats.pluginCacheHits >= 1, 'no plugin bundle was served from cache')
    ok((stats.streams['workspace/follow']?.local ?? 0) >= 1, 'workspace/follow was not local')
    writeFileSync(join(artifacts, 'host-b-stats.json'), `${JSON.stringify(stats, null, 2)}\n`)
  })

  await check('offline first screen: session streams are served by the local pipeline', async () => {
    // Phase B answered `host/upstream-unavailable` error frames here. Phase C
    // opens the streams locally (the control baseline and a follow snapshot with
    // the local event log), so the conversation panel stays usable offline.
    const control = stats.streams['session/control']
    const follow = stats.streams['session/follow']
    ok((control?.local ?? 0) >= 1, `session/control was not local: ${JSON.stringify(control)}`)
    ok((follow?.local ?? 0) >= 1, `session/follow was not local: ${JSON.stringify(follow)}`)
    ok((control?.errors ?? 0) === 0, `session/control errored: ${JSON.stringify(control)}`)
    ok((follow?.errors ?? 0) === 0, `session/follow errored: ${JSON.stringify(follow)}`)
  })

  await check('offline first screen: no fatal boot error in the console', async () => {
    const fatal = chrome.consoleErrors.filter((line) => /__DSH_BOOT__|SyntaxError|Unexpected token|Failed to parse module|Cannot read properties of undefined \(reading 'entries'\)/i.test(line))
    ok(fatal.length === 0, `console errors: ${fatal.slice(0, 3).join(' | ')}`)
  })

  const shot = await chrome.send('Page.captureScreenshot', { format: 'png' })
  writeFileSync(join(artifacts, 'host-b.png'), Buffer.from(shot.data, 'base64'))
  process.stdout.write(`[b-ui] wrote ${join(artifacts, 'host-b.png')}\n`)

  if (process.env.DSH_B_UI_PROMPT === '1') {
    await check('offline prompt is refused with host/upstream-unavailable', async () => {
      const focused = await chrome.evaluate(`(() => {
        const editor = document.querySelector('[contenteditable="true"]');
        if (!editor) return false;
        editor.focus();
        return document.activeElement === editor;
      })()`)
      ok(focused, 'composer could not be focused')
      await chrome.send('Input.insertText', { text: 'OFFLINE-CHECK-1F2E' })
      await sleep(300)
      await chrome.send('Input.dispatchKeyEvent', { type: 'keyDown', key: 'Enter', code: 'Enter', windowsVirtualKeyCode: 13, nativeVirtualKeyCode: 13 })
      await chrome.send('Input.dispatchKeyEvent', { type: 'keyUp', key: 'Enter', code: 'Enter', windowsVirtualKeyCode: 13, nativeVirtualKeyCode: 13 })
      await sleep(2_500)
      const after = await (await fetch(`${origin}/__host/stats`, { headers: { cookie } })).json()
      ok((after.api['session/create']?.errors ?? 0) + (after.api['session/prompt']?.errors ?? 0) >= 1,
        'offline prompt was not refused')
      const failedShot = await chrome.send('Page.captureScreenshot', { format: 'png' })
      writeFileSync(join(artifacts, 'host-b-failed-prompt.png'), Buffer.from(failedShot.data, 'base64'))
    })
  }
} finally {
  if (chrome !== undefined) await chrome.close()
  await stopHost(host.child)
  try { rmSync(chromeUserData, { recursive: true, force: true }) } catch { /* windows lock */ }
  if (tempStateDir !== undefined) {
    try { rmSync(tempStateDir, { recursive: true, force: true }) } catch { /* windows lock */ }
  }
}

process.stdout.write(`\n[b-ui] ${passed} passed, ${failed} failed\n`)
if (failed > 0) {
  process.stdout.write('--- host output ---\n')
  process.stdout.write(host.output())
  process.exit(1)
}
process.exit(0)
