/**
 * Drive the **real JS reference implementation** (`packages/protocol-cli/src/host/turns.mjs`)
 * through the same script the Rust host runs, and return its event log.
 *
 * The reference's `LocalTurns` only needs a `HostState`-shaped object, so a tiny
 * stub with `data.turns` + `save`/`upsertSession`/`session` is enough. Nothing
 * is re-implemented here: the events are whatever the reference produced.
 */

import path from 'node:path'
import { existsSync } from 'node:fs'
import { fileURLToPath, pathToFileURL } from 'node:url'

const here = path.dirname(fileURLToPath(import.meta.url))

export const REFERENCE_MODULE = path.resolve(here, '../../packages/protocol-cli/src/host/turns.mjs')

export function referenceAvailable() {
  return existsSync(REFERENCE_MODULE)
}

/**
 * @param {{prompt?: string, requestId?: string, timeZone?: string, timeoutMs?: number}} options
 */
export async function collectReference(options = {}) {
  const {
    prompt = 'compare-shapes: hello',
    requestId = 'req-compare',
    timeZone = 'UTC',
    timeoutMs = 10_000,
  } = options
  if (!referenceAvailable()) {
    throw new Error(`JS reference not found at ${REFERENCE_MODULE}`)
  }
  const { LocalTurns } = await import(pathToFileURL(REFERENCE_MODULE).href)
  /** @type {any} */
  const state = {
    data: { turns: {} },
    save() {},
    upsertSession() {},
    session() {
      return undefined
    },
  }
  const turns = new LocalTurns({ state })
  const created = turns.create({
    sessionId: 'session-js-reference',
    cwd: path.dirname(REFERENCE_MODULE),
    agentPreset: 'standard',
  })
  const entry = turns.entry(created.sessionId)
  turns.prompt({
    requestId,
    sessionId: created.sessionId,
    mode: 'queue',
    content: [{ type: 'text', text: prompt }],
    clientTimeZone: timeZone,
  })
  const deadline = Date.now() + timeoutMs
  while (!entry.events.some((event) => event.type === 'turn/end')) {
    if (Date.now() > deadline) throw new Error('JS reference turn never ended')
    await new Promise((resolve) => setTimeout(resolve, 10))
  }
  if (turns.cancel) {
    // no-op: keep the shape of the API visible for readers
  }
  const snapshot = await takeSnapshot(turns, entry)
  return {
    sessionId: created.sessionId,
    events: clone(entry.events),
    snapshot,
    projectionValues: clone(turns.projectionValues(entry)),
    summary: clone(turns.summary(entry)),
  }
}

/**
 * The first frame of the reference's `session/follow` stream.
 * @param {any} turns @param {any} entry
 */
async function takeSnapshot(turns, entry) {
  const generator = turns.follow(entry, {})
  try {
    const first = await generator.next()
    return clone(first.value)
  } finally {
    try {
      await generator.return?.(undefined)
    } catch {
      // ignore: the generator is detached by the caller anyway
    }
  }
}

function clone(value) {
  return JSON.parse(JSON.stringify(value))
}

// `node tools/js-reference-shapes.mjs --out file.json` for spot-checking.
if (process.argv[1] && pathToFileURL(process.argv[1]).href === import.meta.url) {
  const { writeFileSync } = await import('node:fs')
  const outIndex = process.argv.indexOf('--out')
  const out = outIndex >= 0 ? process.argv[outIndex + 1] : null
  const collected = await collectReference()
  const body = JSON.stringify(collected, null, 2)
  if (out) writeFileSync(out, body + '\n')
  else process.stdout.write(body + '\n')
  process.stderr.write(`js-reference: ${collected.events.length} event(s)\n`)
}
