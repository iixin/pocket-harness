#!/usr/bin/env node
/**
 * Acceptance: after two Host restarts, the **official** DSH Web shell served by
 * the Rust host still shows the restored Session, its history is readable, and
 * a new prompt still streams into the DOM.
 *
 * Expects a Host whose state directory was seeded before the restarts (see
 * `tools/restart-in-container.sh`): one Session whose last user prompt was
 * `--history-marker`.
 *
 * Usage:
 *   node tools/restart-acceptance.mjs --url http://127.0.0.1:47832 --token uitoken \
 *     --history-marker "BEFORE-RESTART-7C1"
 *
 * Artifacts: `artifacts/rust-host-restart.png`,
 *            `artifacts/rust-host-restart-stats.json`.
 */

import { spawn } from 'node:child_process'
import { mkdirSync, mkdtempSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'

const here = dirname(fileURLToPath(import.meta.url))
const repoRoot = join(here, '..')
const artifacts = join(repoRoot, 'artifacts')
mkdirSync(artifacts, { recursive: true })

const CHROME = process.env.CHROME_PATH ?? 'C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe'
const DEBUG_PORT = Number(process.env.CHROME_DEBUG_PORT ?? 9622)
const STREAM_MARKER = 'RESTART-STREAM-5A2E'
const PROMPT = `请只回复这一行：${STREAM_MARKER}`

function arg(name, fallback) {
  const index = process.argv.indexOf(name)
  return index >= 0 ? process.argv[index + 1] : fallback
}

const url = arg('--url', process.env.HOST_URL ?? 'http://127.0.0.1:47832')
const token = arg('--token', process.env.HOST_TOKEN ?? 'uitoken')
const historyMarker = arg('--history-marker', 'BEFORE-RESTART-7C1')
const origin = new URL(url).origin
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms))

let passed = 0
let failed = 0
const failures = []
const samples = []

async function check(name, body) {
  try {
    await body()
    passed += 1
    process.stdout.write(`[restart-ui] PASS ${name}\n`)
  } catch (error) {
    failed += 1
    failures.push({ name, error: `${error?.stack ?? error}` })
    process.stdout.write(`[restart-ui] FAIL ${name}: ${error?.stack ?? error}\n`)
  }
}

function ok(condition, message) {
  if (!condition) throw new Error(message)
}

// ---------------------------------------------------------------------------
// Wire helpers
// ---------------------------------------------------------------------------

async function mintCookie() {
  const response = await fetch(`${origin}/?token=${encodeURIComponent(token)}`, { redirect: 'manual' })
  ok(response.status === 303, `token exchange answered ${response.status}`)
  return response.headers.getSetCookie().map((entry) => entry.split(';')[0]).join('; ')
}

async function api(cookie, method, args) {
  const response = await fetch(`${origin}/api/${method}`, {
    method: 'POST',
    headers: { 'content-type': 'application/json', cookie },
    body: JSON.stringify({ type: 'client-request', rpcId: `restart-${method}`, method, payload: { args } }),
  })
  ok(response.status === 200, `${method} answered HTTP ${response.status}`)
  const envelope = await response.json()
  ok(envelope.result?.ok === true, `${method} failed: ${JSON.stringify(envelope.result?.error)}`)
  return envelope.result.value
}

async function hostStats(cookie) {
  const response = await fetch(`${origin}/__host/stats`, { headers: { cookie } })
  ok(response.status === 200, `stats answered ${response.status}`)
  return response.json()
}

// ---------------------------------------------------------------------------
// Minimal CDP client (mirrors tools/ui-acceptance.mjs)
// ---------------------------------------------------------------------------

async function launchChrome(userDataDir) {
  const chrome = spawn(
    CHROME,
    [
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
    ],
    { stdio: ['ignore', 'ignore', 'pipe'] },
  )
  chrome.stderr.on('data', () => {})

  let pageWs
  for (let attempt = 0; attempt < 150; attempt += 1) {
    try {
      const list = await (await fetch(`http://127.0.0.1:${DEBUG_PORT}/json/list`)).json()
      const page = list.find((target) => target.type === 'page' && target.webSocketDebuggerUrl)
      if (page !== undefined) {
        pageWs = page.webSocketDebuggerUrl
        break
      }
    } catch {
      /* not debuggable yet */
    }
    await sleep(100)
  }
  ok(pageWs !== undefined, 'Chrome DevTools endpoint never came up')

  const socket = new WebSocket(pageWs)
  const pending = new Map()
  let nextId = 1
  const consoleErrors = []
  const failedRequests = []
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
      const text = (message.params.args ?? []).map((argument) => argument.value ?? argument.description ?? '').join(' ')
      if (text.length > 0) consoleErrors.push(text.slice(0, 600))
    }
    if (message.method === 'Runtime.exceptionThrown') {
      const description = message.params?.exceptionDetails?.exception?.description ?? message.params?.exceptionDetails?.text ?? ''
      consoleErrors.push(`exception: ${String(description).slice(0, 600)}`)
    }
    if (message.method === 'Network.loadingFailed') {
      failedRequests.push({ url: message.params?.documentURL ?? '', error: message.params?.errorText ?? '' })
    }
    if (message.method === 'Network.responseReceived') {
      const status = message.params?.response?.status ?? 0
      if (status >= 400) failedRequests.push({ url: message.params.response.url, error: `HTTP ${status}` })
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
    failedRequests,
    close: async () => {
      try {
        await send('Browser.close')
      } catch {
        /* already gone */
      }
      try {
        socket.close()
      } catch {
        /* already closed */
      }
      chrome.kill()
      await sleep(300)
    },
  }
}

async function waitForValue(cdp, expression, timeoutMs, label) {
  const started = Date.now()
  for (;;) {
    const value = await cdp.evaluate(expression)
    if (value) return value
    if (Date.now() - started > timeoutMs) throw new Error(`timed out waiting for ${label}`)
    await sleep(150)
  }
}

async function key(cdp, name, code, vk, modifiers = 0) {
  const base = { key: name, code, windowsVirtualKeyCode: vk, nativeVirtualKeyCode: vk, modifiers }
  await cdp.send('Input.dispatchKeyEvent', { type: 'keyDown', ...base })
  await cdp.send('Input.dispatchKeyEvent', { type: 'keyUp', ...base })
}

// ---------------------------------------------------------------------------
// Stage 1: the restored state must be visible over the wire
// ---------------------------------------------------------------------------

const cookie = await mintCookie()
const list = await api(cookie, 'session/list', { _request: {} })
const items = list.items ?? []
ok(items.length >= 1, `the restarted Host restored no sessions: ${JSON.stringify(list)}`)

// Pick the Session that carries the seeded history (a previous headless run may
// have created extra Sessions in the same workspace).
let restored
let events
let history = ''
for (const item of items) {
  const page = await api(cookie, 'session/events', {
    request: { address: { kind: 'session', sessionId: item.sessionId }, maxMessages: 500 },
  })
  const text = (page.records ?? [])
    .filter((record) => record.event.type === 'user/message')
    .map((record) => (record.event.data.content ?? []).map((part) => part.text ?? '').join(''))
    .join('\n')
  if (text.includes(historyMarker)) {
    restored = item
    events = page
    history = text
    break
  }
}
ok(
  restored !== undefined,
  `no restored Session carries ${historyMarker}: ${items.map((item) => item.sessionId).join(', ')}`,
)
const sessionId = restored.sessionId
process.stdout.write(
  `[restart-ui] restored session ${sessionId} cwd=${restored.cwd} title=${JSON.stringify(restored.projections?.values?.title)}\n`,
)
const recordTypes = (events.records ?? []).map((record) => record.event.type)
ok(recordTypes.includes('user/message'), `the restored log has no user/message: ${recordTypes.join(',')}`)
ok(recordTypes.includes('turn/end'), `the restored log has no turn/end: ${recordTypes.join(',')}`)
process.stdout.write(`[restart-ui] restored records=${recordTypes.length}, historyBytes=${history.length}\n`)

// ---------------------------------------------------------------------------
// Stage 2: headless Chrome on the official shell
// ---------------------------------------------------------------------------

const chromeUserData = mkdtempSync(join(tmpdir(), 'restart-ui-chrome-'))
const chrome = await launchChrome(chromeUserData)
let liveStats
const before = await hostStats(cookie)

try {
  await chrome.send('Page.navigate', { url: `${origin}/?token=${encodeURIComponent(token)}` })

  await check('official shell boots on the restarted Host', async () => {
    const title = await waitForValue(chrome, 'document.title === "DeepSeek Harness" ? document.title : ""', 60_000, 'document.title')
    ok(title === 'DeepSeek Harness', `title was ${JSON.stringify(title)}`)
    await waitForValue(chrome, `document.querySelectorAll('[data-row-key^="workspace:"]').length > 0`, 30_000, 'workspace row')
    const location = await chrome.evaluate('location.href')
    ok(location === `${origin}/`, `the token redirect should land on /, got ${location}`)
  })

  await check('the first-run notice acknowledges through the restored settings', async () => {
    const present = await chrome.evaluate(`document.body.innerText.includes('预览版说明')`)
    if (present) {
      await chrome.evaluate(`(() => { for (const element of document.querySelectorAll('button')) { if ((element.innerText || '').trim() === '继续') { element.click(); return true } } return false })()`)
    }
    await waitForValue(chrome, 'document.body.innerText.includes("预览版说明") === false', 15_000, 'notice dismissal')
  })

  await check('the restored Session is in the sidebar', async () => {
    // Clicking a workspace row toggles expansion; normalise to expanded.
    await chrome.evaluate(`(() => { const row = document.querySelector('[data-row-key^="workspace:"]'); if (row) row.click(); return true })()`)
    await sleep(600)
    const afterFirstClick = await chrome.evaluate(`document.querySelectorAll('[data-row-key^="session:"]').length`)
    if (afterFirstClick === 0) {
      await chrome.evaluate(`(() => { const row = document.querySelector('[data-row-key^="workspace:"]'); if (row) row.click(); return true })()`)
      await sleep(400)
    }
    await waitForValue(chrome, `document.querySelectorAll('[data-row-key^="session:"]').length > 0`, 15_000, 'session rows')
    const rowKeys = await chrome.evaluate(`[...document.querySelectorAll('[data-row-key^="session:"]')].map((element) => element.getAttribute('data-row-key'))`)
    ok(
      rowKeys.includes(`session:${sessionId}`),
      `the restored session is not in the sidebar: ${rowKeys.slice(0, 6).join(', ')}`,
    )
  })

  await check('opening it shows the restored history', async () => {
    const clicked = await chrome.evaluate(`(() => {
      const row = document.querySelector('[data-row-key="session:${sessionId}"]');
      if (!row) return false;
      const label = [...row.querySelectorAll('span, div')].find((element) => (element.innerText || '').trim().length > 0 && element.querySelectorAll('*').length === 0);
      (label ?? row).click();
      return true;
    })()`)
    ok(clicked, 'the restored session row could not be selected')
    await key(chrome, 'Escape', 'Escape', 27)
    await sleep(500)
    const active = await waitForValue(
      chrome,
      `document.querySelector('[data-conversation-session]')?.getAttribute('data-conversation-session') === ${JSON.stringify(sessionId)} ? ${JSON.stringify(sessionId)} : ""`,
      20_000,
      'session selection',
    )
    ok(active === sessionId, 'selecting the resumed session did not open it')
    const text = await waitForValue(
      chrome,
      `(() => { const node = document.querySelector('[data-conversation-session]'); return node && node.innerText.includes(${JSON.stringify(historyMarker)}) ? node.innerText : '' })()`,
      30_000,
      'restored history in the conversation',
    )
    ok(text.includes(historyMarker), `the conversation does not show the restored prompt: ${text.slice(0, 300)}`)
  })

  const restoredShot = await chrome.send('Page.captureScreenshot', { format: 'png' })
  writeFileSync(join(artifacts, 'rust-host-restart.png'), Buffer.from(restoredShot.data, 'base64'))
  process.stdout.write(`[restart-ui] wrote ${join(artifacts, 'rust-host-restart.png')}\n`)

  await check('a new prompt still streams after the restart', async () => {
    const focused = await waitForValue(
      chrome,
      `(() => { const editor = document.querySelector('[contenteditable="true"]'); if (!editor) return false; editor.focus(); return document.activeElement === editor })()`,
      15_000,
      'composer focus',
    )
    ok(focused, 'the composer could not be focused')
    await chrome.send('Input.insertText', { text: PROMPT })
    await sleep(300)
    const typed = await chrome.evaluate(`document.querySelector('[contenteditable="true"]').innerText`)
    ok(typed.includes(STREAM_MARKER), `composer content is ${JSON.stringify(typed)}`)
    await key(chrome, 'Enter', 'Enter', 13)

    const started = Date.now()
    for (;;) {
      const state = await chrome.evaluate(`(() => {
        const conversation = document.querySelector('[data-conversation-session]');
        return { text: conversation ? conversation.innerText : '', active: conversation?.getAttribute('data-conversation-session') };
      })()`)
      const count = state.text.split(STREAM_MARKER).length - 1
      samples.push({ at: Date.now() - started, count, length: state.text.length })
      if (count >= 2) break
      if (Date.now() - started > 120_000) {
        throw new Error(`no streamed reply in 120s; samples=${JSON.stringify(samples.slice(-8))}; tail=${state.text.slice(-600)}`)
      }
      await sleep(30)
    }
    const growth = []
    for (const sample of samples) {
      if (growth.length === 0 || sample.length > growth[growth.length - 1].length) growth.push(sample)
    }
    const intermediate = growth.filter((sample) => sample.count < 2)
    process.stdout.write(
      `[restart-ui] streaming samples: ${JSON.stringify(samples.slice(0, 10))}\n[restart-ui] growth steps: ${growth.length}, intermediate: ${intermediate.length}, final length=${samples[samples.length - 1].length}\n`,
    )
    ok(growth.length >= 3, `the reply did not grow incrementally: ${JSON.stringify(growth)}`)
    ok(intermediate.length >= 1, `no intermediate streaming sample: ${JSON.stringify(growth)}`)
    liveStats = await hostStats(cookie)
    ok(
      (liveStats.assistantStreamFrames ?? 0) > (before.assistantStreamFrames ?? 0),
      `assistant-stream frame counter did not advance: before=${before.assistantStreamFrames} after=${liveStats.assistantStreamFrames}`,
    )
  })

  const streamedShot = await chrome.send('Page.captureScreenshot', { format: 'png' })
  writeFileSync(join(artifacts, 'rust-host-restart.png'), Buffer.from(streamedShot.data, 'base64'))

  await check('no fatal console error and no failed request', async () => {
    const fatal = chrome.consoleErrors.filter((line) =>
      /TypeError|ReferenceError|is not a function|Cannot read|session wire event|assistant stream|RemoteError|gateway\/internal/.test(line),
    )
    ok(fatal.length === 0, `fatal console errors: ${fatal.slice(0, 3).join(' | ')}`)
    const failedRequests = chrome.failedRequests.filter((request) => !/\/__host\//.test(request.url))
    ok(failedRequests.length === 0, `failed requests: ${failedRequests.slice(0, 4).map((request) => `${request.url} (${request.error})`).join(' | ')}`)
  })

  process.stdout.write(`[restart-ui] assertions: ${passed} passed, ${failed} failed\n`)
} finally {
  try {
    const stats = await hostStats(cookie)
    writeFileSync(
      join(artifacts, 'rust-host-restart-stats.json'),
      `${JSON.stringify(
        {
          at: new Date().toISOString(),
          url,
          sessionId,
          historyMarker,
          restoredRecords: events.records?.length ?? 0,
          passed,
          failed,
          failures,
          consoleErrors: chrome.consoleErrors,
          failedRequests: chrome.failedRequests,
          before,
          stats,
          samples,
        },
        null,
        2,
      )}\n`,
    )
  } catch (error) {
    process.stdout.write(`[restart-ui] could not write stats: ${error?.message ?? error}\n`)
  }
  await chrome.close()
}

if (failed > 0) process.exitCode = 1
