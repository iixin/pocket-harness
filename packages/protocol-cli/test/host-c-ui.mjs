#!/usr/bin/env node
/**
 * Phase-C acceptance: the **official** shell, with **no upstream Host at all**
 * (upstream port `127.0.0.1:1`, a brand-new state directory), driven by headless
 * Chrome.
 *
 * What is asserted:
 *  1. the composed `__DSH_BOOT__` boots the official shell; first screen has the
 *     title, the workspace tree, the composer and a real model chip;
 *  2. the first-run notice acknowledges through the local `settings/mutate`
 *     (it disappears instead of failing with "无法保存确认状态");
 *  3. the sidebar workspace expands to its session rows, including the local
 *     Session created before boot;
 *  4. the composer's `/` panel lists the local `commands/list` catalogue **and**
 *     the local `skills/list` catalogue with no console error;
 *  5. the sidebar's 插件 panel lists the local client-module registry and shows
 *     no "cannot read plugins" degradation;
 *  6. a message typed into the panel of the local Session is answered by the
 *     local turn pipeline (assistant echo appears in the conversation; the
 *     counters prove `session/prompt`/`session/follow` were answered here).
 *
 * Artifacts: `artifacts/host-c.png` (first screen with the workspace tree and
 * the pre-warmed local conversation), `artifacts/host-c-conversation.png`
 * (after a fresh panel prompt), `artifacts/host-c-ui-stats.json`.
 */

import { spawn } from 'node:child_process'
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'

const here = dirname(fileURLToPath(import.meta.url))
const repoRoot = join(here, '..')
const artifacts = join(repoRoot, 'artifacts')
mkdirSync(artifacts, { recursive: true })

const CHROME = process.env.CHROME_PATH ?? 'C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe'
const DEBUG_PORT = Number(process.env.CHROME_DEBUG_PORT ?? 9563)
const TOKEN = 'host-c-ui-token'
const DEAD_UPSTREAM = 'http://127.0.0.1:1'
const MARKER = 'LOCAL-C-UI-7F2A'
const PROMPT = `请回复 ${MARKER}`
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
    process.stdout.write(`[c-ui] PASS ${name}\n`)
  } catch (error) {
    failed += 1
    process.stdout.write(`[c-ui] FAIL ${name}: ${error?.stack ?? error}\n`)
  }
}

/** @param {unknown} condition @param {string} message @returns {asserts condition} */
function ok(condition, message) {
  if (!condition) throw new Error(message)
}

/**
 * @param {string} stateDir
 * @returns {Promise<{child: any, port: number, output: () => string}>}
 */
async function startHost(stateDir) {
  const child = spawn(process.execPath, [join(repoRoot, 'bin', 'dsh-host.mjs'), '--port', '0', '--token', TOKEN, '--upstream', DEAD_UPSTREAM, '--state-dir', stateDir, '--no-sync'], {
    cwd: repoRoot,
    env: { ...process.env, DSH_HOST_UPSTREAM_COOKIE: '' },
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

/**
 * @param {string} origin
 * @returns {Promise<string>}
 */
async function mintCookie(origin) {
  const response = await fetch(`${origin}/?token=${encodeURIComponent(TOKEN)}`, { redirect: 'manual' })
  ok(response.status === 303, `token exchange answered ${response.status}`)
  const cookie = response.headers.getSetCookie().map((entry) => entry.split(';')[0]).join('; ')
  ok(cookie.startsWith('dsh-host-auth=') || cookie.includes('dsh-auth-'), 'token exchange minted no cookie')
  return cookie
}

/**
 * @param {string} origin
 * @param {string} cookie
 * @param {string} method
 * @param {Record<string, unknown>} args
 * @returns {Promise<any>}
 */
async function api(origin, cookie, method, args) {
  const response = await fetch(`${origin}/api/${method}`, {
    method: 'POST',
    headers: { 'content-type': 'application/json', cookie },
    body: JSON.stringify({ type: 'client-request', rpcId: `c-ui-${method}`, method, payload: { args } }),
  })
  ok(response.status === 200, `${method} answered HTTP ${response.status}`)
  const envelope = await response.json()
  ok(envelope.result?.ok === true, `${method} failed: ${JSON.stringify(envelope.result?.error)}`)
  return envelope.result.value
}

/**
 * Wait until the page expression is truthy.
 * @param {{evaluate: Function}} cdp
 * @param {string} expression
 * @param {number} timeoutMs
 * @param {string} label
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

// ---------------------------------------------------------------------------
// Stage 1: an offline Host with a local workspace and a pre-warmed Session.
// ---------------------------------------------------------------------------
const stateDir = mkdtempSync(join(tmpdir(), 'dsh-host-c-ui-state-'))
const host = await startHost(stateDir)
const origin = `http://127.0.0.1:${host.port}`
process.stdout.write(`[c-ui] host(offline) ${origin}\n`)

let chrome
/** @type {any} */
let stats
let sessionId = ''
let workspaceId = ''
const chromeUserData = mkdtempSync(join(tmpdir(), 'dsh-host-c-ui-chrome-'))

try {
  const cookie = await mintCookie(origin)
  const workspace = await api(origin, cookie, 'workspace/create', { request: { path: stateDir } })
  workspaceId = workspace.workspace.workspaceId
  const created = await api(origin, cookie, 'session/create', { request: { workspaceId } })
  sessionId = created.sessionId
  // The official sidebar renders blank Sessions only as the draft row; give the
  // pre-created Session one local turn + a title so it is a normal row.
  await api(origin, cookie, 'session/prompt', {
    request: { requestId: 'c-ui-prewarm', sessionId, mode: 'queue', content: [{ type: 'text', text: '预热 PREWARM-1' }] },
  })
  await waitForValue({ evaluate: async () => {
    const response = await fetch(`${origin}/api/session/events`, {
      method: 'POST',
      headers: { 'content-type': 'application/json', cookie },
      body: JSON.stringify({ type: 'client-request', rpcId: 'c-ui-wait', method: 'session/events', payload: { args: { request: { address: { kind: 'session', sessionId } } } } }),
    })
    const envelope = await response.json()
    return envelope.result?.value?.records?.some((record) => record.event.type === 'assistant/message') === true
  } }, 10_000, 'pre-warm local turn')
  await api(origin, cookie, 'session/rename', { request: { sessionId, title: '本地会话 C' } })
  process.stdout.write(`[c-ui] local session ${sessionId} in workspace ${workspaceId}\n`)

  chrome = await launchChrome(chromeUserData)
  await chrome.send('Page.navigate', { url: `${origin}/?token=${encodeURIComponent(TOKEN)}` })

  await check('offline first screen: official title, workspace tree, composer and model chip', async () => {
    const title = await waitForValue(chrome, 'document.title === "DeepSeek Harness" ? document.title : ""', 45_000, 'document.title')
    ok(title === 'DeepSeek Harness', `title was ${JSON.stringify(title)}`)
    await waitForValue(chrome, `document.querySelectorAll('[data-row-key^="workspace:"]').length > 0`, 30_000, 'workspace row')
    const composer = await waitForValue(chrome, `(() => {
      const rich = document.querySelector('[contenteditable="true"]');
      if (rich) return 'contenteditable';
      return document.querySelector('textarea, [role="textbox"]') ? 'textarea' : '';
    })()`, 20_000, 'composer')
    ok(composer === 'contenteditable', `composer form was ${composer}`)
    const model = await waitForValue(chrome, `document.body.innerText.includes('DeepSeek-V4.1-Flash')`, 20_000, 'model chip')
    ok(model === true, 'the model chip never resolved to the static catalog default')
    const url = await chrome.evaluate('location.href')
    ok(url === `${origin}/`, `the token redirect should land on /, got ${url}`)
    const screen = await chrome.evaluate(`(() => ({
      title: document.title,
      url: location.href,
      workspaceRows: document.querySelectorAll('[data-row-key^="workspace:"]').length,
      sessionRows: document.querySelectorAll('[data-row-key^="session:"]').length,
      model: document.body.innerText.includes('DeepSeek-V4.1-Flash'),
    }))()`)
    process.stdout.write(`[c-ui] first screen: ${JSON.stringify(screen)}\n`)
  })

  await check('the first-run notice acknowledges through the local settings writer', async () => {
    const present = await chrome.evaluate(`document.body.innerText.includes('预览版说明')`)
    if (present) {
      await chrome.evaluate(`(() => { for (const el of document.querySelectorAll('button')) { if ((el.innerText || '').trim() === '继续') { el.click(); return true } } return false })()`)
    }
    const gone = await waitForValue(chrome, 'document.body.innerText.includes("预览版说明") === false', 8_000, 'notice dismissal')
    ok(gone === true, 'the preview notice did not dismiss')
    const after = await (await fetch(`${origin}/__host/stats`, { headers: { cookie } })).json()
    ok((after.api['settings/mutate']?.local ?? 0) >= 1, 'settings/mutate was not answered locally')
  })

  await check('the sidebar workspace expands to its local session rows', async () => {
    // The official tree starts expanded or collapsed depending on the group; get
    // it into the collapsed state first, then expand it like a user would.
    await chrome.evaluate(`(() => { const row = document.querySelector('[data-row-key^="workspace:"]'); if (row) row.click(); return true })()`)
    await sleep(600)
    const afterCollapse = await chrome.evaluate(`document.querySelectorAll('[data-row-key^="session:"]').length`)
    if (afterCollapse > 0) {
      // Already expanded: clicking again collapsed it.
      await chrome.evaluate(`(() => { const row = document.querySelector('[data-row-key^="workspace:"]'); if (row) row.click(); return true })()`)
      await sleep(400)
    }
    await chrome.evaluate(`(() => {
      const row = document.querySelector('[data-row-key^="workspace:"]');
      if (!row) return false;
      const label = [...row.querySelectorAll('span, div')].find((el) => (el.innerText || '').trim().length > 0 && el.querySelectorAll('*').length === 0);
      (label ?? row).click();
      return true;
    })()`)
    const rows = await waitForValue(chrome, `document.querySelectorAll('[data-row-key^="session:"]').length`, 10_000, 'session rows')
    ok(rows > 0, 'the workspace did not reveal any session row')
    const rowKeys = await chrome.evaluate(`[...document.querySelectorAll('[data-row-key^="session:"]')].map((el) => el.getAttribute('data-row-key'))`)
    ok(rowKeys.includes(`session:${sessionId}`), `the pre-created local session is not in the tree: ${rowKeys.slice(0, 5).join(', ')}`)
    const clicked = await chrome.evaluate(`(() => {
      const row = document.querySelector('[data-row-key="session:${sessionId}"]');
      if (!row) return false;
      const label = [...row.querySelectorAll('span, div')].find((el) => (el.innerText || '').trim().length > 0 && el.querySelectorAll('*').length === 0);
      (label ?? row).click();
      return true;
    })()`)
    ok(clicked, 'the local session row could not be selected')
    // Selecting through the row can leave the row actions menu open; a user
    // would dismiss it before reading the conversation.
    await chrome.send('Input.dispatchKeyEvent', { type: 'keyDown', key: 'Escape', code: 'Escape', windowsVirtualKeyCode: 27, nativeVirtualKeyCode: 27 })
    await chrome.send('Input.dispatchKeyEvent', { type: 'keyUp', key: 'Escape', code: 'Escape', windowsVirtualKeyCode: 27, nativeVirtualKeyCode: 27 })
    await sleep(300)
    const active = await waitForValue(chrome, `document.querySelector('[data-conversation-session]')?.getAttribute('data-conversation-session') === ${JSON.stringify(sessionId)} ? ${JSON.stringify(sessionId)} : ""`, 10_000, 'session selection')
    ok(active === sessionId, 'selecting the local session did not open it')
  })

  const shot = await chrome.send('Page.captureScreenshot', { format: 'png' })
  writeFileSync(join(artifacts, 'host-c.png'), Buffer.from(shot.data, 'base64'))
  process.stdout.write(`[c-ui] wrote ${join(artifacts, 'host-c.png')}\n`)

  await check('the composer / panel lists local commands AND local skills', async () => {
    const before = chrome.consoleErrors.length
    await chrome.evaluate(`(() => { const editor = document.querySelector('[contenteditable="true"]'); if (editor) editor.focus(); return document.activeElement === document.querySelector('[contenteditable="true"]') })()`)
    await chrome.send('Input.insertText', { text: '/' })
    const options = await waitForValue(chrome, `(() => {
      const items = [...document.querySelectorAll('[role="option"], [role="menuitem"]')].map((el) => (el.innerText || '').trim());
      return items.length >= 6 ? items : '';
    })()`, 10_000, 'composer / menu')
    ok(options.some((item) => item.includes('compact')), 'the / menu is missing the local compact command')
    ok(options.some((item) => item.includes('permission')), 'the / menu is missing the local permission command')
    ok(options.some((item) => item.includes('android-dev')), 'the / menu is missing the local skill catalogue')
    ok(options.some((item) => item.includes('rust-dev')), 'the / menu is missing the local rust-dev skill')
    const errors = chrome.consoleErrors.slice(before).filter((line) => /RemoteError|command directory|source "skill"|source "command"/.test(line))
    ok(errors.length === 0, `menu errors: ${errors.slice(0, 2).join(' | ')}`)
    await chrome.send('Input.dispatchKeyEvent', { type: 'keyDown', key: 'Escape', code: 'Escape', windowsVirtualKeyCode: 27, nativeVirtualKeyCode: 27 })
    await chrome.send('Input.dispatchKeyEvent', { type: 'keyUp', key: 'Escape', code: 'Escape', windowsVirtualKeyCode: 27, nativeVirtualKeyCode: 27 })
    // Clear the composer for the next step.
    await chrome.evaluate(`(() => { const editor = document.querySelector('[contenteditable="true"]'); if (editor) editor.focus(); return true })()`)
    await chrome.send('Input.dispatchKeyEvent', { type: 'keyDown', key: 'a', code: 'KeyA', modifiers: 2, windowsVirtualKeyCode: 65, nativeVirtualKeyCode: 65 })
    await chrome.send('Input.dispatchKeyEvent', { type: 'keyUp', key: 'a', code: 'KeyA', modifiers: 2, windowsVirtualKeyCode: 65, nativeVirtualKeyCode: 65 })
    await chrome.send('Input.dispatchKeyEvent', { type: 'keyDown', key: 'Backspace', code: 'Backspace', windowsVirtualKeyCode: 8, nativeVirtualKeyCode: 8 })
    await chrome.send('Input.dispatchKeyEvent', { type: 'keyUp', key: 'Backspace', code: 'Backspace', windowsVirtualKeyCode: 8, nativeVirtualKeyCode: 8 })
    await sleep(400)
  })

  await check('the 插件 panel lists the local client-module registry', async () => {
    const before = chrome.consoleErrors.length
    const clicked = await chrome.evaluate(`(() => { for (const el of document.querySelectorAll('button, [role="button"], a')) { if ((el.innerText || '').trim() === '插件') { el.click(); return true } } return false })()`)
    ok(clicked, 'the sidebar 插件 button was not found')
    const panel = await waitForValue(chrome, `document.body.innerText.includes('host-c/local-client-modules')`, 10_000, 'plugin panel')
    ok(panel === true, 'the plugin panel did not list the local registry bundle')
    const text = await chrome.evaluate('document.body.innerText')
    ok(!text.includes('无法读取全部插件'), 'the plugin panel still shows its read failure')
    ok(!text.includes('无法安装或启停插件'), 'the plugin panel still shows its management degradation')
    const errors = chrome.consoleErrors.slice(before).filter((line) => /method-unavailable|pluginManager|pluginInventory|TypeError/.test(line))
    ok(errors.length === 0, `plugin panel errors: ${errors.slice(0, 2).join(' | ')}`)
  })

  /** @type {Array<{at: number, count: number, length: number}>} */
  const samples = []
  await check('a panel prompt is answered by the local turn pipeline', async () => {
    // Return to the conversation (the 插件 panel replaced the right pane).
    const clickSession = async () => chrome.evaluate(`(() => {
      const row = document.querySelector('[data-row-key="session:${sessionId}"]');
      if (!row) return false;
      const label = [...row.querySelectorAll('span, div')].find((el) => (el.innerText || '').trim().length > 0 && el.querySelectorAll('*').length === 0);
      (label ?? row).click();
      return true;
    })()`)
    const back = await clickSession()
    if (!back) {
      await sleep(600)
      await chrome.evaluate(`(() => { const workspace = document.querySelector('[data-row-key^="workspace:"]'); workspace?.click(); return true })()`)
      await sleep(600)
      await clickSession()
    }
    await chrome.send('Input.dispatchKeyEvent', { type: 'keyDown', key: 'Escape', code: 'Escape', windowsVirtualKeyCode: 27, nativeVirtualKeyCode: 27 })
    await chrome.send('Input.dispatchKeyEvent', { type: 'keyUp', key: 'Escape', code: 'Escape', windowsVirtualKeyCode: 27, nativeVirtualKeyCode: 27 })
    await sleep(300)
    const focused = await waitForValue(chrome, `(() => { const editor = document.querySelector('[contenteditable="true"]'); if (!editor) return false; editor.focus(); return document.activeElement === editor })()`, 10_000, 'composer focus')
    ok(focused, 'the composer could not be focused')
    await chrome.send('Input.insertText', { text: PROMPT })
    await sleep(300)
    const typed = await chrome.evaluate(`document.querySelector('[contenteditable="true"]').innerText`)
    ok(typed.includes(MARKER), `composer content is ${JSON.stringify(typed)}`)
    await chrome.send('Input.dispatchKeyEvent', { type: 'keyDown', key: 'Enter', code: 'Enter', windowsVirtualKeyCode: 13, nativeVirtualKeyCode: 13 })
    await chrome.send('Input.dispatchKeyEvent', { type: 'keyUp', key: 'Enter', code: 'Enter', windowsVirtualKeyCode: 13, nativeVirtualKeyCode: 13 })
    const started = Date.now()
    for (;;) {
      const state = await chrome.evaluate(`(() => {
        const conversation = document.querySelector('[data-conversation-session]');
        const text = conversation ? conversation.innerText : '';
        return { text, active: conversation?.getAttribute('data-conversation-session') };
      })()`)
      const count = state.text.split(MARKER).length - 1
      samples.push({ at: Date.now() - started, count, length: state.text.length })
      if (count >= 2) break
      if (Date.now() - started > 30_000) {
        throw new Error(`no local reply in 30s; samples=${JSON.stringify(samples.slice(-6))}; tail=${state.text.slice(-500)}`)
      }
      await sleep(250)
    }
    const active = await chrome.evaluate(`document.querySelector('[data-conversation-session]').getAttribute('data-conversation-session')`)
    ok(active === sessionId, `conversation switched from ${sessionId} to ${active}`)
    process.stdout.write(`[c-ui] local reply observed after ${samples[samples.length - 1].at}ms; samples=${JSON.stringify(samples.slice(0, 6))}\n`)
  })

  const conversationShot = await chrome.send('Page.captureScreenshot', { format: 'png' })
  writeFileSync(join(artifacts, 'host-c-conversation.png'), Buffer.from(conversationShot.data, 'base64'))

  await check('the counter table proves the whole first screen was local', async () => {
    const response = await fetch(`${origin}/__host/stats`, { headers: { cookie } })
    ok(response.status === 200, `stats answered ${response.status}`)
    stats = await response.json()
    writeFileSync(join(artifacts, 'host-c-ui-stats.json'), `${JSON.stringify(stats, null, 2)}\n`)
    for (const method of ['session/list', 'commands/list', 'skills/list', 'pluginInventory/list', 'pluginManager/listPlugins', 'pluginManager/listBundles', 'settings/describe', 'settings/mutate', 'session/create', 'session/prompt']) {
      const counter = stats.api[method]
      ok(counter !== undefined, `${method} was never called by the official shell`)
      ok((counter.local ?? 0) >= 1, `${method} was not answered locally: ${JSON.stringify(counter)}`)
      ok((counter.forwarded ?? 0) === 0, `${method} was forwarded upstream: ${JSON.stringify(counter)}`)
    }
    ok((stats.streams['session/follow']?.local ?? 0) >= 1, 'session/follow was not local')
    ok((stats.streams['workspace/follow']?.local ?? 0) >= 1, 'workspace/follow was not local')
    ok((stats.streams['account/watch']?.local ?? 0) >= 1, 'account/watch was not local')
    ok(stats.moduleBundles >= 2, `moduleBundles=${stats.moduleBundles}`)
    ok(stats.moduleBundleEntries >= 50, `moduleBundleEntries=${stats.moduleBundleEntries}`)
    ok(stats.hmrConnections >= 1, 'the shell never opened /plugins/events')
    ok(stats.shellCacheHits >= 1, 'the composed shell was not served')
    ok(stats.state.turns >= 1, 'the local turn log is empty')
  })

  await check('the official UI console has no fatal error', async () => {
    const fatal = chrome.consoleErrors.filter((line) => /__DSH_BOOT__|SyntaxError|Unexpected token|Failed to parse module|slot entry crashed|method-unavailable|Cannot read properties of null|Cannot read properties of undefined|RemoteError|WebSocket|Failed to fetch/i.test(line))
    ok(fatal.length === 0, `console errors: ${fatal.slice(0, 3).join(' | ')}`)
  })
} finally {
  if (chrome !== undefined) await chrome.close()
  await stopHost(host.child)
  try { rmSync(chromeUserData, { recursive: true, force: true }) } catch { /* windows lock */ }
  try { rmSync(stateDir, { recursive: true, force: true }) } catch { /* windows lock */ }
}

process.stdout.write(`\n[c-ui] ${passed} passed, ${failed} failed\n`)
if (failed > 0) {
  process.stdout.write('--- host output ---\n')
  process.stdout.write(host.output())
  process.exit(1)
}
process.exit(0)
