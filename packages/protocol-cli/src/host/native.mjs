/**
 * Phase B's native (local) implementations of the Host's hot-path methods.
 *
 * The split that matters here:
 *
 * - **Boot enumerations are the Host's own data.** `settings/describe`,
 *   `agentPresets/list`, `credentials/describe`, `web/listProviders`,
 *   `session/modelCatalog` and `permissionPresets/catalog` are answered from the
 *   persisted cache (`state.mjs`) - upstream is consulted only to fill or
 *   refresh that cache, never to serve a caller. They therefore work with the
 *   upstream port closed.
 * - **`session/list` is a local index.** The index is persisted, updatable by
 *   this Host, and served offline. While the upstream is reachable the index is
 *   refreshed **through** it before answering, which is what makes the id set
 *   identical to the real Host at answer time - the shape of the answer is still
 *   built here.
 * - **Session-bound methods** (`session/create`, `session/prompt`,
 *   `session/state`, `session/events`, `session/page`, `session/cancel`,
 *   `$events/result`) need the Agent Host that owns the sessions. They are
 *   forwarded when the upstream is reachable and answer the explicit
 *   `host/upstream-unavailable` failure when it is not, because inventing a
 *   conversation would be worse than an honest error.
 *
 * Shapes come from the bundled typert Remote descriptors (observed live, see
 * `test/probe-host-b.mjs`): `session/list` = `{items}`, `workspace/follow`
 * baseline = `{items,archivedSessionIds,pinnedSessionIds}`,
 * `session/modelCatalog` = `{default,routableProviders,groups,failures}`,
 * `credentials/describe` = one entry per requested ref.
 */

import { randomUUID } from 'node:crypto'

import { AuthError, ForbiddenError, NetworkError, ProtocolError, TimeoutError } from '../errors.mjs'
import { PANEL_UNARY, panelCall } from './panels.mjs'
import { SETTINGS_UNARY, createLocalSettings } from './settings.mjs'
import { createLocalTurns } from './turns.mjs'

/** Upstream is needed for anything that owns a conversation. */
export const UPSTREAM_UNARY = Object.freeze(new Set([
  'session/create',
  'session/prompt',
  'session/state',
  'session/events',
  'session/page',
  'session/cancel',
  'session/wait',
  'session/rename',
  '$events/result',
]))

/** Phase C: methods the local turn pipeline can answer with no upstream. */
export const LOCAL_TURN_UNARY = Object.freeze(new Set([
  'session/create',
  'session/prompt',
  'session/state',
  'session/events',
  'session/page',
  'session/cancel',
  'session/wait',
  'session/rename',
]))

/** Phase C: `workspace/*` write methods answered from the local registry. */
export const WORKSPACE_WRITE_UNARY = Object.freeze(new Set([
  'workspace/create',
  'workspace/rename',
  'workspace/delete',
  'workspace/insertBefore',
  'workspace/insertSessionBefore',
  'workspace/archiveSession',
  'workspace/unarchiveSession',
  'workspace/pinSession',
  'workspace/unpinSession',
  'workspace/initializeDefault',
]))

/** Stream endpoints that cannot be synthesized without the Agent Host. */
export const UPSTREAM_STREAMS = Object.freeze(new Set([
  'session/follow',
  'session/control',
]))

/** Explicit "this Host has no upstream right now" failure. */
export class HostCallError extends Error {
  /**
   * @param {string} code
   * @param {string} message
   * @param {Record<string, unknown>} [details]
   */
  constructor(code, message, details = {}) {
    super(message)
    this.name = 'HostCallError'
    this.code = code
    this.details = details
  }
}

/** The six boot enumerations Phase B owns, in the order the shell asks for them. */
export const BOOT_ENUMS = Object.freeze([
  'settings/describe',
  'agentPresets/list',
  'credentials/describe',
  'web/listProviders',
  'session/modelCatalog',
  'permissionPresets/catalog',
])

/** Credential refs the official shell asks for on its first screen. */
const SHELL_CREDENTIAL_REFS = Object.freeze(['DEEPSEEK_API_KEY'])

/**
 * The exact argument shape each enumeration needs. The real Host validates
 * arguments strictly (`settings/describe` rejects a `{request}` wrapper with
 * `gateway/arguments-invalid`), so the local Host asks upstream with these and
 * ignores a caller's wrapper when it has to fill the cache.
 * @type {Record<string, {args: () => Record<string, unknown>}>}
 */
const ENUM_ARGS = Object.freeze({
  'settings/describe': { args: () => ({}) },
  'agentPresets/list': { args: () => ({}) },
  'credentials/describe': { args: () => ({ refs: [...SHELL_CREDENTIAL_REFS] }) },
  'web/listProviders': { args: () => ({}) },
  'session/modelCatalog': { args: () => ({}) },
  'permissionPresets/catalog': { args: () => ({}) },
})

/** Built-in answers for a cold cache with no upstream (shape-correct, not invented data). */
const ENUM_FALLBACKS = Object.freeze({
  'settings/describe': () => ({ writable: false, hasDocument: false, namespaces: [] }),
  'agentPresets/list': () => ({ presets: [{ id: 'standard', order: 1, isDefault: true }] }),
  'credentials/describe': (args) => Object.fromEntries(
    (Array.isArray(args?.refs) ? args.refs : SHELL_CREDENTIAL_REFS)
      .map((ref) => [String(ref), { configured: false, source: 'none', writable: false }]),
  ),
  'web/listProviders': () => ({ search: [], fetch: [] }),
  // The shell's model chip reads `catalog.default.provider`; a null default
  // crashes its slot (`ModelCatalogDirectory.reasoningFor`). These are the live
  // Host's own catalog entries, frozen as the offline chrome.
  'session/modelCatalog': () => STATIC_MODEL_CATALOG(),
  'permissionPresets/catalog': () => ({
    options: [
      { value: 'read-only', name: 'read-only' },
      { value: 'workspace-write', name: 'workspace-write' },
      { value: 'danger-full-access', name: 'danger-full-access' },
    ],
    defaultOptions: [
      { value: 'read-only', name: 'read-only' },
      { value: 'workspace-write', name: 'workspace-write' },
      { value: 'danger-full-access', name: 'danger-full-access' },
    ],
    defaultPreset: 'danger-full-access',
  }),
})

/**
 * The live Host's model catalogue (captured 2026-11-22). Static by design: it is
 * the chrome the model selector needs offline, not a claim that the local Host
 * can run these models.
 */
function STATIC_MODEL_CATALOG() {
  /** @type {Array<{id: string, name: string, description?: string}>} */
  const efforts = [
    { id: 'off', name: 'Off', description: 'Use for simple tasks that do not need reasoning.' },
    { id: 'low', name: 'Low', description: 'Prefer for routine or latency-sensitive tasks.' },
    { id: 'high', name: 'High', description: 'The default balance for most tasks.' },
    { id: 'max', name: 'Max', description: 'Reserve for the hardest quality-first tasks.' },
  ]
  const model = (id, name, description) => ({
    id,
    name,
    ...(description === undefined ? {} : { description }),
    reasoning: { efforts, defaultEffort: 'high' },
  })
  return {
    default: { provider: 'deepseek-account', model: 'deepseek-flash' },
    routableProviders: ['deepseek-official', 'deepseek-account'],
    groups: [
      {
        id: 'deepseek-official',
        name: 'DeepSeek',
        models: [
          model('deepseek-flash', 'DeepSeek-V4.1-Flash'),
          model('deepseek-v4-pro', 'DeepSeek-V4-Pro', 'Stronger agentic coding, knowledge, and difficult reasoning; suited to complex or quality-critical tasks at higher cost.'),
        ],
      },
      {
        id: 'deepseek-account',
        name: 'DeepSeek Account',
        models: [
          model('deepseek-flash', 'DeepSeek-V4.1-Flash'),
          model('deepseek-v4-pro', 'DeepSeek-V4-Pro', 'Stronger agentic coding, knowledge, and difficult reasoning; suited to complex or quality-critical tasks at higher cost.'),
        ],
      },
    ],
    failures: [],
  }
}

/**
 * Never persist a credential's masked value to disk: the cache is for rendering
 * chrome, not for storing key material (even partially masked).
 * @param {string} method
 * @param {unknown} value
 * @returns {unknown}
 */
function scrubForDisk(method, value) {
  if (method !== 'credentials/describe') return value
  if (value === null || typeof value !== 'object') return value
  /** @type {Record<string, unknown>} */
  const scrubbed = {}
  for (const [ref, entry] of Object.entries(value)) {
    if (entry === null || typeof entry !== 'object') {
      scrubbed[ref] = entry
      continue
    }
    scrubbed[ref] = { ...entry, masked: null }
  }
  return scrubbed
}

/**
 * Read `__DSH_BOOT__`'s plugin entries out of the shell document.
 * @param {string} html
 * @returns {Array<{id: string, url: string}>}
 */
export function parseBootEntries(html) {
  if (typeof html !== 'string') return []
  const marker = 'globalThis["__DSH_BOOT__"]'
  const at = html.indexOf(marker)
  if (at < 0) return []
  const start = html.indexOf('{', at)
  const end = html.indexOf('</script>', start)
  if (start < 0 || end < 0) return []
  try {
    const boot = JSON.parse(html.slice(start, end).trim().replace(/;$/, ''))
    return Array.isArray(boot?.entries)
      ? boot.entries.filter((entry) => typeof entry?.url === 'string').map((entry) => ({ id: String(entry.id ?? ''), url: entry.url }))
      : []
  } catch {
    return []
  }
}

/**
 * Every plugin URL the shell document references.
 *
 * The boot list is not the whole set: the Host also injects a bare
 * `<script src="plugins/??@deepseek-ai/dsh-client-modules/client.js&rev=…">`
 * *before* the boot object (the module-loader preload), and that URL is not
 * necessarily one of the boot entries. Missing it leaves the official shell
 * stuck at "client-modules: HTML did not preload …", so both sources are read.
 * @param {string} html
 * @returns {string[]} relative `plugins/...` URLs, HTML-unescaped and deduped
 */
export function parseShellPluginUrls(html) {
  if (typeof html !== 'string') return []
  const urls = new Set()
  const attribute = /(?:src|href)\s*=\s*"([^"]*plugins\/[^"]*)"/g
  for (const match of html.matchAll(attribute)) {
    urls.add(match[1].replace(/&amp;/g, '&'))
  }
  for (const entry of parseBootEntries(html)) urls.add(entry.url.replace(/&amp;/g, '&'))
  return [...urls]
}

/**
 * @typedef {object} NativeApiOptions
 * @property {import('./state.mjs').HostState} state
 * @property {import('../client.mjs').DshClient} client
 * @property {string} upstreamUrl
 * @property {import('./turns.mjs').LocalTurns} [turns] - Phase C local turn pipeline
 * @property {import('./modules.mjs').ModuleRegistry} [registry] - Phase C client-module registry
 * @property {(line: string) => void} [log]
 * @property {number} [enumTtlMs] - how long a cached enumeration is trusted; 0 = always local
 */

/**
 * Create the native API surface for one Host process.
 * @param {NativeApiOptions} options
 */
export function createNativeApi({ state, client, upstreamUrl, turns = undefined, registry = undefined, log = () => {}, enumTtlMs = 60_000 }) {
  // The local turn pipeline is the offline answer path; a caller may pass the
  // shared instance (the Host does, so mux streams see the same log) or let the
  // native API own one.
  if (turns === undefined) turns = createLocalTurns({ state, log })
  const settings = createLocalSettings({ state, log })
  /** @type {Promise<void>|undefined} */
  let syncInFlight
  /** @type {Promise<void>|undefined} */
  let backgroundRefresh

  /**
   * Fetch one upstream path as text.
   * @param {string} path
   * @returns {Promise<string|null>}
   */
  async function fetchUpstreamText(path) {
    try {
      /** @type {Record<string, string>} */
      const headers = {}
      if (typeof client.cookie === 'string' && client.cookie.length > 0) headers.cookie = client.cookie
      const response = await fetch(`${upstreamUrl}${path}`, {
        headers,
        redirect: 'manual',
        signal: AbortSignal.timeout(15_000),
      })
      if (response.status !== 200) {
        log(`[native] shell ${path} answered HTTP ${response.status}`)
        return null
      }
      return await response.text()
    } catch (cause) {
      log(`[native] cannot fetch ${path} from upstream: ${cause?.message ?? cause}`)
      return null
    }
  }

  /**
   * Fetch one plugin bundle (relative boot URL) and persist it under the exact
   * path+search the browser will request from this Host.
   * @param {string} relativeUrl
   * @returns {Promise<boolean>}
   */
  async function prefetchPlugin(relativeUrl) {
    let url
    try {
      url = new URL(relativeUrl, `${upstreamUrl}/`)
    } catch {
      return false
    }
    if (url.origin !== upstreamUrl) return false
    try {
      /** @type {Record<string, string>} */
      const headers = {}
      if (typeof client.cookie === 'string' && client.cookie.length > 0) headers.cookie = client.cookie
      const response = await fetch(url, { headers, redirect: 'manual', signal: AbortSignal.timeout(20_000) })
      if (response.status !== 200) return false
      const contentType = response.headers.get('content-type') ?? 'application/javascript; charset=utf-8'
      const body = Buffer.from(await response.arrayBuffer())
      state.cachePlugin(url.pathname + url.search, { status: 200, contentType, body })
      return true
    } catch {
      return false
    }
  }

  /**
   * Refresh the shell document + every plugin bundle it references (boot list
   * *and* the module-loader preload script). This is what makes the first screen
   * survive an offline upstream: the shell, and the client modules it loads, are
   * on disk.
   * @returns {Promise<{cached: boolean, plugins: number, total: number}>}
   */
  async function syncShell() {
    const html = await fetchUpstreamText('/')
    if (html === null) return { cached: false, plugins: 0, total: 0 }
    const cached = state.cacheShell(html)
    const urls = parseShellPluginUrls(html)
    let plugins = 0
    const queue = [...urls]
    /** @param {number} index */
    const worker = async () => {
      for (;;) {
        const url = queue.shift()
        if (url === undefined) return
        if (await prefetchPlugin(url)) plugins += 1
      }
    }
    await Promise.all(Array.from({ length: Math.min(6, Math.max(1, urls.length)) }, worker))
    log(`[native] shell cached=${cached} plugins=${plugins}/${urls.length}`)
    return { cached, plugins, total: urls.length }
  }

  /**
   * Read exactly one frame from an upstream stream (baseline probes).
   * @param {string} endpoint
   * @returns {Promise<unknown>}
   */
  async function firstFrame(endpoint) {
    const iterator = client.stream(endpoint, {})[Symbol.asyncIterator]()
    try {
      const next = await iterator.next()
      return next.done === true ? null : next.value
    } finally {
      await iterator.return?.()
    }
  }

  /** Refresh only the session index from upstream (`session/list`). */
  async function refreshSessions() {
    const value = /** @type {{items?: unknown[]}} */ (await client.request('session/list', { _request: {} }))
    const items = Array.isArray(value?.items) ? value.items : []
    state.replaceSessions(items, { keepLocal: true })
    return items
  }

  /** Refresh only the workspace registry from upstream (`workspace/follow` baseline). */
  async function refreshRegistry() {
    const frame = /** @type {{type?: string, value?: any}} */ (await firstFrame('workspace/follow'))
    if (frame?.type !== 'baseline') return null
    state.replaceRegistry(frame.value ?? {})
    return state.registryValue()
  }

  /**
   * Refresh one enumeration from upstream and cache it.
   * @param {string} method
   */
  async function refreshEnum(method) {
    const args = ENUM_ARGS[method].args()
    const value = await client.request(method, args)
    state.setEnum(method, args, scrubForDisk(method, value))
    return value
  }

  /**
   * Full one-shot sync: everything Phase B localizes is read upstream **once**
   * and written to disk. Every step is independent: a provider failure does not
   * stop the others.
   * @param {{assets?: boolean}} [options]
   */
  async function syncAll({ assets = true } = {}) {
    if (syncInFlight !== undefined) return syncInFlight
    syncInFlight = (async () => {
      /** @type {Record<string, string>} */
      const report = {}
      try {
        const items = await refreshSessions()
        report.sessions = `ok ${items.length}`
      } catch (cause) {
        report.sessions = fail(cause)
      }
      try {
        const registry = await refreshRegistry()
        report.workspaces = registry === null ? 'no baseline' : `ok ${registry.items.length}`
      } catch (cause) {
        report.workspaces = fail(cause)
      }
      for (const method of BOOT_ENUMS) {
        try {
          const value = await refreshEnum(method)
          report[method] = value === null || typeof value !== 'object' ? 'ok' : `ok ${Object.keys(value).length}`
        } catch (cause) {
          report[method] = fail(cause)
        }
      }
      try {
        const frame = /** @type {{type?: string, value?: any}} */ (await firstFrame('session/control'))
        if (frame?.type === 'baseline') state.setControlBaseline(frame.value ?? {})
        report['session/control'] = frame?.type === 'baseline' ? 'ok baseline' : 'no baseline'
      } catch (cause) {
        report['session/control'] = fail(cause)
      }
      try {
        const frame = await firstFrame('remoteAccess/follow')
        state.setAccessBaseline(frame)
        report['remoteAccess/follow'] = 'ok baseline'
      } catch (cause) {
        report['remoteAccess/follow'] = fail(cause)
      }
      if (assets) {
        try {
          const shell = await syncShell()
          report.shell = shell.cached ? `ok plugins=${shell.plugins}/${shell.total}` : 'unavailable'
        } catch (cause) {
          report.shell = fail(cause)
        }
      }
      state.setUpstream(upstreamUrl)
      state.markSynced()
      state.save()
      log(`[native] sync ${Object.entries(report).map(([key, value]) => `${key}=${value}`).join(' ')}`)
      return report
    })().finally(() => {
      syncInFlight = undefined
    })
    return syncInFlight
  }

  /**
   * Non-blocking cache refresh (online only), at most one at a time.
   * @param {string} method
   */
  function refreshInBackground(method) {
    if (backgroundRefresh !== undefined) return
    backgroundRefresh = refreshEnum(method)
      .catch(() => {})
      .finally(() => {
        backgroundRefresh = undefined
      })
  }

  /**
   * Answer `credentials/describe` for exactly the refs the caller named, using
   * whatever the cache knows. A ref the cache never saw is reported as
   * not-configured instead of leaking another ref's row (the cache is keyed by
   * the shell's argument shape, but a caller may ask for a different set).
   * @param {unknown} cached
   * @param {Record<string, unknown>} args
   */
  function credentialsFor(cached, args) {
    const refs = Array.isArray(args?.refs) ? args.refs.map(String) : [...SHELL_CREDENTIAL_REFS]
    const known = cached !== null && typeof cached === 'object' ? /** @type {Record<string, any>} */ (cached) : {}
    /** @type {Record<string, unknown>} */
    const value = {}
    for (const ref of refs) {
      value[ref] = known[ref] ?? { configured: false, source: 'none', writable: false }
    }
    return value
  }

  /**
   * Answer one boot enumeration from local state.
   * @param {string} method
   * @param {Record<string, unknown>} args
   */
  function enumValue(method, args) {
    const cached = state.getEnum(method, args)
    if (cached !== undefined) {
      const value = method === 'credentials/describe' ? credentialsFor(cached.value, args) : cached.value
      if (Date.now() - cached.at < enumTtlMs) return value
      refreshInBackground(method)
      return value
    }
    return undefined
  }

  /**
   * Fill an empty cache from upstream when possible; otherwise answer the
   * built-in shape-correct default.
   * @param {string} method
   * @param {Record<string, unknown>} args
   */
  async function enumMissing(method, args) {
    try {
      const value = await refreshEnum(method)
      log(`[native] ${method} cache filled from upstream`)
      const scrubbed = scrubForDisk(method, value)
      return method === 'credentials/describe' ? credentialsFor(scrubbed, args) : scrubbed
    } catch (cause) {
      const fallback = ENUM_FALLBACKS[method](args)
      log(`[native] ${method} answered the built-in default (${fail(cause)})`)
      return fallback
    }
  }

  /**
   * Serve `session/list`: refresh the index through upstream when that is
   * possible, then answer from the local index. Offline, the last persisted
   * index is the answer (an empty index answers `{items:[]}`, which the official
   * shell accepts - contract section 8 step 6).
   * @param {Record<string, unknown>} args
   */
  async function sessionList(args) {
    void args
    try {
      await refreshSessions()
    } catch (cause) {
      log(`[native] session/list served from the local index (${state.sessionItems().length}); upstream ${fail(cause)}`)
    }
    return state.sessionListValue()
  }

  /**
   * Create a Session: upstream owns the Agent when it is reachable; otherwise
   * the local turn pipeline owns it. Either way this Host owns the index, the
   * registry membership and the local audit log.
   * @param {Record<string, unknown>} args
   */
  async function sessionCreate(args) {
    const request = requestOf(args)
    /** @type {any} */
    let value
    try {
      value = await client.request('session/create', args)
      const sessionId = typeof value?.sessionId === 'string' ? value.sessionId : request.sessionId
      try {
        await refreshSessions()
        if (typeof request.workspaceId === 'string' && typeof sessionId === 'string') {
          state.addSessionToWorkspace(request.workspaceId, sessionId, request.cwd)
        }
      } catch (cause) {
        log(`[native] session/create bookkeeping degraded: ${fail(cause)}`)
        if (typeof sessionId === 'string') {
          state.upsertSession({
            sessionId,
            updatedAt: Date.now(),
            agentAvailable: true,
            formatStatus: 'current',
            running: false,
            blank: false,
            origin: 'user',
            cwd: typeof request.cwd === 'string' ? request.cwd : '',
            projections: { kind: 'sequenced', asOfSeq: 0, values: { title: '' } },
          })
        }
      }
      if (typeof sessionId === 'string') {
        state.appendEvent(sessionId, {
          kind: 'create',
          workspaceId: typeof request.workspaceId === 'string' ? request.workspaceId : null,
          cwd: typeof request.cwd === 'string' ? request.cwd : null,
          requestId: typeof request.requestId === 'string' ? request.requestId : null,
        })
        state.emitProjection(sessionId, 'title', '')
      }
      return { value, local: false }
    } catch (cause) {
      if (!isUpstreamUnavailable(cause)) throw cause
      log(`[native] session/create answered locally (upstream ${fail(cause)})`)
      return { value: createLocalSession(request), local: true }
    }
  }

  /**
   * One locally-owned `session/create`.
   * @param {any} request
   */
  function createLocalSession(request) {
    const created = turns.create({
      sessionId: request.sessionId,
      cwd: request.cwd,
      workspaceId: request.workspaceId,
      agentPreset: request.agentPreset,
    })
    if (typeof request.workspaceId === 'string') {
      state.addSessionToWorkspace(request.workspaceId, created.sessionId, request.cwd)
    }
    state.appendEvent(created.sessionId, {
      kind: 'create',
      local: true,
      workspaceId: typeof request.workspaceId === 'string' ? request.workspaceId : null,
      cwd: typeof request.cwd === 'string' ? request.cwd : null,
      requestId: typeof request.requestId === 'string' ? request.requestId : null,
    })
    log(`[native] local session ${created.sessionId} created (cwd=${typeof request.cwd === 'string' ? request.cwd : '(default)'})`)
    return {
      sessionId: created.sessionId,
      ...(typeof created.agentPreset === 'string' ? { agentPreset: created.agentPreset } : {}),
    }
  }

  /**
   * A locally-owned conversation entry, seeded from the index when the Session
   * was created on another Host (offline browsing).
   * @param {string} sessionId
   * @param {string} method
   */
  function localEntry(sessionId, method) {
    const entry = turns.entry(sessionId) ?? turns.ensureFromIndex(sessionId)
    if (entry === undefined) {
      throw new HostCallError('session/not-found', `no session ${sessionId}`, { sessionId, endpoint: method })
    }
    return entry
  }

  /**
   * Admit a prompt: upstream runs the turn when it is reachable, otherwise the
   * local pipeline echoes it. A locally-owned Session is never forwarded - the
   * upstream Host never saw it.
   * @param {Record<string, unknown>} args
   */
  async function sessionPrompt(args) {
    const request = requestOf(args)
    const sessionId = typeof request.sessionId === 'string' ? request.sessionId : ''
    if (turns.isLocal(sessionId)) {
      localEntry(sessionId, 'session/prompt')
      const accepted = turns.prompt(request)
      state.appendEvent(sessionId, {
        kind: 'prompt',
        local: true,
        requestId: typeof request.requestId === 'string' ? request.requestId : null,
        mode: request.mode ?? 'queue',
        parts: (Array.isArray(request.content) ? request.content : []).map((part) => part?.type ?? 'unknown'),
      })
      return { value: accepted, local: true }
    }
    try {
      const value = await client.request('session/prompt', args)
      if (sessionId.length > 0) {
        const content = Array.isArray(request.content) ? request.content : []
        state.appendEvent(sessionId, {
          kind: 'prompt',
          requestId: typeof request.requestId === 'string' ? request.requestId : null,
          mode: request.mode ?? 'queue',
          parts: content.map((part) => part?.type ?? 'unknown'),
          textLength: content.reduce((sum, part) => sum + (typeof part?.text === 'string' ? part.text.length : 0), 0),
        })
      }
      try {
        await refreshSessions()
      } catch (cause) {
        log(`[native] session/prompt index refresh skipped: ${fail(cause)}`)
      }
      return { value, local: false }
    } catch (cause) {
      if (!isUpstreamUnavailable(cause) || sessionId.length === 0) throw cause
      log(`[native] session/prompt answered locally (upstream ${fail(cause)})`)
      localEntry(sessionId, 'session/prompt')
      const accepted = turns.prompt(request)
      state.appendEvent(sessionId, {
        kind: 'prompt',
        local: true,
        requestId: typeof request.requestId === 'string' ? request.requestId : null,
        mode: request.mode ?? 'queue',
      })
      return { value: accepted, local: true }
    }
  }

  /**
   * `session/state`, `session/events|page`, `session/cancel`, `session/wait` and
   * `session/rename`: forward unless this conversation is locally owned, then
   * answer from the local event log.
   * @param {string} method
   * @param {Record<string, unknown>} args
   */
  async function sessionCall(method, args) {
    const request = requestOf(args)
    const sessionId = typeof request.sessionId === 'string'
      ? request.sessionId
      : typeof request.address?.sessionId === 'string' ? request.address.sessionId : ''
    const local = turns.isLocal(sessionId)
    if (local) return localSessionCall(method, request, sessionId)
    try {
      return await sessionForward(method, args)
    } catch (cause) {
      if (!isUpstreamUnavailable(cause) || sessionId.length === 0) throw cause
      log(`[native] ${method} answered locally (upstream ${fail(cause)})`)
      return localSessionCall(method, request, sessionId)
    }
  }

  /**
   * @param {string} method
   * @param {any} request
   * @param {string} sessionId
   */
  function localSessionCall(method, request, sessionId) {
    switch (method) {
      case 'session/state': {
        const entry = localEntry(sessionId, method)
        return turns.stateValue(entry)
      }
      case 'session/events':
      case 'session/page': {
        const entry = localEntry(sessionId, method)
        return turns.eventsValue(entry, request)
      }
      case 'session/cancel': {
        const entry = turns.entry(sessionId)
        state.appendEvent(sessionId, { kind: 'cancel', local: true, requestId: request.requestId ?? null })
        if (entry === undefined) return { accepted: true }
        return turns.cancel(sessionId)
      }
      case 'session/wait': {
        const entry = localEntry(sessionId, method)
        return turns.waitValue(entry, request)
      }
      case 'session/rename': {
        const entry = localEntry(sessionId, method)
        const title = typeof request.title === 'string' ? request.title : ''
        const renamed = turns.rename(sessionId, title)
        return renamed ?? { title, seq: entry.cursor }
      }
      default:
        throw new HostCallError('gateway/method-unavailable', `local pipeline does not implement ${method}`, {
          endpoint: method,
        })
    }
  }

  /**
   * Phase C `workspace/*` writes, answered from the registry that already emits
   * the increment frames. Result shapes are the live typert descriptors'.
   * @param {string} method
   * @param {Record<string, unknown>} args
   */
  function workspaceWrite(method, args) {
    const request = requestOf(args)
    const workspaceId = typeof request.workspaceId === 'string' ? request.workspaceId : ''
    switch (method) {
      case 'workspace/create': {
        const result = state.createWorkspace({ path: request.path, title: request.title })
        if ('error' in result) {
          throw new HostCallError('workspace/invalid-path', result.error, { path: request.path })
        }
        log(`[native] workspace/create ${result.created ? 'created' : 'existing'} ${result.workspace.workspaceId}`)
        return result
      }
      case 'workspace/rename': {
        const value = state.renameWorkspace(workspaceId, typeof request.title === 'string' ? request.title : '')
        if (value === undefined) throw new HostCallError('workspace/not-found', `no workspace ${workspaceId}`, { workspaceId })
        return value
      }
      case 'workspace/delete': {
        if (!state.deleteWorkspace(workspaceId)) throw new HostCallError('workspace/not-found', `no workspace ${workspaceId}`, { workspaceId })
        return { deleted: true }
      }
      case 'workspace/insertBefore': {
        const value = state.insertWorkspaceBefore(workspaceId, typeof request.beforeWorkspaceId === 'string' ? request.beforeWorkspaceId : undefined)
        if (value === undefined) throw new HostCallError('workspace/not-found', `no workspace ${workspaceId}`, { workspaceId })
        return value
      }
      case 'workspace/insertSessionBefore': {
        const sessionId = typeof request.sessionId === 'string' ? request.sessionId : ''
        const value = state.insertSessionBefore(workspaceId, sessionId, typeof request.beforeSessionId === 'string' ? request.beforeSessionId : undefined)
        if (value === undefined) throw new HostCallError('workspace/not-found', `no workspace ${workspaceId}`, { workspaceId })
        return value
      }
      case 'workspace/archiveSession':
        return state.archiveSessionValue(String(request.sessionId ?? ''), { stopActivity: request.stopActivity === true })
      case 'workspace/unarchiveSession':
        return state.unarchiveSessionValue(String(request.sessionId ?? ''))
      case 'workspace/pinSession':
        return state.pinSessionValue(String(request.sessionId ?? ''))
      case 'workspace/unpinSession':
        return state.unpinSessionValue(String(request.sessionId ?? ''))
      case 'workspace/initializeDefault': {
        const path = typeof request.path === 'string' ? request.path : undefined
        const value = state.initializeDefaultWorkspace(path)
        if (value !== undefined) log(`[native] workspace/initializeDefault created ${value.workspace.workspaceId}`)
        return value
      }
      default:
        throw new HostCallError('gateway/method-unavailable', `Phase-C host does not implement ${method}`, { endpoint: method })
    }
  }

  /**
   * Forward a session-bound method, recording the local touch first so the audit
   * trail survives even when the upstream turn is rejected.
   * @param {string} method
   * @param {Record<string, unknown>} args
   */
  async function sessionForward(method, args) {
    const request = requestOf(args)
    /** @type {{sessionId?: string, address?: {sessionId?: string}}} */
    const target = request
    const sessionId = typeof target.sessionId === 'string'
      ? target.sessionId
      : typeof target.address?.sessionId === 'string' ? target.address.sessionId : ''
    if (sessionId.length > 0 && (method === 'session/cancel')) {
      state.appendEvent(sessionId, { kind: 'cancel', requestId: request.requestId ?? null })
    }
    return client.request(method, args)
  }

  /**
   * `settings/describe`: the cached upstream document (refreshed when a fill is
   * possible) with the local user-layer overlay applied. Always answerable.
   * @param {Record<string, unknown>} args
   */
  async function describeSettings(args) {
    void args
    if (state.getEnum('settings/describe', {}) === undefined) {
      try {
        await refreshEnum('settings/describe')
      } catch (cause) {
        log(`[native] settings/describe answered without the upstream document (${fail(cause)})`)
      }
    }
    return settings.describe()
  }

  /**
   * `settings/mutate|update|replace`: the upstream Host owns the agent
   * configuration, so forward when it is reachable; otherwise apply the local
   * overlay (which is what keeps the shell's own chrome state, such as the
   * first-run notice acknowledgement, working offline).
   * @param {string} method
   * @param {Record<string, unknown>} args
   */
  async function settingsWrite(method, args) {
    try {
      const value = await client.request(method, args)
      void refreshEnum('settings/describe').catch(() => {})
      return { value, local: false }
    } catch (cause) {
      if (!isUpstreamUnavailable(cause)) throw cause
      const request = requestOf(args)
      const value = method === 'settings/update'
        ? settings.update(request)
        : method === 'settings/replace' ? settings.replace(request) : settings.mutate(request)
      log(`[native] ${method} applied locally (upstream ${fail(cause)})`)
      return { value, local: true }
    }
  }

  /**
   * The installed client-module rows, shared by `pluginInventory/list` and
   * `pluginManager/listPlugins` (the shapes are the same entries; the manager
   * list adds `readOnlyReason`).
   * @returns {Array<Record<string, unknown>>}
   */
  function pluginEntries() {
    /** @type {Array<Record<string, unknown>>} */
    const entries = [{ entryId: 'include', moduleName: 'cordis:include', enabled: true, fiberPhase: 'active', readOnlyReason: 'unaddressable' }]
    const seen = new Set()
    for (const entry of registry?.entries() ?? []) {
      const moduleName = entry?.id
      if (typeof moduleName !== 'string' || seen.has(moduleName)) continue
      seen.add(moduleName)
      const short = moduleName.startsWith('@deepseek-ai/') ? moduleName.slice('@deepseek-ai/'.length) : moduleName
      entries.push({
        entryId: `include:${short}`,
        moduleName,
        enabled: true,
        fiberPhase: 'active',
        readOnlyReason: 'management-required',
      })
    }
    return entries
  }

  /**
   * `pluginInventory/list`: the installed client-module inventory, built from
   * the local registry. Shape: `{entries,agentPresets,managementAvailable}`
   * (captured from the live Host). The plugin settings panel renders this list
   * and the plugin manager's two lists below; answering them keeps the panel
   * from showing its "cannot read all plugins" degradation.
   */
  function pluginInventory() {
    return { entries: pluginEntries(), agentPresets: [], managementAvailable: true }
  }

  /**
   * `pluginManager/listBundles`: one local bundle standing for the registry
   * fixture (the official install's own module table), with one row per client
   * module. Shape captured from the live Host.
   */
  function localPluginBundles() {
    const release = registry?.snapshot()?.release
    const version = typeof release?.version === 'string' ? release.version : 'local'
    return [{
      name: 'host-c/local-client-modules',
      official: false,
      availability: 'installation',
      version,
      description: 'Local client-module registry composed by the Phase-C Host (fixtures/host-c/client-modules.json)',
      meta: {
        title: 'host-c/local-client-modules',
        description: 'Local client-module registry composed by the Phase-C Host',
      },
      enabled: true,
      installed: true,
      optional: false,
      removable: false,
      readOnlyReason: 'management-required',
      rows: pluginEntries()
        .filter((entry) => typeof entry.moduleName === 'string' && entry.moduleName.startsWith('@deepseek-ai/'))
        .map((entry) => ({
          rowId: String(entry.entryId).replace(/^include:/, ''),
          moduleName: entry.moduleName,
          entryId: entry.entryId,
        })),
    }]
  }

  /**
   * Route one unary call. Returns the value **and whether it was answered
   * locally** (the server's `local`/`forwarded` counters need the distinction).
   * @param {string} method
   * @param {Record<string, unknown>} args
   * @returns {Promise<{value: unknown, local: boolean}>}
   */
  async function call(method, args) {
    if (method === 'session/list') return { value: await sessionList(args), local: true }
    if (method === 'pluginInventory/list') return { value: pluginInventory(), local: true }
    if (method === 'pluginManager/listPlugins') return { value: pluginEntries(), local: true }
    if (method === 'pluginManager/listBundles') return { value: localPluginBundles(), local: true }
    if (method === 'settings/describe') return { value: await describeSettings(args), local: true }
    if (SETTINGS_UNARY.has(method)) return settingsWrite(method, args)
    if (method in ENUM_ARGS) {
      const cached = enumValue(method, args)
      if (cached !== undefined) return { value: cached, local: true }
      return { value: await enumMissing(method, args), local: true }
    }
    if (WORKSPACE_WRITE_UNARY.has(method)) return { value: workspaceWrite(method, args), local: true }
    const panel = panelCall(method, args)
    if (panel.handled) return { value: panel.value, local: true }
    if (method === 'session/create') return sessionCreate(args)
    if (method === 'session/prompt') return sessionPrompt(args)
    if (LOCAL_TURN_UNARY.has(method)) {
      const request = requestOf(args)
      const sessionId = typeof request.sessionId === 'string'
        ? request.sessionId
        : typeof request.address?.sessionId === 'string' ? request.address.sessionId : ''
      return { value: await sessionCall(method, args), local: turns.isLocal(sessionId) }
    }
    if (UPSTREAM_UNARY.has(method)) {
      // `$events/result` has no local waterfall to answer; with no upstream it is
      // accepted as a no-op instead of failing the caller's whole waterfall loop.
      try {
        return { value: await sessionForward(method, args), local: false }
      } catch (cause) {
        if (method === '$events/result' && isUpstreamUnavailable(cause)) {
          log('[native] $events/result accepted locally (no local waterfall answers)')
          return { value: undefined, local: true }
        }
        throw cause
      }
    }
    throw new HostCallError('gateway/method-unavailable', `Phase-C host does not implement ${method}`, {
      endpoint: method,
    })
  }

  return {
    call,
    syncAll,
    syncShell,
    refreshSessions,
    refreshRegistry,
    refreshEnum,
    firstFrame,
    sessionList,
    enumValue,
    /** Cached shell document (offline first screen), or null. */
    readShell: () => state.readShell(),
    upstreamUrl,
    /** Does this method have a local answer when the upstream is gone? */
    handlesLocally: (method) => method === 'session/list' || method === 'pluginInventory/list'
      || method === 'pluginManager/listPlugins' || method === 'pluginManager/listBundles'
      || method in ENUM_ARGS
      || SETTINGS_UNARY.has(method) || WORKSPACE_WRITE_UNARY.has(method) || PANEL_UNARY.has(method) || LOCAL_TURN_UNARY.has(method),
  }
}

/**
 * Unwrap the contract's `{request: …}` argument wrapper (some endpoints take
 * bare fields).
 * @param {Record<string, unknown>} args
 * @returns {any}
 */
function requestOf(args) {
  const request = /** @type {any} */ (args)?.request
  return request !== null && typeof request === 'object' ? request : (args ?? {})
}

/**
 * Is this failure "the upstream Agent Host is not reachable" (as opposed to a
 * rejection the caller must see)?
 * @param {unknown} cause
 * @returns {boolean}
 */
export function isUpstreamUnavailable(cause) {
  const error = /** @type {any} */ (cause)
  if (error instanceof NetworkError || error instanceof TimeoutError || error instanceof ProtocolError
    || error instanceof AuthError || error instanceof ForbiddenError) return true
  const code = typeof error?.code === 'string' ? error.code : ''
  return code === 'host/upstream-unavailable' || code === 'host/upstream-unreachable'
    || code === 'host/upstream-timeout' || code === 'host/upstream-auth'
    || code === 'host/upstream-forbidden' || code === 'cli/timeout'
}

/**
 * One-line failure text for logs.
 * @param {unknown} cause
 */
function fail(cause) {
  const error = /** @type {{code?: string, message?: string}} */ (cause)
  return `${error?.code ?? error?.name ?? 'error'}${typeof error?.message === 'string' ? `: ${error.message}` : ''}`
}

/** Fresh correlation id for local stream frames. */
export function localId(prefix = '') {
  return `${prefix}${randomUUID()}`
}
