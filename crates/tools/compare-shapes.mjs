#!/usr/bin/env node
/**
 * Event-shape comparison: **JS reference vs Rust implementation**.
 *
 * Inputs
 *  - JS side: driven live from `packages/protocol-cli/src/host/turns.mjs` (see
 *    `js-reference-shapes.mjs`) — the real reference code, not a copy.
 *  - Rust side: `tools/out/rust-echo.jsonl` + `tools/out/rust-echo.meta.json`,
 *    produced by `cargo run --example dump_events` inside the build container.
 *
 * What is asserted
 *  1. `seq` is a real contiguous counter in both logs;
 *  2. the JS type sequence is an order-preserving subsequence of the Rust type
 *     sequence (the Rust port adds streaming/tool events, so it is a superset);
 *  3. required order `turn/start < user/message < assistant/message < turn/end`
 *     holds in both;
 *  4. every JS event type's **field tree** equals the Rust one (values of
 *     volatile fields ignored, everything else compared key-by-key);
 *  5. key values match: turn numbers, message text, roles, source kinds,
 *     `turn/end.reason.kind`, `surfaceOp`;
 *  6. `session/follow` snapshot / projections / summary field trees match;
 *  7. Rust-only event types (`assistant/chunk`, `tool/call`, `tool/result`) match
 *     the field trees the contract documents (checked against a table below).
 *
 * Deviations are printed with a reason. Exit code 0 = all assertions passed.
 */

import { readFileSync, existsSync } from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'

import { collectReference, REFERENCE_MODULE } from './js-reference-shapes.mjs'

const here = path.dirname(fileURLToPath(import.meta.url))
const OUT_DIR = path.resolve(here, 'out')
const RUST_EVENTS = path.join(OUT_DIR, 'rust-echo.jsonl')
const RUST_META = path.join(OUT_DIR, 'rust-echo.meta.json')
const RUST_TOOLS_EVENTS = path.join(OUT_DIR, 'rust-tools.jsonl')
const PROMPT = 'compare-shapes: hello'

/** Fields whose values are volatile between runs (still shape-compared). */
const VOLATILE_KEYS = new Set([
  'seq',
  'time',
  'ts',
  'id',
  'rpcId',
  'attemptId',
  'requestId',
  'callId',
  'toolCallId',
  'createdAt',
  'updatedAt',
  'asOfSeq',
  'cursor',
  'durationMs',
  'startedAt',
])

const REQUIRED_ORDER = ['turn/start', 'user/message', 'assistant/message', 'turn/end']

/**
 * Field trees for the Rust-only events, taken from
 * `dispatch/PROTOCOL-CONTRACT.md` §7 (event payloads) and
 * `packages/protocol-cli/src/format.mjs::summarizeRecord` (tool/call, tool/result readers).
 * `"text?"` etc. mean the key exists in the source but may be absent at runtime.
 */
const CONTRACT_SHAPES = {
  'assistant/chunk': {
    turn: 'number',
    step: 'number',
    attemptId: 'string',
    revision: 'number',
    delta: { type: 'string', text: 'string' },
  },
  'tool/call': {
    turn: 'number',
    step: 'number',
    callId: 'string',
    name: 'string',
    arguments: 'string',
  },
  'tool/result': {
    turn: 'number',
    step: 'number',
    message: {
      role: 'string',
      toolCallId: 'string',
      content: [{ type: 'string', text: 'string' }],
      isError: 'boolean',
    },
    meta: { durationMs: 'number' },
  },
}

/** Field tree of a JSON value: sorted key -> subtree, arrays as `[elementTree]`. */
function shapeOf(value) {
  if (Array.isArray(value)) {
    if (value.length === 0) return 'EMPTY_ARRAY'
    const first = value[0]
    const isObject = first !== null && typeof first === 'object' && !Array.isArray(first)
    return [isObject || Array.isArray(first) ? shapeOf(first) : typeof first]
  }
  if (value !== null && typeof value === 'object') {
    /** @type {Record<string, unknown>} */
    const out = {}
    for (const key of Object.keys(value).sort()) {
      out[key] = shapeOf(value[key])
    }
    return out
  }
  return typeof value
}

function isObjectShape(shape) {
  return shape !== null && typeof shape === 'object' && !Array.isArray(shape) && shape !== 'EMPTY_ARRAY'
}

/** Human-readable differences between two field trees. */
function diffShapes(expected, actual, pathName = '', out = []) {
  if (typeof expected === 'string' && typeof actual !== 'string') {
    out.push(`${pathName || '<root>'}: expected ${expected}, got ${JSON.stringify(actual)}`)
    return out
  }
  if (typeof actual === 'string' && typeof expected !== 'string') {
    out.push(`${pathName || '<root>'}: expected ${JSON.stringify(expected)}, got ${actual}`)
    return out
  }
  if (typeof expected === 'string' && typeof actual === 'string') {
    if (expected !== actual) {
      out.push(`${pathName || '<root>'}: expected ${expected}, got ${actual}`)
    }
    return out
  }
  if (Array.isArray(expected) || Array.isArray(actual)) {
    if (!Array.isArray(expected) || !Array.isArray(actual)) {
      out.push(`${pathName || '<root>'}: array vs non-array`)
      return out
    }
    if (expected.length === 0 || actual.length === 0) {
      if (expected.length !== actual.length) {
        out.push(
          `${pathName || '<root>'}: array emptiness differs (expected ${expected.length}, got ${actual.length})`
        )
      }
      return out
    }
    return diffShapes(expected[0], actual[0], `${pathName}[]`, out)
  }
  const expectedKeys = Object.keys(expected)
  const actualKeys = Object.keys(actual)
  for (const key of expectedKeys) {
    if (!(key in actual)) {
      out.push(`${pathName}.${key}`.replace(/^\./, '') + ': missing in actual')
      continue
    }
    diffShapes(expected[key], actual[key], `${pathName}.${key}`.replace(/^\./, ''), out)
  }
  for (const key of actualKeys) {
    if (!(key in expected)) {
      out.push(`${pathName}.${key}`.replace(/^\./, '') + ': extra in actual')
    }
  }
  return out
}

/** Normalize one value: volatile *values* become a placeholder, shapes are kept. */
function normalize(value, pathName = '') {
  if (Array.isArray(value)) {
    return value.map((item) => normalize(item, `${pathName}[]`))
  }
  if (value !== null && typeof value === 'object') {
    /** @type {Record<string, unknown>} */
    const out = {}
    for (const [key, item] of Object.entries(value)) {
      out[key] = VOLATILE_KEYS.has(key) ? '<volatile>' : normalize(item, `${pathName}.${key}`)
    }
    return out
  }
  return value
}

/** Keys present in `actual` but missing from `expected` (contract superset check). */
function checkAgainstContract(contract, actual, pathName = '', out = []) {
  if (Array.isArray(contract)) {
    if (!Array.isArray(actual)) {
      out.push(`${pathName}: expected an array, got ${typeof actual}`)
      return out
    }
    if (actual.length > 0) return checkAgainstContract(contract[0], actual[0], `${pathName}[]`, out)
    return out
  }
  if (contract !== null && typeof contract === 'object') {
    if (actual === null || typeof actual !== 'object' || Array.isArray(actual)) {
      out.push(`${pathName}: expected an object, got ${Array.isArray(actual) ? 'array' : typeof actual}`)
      return out
    }
    for (const [key, subtree] of Object.entries(contract)) {
      if (!(key in actual)) {
        out.push(`${pathName}.${key}`.replace(/^\./, '') + ': missing')
        continue
      }
      checkAgainstContract(subtree, actual[key], `${pathName}.${key}`.replace(/^\./, ''), out)
    }
    return out
  }
  if (typeof contract === 'string') {
    const type = Array.isArray(actual) ? 'array' : actual === null ? 'null' : typeof actual
    if (type !== contract) {
      out.push(`${pathName}: expected ${contract}, got ${type}`)
    }
  }
  return out
}

function loadRustEvents() {
  if (!existsSync(RUST_EVENTS)) {
    throw new Error(
      `missing ${RUST_EVENTS}\n` +
        'run the kernel example in the container first:\n' +
        '  cargo run --example dump_events -- --mode echo --out tools/out/rust-echo.jsonl'
    )
  }
  return readEventsFile(RUST_EVENTS)
}

function readEventsFile(file) {
  return readFileSync(file, 'utf8')
    .split('\n')
    .filter((line) => line.trim().length > 0)
    .map((line) => JSON.parse(line))
}

/** The tool-loop log is only used to validate the tool/call + tool/result shapes. */
function loadToolEvents() {
  return existsSync(RUST_TOOLS_EVENTS) ? readEventsFile(RUST_TOOLS_EVENTS) : []
}

function loadRustMeta() {
  if (!existsSync(RUST_META)) throw new Error(`missing ${RUST_META}`)
  return JSON.parse(readFileSync(RUST_META, 'utf8'))
}

/** Is `expected` an order-preserving subsequence of `actual`? */
function isSubsequence(expected, actual) {
  let index = 0
  for (const item of actual) {
    if (index < expected.length && expected[index] === item) index += 1
  }
  return index === expected.length
}

function firstOf(events, type) {
  return events.find((event) => event.type === type)
}

const REASONS = {
  'assistant/chunk':
    'JS reference emits no streaming deltas (fixed 180 ms echo, assistantStream revision 0). Rust streams the real model output and records each delta as an event; real DSH carries this payload in `assistant-stream` mux frames with `frame.type === "chunk"` (contract §7), not as a session event.',
  'tool/call':
    'JS reference does no tool execution (deliberately "not an Agent Host"). Rust runs a tool loop; fields follow contract §7 `{turn,step,callId,name,arguments:string}` and `format.mjs::summarizeRecord`.',
  'tool/result':
    'Same as tool/call: Rust executes tools and records results; fields follow contract §7 `{turn,step,message,error?,meta?}` with `message.content` read by `format.mjs`.',
}

const problems = []
const deviations = []

function check(condition, message) {
  if (!condition) problems.push(message)
}

function main() {
  if (!existsSync(REFERENCE_MODULE)) {
    console.error(`JS reference module missing: ${REFERENCE_MODULE}`)
    process.exit(2)
  }
  const rust = loadRustEvents()
  const rustMeta = loadRustMeta()
  const rustTools = loadToolEvents()
  return collectReference({ prompt: PROMPT }).then((reference) => {
    const js = reference.events
    const jsTypes = js.map((event) => event.type)
    const rustTypes = rust.map((event) => event.type)

    console.log(`reference: ${path.relative(process.cwd(), REFERENCE_MODULE)} (live import)`)
    console.log(`prompt   : ${JSON.stringify(PROMPT)}`)
    console.log(`js events: ${js.length}, rust events: ${rust.length}\n`)

    // 1. real, contiguous seq in both.
    for (const [name, events] of [
      ['js', js],
      ['rust', rust],
    ]) {
      events.forEach((event, index) => {
        check(event.seq === index, `${name}: seq ${event.seq} at index ${index} is not contiguous`)
        check(typeof event.time === 'number' && event.time > 0, `${name}: event ${index} has no time`)
        check(typeof event.data === 'object', `${name}: event ${index} has no data object`)
      })
    }

    // 2/3. type sequences.
    console.log('== type sequence ==')
    console.log(`JS  : ${jsTypes.join(' → ')}`)
    console.log(`RUST: ${rustTypes.join(' → ')}`)
    check(
      isSubsequence(jsTypes, rustTypes),
      `JS type sequence is not an order-preserving subsequence of the Rust sequence\n  JS  : ${jsTypes.join(',')}\n  RUST: ${rustTypes.join(',')}`
    )
    for (const required of [REQUIRED_ORDER]) {
      const positions = required.map((type) => rustTypes.indexOf(type))
      check(
        positions.every((position) => position >= 0),
        `rust is missing a required type of ${required.join(' → ')}`
      )
      check(
        positions.every((position, index) => index === 0 || positions[index - 1] < position),
        `rust order is wrong for ${required.join(' → ')}`
      )
    }
    const rustOnly = [...new Set(rustTypes.filter((type) => !jsTypes.includes(type)))]
    const jsOnly = [...new Set(jsTypes.filter((type) => !rustTypes.includes(type)))]
    for (const type of rustOnly) {
      deviations.push({ type, kind: 'rust-only', reason: REASONS[type] ?? 'not documented' })
      check(REASONS[type] !== undefined, `undocumented Rust-only event type: ${type}`)
    }
    for (const type of jsOnly) {
      problems.push(`JS type missing from the Rust log: ${type}`)
    }
    console.log(`rust-only types: ${rustOnly.length ? rustOnly.join(', ') : '(none)'}`)
    console.log(`js-only types  : ${jsOnly.length ? jsOnly.join(', ') : '(none)'}`)
    if (rustTools.length > 0) {
      console.log(`TOOLS: ${rustTools.map((event) => event.type).join(' → ')}`)
    }
    console.log('')

    // 4. field trees per JS event type.
    console.log('== field trees (values of volatile keys ignored) ==')
    for (const type of new Set(jsTypes)) {
      const jsEvent = js.find((event) => event.type === type)
      const rustEvent = rust.find((event) => event.type === type)
      if (!rustEvent) {
        problems.push(`rust has no ${type} event to compare`)
        continue
      }
      const differences = diffShapes(
        shapeOf(normalize(jsEvent)),
        shapeOf(normalize(rustEvent)),
        ''
      )
      if (differences.length === 0) {
        console.log(`  ${type.padEnd(22)} OK`)
      } else {
        console.log(`  ${type.padEnd(22)} DIFF`)
        for (const difference of differences) {
          console.log(`    · ${difference}`)
          problems.push(`${type}: ${difference}`)
        }
      }
    }

    // 5. key values.
    console.log('\n== key values ==')
    const jsUser = firstOf(js, 'user/message')
    const rustUser = firstOf(rust, 'user/message')
    check(jsUser.data.role === rustUser.data.role, 'user/message role differs')
    check(
      jsUser.data.content[0]?.text === rustUser.data.content[0]?.text,
      `user/message text differs: ${jsUser.data.content[0]?.text} vs ${rustUser.data.content[0]?.text}`
    )
    check(
      jsUser.data.source?.kind === rustUser.data.source?.kind,
      'user/message source.kind differs'
    )
    check(jsUser.surfaceOp === rustUser.surfaceOp, 'user/message surfaceOp differs')

    const jsAssistant = firstOf(js, 'assistant/message')
    const rustAssistant = firstOf(rust, 'assistant/message')
    check(
      jsAssistant.data.message.content[0]?.text === rustAssistant.data.message.content[0]?.text,
      'assistant/message text differs'
    )
    check(
      jsAssistant.data.message.source?.kind === rustAssistant.data.message.source?.kind,
      'assistant/message source.kind differs'
    )
    check(
      jsAssistant.data.message.source?.provider === rustAssistant.data.message.source?.provider,
      'assistant/message provider differs'
    )
    check(
      jsAssistant.data.message.source?.model === rustAssistant.data.message.source?.model,
      'assistant/message model differs'
    )
    check(jsAssistant.data.stream?.length === 0, 'JS assistant/message.stream is not empty')
    check(rustAssistant.data.stream?.length === 0, 'Rust assistant/message.stream is not empty')
    check(
      jsAssistant.surfaceOp === rustAssistant.surfaceOp,
      'assistant/message surfaceOp differs'
    )

    const jsEnd = firstOf(js, 'turn/end')
    const rustEnd = firstOf(rust, 'turn/end')
    check(
      jsEnd.data.reason?.kind === rustEnd.data.reason?.kind,
      `turn/end reason.kind differs: ${jsEnd.data.reason?.kind} vs ${rustEnd.data.reason?.kind}`
    )
    check(
      firstOf(js, 'turn/start').data.turn === firstOf(rust, 'turn/start').data.turn,
      'turn/start turn differs'
    )
    check(jsUser.data.content[0]?.text === PROMPT, 'JS user message does not carry the prompt')
    console.log(`  user text      : ${JSON.stringify(rustUser.data.content[0]?.text)}`)
    console.log(`  assistant text : ${JSON.stringify(rustAssistant.data.message.content[0]?.text)}`)
    console.log(`  turn/end reason: ${JSON.stringify(rustEnd.data.reason)}`)

    // 6. snapshot / projections / summary field trees.
    console.log('\n== follow snapshot / projections / summary ==')
    const jsSnapshot = shapeOf(normalize(reference.snapshot))
    const rustSnapshot = shapeOf(normalize(rustMeta.snapshot))
    const snapshotDiff = diffShapes(jsSnapshot, rustSnapshot, 'snapshot')
    if (snapshotDiff.length === 0) console.log('  snapshot           OK')
    else {
      console.log('  snapshot           DIFF')
      for (const difference of snapshotDiff) {
        console.log(`    · ${difference}`)
        problems.push(`snapshot: ${difference}`)
      }
    }
    const projectionsDiff = diffShapes(
      shapeOf(normalize(reference.projectionValues)),
      shapeOf(normalize(rustMeta.projectionValues)),
      'projectionValues'
    )
    if (projectionsDiff.length === 0) console.log('  projectionValues   OK')
    else {
      console.log('  projectionValues   DIFF')
      for (const difference of projectionsDiff) {
        console.log(`    · ${difference}`)
        problems.push(`projectionValues: ${difference}`)
      }
    }
    const summaryDiff = diffShapes(
      shapeOf(normalize(reference.summary)),
      shapeOf(normalize(rustMeta.summary)),
      'summary'
    )
    if (summaryDiff.length === 0) console.log('  summary            OK')
    else {
      console.log('  summary            DIFF')
      for (const difference of summaryDiff) {
        console.log(`    · ${difference}`)
        problems.push(`summary: ${difference}`)
      }
    }
    check(
      rustMeta.snapshot.header.agentPreset === reference.snapshot.header.agentPreset,
      'snapshot header.agentPreset differs'
    )
    check(
      rustMeta.snapshot.header.origin === reference.snapshot.header.origin,
      'snapshot header.origin differs'
    )

    // 7. contract shapes for the Rust-only events.
    console.log('\n== rust-only events vs the documented contract shapes ==')
    for (const [type, contract] of Object.entries(CONTRACT_SHAPES)) {
      const event =
        rust.find((candidate) => candidate.type === type) ??
        rustTools.find((candidate) => candidate.type === type)
      if (!event) {
        console.log(`  ${type.padEnd(22)} MISSING (expected: ${Object.keys(contract).join(', ')})`)
        problems.push(`rust has no ${type} event although the port implements it`)
        continue
      }
      const differences = checkAgainstContract(contract, event.data, 'data', [])
      if (differences.length === 0) console.log(`  ${type.padEnd(22)} OK`)
      else {
        console.log(`  ${type.padEnd(22)} DIFF`)
        for (const difference of differences) {
          console.log(`    · ${difference}`)
          problems.push(`${type}: ${difference}`)
        }
      }
    }
    console.log(
      `  (tool/call and tool/result come from the tools-mode log: ${path.basename(
        RUST_TOOLS_EVENTS
      )}, ${rustTools.length} events — the echo scenario calls no tools by design)`
    )

    // Deviations report.
    console.log('\n== deviations (by design) ==')
    console.log('  1. `ts` vs `time`: the brief says `seq/type/data/ts`, but both the JS reference')
    console.log('     (`turns.mjs::append`) and the contract (§7 `SessionWireEvent`) use `time`')
    console.log('     (epoch millis). The Rust envelope matches `time`; no `ts` field is emitted.')
    console.log('  2. JS `seq` is `entry.events.length`, which restarts after the bounded log')
    console.log('     trims. Rust keeps a real monotonic counter (identical below 4 000 events).')
    for (const deviation of deviations) {
      const index = 3 + deviations.indexOf(deviation)
      console.log(`  ${index}. ${deviation.type} (${deviation.kind}): ${deviation.reason}`)
    }

    console.log('\n== result ==')
    if (problems.length === 0) {
      console.log(
        `PASS — ${js.length} JS event(s) matched in shape and order; ${rust.length} Rust event(s) ` +
          `(${deviations.length} documented addition(s)).`
      )
      process.exit(0)
    }
    console.log(`FAIL — ${problems.length} problem(s):`)
    for (const problem of problems) console.log(`  · ${problem}`)
    process.exit(1)
  })
}

main().catch((cause) => {
  console.error(`compare-shapes failed: ${cause?.stack ?? cause}`)
  process.exit(2)
})
