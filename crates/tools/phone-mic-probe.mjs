/**
 * Measure what the phone microphone actually hears inside the official WebView,
 * with and without echo cancellation.
 *
 *   node tools/phone-mic-probe.mjs --cdp http://127.0.0.1:9223 \
 *        --speak-wav ../voice-stream/test/speech-zh.wav
 *
 * Prints one JSON line per phase: baseline noise floor, then RMS during speaker
 * playback. This distinguishes "the WebView has no microphone" from "the
 * microphone hears silence because the speaker is too quiet or the capture is
 * echo-cancelled".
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
const speakWav = resolve(String(arg('speak-wav', '../voice-stream/test/speech-zh.wav')))
/** Sample the microphone without playing anything on the phone (external source). */
const external = arg('external', false) === true
const sleep = (ms) => new Promise((done) => setTimeout(done, ms))
const log = (label, value) => console.log(`${label} ${JSON.stringify(value)}`)

const targets = await (await fetch(`${cdp}/json/list`)).json()
const page = targets.find((target) => target.type === 'page')
if (!page) throw new Error('no page target')
const socket = new WebSocket(page.webSocketDebuggerUrl)
await new Promise((done, fail) => {
  socket.addEventListener('open', done, { once: true })
  socket.addEventListener('error', () => fail(new Error('cdp socket error')), { once: true })
})

let nextId = 0
const pending = new Map()
socket.addEventListener('message', (event) => {
  const message = JSON.parse(event.data)
  if (message.id === undefined) return
  const entry = pending.get(message.id)
  if (!entry) return
  pending.delete(message.id)
  message.error ? entry.reject(new Error(JSON.stringify(message.error))) : entry.resolve(message.result)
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
log('page', page.url)

const base64 = readFileSync(speakWav).toString('base64')
await evaluate(`(() => {
  document.getElementById('dsh-mic-probe-audio')?.remove()
  const audio = document.createElement('audio')
  audio.id = 'dsh-mic-probe-audio'
  audio.src = 'data:audio/wav;base64,${base64}'
  audio.volume = 1
  document.body.appendChild(audio)
  return true
})()`)

async function measure(label, constraints) {
  const started = await evaluate(`(async () => {
    try {
      window.__micProbe?.stream?.getTracks().forEach((track) => track.stop())
      clearInterval(window.__micProbe?.timer)
      const stream = await navigator.mediaDevices.getUserMedia({ audio: ${JSON.stringify(constraints)} })
      const context = new AudioContext()
      await context.resume()
      const analyser = context.createAnalyser()
      analyser.fftSize = 2048
      context.createMediaStreamSource(stream).connect(analyser)
      const buffer = new Float32Array(analyser.fftSize)
      const probe = { stream, context, analyser, samples: [], timer: 0 }
      probe.timer = setInterval(() => {
        analyser.getFloatTimeDomainData(buffer)
        let sum = 0
        for (const sample of buffer) sum += sample * sample
        probe.samples.push(Math.sqrt(sum / buffer.length))
      }, 100)
      window.__micProbe = probe
      const track = stream.getAudioTracks()[0]
      return {
        ok: true,
        label: track?.label ?? null,
        settings: track?.getSettings?.() ?? null
      }
    } catch (error) {
      return { ok: false, reason: String(error) }
    }
  })()`)
  log(`${label}-capture`, started)
  if (!started.ok) return null

  await sleep(1400)
  const baseline = await evaluate(`(() => {
    const probe = window.__micProbe
    const samples = probe.samples.slice()
    probe.samples.length = 0
    const peak = samples.length ? Math.max(...samples) : 0
    const mean = samples.length ? samples.reduce((a, b) => a + b, 0) / samples.length : 0
    return { count: samples.length, peak, mean }
  })()`)
  log(`${label}-baseline`, baseline)

  const played = external
    ? 'external-source'
    : await evaluate(`(() => {
    const audio = document.getElementById('dsh-mic-probe-audio')
    audio.currentTime = 0
    return audio.play().then(() => true, (error) => String(error))
  })()`)
  log(`${label}-play`, played)
  await sleep(external ? 6000 : 4000)
  const during = await evaluate(`(() => {
    const probe = window.__micProbe
    const samples = probe.samples.slice()
    probe.samples.length = 0
    const peak = samples.length ? Math.max(...samples) : 0
    const mean = samples.length ? samples.reduce((a, b) => a + b, 0) / samples.length : 0
    return {
      count: samples.length,
      peak,
      mean,
      audible: samples.filter((value) => value > 0.01).length,
      currentTime: document.getElementById('dsh-mic-probe-audio')?.currentTime ?? null
    }
  })()`)
  log(`${label}-during`, during)

  await evaluate(`(() => {
    const probe = window.__micProbe
    if (probe) {
      clearInterval(probe.timer)
      probe.stream?.getTracks().forEach((track) => track.stop())
      probe.context?.close?.()
      window.__micProbe = null
    }
    return true
  })()`)
  return during
}

const plain = await measure('plain', { echoCancellation: false, noiseSuppression: false })
const cancelled = await measure('aec', { echoCancellation: true, noiseSuppression: true })
socket.close()
console.log(`RESULT ${JSON.stringify({ plain, cancelled })}`)
process.exit(0)
