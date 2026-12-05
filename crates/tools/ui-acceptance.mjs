#!/usr/bin/env node
/**
 * Acceptance: the **official** DSH Web shell, served by the **Rust** host,
 * driven by headless Chrome.
 *
 * What is asserted:
 *  1. the composed `__DSH_BOOT__` document boots the official shell: title
 *     `DeepSeek Harness`, a workspace row in the sidebar, a `/`-capable
 *     composer, the model chip from the local catalogue, and the token
 *     redirect landing on `/`;
 *  2. the sidebar workspace expands to its session rows, including a Session
 *     created over the wire before boot;
 *  3. selecting that Session opens its conversation (`data-conversation-session`);
 *  4. a prompt typed into the composer is answered by the **real model** and
 *     the reply appears **incrementally** in the DOM (streaming), with the
 *     `assistant-stream` frame counter proving the live path was used;
 *  5. no fatal console error / failed request during the run.
 *
 * Usage:
 *   node tools/ui-acceptance.mjs --url http://127.0.0.1:47830 --token uitoken
 *
 * Artifacts: `artifacts/rust-host-ui.png`, `artifacts/rust-host-conversation.png`,
 * `artifacts/rust-host-ui-stats.json`.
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
const DEBUG_PORT = Number(process.env.CHROME_DEBUG_PORT ?? 9621)
const MARKER = 'RUST-UI-STREAM-9F3A'
const PROMPT = `请只回复这一行：${MARKER}`

function arg(name, fallback) {
  const index = process.argv.indexOf(name)
  return index >= 0 ? process.argv[index + 1] : fallback
}

const url = arg('--url', process.env.HOST_URL ?? 'http://127.0.0.1:47830')
const token = arg('--token', process.env.HOST_TOKEN ?? 'uitoken')
const origin = new URL(url).origin
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms))

let passed = 0
let failed = 0
const failures = []
/** Streaming samples of the conversation text (`{at,count,length}`). */
const samples = []

async function check(name, body) {
  try {
    await body()
    passed += 1
    process.stdout.write(`[rust-ui] PASS ${name}\n`)
  } catch (error) {
    failed += 1
    failures.push({ name, error: `${error?.stack ?? error}` })
    process.stdout.write(`[rust-ui] FAIL ${name}: ${error?.stack ?? error}\n`)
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
  const cookie = response.headers.getSetCookie().map((entry) => entry.split(';')[0]).join('; ')
  ok(cookie.includes('dsh-auth-'), `token exchange minted no cookie: ${cookie}`)
  return cookie
}

async function api(cookie, method, args) {
  const response = await fetch(`${origin}/api/${method}`, {
    method: 'POST',
    headers: { 'content-type': 'application/json', cookie },
    body: JSON.stringify({ type: 'client-request', rpcId: `rust-ui-${method}`, method, payload: { args } }),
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
// Minimal CDP client (same shape as packages/protocol-cli/test/host-c-ui.mjs)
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
      failedRequests.push({
        url: message.params?.documentURL ?? '',
        error: message.params?.errorText ?? '',
      })
    }
    if (message.method === 'Network.responseReceived') {
      const status = message.params?.response?.status ?? 0
      if (status >= 400) {
        failedRequests.push({ url: message.params.response.url, error: `HTTP ${status}` })
      }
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
// Stage 1: wire-only setup — one workspace session with a real turn
// ---------------------------------------------------------------------------

const cookie = await mintCookie()
const created = await api(cookie, 'session/create', { request: {} })
const sessionId = created.sessionId
process.stdout.write(`[rust-ui] local session ${sessionId}\n`)

await api(cookie, 'session/prompt', {
  request: {
    requestId: 'rust-ui-prewarm',
    sessionId,
    mode: 'queue',
    content: [{ type: 'text', text: '预热：请只回复 OK，不要调用任何工具。' }],
  },
})
{
  const deadline = Date.now() + 60_000
  for (;;) {
    const page = await api(cookie, 'session/events', { request: { address: { kind: 'session', sessionId } } })
    const settled = (page.records ?? []).some((record) => record.event.type === 'assistant/message')
    if (settled) break
    ok(Date.now() < deadline, 'the pre-warm turn never settled')
    await sleep(250)
  }
}
await api(cookie, 'session/rename', { request: { sessionId, title: 'Rust 本地会话' } })
process.stdout.write('[rust-ui] pre-warm turn settled, session renamed\n')

// ---------------------------------------------------------------------------
// Stage 2: headless Chrome against the official shell
// ---------------------------------------------------------------------------

const chromeUserData = mkdtempSync(join(tmpdir(), 'rust-ui-chrome-'))
const chrome = await launchChrome(chromeUserData)
let liveStats

try {
  liveStats = await hostStats(cookie)
  await chrome.send('Page.navigate', { url: `${origin}/?token=${encodeURIComponent(token)}` })

  await check('official shell boots: title and a workspace row', async () => {
    const title = await waitForValue(chrome, 'document.title === "DeepSeek Harness" ? document.title : ""', 60_000, 'document.title')
    ok(title === 'DeepSeek Harness', `title was ${JSON.stringify(title)}`)
    await waitForValue(chrome, `document.querySelectorAll('[data-row-key^="workspace:"]').length > 0`, 30_000, 'workspace row')
    const location = await chrome.evaluate('location.href')
    ok(location === `${origin}/`, `the token redirect should land on /, got ${location}`)
  })

  await check('the first-run notice acknowledges through the local settings writer', async () => {
    const present = await chrome.evaluate(`document.body.innerText.includes('预览版说明')`)
    if (present) {
      const clicked = await chrome.evaluate(`(() => { for (const element of document.querySelectorAll('button')) { if ((element.innerText || '').trim() === '继续') { element.click(); return true } } return false })()`)
      ok(clicked, 'the preview notice has no 继续 button')
    }
    const gone = await waitForValue(chrome, 'document.body.innerText.includes("预览版说明") === false', 15_000, 'notice dismissal')
    ok(gone === true, 'the preview notice did not dismiss')
    const stats = await hostStats(cookie)
    ok((stats.apiCalls['settings/mutate'] ?? 0) >= 1, `settings/mutate was not answered locally: ${JSON.stringify(stats.apiCalls)}`)
    const stored = await chrome.evaluate(`document.body.innerText.includes('暂时无法保存确认状态') === false`)
    ok(stored === true, 'the shell still shows the settings-save failure')
  })

  await check('the composer is the rich editor and the model chip resolves', async () => {
    const composer = await waitForValue(
      chrome,
      `(() => {
        if (document.querySelector('[contenteditable="true"]')) return 'contenteditable';
        const fallback = document.querySelector('textarea, [role="textbox"]');
        return fallback === null ? '' : 'fallback';
      })()`,
      20_000,
      'composer',
    )
    ok(composer === 'contenteditable', `composer form was ${composer}`)
    const model = await waitForValue(chrome, `document.body.innerText.includes('DeepSeek-V4.1-Flash')`, 20_000, 'model chip')
    ok(model === true, 'the model chip never resolved to the local catalogue default')
    const screen = await chrome.evaluate(`(() => ({
      title: document.title,
      url: location.href,
      workspaceRows: document.querySelectorAll('[data-row-key^="workspace:"]').length,
      sessionRows: document.querySelectorAll('[data-row-key^="session:"]').length,
      model: document.body.innerText.includes('DeepSeek-V4.1-Flash'),
    }))()`)
    process.stdout.write(`[rust-ui] first screen: ${JSON.stringify(screen)}\n`)
  })

  const firstShot = await chrome.send('Page.captureScreenshot', { format: 'png' })
  writeFileSync(join(artifacts, 'rust-host-ui.png'), Buffer.from(firstShot.data, 'base64'))
  process.stdout.write(`[rust-ui] wrote ${join(artifacts, 'rust-host-ui.png')}\n`)

  await check('the sidebar expands to the wire-created session row', async () => {
    // Get the workspace into the collapsed state, then expand it like a user.
    await chrome.evaluate(`(() => { const row = document.querySelector('[data-row-key^="workspace:"]'); if (row) row.click(); return true })()`)
    await sleep(600)
    const afterCollapse = await chrome.evaluate(`document.querySelectorAll('[data-row-key^="session:"]').length`)
    if (afterCollapse > 0) {
      await chrome.evaluate(`(() => { const row = document.querySelector('[data-row-key^="workspace:"]'); if (row) row.click(); return true })()`)
      await sleep(400)
    }
    await chrome.evaluate(`(() => {
      const row = document.querySelector('[data-row-key^="workspace:"]');
      if (!row) return false;
      const label = [...row.querySelectorAll('span, div')].find((element) => (element.innerText || '').trim().length > 0 && element.querySelectorAll('*').length === 0);
      (label ?? row).click();
      return true;
    })()`)
    const rows = await waitForValue(chrome, `document.querySelectorAll('[data-row-key^="session:"]').length`, 15_000, 'session rows')
    ok(rows > 0, 'the workspace did not reveal any session row')
    const rowKeys = await chrome.evaluate(`[...document.querySelectorAll('[data-row-key^="session:"]')].map((element) => element.getAttribute('data-row-key'))`)
    ok(
      rowKeys.includes(`session:${sessionId}`),
      `the wire-created session is not in the tree: ${rowKeys.slice(0, 5).join(', ')}`,
    )
    const clicked = await chrome.evaluate(`(() => {
      const row = document.querySelector('[data-row-key="session:${sessionId}"]');
      if (!row) return false;
      const label = [...row.querySelectorAll('span, div')].find((element) => (element.innerText || '').trim().length > 0 && element.querySelectorAll('*').length === 0);
      (label ?? row).click();
      return true;
    })()`)
    ok(clicked, 'the session row could not be selected')
    await key(chrome, 'Escape', 'Escape', 27)
    await sleep(300)
    const active = await waitForValue(
      chrome,
      `document.querySelector('[data-conversation-session]')?.getAttribute('data-conversation-session') === ${JSON.stringify(sessionId)} ? ${JSON.stringify(sessionId)} : ""`,
      15_000,
      'session selection',
    )
    ok(active === sessionId, 'selecting the session did not open it')
  })

  await check('a composer prompt is answered by the real model, streaming into the DOM', async () => {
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
    ok(typed.includes(MARKER), `composer content is ${JSON.stringify(typed)}`)
    await key(chrome, 'Enter', 'Enter', 13)

    const started = Date.now()
    let final = ''
    for (;;) {
      const state = await chrome.evaluate(`(() => {
        const conversation = document.querySelector('[data-conversation-session]');
        return { text: conversation ? conversation.innerText : '', active: conversation?.getAttribute('data-conversation-session') };
      })()`)
      const count = state.text.split(MARKER).length - 1
      samples.push({ at: Date.now() - started, count, length: state.text.length })
      final = state.text
      if (count >= 2) break
      if (Date.now() - started > 120_000) {
        throw new Error(
          `no assistant reply in 120s; samples=${JSON.stringify(samples.slice(-8))}; tail=${state.text.slice(-800)}`,
        )
      }
      await sleep(50)
    }
    const active = await chrome.evaluate(`document.querySelector('[data-conversation-session]').getAttribute('data-conversation-session')`)
    ok(active === sessionId, `conversation switched from ${sessionId} to ${active}`)

    // Streaming evidence: the conversation text length must have grown through
    // intermediate values (user message → partial assistant text → final text).
    const growth = []
    for (const sample of samples) {
      if (growth.length === 0 || sample.length > growth[growth.length - 1].length) growth.push(sample)
    }
    const intermediate = growth.filter((sample) => sample.count < 2)
    process.stdout.write(
      `[rust-ui] streaming samples: ${JSON.stringify(samples.slice(0, 8))}\n[rust-ui] growth steps: ${growth.length}, intermediate: ${intermediate.length}, final length=${samples[samples.length - 1].length}\n`,
    )
    ok(growth.length >= 3, `the reply did not grow incrementally: ${JSON.stringify(growth)}`)
    liveStats = await hostStats(cookie)
    ok(
      (liveStats.assistantStreamFrames ?? 0) > 0,
      `the host's assistant-stream frame counter is ${liveStats.assistantStreamFrames}`,
    )
    ok(final.includes(MARKER), 'the final conversation text lost the marker')
  })

  const conversationShot = await chrome.send('Page.captureScreenshot', { format: 'png' })
  writeFileSync(join(artifacts, 'rust-host-conversation.png'), Buffer.from(conversationShot.data, 'base64'))
  process.stdout.write(`[rust-ui] wrote ${join(artifacts, 'rust-host-conversation.png')}\n`)

  await check('the console carries no fatal error and no failed request', async () => {
    const fatal = chrome.consoleErrors.filter((line) =>
      /TypeError|ReferenceError|is not a function|Cannot read|session wire event|assistant stream|RemoteError|gateway\/internal/.test(line),
    )
    ok(fatal.length === 0, `fatal console errors: ${fatal.slice(0, 3).join(' | ')}`)
    const failed = chrome.failedRequests.filter((request) => !/\/__host\//.test(request.url))
    ok(failed.length === 0, `failed requests: ${failed.slice(0, 4).map((request) => `${request.url} (${request.error})`).join(' | ')}`)
  })

  const stats = await hostStats(cookie)
  process.stdout.write(`[rust-ui] assertions: ${passed} passed, ${failed} failed\n`)
  process.stdout.write(`[rust-ui] stats: ${JSON.stringify(stats)}\n`)
} finally {
  // Always leave the evidence behind, even when an assertion failed early.
  try {
    const stats = await hostStats(cookie)
    writeFileSync(
      join(artifacts, 'rust-host-ui-stats.json'),
      `${JSON.stringify(
        {
          at: new Date().toISOString(),
          url,
          sessionId,
          passed,
          failed,
          failures,
          consoleErrors: chrome.consoleErrors,
          failedRequests: chrome.failedRequests,
          stats,
          samples,
        },
        null,
        2,
      )}\n`,
    )
  } catch (error) {
    process.stdout.write(`[rust-ui] could not write stats: ${error?.message ?? error}\n`)
  }
  await chrome.close()
}

if (failed > 0) {
  process.exitCode = 1
}
