/**
 * Phase-B local state: the persisted snapshot that turns the hot path from
 * "forward the upstream answer" into "answer locally".
 *
 * Layout under `stateDir` (default `~/.dsh-ports/host-b`):
 *   state.json                 registry, session index, enum cache, stream
 *                              baselines, local event log
 *   shell/index.html           the upstream shell document **including** its
 *                              `__DSH_BOOT__` plugin list (offline first screen)
 *   shell/plugins/<sha1>.json  one cached `/plugins/*` response (offline plugin
 *                              bundles; the official shell cannot boot without
 *                              them)
 *
 * Everything here is written atomically (`<file>.tmp` + rename) and read
 * tolerantly: a corrupt file degrades to the built-in defaults instead of
 * failing startup.
 *
 * The store is also the **registry's** in-memory owner: every mutation
 * (`upsertWorkspace`, `removeWorkspace`, `orderWorkspaces`, `archiveSession`,
 * `pinSession`) emits the exact `workspace/follow` increment frame documented by
 * `dsh-api-workspace-controller/client.js`:
 *   baseline/replace {value:{items,archivedSessionIds,pinnedSessionIds}}
 *   upsert {workspace}  remove {workspaceId}  order {workspaceIds}
 *   archived {archivedSessionIds}  pinned {pinnedSessionIds}
 * Streams subscribe through {@link HostState.subscribe}; the mux layer turns
 * those frames into `item` frames on `workspace/follow`.
 */

import { createHash, randomUUID } from 'node:crypto'
import { chmodSync, closeSync, existsSync, mkdirSync, openSync, readFileSync, readdirSync, renameSync, statSync, writeSync } from 'node:fs'
import { basename, join, resolve as resolvePath } from 'node:path'

/** Default state-directory name under the dsh-ports home. */
export const STATE_VERSION = 1

/**
 * @typedef {object} WorkspaceEntry
 * @property {string} workspaceId
 * @property {string} path
 * @property {string} title
 * @property {string[]} sessionIds
 * @property {string} createdAt
 * @property {string} updatedAt
 *
 * @typedef {object} WorkspaceValue
 * @property {WorkspaceEntry[]} items
 * @property {string[]} archivedSessionIds
 * @property {string[]} pinnedSessionIds
 *
 * @typedef {object} SessionSummary
 * @property {string} sessionId
 * @property {number} updatedAt
 * @property {boolean} agentAvailable
 * @property {string} formatStatus
 * @property {boolean} running
 * @property {boolean} blank
 * @property {string|undefined} parentSessionId
 * @property {string} origin
 * @property {string} cwd
 * @property {object} projections
 */

/** @returns {WorkspaceValue} */
function emptyWorkspaceValue() {
  return { items: [], archivedSessionIds: [], pinnedSessionIds: [] }
}

/** Canonical cache key for one (method, args) pair. */
function enumKey(method, args) {
  return `${method}|${JSON.stringify(args ?? {})}`
}

/** Stable short hash used as a cache filename. */
function sha1(text) {
  return createHash('sha1').update(text).digest('hex')
}

/**
 * Write a file atomically (same directory tmp file + rename).
 * @param {string} file
 * @param {string|Buffer} data
 */
function writeAtomic(file, data) {
  const tmp = `${file}.${process.pid}.tmp`
  const fd = openSync(tmp, 'w')
  try {
    writeSync(fd, data)
  } finally {
    closeSync(fd)
  }
  renameSync(tmp, file)
}

/**
 * The Phase-B local store. One instance per Host process.
 */
export class HostState {
  /**
   * @param {object} options
   * @param {string} options.dir - state directory (created on demand)
   * @param {(line: string) => void} [options.log]
   */
  constructor({ dir, log = () => {} }) {
    this.dir = dir
    this.log = log
    /** @type {Record<string, unknown>} */
    this.data = {
      version: STATE_VERSION,
      upstream: null,
      syncedAt: null,
      registry: { ...emptyWorkspaceValue(), at: null },
      sessions: { items: [], at: null },
      enums: {},
      control: { baseline: null, at: null },
      access: { baseline: null, at: null },
      eventLog: {},
      turns: {},
      settings: { namespaces: {} },
    }
    /** @type {Set<(frame: any) => void>} */
    this.workspaceListeners = new Set()
    /** @type {Set<(event: any) => void>} */
    this.sessionListeners = new Set()
    this.loaded = false
  }

  // ------------------------------------------------------------------ loading

  /** Load `state.json` if present; never throws. */
  load() {
    if (this.loaded) return this
    this.loaded = true
    const file = join(this.dir, 'state.json')
    if (!existsSync(file)) return this
    try {
      const parsed = JSON.parse(readFileSync(file, 'utf8'))
      if (parsed === null || typeof parsed !== 'object' || parsed.version !== STATE_VERSION) {
        this.log(`[state] ignoring state.json with unsupported version ${JSON.stringify(parsed?.version)}`)
        return this
      }
      const registry = parsed.registry ?? {}
      const sessions = parsed.sessions ?? {}
      this.data = {
        version: STATE_VERSION,
        upstream: typeof parsed.upstream === 'string' ? parsed.upstream : null,
        syncedAt: typeof parsed.syncedAt === 'string' ? parsed.syncedAt : null,
        registry: {
          items: Array.isArray(registry.items) ? registry.items : [],
          archivedSessionIds: Array.isArray(registry.archivedSessionIds) ? registry.archivedSessionIds : [],
          pinnedSessionIds: Array.isArray(registry.pinnedSessionIds) ? registry.pinnedSessionIds : [],
          at: typeof registry.at === 'number' ? registry.at : null,
        },
        sessions: {
          items: Array.isArray(sessions.items) ? sessions.items : [],
          at: typeof sessions.at === 'number' ? sessions.at : null,
        },
        enums: parsed.enums !== null && typeof parsed.enums === 'object' ? parsed.enums : {},
        control: { baseline: parsed.control?.baseline ?? null, at: parsed.control?.at ?? null },
        access: { baseline: parsed.access?.baseline ?? null, at: parsed.access?.at ?? null },
        eventLog: parsed.eventLog !== null && typeof parsed.eventLog === 'object' ? parsed.eventLog : {},
        turns: parsed.turns !== null && typeof parsed.turns === 'object' ? parsed.turns : {},
        settings: parsed.settings !== null && typeof parsed.settings === 'object' ? parsed.settings : { namespaces: {} },
      }
    } catch (cause) {
      this.log(`[state] cannot read state.json: ${cause?.message ?? cause}`)
    }
    return this
  }

  /** Persist the whole state file. Never throws (a broken disk must not kill the Host). */
  save() {
    try {
      mkdirSync(this.dir, { recursive: true, mode: 0o700 })
      const file = join(this.dir, 'state.json')
      writeAtomic(file, `${JSON.stringify(this.data)}\n`)
      try {
        // The state holds the session index and redacted settings; keep it
        // per-user like the credential jar (no-op on Windows, where the profile
        // ACL scopes it).
        chmodSync(file, 0o600)
      } catch {
        // Windows has no POSIX mode bits.
      }
    } catch (cause) {
      this.log(`[state] cannot write state.json: ${cause?.message ?? cause}`)
    }
  }

  /** @param {string} origin */
  setUpstream(origin) {
    this.data.upstream = origin
  }

  /** Mark a completed sync. */
  markSynced(at = Date.now()) {
    this.data.syncedAt = new Date(at).toISOString()
  }

  // ------------------------------------------------------------- session index

  /** @returns {SessionSummary[]} */
  sessionItems() {
    const items = this.data.sessions.items
    return Array.isArray(items) ? items : []
  }

  /** The `session/list` value: exactly one `items` array, like the real Host. */
  sessionListValue() {
    return { items: this.sessionItems() }
  }

  /**
   * Replace the whole index with a fresh upstream page, preserving local-only
   * rows (sessions created through this Host that the upstream page has not
   * surfaced yet).
   * @param {SessionSummary[]} items
   * @param {{keepLocal?: boolean}} [options]
   */
  replaceSessions(items, { keepLocal = true } = {}) {
    /** @type {Map<string, SessionSummary>} */
    const merged = new Map()
    for (const item of items ?? []) {
      if (item !== null && typeof item === 'object' && typeof item.sessionId === 'string') merged.set(item.sessionId, item)
    }
    if (keepLocal) {
      for (const item of this.sessionItems()) {
        if (!merged.has(item.sessionId)) merged.set(item.sessionId, item)
      }
    }
    const ordered = [...merged.values()].sort((left, right) => (right.updatedAt ?? 0) - (left.updatedAt ?? 0))
    this.data.sessions = { items: ordered, at: Date.now() }
    this.save()
  }

  /**
   * Insert/update one row (used right after a local `session/create`).
   * @param {SessionSummary} item
   */
  upsertSession(item) {
    const items = this.sessionItems().filter((existing) => existing.sessionId !== item.sessionId)
    items.unshift(item)
    this.data.sessions = { items, at: Date.now() }
    this.save()
  }

  /** @param {string} sessionId */
  removeSession(sessionId) {
    const items = this.sessionItems().filter((item) => item.sessionId !== sessionId)
    this.data.sessions = { items, at: Date.now() }
    this.save()
  }

  /** @param {string} sessionId @returns {SessionSummary|undefined} */
  session(sessionId) {
    return this.sessionItems().find((item) => item.sessionId === sessionId)
  }

  /** @returns {number|null} */
  sessionsSyncedAt() {
    return this.data.sessions.at ?? null
  }

  // -------------------------------------------------------- workspace registry

  /** @returns {WorkspaceValue} */
  registryValue() {
    const registry = this.data.registry
    return {
      items: Array.isArray(registry.items) ? registry.items : [],
      archivedSessionIds: Array.isArray(registry.archivedSessionIds) ? registry.archivedSessionIds : [],
      pinnedSessionIds: Array.isArray(registry.pinnedSessionIds) ? registry.pinnedSessionIds : [],
    }
  }

  /** @returns {number|null} */
  registrySyncedAt() {
    return this.data.registry.at ?? null
  }

  /**
   * Replace the registry from an upstream `workspace/follow` baseline.
   * @param {{items?: WorkspaceEntry[], archivedSessionIds?: string[], pinnedSessionIds?: string[]}} value
   * @returns {boolean} whether anything differed from the previous registry
   */
  replaceRegistry(value) {
    const next = {
      items: Array.isArray(value?.items) ? value.items : [],
      archivedSessionIds: Array.isArray(value?.archivedSessionIds) ? value.archivedSessionIds : [],
      pinnedSessionIds: Array.isArray(value?.pinnedSessionIds) ? value.pinnedSessionIds : [],
      at: Date.now(),
    }
    const changed = JSON.stringify(this.registryValue()) !== JSON.stringify({
      items: next.items,
      archivedSessionIds: next.archivedSessionIds,
      pinnedSessionIds: next.pinnedSessionIds,
    })
    this.data.registry = next
    this.save()
    return changed
  }

  /**
   * Emit one `workspace/follow` increment to every subscriber.
   * @param {Record<string, unknown>} frame
   */
  emitWorkspace(frame) {
    for (const listener of [...this.workspaceListeners]) {
      try {
        listener(frame)
      } catch (cause) {
        this.log(`[state] workspace listener failed: ${cause?.message ?? cause}`)
      }
    }
  }

  /**
   * Subscribe to registry increment frames.
   * @param {(frame: Record<string, unknown>) => void} listener
   * @returns {() => void}
   */
  subscribeWorkspace(listener) {
    this.workspaceListeners.add(listener)
    return () => this.workspaceListeners.delete(listener)
  }

  /**
   * Subscribe to session projection frames.
   * @param {(event: Record<string, unknown>) => void} listener
   * @returns {() => void}
   */
  subscribeSession(listener) {
    this.sessionListeners.add(listener)
    return () => this.sessionListeners.delete(listener)
  }

  /**
   * @param {string} sessionId
   * @param {string} key
   * @param {unknown} value
   * @param {number} [seq]
   */
  emitProjection(sessionId, key, value, seq = 0) {
    const frame = {
      type: 'projection',
      sessionId,
      seq,
      changes: [{ key, val: value }],
    }
    for (const listener of [...this.sessionListeners]) {
      try {
        listener(frame)
      } catch (cause) {
        this.log(`[state] session listener failed: ${cause?.message ?? cause}`)
      }
    }
    return frame
  }

  /**
   * Upsert one Workspace row and emit `{type:'upsert', workspace}`.
   * @param {WorkspaceEntry} workspace
   */
  upsertWorkspace(workspace) {
    const items = this.registryValue().items.filter((item) => item.workspaceId !== workspace.workspaceId)
    items.unshift(workspace)
    this.data.registry.items = items
    this.save()
    const frame = { type: 'upsert', workspace }
    this.emitWorkspace(frame)
    return frame
  }

  /**
   * Remove one Workspace row and emit `{type:'remove', workspaceId}`.
   * @param {string} workspaceId
   */
  removeWorkspace(workspaceId) {
    this.data.registry.items = this.registryValue().items.filter((item) => item.workspaceId !== workspaceId)
    this.save()
    const frame = { type: 'remove', workspaceId }
    this.emitWorkspace(frame)
    return frame
  }

  /**
   * Replace the Workspace order and emit `{type:'order', workspaceIds}`.
   * @param {string[]} workspaceIds
   */
  orderWorkspaces(workspaceIds) {
    const value = this.registryValue()
    /** @type {WorkspaceEntry[]} */
    const ordered = []
    const byId = new Map(value.items.map((item) => [item.workspaceId, item]))
    for (const id of workspaceIds) {
      const item = byId.get(id)
      if (item !== undefined) {
        ordered.push(item)
        byId.delete(id)
      }
    }
    for (const item of byId.values()) ordered.push(item)
    this.data.registry.items = ordered
    this.save()
    const ids = ordered.map((item) => item.workspaceId)
    const frame = { type: 'order', workspaceIds: ids }
    this.emitWorkspace(frame)
    return frame
  }

  /**
   * Archive/unarchive one Session and emit `{type:'archived', archivedSessionIds}`.
   *
   * The real Host keeps an archived Session inside its Workspace's `sessionIds`
   * (observed on the live Host: the same id appears in both lists) and only adds
   * it to `archivedSessionIds`, so this does the same.
   * @param {string} sessionId
   * @param {boolean} archived
   */
  archiveSession(sessionId, archived) {
    const current = this.registryValue().archivedSessionIds.filter((id) => id !== sessionId)
    if (archived) current.unshift(sessionId)
    this.data.registry.archivedSessionIds = current
    this.save()
    const frame = { type: 'archived', archivedSessionIds: current }
    this.emitWorkspace(frame)
    return frame
  }

  /**
   * Pin/unpin one Session and emit `{type:'pinned', pinnedSessionIds}`.
   * @param {string} sessionId
   * @param {boolean} pinned
   */
  pinSession(sessionId, pinned) {
    const current = this.registryValue().pinnedSessionIds.filter((id) => id !== sessionId)
    if (pinned) current.unshift(sessionId)
    this.data.registry.pinnedSessionIds = current
    this.save()
    const frame = { type: 'pinned', pinnedSessionIds: current }
    this.emitWorkspace(frame)
    return frame
  }

  /**
   * The baseline frame served to a fresh `workspace/follow` subscriber.
   * @returns {{type: 'baseline', value: WorkspaceValue}}
   */
  baselineFrame() {
    return { type: 'baseline', value: this.registryValue() }
  }

  /**
   * Ensure a Session id is a member of a Workspace (`session/create` with a
   * `workspaceId`), emitting `upsert`. Does nothing when the registry has no
   * such Workspace (the next upstream sync will add it).
   * @param {string} workspaceId
   * @param {string} sessionId
   * @param {string} [sessionCwd]
   * @returns {WorkspaceEntry|undefined}
   */
  addSessionToWorkspace(workspaceId, sessionId, sessionCwd) {
    const value = this.registryValue()
    const workspace = value.items.find((item) => item.workspaceId === workspaceId)
    if (workspace === undefined) return undefined
    if (!Array.isArray(workspace.sessionIds)) workspace.sessionIds = []
    if (!workspace.sessionIds.includes(sessionId)) workspace.sessionIds.unshift(sessionId)
    workspace.updatedAt = new Date().toISOString()
    this.data.registry.items = value.items.map((item) => (item.workspaceId === workspaceId ? workspace : item))
    this.save()
    this.emitWorkspace({ type: 'upsert', workspace })
    void sessionCwd
    return workspace
  }

  // ------------------------------------------------------- workspace writes
  //
  // Phase C: the `workspace/*` write surface, on top of the registry that
  // already emits the increment frames. Result shapes come from the live
  // typert descriptors (`dsh-api-workspace-controller/lib/typert.host.js`):
  //   create               {path}                              -> {workspace, created}
  //   rename               {workspaceId, title}                -> {workspace}
  //   delete               {workspaceId}                       -> {deleted:true}
  //   insertBefore         {workspaceId, beforeWorkspaceId?}   -> {workspaceIds}
  //   insertSessionBefore  {workspaceId, sessionId, beforeSessionId?} -> {workspace}
  //   archiveSession       {sessionId, stopActivity?}          -> {archivedSessionIds}
  //   unarchiveSession     {sessionId}                         -> {archivedSessionIds}
  //   pinSession           {sessionId}                          -> {pinnedSessionIds}
  //   unpinSession         {sessionId}                          -> {pinnedSessionIds}
  //   initializeDefault    {}                                   -> {workspace}|undefined

  /**
   * @param {{path: string, title?: string}} input
   * @returns {{workspace: WorkspaceEntry, created: boolean} | {error: string}}
   */
  createWorkspace({ path, title } = /** @type {any} */ ({})) {
    if (typeof path !== 'string' || path.trim().length === 0) return { error: 'workspace path is required' }
    const absolute = resolvePath(path)
    let directory = false
    try {
      directory = statSync(absolute).isDirectory()
    } catch {
      directory = false
    }
    if (!directory) return { error: `workspace path is not a directory: ${absolute}` }
    const existing = this.registryValue().items.find((item) => {
      try {
        return resolvePath(item.path) === absolute
      } catch {
        return item.path === absolute
      }
    })
    if (existing !== undefined) return { workspace: existing, created: false }
    const now = new Date().toISOString()
    /** @type {WorkspaceEntry} */
    const workspace = {
      workspaceId: randomUUID(),
      path: absolute,
      title: typeof title === 'string' && title.trim().length > 0 ? title.trim() : basename(absolute),
      sessionIds: [],
      createdAt: now,
      updatedAt: now,
    }
    const items = this.registryValue().items
    items.unshift(workspace)
    this.data.registry.items = items
    this.save()
    this.emitWorkspace({ type: 'upsert', workspace })
    return { workspace, created: true }
  }

  /**
   * @param {string} workspaceId
   * @param {string} title
   * @returns {{workspace: WorkspaceEntry} | undefined}
   */
  renameWorkspace(workspaceId, title) {
    const value = this.registryValue()
    const workspace = value.items.find((item) => item.workspaceId === workspaceId)
    if (workspace === undefined || typeof title !== 'string') return undefined
    workspace.title = title
    workspace.updatedAt = new Date().toISOString()
    this.save()
    this.emitWorkspace({ type: 'upsert', workspace })
    return { workspace }
  }

  /**
   * @param {string} workspaceId
   * @returns {boolean}
   */
  deleteWorkspace(workspaceId) {
    const value = this.registryValue()
    if (!value.items.some((item) => item.workspaceId === workspaceId)) return false
    this.removeWorkspace(workspaceId)
    return true
  }

  /**
   * Move one Workspace before another (`beforeWorkspaceId` omitted = to the end).
   * @param {string} workspaceId
   * @param {string} [beforeWorkspaceId]
   * @returns {{workspaceIds: string[]} | undefined}
   */
  insertWorkspaceBefore(workspaceId, beforeWorkspaceId) {
    const value = this.registryValue()
    if (!value.items.some((item) => item.workspaceId === workspaceId)) return undefined
    const ids = value.items.map((item) => item.workspaceId).filter((id) => id !== workspaceId)
    if (beforeWorkspaceId === undefined) ids.push(workspaceId)
    else {
      const at = ids.indexOf(beforeWorkspaceId)
      if (at < 0) ids.push(workspaceId)
      else ids.splice(at, 0, workspaceId)
    }
    this.orderWorkspaces(ids)
    return { workspaceIds: ids }
  }

  /**
   * Reorder one Session inside a Workspace's manual order.
   * @param {string} workspaceId
   * @param {string} sessionId
   * @param {string} [beforeSessionId]
   * @returns {{workspace: WorkspaceEntry} | undefined}
   */
  insertSessionBefore(workspaceId, sessionId, beforeSessionId) {
    const value = this.registryValue()
    const workspace = value.items.find((item) => item.workspaceId === workspaceId)
    if (workspace === undefined) return undefined
    const ids = (Array.isArray(workspace.sessionIds) ? workspace.sessionIds : []).filter((id) => id !== sessionId)
    if (beforeSessionId === undefined) ids.push(sessionId)
    else {
      const at = ids.indexOf(beforeSessionId)
      if (at < 0) ids.push(sessionId)
      else ids.splice(at, 0, sessionId)
    }
    workspace.sessionIds = ids
    workspace.updatedAt = new Date().toISOString()
    this.save()
    this.emitWorkspace({ type: 'upsert', workspace })
    return { workspace }
  }

  /**
   * @param {string} sessionId
   * @param {{stopActivity?: boolean}} [options]
   * @returns {{archivedSessionIds: string[]}}
   */
  archiveSessionValue(sessionId, options = {}) {
    void options
    this.archiveSession(sessionId, true)
    return { archivedSessionIds: this.registryValue().archivedSessionIds }
  }

  /**
   * @param {string} sessionId
   * @returns {{archivedSessionIds: string[]}}
   */
  unarchiveSessionValue(sessionId) {
    this.archiveSession(sessionId, false)
    return { archivedSessionIds: this.registryValue().archivedSessionIds }
  }

  /**
   * @param {string} sessionId
   * @returns {{pinnedSessionIds: string[]}}
   */
  pinSessionValue(sessionId) {
    this.pinSession(sessionId, true)
    return { pinnedSessionIds: this.registryValue().pinnedSessionIds }
  }

  /**
   * @param {string} sessionId
   * @returns {{pinnedSessionIds: string[]}}
   */
  unpinSessionValue(sessionId) {
    this.pinSession(sessionId, false)
    return { pinnedSessionIds: this.registryValue().pinnedSessionIds }
  }

  /**
   * Create the default Workspace when the registry is empty; a no-op otherwise.
   * @param {string} [path]
   * @returns {{workspace: WorkspaceEntry} | undefined}
   */
  initializeDefaultWorkspace(path = process.cwd()) {
    if (this.registryValue().items.length > 0) return undefined
    const result = this.createWorkspace({ path })
    if ('error' in result) return undefined
    return { workspace: result.workspace }
  }

  // ------------------------------------------------------------ auth secret
  //
  // The official Host persists its browser-session signing secret (32 random
  // bytes) so minted cookies survive a restart; Phase C does the same, under
  // the state directory (`auth-secret`, base64url, mode 0600).

  /** @returns {Buffer|null} */
  readAuthSecret() {
    const file = join(this.dir, 'auth-secret')
    if (!existsSync(file)) return null
    try {
      const secret = Buffer.from(readFileSync(file, 'utf8').trim(), 'base64url')
      return secret.length === 32 ? secret : null
    } catch {
      return null
    }
  }

  /** @param {Buffer} secret */
  writeAuthSecret(secret) {
    try {
      mkdirSync(this.dir, { recursive: true, mode: 0o700 })
      const file = join(this.dir, 'auth-secret')
      writeAtomic(file, secret.toString('base64url'))
      try {
        chmodSync(file, 0o600)
      } catch {
        // Windows has no POSIX mode bits.
      }
      return true
    } catch (cause) {
      this.log(`[state] cannot write auth-secret: ${cause?.message ?? cause}`)
      return false
    }
  }

  // ------------------------------------------------------------ enum caching

  /**
   * Cache one enumeration answer under its exact argument shape.
   * @param {string} method
   * @param {Record<string, unknown>} args
   * @param {unknown} value
   */
  setEnum(method, args, value) {
    this.data.enums[enumKey(method, args)] = { value, at: Date.now() }
    this.save()
  }

  /**
   * Exact-args hit first, then any cached answer for the method (the offline
   * path: the shell always asks the same shapes, but an older cache may have
   * been written under a different wrapper).
   * @param {string} method
   * @param {Record<string, unknown>} args
   * @returns {{value: unknown, at: number}|undefined}
   */
  getEnum(method, args) {
    const exact = this.data.enums[enumKey(method, args)]
    if (exact !== undefined) return { value: exact.value, at: exact.at }
    const prefix = `${method}|`
    for (const [key, entry] of Object.entries(this.data.enums)) {
      if (key.startsWith(prefix)) return { value: entry.value, at: entry.at }
    }
    return undefined
  }

  /** @returns {number} how many cached enum answers exist */
  enumCacheSize() {
    return Object.keys(this.data.enums).length
  }

  // --------------------------------------------------- upstream stream caches

  /**
   * @param {{projections?: object}} baseline
   */
  setControlBaseline(baseline) {
    this.data.control = { baseline, at: Date.now() }
    this.save()
  }

  /** @returns {object|null} */
  controlBaseline() {
    return this.data.control.baseline ?? null
  }

  /**
   * @param {unknown} baseline
   */
  setAccessBaseline(baseline) {
    this.data.access = { baseline, at: Date.now() }
    this.save()
  }

  /** @returns {unknown|null} */
  accessBaseline() {
    return this.data.access.baseline ?? null
  }

  // ------------------------------------------------------------- local event log

  /**
   * Append one local bookkeeping entry (a prompt we admitted, a cancel we
   * forwarded, a create we served). This is *not* a replacement for the
   * upstream event log: it is the Host's own audit trail, used for
   * `session/state` fallbacks and the `/__host/stats` evidence.
   * @param {string} sessionId
   * @param {{kind: string} & Record<string, unknown>} entry
   */
  appendEvent(sessionId, entry) {
    const log = this.data.eventLog[sessionId] ?? { createdAt: new Date().toISOString(), entries: [] }
    log.entries.push({ at: Date.now(), ...entry })
    if (log.entries.length > 200) log.entries = log.entries.slice(-200)
    this.data.eventLog[sessionId] = log
    this.save()
    return entry
  }

  /**
   * @param {string} sessionId
   * @returns {Array<{at: number} & Record<string, unknown>>}
   */
  events(sessionId) {
    const log = this.data.eventLog[sessionId]
    return Array.isArray(log?.entries) ? log.entries : []
  }

  /** @returns {string[]} every session id with a local log */
  loggedSessionIds() {
    return Object.keys(this.data.eventLog)
  }

  // ----------------------------------------------------------- shell assets

  /** @param {string} html */
  cacheShell(html) {
    try {
      mkdirSync(join(this.dir, 'shell'), { recursive: true })
      writeAtomic(join(this.dir, 'shell', 'index.html'), html)
      return true
    } catch (cause) {
      this.log(`[shell] cannot cache index.html: ${cause?.message ?? cause}`)
      return false
    }
  }

  /** @returns {string|null} */
  readShell() {
    const file = join(this.dir, 'shell', 'index.html')
    if (!existsSync(file)) return null
    try {
      return readFileSync(file, 'utf8')
    } catch {
      return null
    }
  }

  /**
   * Cache one `/plugins/*` GET response (the official shell's client modules).
   * @param {string} url - path + search exactly as the browser asked for it
   * @param {{status: number, contentType: string, body: Buffer}} response
   */
  cachePlugin(url, { status, contentType, body }) {
    try {
      mkdirSync(join(this.dir, 'shell', 'plugins'), { recursive: true })
      const file = join(this.dir, 'shell', 'plugins', `${sha1(url)}.json`)
      writeAtomic(file, JSON.stringify({
        url,
        status,
        contentType,
        at: Date.now(),
        body: body.toString('base64'),
      }))
      return true
    } catch (cause) {
      this.log(`[shell] cannot cache plugin ${url}: ${cause?.message ?? cause}`)
      return false
    }
  }

  /**
   * @param {string} url
   * @returns {{status: number, contentType: string, body: Buffer, at: number}|null}
   */
  readPlugin(url) {
    const file = join(this.dir, 'shell', 'plugins', `${sha1(url)}.json`)
    if (!existsSync(file)) return null
    try {
      const parsed = JSON.parse(readFileSync(file, 'utf8'))
      return {
        status: Number(parsed.status ?? 200),
        contentType: typeof parsed.contentType === 'string' ? parsed.contentType : 'application/javascript; charset=utf-8',
        body: Buffer.from(String(parsed.body ?? ''), 'base64'),
        at: Number(parsed.at ?? 0),
      }
    } catch {
      return null
    }
  }

  /** @returns {number} number of cached plugin responses */
  pluginCacheSize() {
    const dir = join(this.dir, 'shell', 'plugins')
    if (!existsSync(dir)) return 0
    try {
      return readdirSync(dir).length
    } catch {
      return 0
    }
  }

  // -------------------------------------------------------------- introspection

  /** @returns {Record<string, unknown>} */
  snapshot() {
    return {
      version: this.data.version,
      upstream: this.data.upstream,
      syncedAt: this.data.syncedAt,
      sessions: this.sessionItems().length,
      sessionsSyncedAt: this.sessionsSyncedAt(),
      workspaces: this.registryValue().items.length,
      workspaceSessions: this.registryValue().items.reduce((sum, item) => sum + (item.sessionIds?.length ?? 0), 0),
      registrySyncedAt: this.registrySyncedAt(),
      archived: this.registryValue().archivedSessionIds.length,
      pinned: this.registryValue().pinnedSessionIds.length,
      enums: this.enumCacheSize(),
      loggedSessions: this.loggedSessionIds().length,
      shellCached: this.readShell() !== null,
      eventLogEntries: this.loggedSessionIds().reduce((sum, id) => sum + this.events(id).length, 0),
      turns: Object.keys(this.data.turns ?? {}).length,
      turnEvents: Object.values(this.data.turns ?? {}).reduce((sum, entry) => sum + (Array.isArray(entry?.events) ? entry.events.length : 0), 0),
    }
  }
}
