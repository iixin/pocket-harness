#!/usr/bin/env node
/**
 * Phase-C parity probe: compare this Host's **locally composed** artifacts with
 * the live Host's own answers, byte for byte.
 *
 *   - the shell document: `GET /` from the live Host vs
 *     `ModuleRegistry.composeIndex(official dist/index.html)`;
 *   - every module in the fixture's module table: the live
 *     `plugins/??<id>/client.js&rev=<rev>` vs `ModuleRegistry.moduleBody(id)`.
 *
 * This is the evidence behind the README's "byte-identical" claim. It needs a
 * live Host (cookie from `DSH_COOKIE` or the dsh-cli jar); the Phase-C tests do
 * not.
 *
 * Usage:
 *   node tools/compare-bundle-parity.mjs [--upstream <origin>] [--modules <n>]
 */

import { createHash } from 'node:crypto'
import { dirname } from 'node:path'
import { fileURLToPath } from 'node:url'

import { cookieHeader } from '../src/creds.mjs'
import { loadCreds } from '../src/creds-store.mjs'
import { openDist } from '../src/host/dist.mjs'
import { createModuleRegistry } from '../src/host/modules.mjs'

const here = dirname(fileURLToPath(import.meta.url))

/** @param {string[]} argv */
function parseArgs(argv) {
  const options = {
    upstream: process.env.DSH_UPSTREAM ?? process.env.DSH_URL ?? 'http://127.0.0.1:14856',
    modules: Infinity,
  }
  for (let index = 0; index < argv.length; index += 1) {
    const arg = argv[index]
    const next = () => {
      index += 1
      if (index >= argv.length) throw new Error(`${arg} needs a value`)
      return argv[index]
    }
    switch (arg) {
      case '--upstream': options.upstream = next(); break
      case '--modules': options.modules = Number(next()); break
      case '--help':
      case '-h':
        process.stdout.write('usage: node tools/compare-bundle-parity.mjs [--upstream <origin>] [--modules <n>]\n')
        process.exit(0)
        break
      default: throw new Error(`unknown argument ${JSON.stringify(arg)}`)
    }
  }
  return options
}

/**
 * @param {string} text
 * @returns {string}
 */
function digest(text) {
  return createHash('sha256').update(text).digest('hex').slice(0, 16)
}

const options = parseArgs(process.argv.slice(2))
let cookie = process.env.DSH_COOKIE ?? ''
if (cookie.length === 0) {
  try {
    const creds = loadCreds()
    if (creds !== null) cookie = cookieHeader(creds)
  } catch {
    // no jar
  }
}
const headers = cookie.length > 0 ? { cookie } : {}
const base = options.upstream.replace(/\/$/, '')

const registry = createModuleRegistry({ log: () => {} })
const dist = openDist({})
const distIndex = dist.read('index.html')?.toString('utf8') ?? ''
const composed = registry.composeIndex(distIndex) ?? ''

const liveIndexResponse = await fetch(`${base}/`, { headers })
const liveIndex = await liveIndexResponse.text()
const indexEqual = liveIndex === composed
process.stdout.write(`[parity] index: live=${liveIndex.length} composed=${composed.length} equal=${indexEqual}\n`)
if (!indexEqual) {
  let at = 0
  while (at < Math.min(liveIndex.length, composed.length) && liveIndex[at] === composed[at]) at += 1
  process.stdout.write(`[parity] index diverges at ${at}: live=${JSON.stringify(liveIndex.slice(at, at + 120))}\n`)
  process.stdout.write(`[parity]                            composed=${JSON.stringify(composed.slice(at, at + 120))}\n`)
}

let compared = 0
let equal = 0
for (const entry of registry.entries()) {
  if (compared >= options.modules) break
  compared += 1
  const ours = registry.moduleBody(entry.id)
  const response = await fetch(`${base}/plugins/??${entry.id}/client.js&rev=${entry.rev}`, { headers })
  if (!response.ok) {
    process.stdout.write(`[parity] ${entry.id}: live answered ${response.status}\n`)
    continue
  }
  const theirs = Buffer.from(await response.arrayBuffer())
  const same = ours !== null && ours.equals(theirs)
  if (same) equal += 1
  if (!same) {
    process.stdout.write(`[parity] ${entry.id}: ours=${ours?.length} live=${theirs.length} sha ours=${digest(ours?.toString('utf8') ?? '')} live=${digest(theirs.toString('utf8'))}\n`)
  }
}
process.stdout.write(`[parity] modules: ${equal}/${compared} byte-identical (fixture ${here ? '' : ''}${registry.fixturePath})\n`)
registry.close()
dist.close()
process.exit(indexEqual && equal === compared ? 0 : 1)
