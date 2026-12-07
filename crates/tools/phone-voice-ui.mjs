/**
 * Drive the **official UI's** voice input on the phone through WebView CDP.
 *
 *   node tools/phone-voice-ui.mjs --cdp http://127.0.0.1:9223 \
 *        [--speak-wav ../voice-stream/test/speech-short.wav] [--timeout 45]
 *
 * It finds the Host page in the WebView, snapshots the voice-stream plugin's
 * DOM (`[data-voice-stream]`), clicks the plugin's own microphone button (a real
 * click, not a synthetic call into the plugin), optionally plays a speech WAV
 * out of the phone speaker through an `<audio>` element so the microphone has
 * something to hear, and then polls the composer draft until text lands.
 *
 * Prints one JSON line per step so a shell wrapper can tee it as evidence.
 */
import { readFileSync } from 'node:fs'
import { resolve } from 'node:path'

function arg(name, fallback) {
  const index = process.argv.indexOf(`--${name}`)
  if (index === -1) return fallback
  const value = process.argv[index + 1]
  return value === undefined || value.startsWith('--') ? true : value
}

const cdp = arg('cdp', 'http://127.0.0.1:9223')
const speakWav = arg('speak-wav', '')
/**
 * Test harness only: force `echoCancellation:false` on the page's
 * `getUserMedia`. Needed because the only acoustic source an automated run has
 * is the phone's **own speaker**, and the platform AEC (which the plugin
 * requests, correctly, for real users) cancels exactly that. See
 * `tools/phone-mic-probe.mjs` for the measurement.
 */
const relaxAec = arg('relax-aec', false) === true
const timeoutMs = Number(arg('timeout', 45)) * 1000
const sleep = (ms) => new Promise((done) => setTimeout(done, ms))
const log = (label, value) => console.log(`${label} ${JSON.stringify(value)}`)

const targets = await (await fetch(`${cdp}/json/list`)).json()
log('targets', targets.map((target) => ({ type: target.type, url: target.url, title: target.title })))
const page =
  targets.find((target) => target.type === 'page' && String(target.url).includes('127.0.0.1')) ??
  targets.find((target) => target.type === 'page')
if (!page) throw new Error('no page target in the WebView')

const socket = new WebSocket(page.webSocketDebuggerUrl)
await new Promise((done, fail) => {
  socket.addEventListener('open', done, { once: true })
  socket.addEventListener('error', () => fail(new Error('cdp socket error')), { once: true })
})

let nextId = 0
const pending = new Map()
const consoleErrors = []
socket.addEventListener('message', (event) => {
  const message = JSON.parse(event.data)
  if (message.id !== undefined) {
    const entry = pending.get(message.id)
    if (entry) {
      pending.delete(message.id)
      message.error ? entry.reject(new Error(JSON.stringify(message.error))) : entry.resolve(message.result)
    }
    return
  }
  if (message.method === 'Runtime.consoleAPICalled' && message.params.type === 'error') {
    consoleErrors.push(message.params.args.map((item) => item.value ?? item.description ?? '').join(' '))
  }
  if (message.method === 'Runtime.exceptionThrown') {
    consoleErrors.push(message.params.exceptionDetails?.text ?? 'exception')
  }
})

const send = (method, params = {}) =>
  new Promise((done, fail) => {
    const id = ++nextId
    pending.set(id, { resolve: done, reject: fail })
    socket.send(JSON.stringify({ id, method, params }))
  })

const evaluate = async (expression) => {
  const result = await send('Runtime.evaluate', {
    expression,
    awaitPromise: true,
    returnByValue: true,
    userGesture: true
  })
  if (result.exceptionDetails) {
    throw new Error(result.exceptionDetails.text + ': ' + (result.exceptionDetails.exception?.description ?? ''))
  }
  return result.result?.value
}

await send('Runtime.enable')
await send('Page.enable')

const snapshot = () =>
  evaluate(`(() => {
    const trigger = document.querySelector('[data-voice-stream="trigger"]')
    const activity = document.querySelector('[data-voice-stream="activity"]')
    const editor = document.querySelector('[contenteditable="true"]')
    const labels = [...document.querySelectorAll('button,[role="button"]')]
      .map((node) => (node.getAttribute('aria-label') || node.innerText || '').trim())
      .filter((label) => label.length > 0)
      .slice(0, 40)
    return {
      url: location.href,
      trigger: trigger ? { label: trigger.getAttribute('aria-label') } : null,
      phase: activity ? activity.getAttribute('data-voice-activity') : null,
      status: activity ? activity.innerText : null,
      draft: editor ? editor.innerText : null,
      debug: globalThis.__dshVoiceStreamDebug ?? null,
      labels
    }
  })()`)

// Start from a clean mount: a previous click leaves the plugin in `feedback`
// (it shows the error row instead of the microphone button) until it remounts.
await send('Page.reload', { ignoreCache: false })
let initial = null
const mountDeadline = Date.now() + 30_000
while (Date.now() < mountDeadline) {
  await sleep(1000)
  initial = await snapshot()
  if (initial.trigger || initial.phase === 'listening') break
}
log('initial', initial)
if (!initial.trigger) {
  console.error('FAIL: the voice-stream trigger is not in the page')
  socket.close()
  process.exit(2)
}

// Optional speaker source: an <audio> element inside the same page, so the only
// thing between the WAV and the microphone is the phone's speaker + AEC.
if (speakWav) {
  const absolute = resolve(String(speakWav))
  const base64 = readFileSync(absolute).toString('base64')
  const prepared = await evaluate(`(() => {
    document.getElementById('dsh-voice-probe-audio')?.remove()
    const audio = document.createElement('audio')
    audio.id = 'dsh-voice-probe-audio'
    audio.src = 'data:audio/wav;base64,${base64}'
    audio.volume = 1
    audio.preload = 'auto'
    document.body.appendChild(audio)
    return { duration: audio.duration, readyState: audio.readyState }
  })()`)
  log('audio-prepared', { file: absolute, ...prepared })
}

if (relaxAec) {
  const patched = await evaluate(`(() => {
    const devices = navigator.mediaDevices
    if (!devices) return false
    if (devices.__dshProbePatched) return true
    const original = devices.getUserMedia.bind(devices)
    devices.getUserMedia = (constraints = {}) => {
      const requested = typeof constraints.audio === 'object' ? constraints.audio : {}
      return original({
        ...constraints,
        audio: { ...requested, echoCancellation: false, noiseSuppression: false, autoGainControl: false }
      })
    }
    devices.__dshProbePatched = true
    return true
  })()`)
  log('aec-relaxed', patched)
}

const clicked = await evaluate(`(() => {
  const trigger = document.querySelector('[data-voice-stream="trigger"]')
  if (!trigger) return false
  trigger.click()
  return true
})()`)
log('clicked', clicked)

// Play into the phone's speaker only after the plugin has switched to capture,
// so the utterance lands inside the recording window.
if (speakWav) {
  await sleep(800)
  const playable = await evaluate(`(() => {
    const audio = document.getElementById('dsh-voice-probe-audio')
    if (!audio) return { ok: false, reason: 'missing' }
    return audio.play().then(
      () => ({ ok: true, duration: audio.duration }),
      (error) => ({ ok: false, reason: String(error) })
    )
  })()`)
  log('audio-play', playable)
}

let final = null
const deadline = Date.now() + timeoutMs
let sawListening = false
for (let second = 1; Date.now() < deadline; second += 1) {
  await sleep(1000)
  const state = await snapshot()
  if (second % 2 === 0 || state.phase === 'feedback') {
    log(`t+${second}s`, { phase: state.phase, status: state.status, draft: state.draft })
  }
  if (state.phase === 'listening' || state.phase === 'requesting') sawListening = true
  if (state.draft && state.draft.trim().length > 0 && state.phase === null) {
    final = state
    break
  }
  if (state.phase === 'feedback' && state.status) {
    final = state
    break
  }
  final = state
}

log('final', {
  phase: final?.phase ?? null,
  status: final?.status ?? null,
  draft: final?.draft ?? null,
  debug: final?.debug ?? null,
  sawListening
})
log('console-errors', consoleErrors.slice(-10))
socket.close()

const draft = (final?.draft ?? '').trim()
if (draft.length > 0) {
  console.log(`PASS: the official UI put text in the composer: ${JSON.stringify(draft)}`)
  process.exit(0)
}
console.error('FAIL: no transcript reached the composer')
process.exit(3)
