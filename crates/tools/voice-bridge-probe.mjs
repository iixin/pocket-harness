/**
 * Probe the Rust Host's `/voice-stream/ws` bridge with real speech.
 *
 *   node tools/voice-bridge-probe.mjs --url ws://127.0.0.1:18081/voice-stream/ws \
 *        --wav ../voice-stream/test/speech-zh.wav [--fast] [--timeout 40]
 *
 * Speaks a 16 kHz mono PCM16 WAV into the same protocol the official
 * voice-stream plugin uses (binary PCM frames, then `{"kind":"finish"}`) and
 * prints every DashScope event the Host relays back. Exits non-zero when no
 * final sentence arrives.
 *
 * This never needs the DashScope key: the Host owns it.
 */
import { readFileSync } from 'node:fs'
import { resolve } from 'node:path'

function arg(name, fallback) {
  const index = process.argv.indexOf(`--${name}`)
  if (index === -1) return fallback
  const value = process.argv[index + 1]
  return value === undefined || value.startsWith('--') ? true : value
}

const url = arg('url', 'ws://127.0.0.1:18081/voice-stream/ws')
const wavPath = resolve(arg('wav', '../voice-stream/test/speech-zh.wav'))
const fast = arg('fast', false) === true
const timeoutMs = Number(arg('timeout', 45)) * 1000
const chunkBytes = 3200 // 100 ms of 16 kHz mono PCM16

const sleep = (ms) => new Promise((done) => setTimeout(done, ms))

function readWav(path) {
  const buffer = readFileSync(path)
  if (buffer.toString('ascii', 0, 4) !== 'RIFF' || buffer.toString('ascii', 8, 12) !== 'WAVE') {
    throw new Error(`${path}: not a RIFF/WAVE file`)
  }
  let offset = 12
  let format
  let data
  while (offset + 8 <= buffer.length) {
    const id = buffer.toString('ascii', offset, offset + 4)
    const size = buffer.readUInt32LE(offset + 4)
    const body = offset + 8
    if (id === 'fmt ') {
      format = {
        code: buffer.readUInt16LE(body),
        channels: buffer.readUInt16LE(body + 2),
        rate: buffer.readUInt32LE(body + 4),
        bits: buffer.readUInt16LE(body + 14)
      }
    } else if (id === 'data') {
      data = buffer.subarray(body, Math.min(body + size, buffer.length))
    }
    offset = body + size + (size % 2)
  }
  if (!format || !data) throw new Error(`${path}: missing fmt/data chunk`)
  if (format.code !== 1 || format.channels !== 1 || format.bits !== 16 || format.rate !== 16000) {
    throw new Error(
      `${path}: need 16 kHz mono PCM16, got code=${format.code} channels=${format.channels}` +
        ` rate=${format.rate} bits=${format.bits}`
    )
  }
  return data
}

const pcm = readWav(wavPath)
console.log(`wav ${wavPath} pcm=${pcm.length} bytes (${(pcm.length / 32000).toFixed(2)} s)`)
console.log(`ws  ${url}`)

const socket = new WebSocket(url)
socket.binaryType = 'arraybuffer'
const sentences = []
const partials = []
const events = []
const errors = []
let started = false
let finished = false

const closed = new Promise((done) => {
  socket.addEventListener('close', (event) => {
    console.log(`close code=${event.code} reason=${event.reason || ''}`)
    done()
  })
})

socket.addEventListener('error', () => console.log('socket error'))
socket.addEventListener('message', (message) => {
  if (typeof message.data !== 'string') return
  let payload
  try {
    payload = JSON.parse(message.data)
  } catch {
    return
  }
  if (payload.kind === 'state') {
    started = payload.state === 'started'
    console.log(`state ${payload.state}`)
    return
  }
  if (payload.kind === 'error') {
    errors.push(String(payload.message ?? ''))
    console.log(`error ${payload.message}`)
    return
  }
  if (payload.kind !== 'asr') return
  const event = payload.event
  const name = event?.header?.event
  events.push(name)
  if (name === 'result-generated') {
    const sentence = event.payload?.output?.sentence
    if (!sentence || sentence.heartbeat === true) return
    const text = typeof sentence.text === 'string' ? sentence.text : ''
    if (!text) return
    if (sentence.sentence_end === true) {
      sentences.push(text)
      console.log(`final   ${text}`)
    } else {
      partials.push(text)
      console.log(`partial ${text}`)
    }
    return
  }
  console.log(`event ${name}`)
  if (name === 'task-finished' || name === 'task-failed') {
    finished = true
    if (name === 'task-failed') {
      errors.push(JSON.stringify(event?.payload ?? {}))
    }
  }
})

await new Promise((done, fail) => {
  socket.addEventListener('open', done, { once: true })
  socket.addEventListener('error', () => fail(new Error('websocket never opened')), { once: true })
})

// Wait for `task-started` (the Host buffers audio until then, exactly like the
// desktop bridge), then stream at wall-clock speed like the browser does.
const startDeadline = Date.now() + 12000
while (!started && Date.now() < startDeadline && !finished) await sleep(50)
if (!started) console.log('warning: no task-started yet; streaming anyway (Host buffers)')

for (let offset = 0; offset < pcm.length; offset += chunkBytes) {
  const end = Math.min(offset + chunkBytes, pcm.length)
  socket.send(pcm.subarray(offset, end))
  if (!fast) await sleep(100)
}
console.log('audio sent; finish')
socket.send(JSON.stringify({ kind: 'finish' }))

const deadline = Date.now() + timeoutMs
while (!finished && Date.now() < deadline) await sleep(100)
await Promise.race([closed, sleep(3000)])

const text = sentences.join('')
console.log(`events=${events.length} ${JSON.stringify([...new Set(events)])}`)
console.log(`errors=${JSON.stringify(errors)}`)
console.log(`TRANSCRIPT=${JSON.stringify(text)}`)
if (text.length === 0) {
  console.error('FAIL: the bridge returned no final sentence')
  process.exit(1)
}
console.log('PASS: real speech transcribed through the Host bridge')
process.exit(0)
