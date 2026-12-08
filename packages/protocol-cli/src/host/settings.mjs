/**
 * Phase C: a **local settings writer**.
 *
 * Phase B only cached `settings/describe` and refused `settings/mutate` with
 * `gateway/method-unavailable`. The official shell uses `settings/mutate` for
 * ordinary UI state - the first-run preview notice is acknowledged by
 * `settings/mutate {ns:"ui-settings-general", ops:[{op:"set",path:["welcomeNoticeVersion"],value:"…"}]}`
 * - so refusing the write leaves the notice on screen with
 * "暂时无法保存确认状态" even though the whole conversation pipeline works.
 *
 * This module keeps a small, path-addressed **local overlay** of user settings
 * sections on top of whatever `settings/describe` already answers (the Phase-B
 * upstream cache, or the built-in empty default). The write endpoints
 * (`settings/mutate`, `settings/update`, `settings/replace`) apply the official
 * path-addressed edits and answer the official namespace view, so the shell's
 * own chrome state persists in `state.json`. It is not a configuration engine:
 * the schema and the values come from the cache; only the user layer is ours.
 */

/** Namespace keys the local overlay can describe without a cache entry. */
const MINIMAL_SCHEMA = Object.freeze({ type: 'object', dict: {} })

/**
 * @param {unknown} value
 * @returns {any}
 */
function isRecord(value) {
  return value !== null && typeof value === 'object' && !Array.isArray(value)
}

/**
 * Deep-merge `patch` onto `base` (plain JSON objects only).
 * @param {any} base
 * @param {any} patch
 * @returns {any}
 */
function merge(base, patch) {
  if (!isRecord(base) || !isRecord(patch)) return structuredClone(patch)
  const out = structuredClone(base)
  for (const [key, value] of Object.entries(patch)) {
    out[key] = isRecord(value) && isRecord(out[key]) ? merge(out[key], value) : structuredClone(value)
  }
  return out
}

/**
 * Resolve one `ops` edit list against a section.
 * @param {any} section
 * @param {Array<{op: string, path: string[], value?: unknown}>} ops
 * @returns {any}
 */
function applyOps(section, ops) {
  let current = isRecord(section) ? structuredClone(section) : {}
  for (const op of ops) {
    const path = Array.isArray(op?.path) ? op.path.map(String) : []
    if (path.length === 0) continue
    if (op.op === 'unset') {
      let node = current
      for (const key of path.slice(0, -1)) {
        if (!isRecord(node[key])) return current
        node = node[key]
      }
      delete node[path[path.length - 1]]
      continue
    }
    if (op.op !== 'set') continue
    let node = current
    for (const key of path.slice(0, -1)) {
      if (!isRecord(node[key])) node[key] = {}
      node = node[key]
    }
    node[path[path.length - 1]] = structuredClone(op.value)
  }
  return current
}

/**
 * @typedef {object} LocalSettingsOptions
 * @property {import('./state.mjs').HostState} state
 * @property {(line: string) => void} [log]
 */

export class LocalSettings {
  /**
   * @param {LocalSettingsOptions} options
   */
  constructor({ state, log = () => {} }) {
    this.state = state
    this.log = log
  }

  /** @returns {{namespaces: Record<string, {revision: number, user: any}>}} */
  get data() {
    if (!isRecord(this.state.data.settings)) this.state.data.settings = { namespaces: {} }
    if (!isRecord(this.state.data.settings.namespaces)) this.state.data.settings.namespaces = {}
    return this.state.data.settings
  }

  /**
   * The cached upstream describe document (`settings/describe`), if any.
   * @returns {any|undefined}
   */
  cachedDescribe() {
    return this.state.getEnum('settings/describe', {})?.value
  }

  /**
   * Build the describe answer: the cached document (or empty default) with the
   * local user layer merged onto every namespace it touches.
   * @returns {any}
   */
  describe() {
    /** @type {any} */
    const base = isRecord(this.cachedDescribe())
      ? structuredClone(this.cachedDescribe())
      : { writable: true, hasDocument: true, namespaces: [] }
    if (!Array.isArray(base.namespaces)) base.namespaces = []
    // A local Host can always accept its own chrome writes (the preview notice
    // ack, UI preferences). The underlying agent configuration is still the
    // upstream document, which is why online writes are forwarded first.
    base.writable = true
    base.hasDocument = true
    for (const [ns, stored] of Object.entries(this.data.namespaces)) {
      const index = base.namespaces.findIndex((entry) => entry?.ns === ns)
      const section = isRecord(stored.user) ? stored.user : {}
      if (index < 0) {
        base.namespaces.push({
          autoGenerate: false,
          ns,
          schema: structuredClone(MINIMAL_SCHEMA),
          value: structuredClone(section),
          base: {},
          user: structuredClone(section),
          applies: 'live',
          secrets: [],
          revision: stored.revision,
        })
        continue
      }
      const entry = base.namespaces[index]
      base.namespaces[index] = this.#view(ns, section, stored.revision, entry)
    }
    return base
  }

  /**
   * One namespace view, using the cached schema when there is one.
   * @param {string} ns
   * @param {any} section
   * @param {number} revision
   * @param {any} [known]
   */
  #view(ns, section, revision, known = undefined) {
    const cached = known ?? (Array.isArray(this.cachedDescribe()?.namespaces)
      ? this.cachedDescribe().namespaces.find((entry) => entry?.ns === ns)
      : undefined)
    return {
      autoGenerate: typeof cached?.autoGenerate === 'boolean' ? cached.autoGenerate : false,
      ns,
      schema: isRecord(cached?.schema) || cached?.schema !== undefined ? structuredClone(cached.schema) : structuredClone(MINIMAL_SCHEMA),
      value: merge(isRecord(cached?.base) ? cached.base : {}, section),
      base: isRecord(cached?.base) ? structuredClone(cached.base) : {},
      user: structuredClone(section),
      applies: 'live',
      secrets: Array.isArray(cached?.secrets) ? structuredClone(cached.secrets) : [],
      revision,
    }
  }

  /**
   * `settings/mutate {ns, ops, expectedRevision?}`.
   * @param {{ns?: string, ops?: Array<{op: string, path: string[], value?: unknown}>, expectedRevision?: number}} args
   */
  mutate(args = {}) {
    const ns = typeof args.ns === 'string' && args.ns.length > 0 ? args.ns : 'ui-settings-general'
    const stored = this.data.namespaces[ns] ?? { revision: 0, user: {} }
    const section = applyOps(stored.user, Array.isArray(args.ops) ? args.ops : [])
    const revision = stored.revision + 1
    this.data.namespaces[ns] = { revision, user: section }
    this.state.save()
    this.log(`[settings] ${ns} mutate revision=${revision} ops=${(args.ops ?? []).length}`)
    return this.#view(ns, section, revision)
  }

  /**
   * `settings/update {ns, patch, expectedRevision?}`.
   * @param {{ns?: string, patch?: Record<string, unknown>}} args
   */
  update(args = {}) {
    const ns = typeof args.ns === 'string' && args.ns.length > 0 ? args.ns : 'ui-settings-general'
    const stored = this.data.namespaces[ns] ?? { revision: 0, user: {} }
    const section = merge(stored.user, isRecord(args.patch) ? args.patch : {})
    const revision = stored.revision + 1
    this.data.namespaces[ns] = { revision, user: section }
    this.state.save()
    this.log(`[settings] ${ns} update revision=${revision}`)
    return this.#view(ns, section, revision)
  }

  /**
   * `settings/replace {ns, value, expectedRevision?}` - replace the user section.
   * @param {{ns?: string, value?: unknown}} args
   */
  replace(args = {}) {
    const ns = typeof args.ns === 'string' && args.ns.length > 0 ? args.ns : 'ui-settings-general'
    const stored = this.data.namespaces[ns] ?? { revision: 0, user: {} }
    const section = isRecord(args.value) ? structuredClone(args.value) : {}
    const revision = stored.revision + 1
    this.data.namespaces[ns] = { revision, user: section }
    this.state.save()
    this.log(`[settings] ${ns} replace revision=${revision}`)
    return this.#view(ns, section, revision)
  }
}

/** Methods this module owns. */
export const SETTINGS_UNARY = Object.freeze(new Set([
  'settings/describe',
  'settings/mutate',
  'settings/update',
  'settings/replace',
]))

/**
 * @param {{state: import('./state.mjs').HostState, log?: (line: string) => void}} options
 */
export function createLocalSettings({ state, log }) {
  return new LocalSettings({ state, log })
}
