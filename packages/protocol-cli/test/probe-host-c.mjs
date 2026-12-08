#!/usr/bin/env node
/**
 * Shape probe for Phase C: calls the **live** Host for every endpoint the
 * Phase-C local answers were modelled on, and writes the answers under
 * `artifacts/c-probe/`.
 *
 * This is evidence, not a test: the smoke suite never needs an upstream. The
 * probe is how the static catalogues (`commands`, `skills`, providers, account
 * links, plugin inventory) and the session wire-event shapes in
 * `src/host/panels.mjs` / `src/host/turns.mjs` were captured, and how to
 * re-capture them after a DSH upgrade.
 *
 * Requires `DSH_COOKIE` or the dsh-cli credential jar. Read-only: it creates no
 * Session and mutates no registry entry. Pass `--workspace <dir>` to also probe
 * the `workspace/*` write result shapes against a throwaway Workspace (it is
 * created and deleted inside that directory).
 *
 * Usage:
 *   node test/probe-host-c.mjs [--out <dir>] [--workspace <dir>]
 */

import { mkdirSync, writeFileSync } from 'node:fs'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'

import { DshClient } from '../src/client.mjs'
import { cookieHeader } from '../src/creds.mjs'
import { loadCreds } from '../src/creds-store.mjs'

const here = dirname(fileURLToPath(import.meta.url))
const repoRoot = join(here, '..')

/** @param {string[]} argv */
function parseArgs(argv) {
  const options = {
    out: join(repoRoot, 'artifacts', 'c-probe'),
    workspace: undefined,
  }
  for (let index = 0; index < argv.length; index += 1) {
    const arg = argv[index]
    const next = () => {
      index += 1
      if (index >= argv.length) throw new Error(`${arg} needs a value`)
      return argv[index]
    }
    switch (arg) {
      case '--out': options.out = next(); break
      case '--workspace': options.workspace = next(); break
      case '--help':
      case '-h':
        process.stdout.write('usage: node test/probe-host-c.mjs [--out <dir>] [--workspace <dir>]\n')
        process.exit(0)
        break
      default: throw new Error(`unknown argument ${JSON.stringify(arg)}`)
    }
  }
  return options
}

/**
 * @param {DshClient} client
 * @param {string} method
 * @param {Record<string, unknown>} args
 * @param {Record<string, unknown>} output
 */
async function captureUnary(client, method, args, output) {
  try {
    output[method] = await client.request(method, args)
    return `ok ${JSON.stringify(output[method]).length} bytes`
  } catch (error) {
    output[`${method}#error`] = { code: error.code, message: error.message, details: error.details }
    return `error ${error.code}`
  }
}

/**
 * @param {DshClient} client
 * @param {string} endpoint
 * @param {Record<string, unknown>} args
 * @param {Record<string, unknown>} output
 * @param {number} [frames]
 */
async function captureStream(client, endpoint, args, output, frames = 2) {
  const mux = client.openMux()
  const source = mux.openStream(endpoint, args)
  const captured = []
  const iterator = source[Symbol.asyncIterator]()
  try {
    for (let index = 0; index < frames; index += 1) {
      const next = await Promise.race([
        iterator.next(),
        new Promise((resolve) => setTimeout(() => resolve({ done: true, timeout: true }), 3_000)),
      ])
      if (next.timeout === true || next.done === true) break
      captured.push(next.value)
    }
  } catch (error) {
    captured.push({ error: { code: error.code, message: error.message } })
  } finally {
    await iterator.return?.().catch(() => {})
    mux.close()
  }
  output[endpoint] = captured
  return `ok ${captured.length} frame(s)`
}

const options = parseArgs(process.argv.slice(2))
let cookie = process.env.DSH_COOKIE ?? ''
let baseUrl = process.env.DSH_URL ?? 'http://127.0.0.1:14856'
if (cookie.length === 0) {
  const creds = loadCreds()
  if (creds === null) {
    process.stderr.write('[probe-c] no upstream cookie: run `node bin/dsh-cli.mjs auth` or set DSH_COOKIE\n')
    process.exit(3)
  }
  cookie = cookieHeader(creds)
  baseUrl = creds.baseUrl
}
const client = new DshClient({ baseUrl, cookie, timeoutMs: 30_000 })
mkdirSync(options.out, { recursive: true })

const list = await client.request('session/list', { _request: {} })
const sessionIds = list.items.map((item) => item.sessionId)
const sampleSession = list.items.find((item) => item.blank !== true && item.parentSessionId === undefined)
  ?? list.items[0]

/** @type {Record<string, unknown>} */
const output = { upstream: baseUrl, capturedAt: new Date().toISOString(), sessions: list.items.length }

const results = {}
results['session/list'] = 'ok'
results['commands/list'] = await captureUnary(client, 'commands/list', { agentId: sampleSession.sessionId }, output)
results['skills/list'] = await captureUnary(client, 'skills/list', { request: { sessionId: sampleSession.sessionId } }, output)
results['llm/listProviders'] = await captureUnary(client, 'llm/listProviders', {}, output)
results['llm/listConfigurableProviders'] = await captureUnary(client, 'llm/listConfigurableProviders', {}, output)
results['schedule/catalog'] = await captureUnary(client, 'schedule/catalog', {}, output)
results['dynamicCordisRunner/inventory'] = await captureUnary(client, 'dynamicCordisRunner/inventory', {}, output)
results['dynamicCordisRunner/syncInspectManifest'] = await captureUnary(client, 'dynamicCordisRunner/syncInspectManifest', { providers: [] }, output)
results['pluginInventory/list'] = await captureUnary(client, 'pluginInventory/list', {}, output)
results['pluginManager/listPlugins'] = await captureUnary(client, 'pluginManager/listPlugins', {}, output)
results['pluginManager/listBundles'] = await captureUnary(client, 'pluginManager/listBundles', {}, output)
results['session/modelCatalog'] = await captureUnary(client, 'session/modelCatalog', {}, output)
results['session/events (sample)'] = await captureUnary(client, 'session/events', {
  request: { address: { kind: 'session', sessionId: sampleSession.sessionId } },
}, output)
results['session/state (sample)'] = await captureUnary(client, 'session/state', { request: { sessionId: sampleSession.sessionId } }, output)
results['account/watch'] = await captureStream(client, 'account/watch', {}, output, 1)
results['terminal/watch'] = await captureStream(client, 'terminal/watch', { sessionId: sampleSession.sessionId }, output, 1)
results['job/list'] = await captureStream(client, 'job/list', { request: { sessionId: sampleSession.sessionId } }, output, 1)
results['session/follow (sample)'] = await captureStream(client, 'session/follow', {
  request: { address: { kind: 'session', sessionId: sampleSession.sessionId }, activate: false, assistantStream: true, maxMessages: 3 },
}, output, 1)

if (options.workspace !== undefined) {
  mkdirSync(options.workspace, { recursive: true })
  const created = await client.request('workspace/create', { request: { path: options.workspace } }).catch((error) => ({ code: error.code, message: error.message }))
  output['workspace/create'] = created
  if (created?.workspace !== undefined) {
    const workspaceId = created.workspace.workspaceId
    output['workspace/rename'] = await client.request('workspace/rename', { request: { workspaceId, title: 'probe-c' } }).catch((error) => ({ code: error.code, message: error.message }))
    output['workspace/insertSessionBefore'] = await client.request('workspace/insertSessionBefore', { request: { workspaceId, sessionId: sessionIds[0] } }).catch((error) => ({ code: error.code, message: error.message }))
    output['workspace/archiveSession'] = await client.request('workspace/archiveSession', { request: { sessionId: sessionIds[0] } }).catch((error) => ({ code: error.code, message: error.message }))
    output['workspace/unarchiveSession'] = await client.request('workspace/unarchiveSession', { request: { sessionId: sessionIds[0] } }).catch((error) => ({ code: error.code, message: error.message }))
    output['workspace/pinSession'] = await client.request('workspace/pinSession', { request: { sessionId: sessionIds[0] } }).catch((error) => ({ code: error.code, message: error.message }))
    output['workspace/unpinSession'] = await client.request('workspace/unpinSession', { request: { sessionId: sessionIds[0] } }).catch((error) => ({ code: error.code, message: error.message }))
    output['workspace/delete'] = await client.request('workspace/delete', { request: { workspaceId } }).catch((error) => ({ code: error.code, message: error.message }))
  }
}

writeFileSync(join(options.out, 'shapes.json'), `${JSON.stringify(output, null, 2)}\n`)
process.stdout.write(`[probe-c] upstream ${baseUrl} sessions=${list.items.length} sample=${sampleSession.sessionId}\n`)
for (const [endpoint, status] of Object.entries(results)) process.stdout.write(`[probe-c] ${endpoint}: ${status}\n`)
process.stdout.write(`[probe-c] wrote ${join(options.out, 'shapes.json')}\n`)
