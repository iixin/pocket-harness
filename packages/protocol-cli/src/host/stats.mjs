/**
 * In-process counters for the compatible Host.
 *
 * Deliverable #4 of Phase A is "which methods does the official UI really
 * call?"; Phase B adds the question that matters next: "which of them does this
 * Host answer itself?" - hence `local` next to `forwarded` for unary calls and
 * streams. Nothing here touches the wire; it only observes what the router
 * already decided to do.
 */

/**
 * @typedef {{forwarded: number, local: number, blocked: number, errors: number, items: number, totalMs: number}} ApiCounter
 * @typedef {{allowed: number, local: number, blocked: number, items: number, errors: number, ends: number}} StreamCounter
 */

export class HostStats {
  constructor() {
    this.startedAt = Date.now()
    /** @type {Map<string, ApiCounter>} */
    this.api = new Map()
    /** @type {Map<string, StreamCounter>} */
    this.streams = new Map()
    /** @type {Map<string, number>} */
    this.staticPaths = new Map()
    this.indexRequests = 0
    this.tokenExchanges = 0
    this.unauthorized = 0
    this.muxConnections = 0
    this.muxConnectionsRejected = 0
    this.lastSessionListItems = null
    this.upstreamSessionListItems = null
    this.shellCacheHits = 0
    this.pluginCacheHits = 0
    this.pluginCacheMisses = 0
    /** Phase C: trust-fence rejections (403 before authentication). */
    this.fenceRejections = 0
    /** Phase C: client modules served from the local registry. */
    this.moduleBundles = 0
    this.moduleBundleEntries = 0
    this.moduleBundleBytes = 0
    /** Phase C: /plugins/events SSE clients ever accepted. */
    this.hmrConnections = 0
    /** Phase C: v2 API Peers minted by `GET /connect`. */
    this.apiPeersMinted = 0
  }

  /**
   * @param {string} method
   * @returns {ApiCounter}
   */
  #apiCounter(method) {
    let counter = this.api.get(method)
    if (counter === undefined) {
      counter = { forwarded: 0, local: 0, blocked: 0, errors: 0, items: 0, totalMs: 0 }
      this.api.set(method, counter)
    }
    return counter
  }

  /**
   * @param {string} endpoint
   * @returns {StreamCounter}
   */
  #streamCounter(endpoint) {
    let counter = this.streams.get(endpoint)
    if (counter === undefined) {
      counter = { allowed: 0, local: 0, blocked: 0, items: 0, errors: 0, ends: 0 }
      this.streams.set(endpoint, counter)
    }
    return counter
  }

  /** @param {string} method */
  recordApiAllowed(method) {
    this.#apiCounter(method).forwarded += 1
  }

  /**
   * Record one call answered by this Host's own implementation.
   * @param {string} method
   */
  recordApiLocal(method) {
    this.#apiCounter(method).local += 1
  }

  /** @param {string} method */
  recordApiBlocked(method) {
    this.#apiCounter(method).blocked += 1
  }

  /**
   * @param {string} method
   * @param {number} elapsedMs
   * @param {number} [items]
   */
  recordApiResult(method, elapsedMs, items = 0) {
    const counter = this.#apiCounter(method)
    counter.totalMs += elapsedMs
    counter.items += items
  }

  /** @param {string} method */
  recordApiError(method) {
    this.#apiCounter(method).errors += 1
  }

  /** @param {string} endpoint */
  recordStreamAllowed(endpoint) {
    this.#streamCounter(endpoint).allowed += 1
  }

  /** @param {string} endpoint */
  recordStreamLocal(endpoint) {
    this.#streamCounter(endpoint).local += 1
  }

  /** @param {string} endpoint */
  recordStreamBlocked(endpoint) {
    this.#streamCounter(endpoint).blocked += 1
  }

  /** @param {string} endpoint */
  recordStreamItem(endpoint) {
    this.#streamCounter(endpoint).items += 1
  }

  /** @param {string} endpoint */
  recordStreamError(endpoint) {
    this.#streamCounter(endpoint).errors += 1
  }

  /** @param {string} endpoint */
  recordStreamEnd(endpoint) {
    this.#streamCounter(endpoint).ends += 1
  }

  /**
   * Group raw static paths so the snapshot stays readable (`/assets/...`).
   * @param {string} pathname
   */
  recordStatic(pathname) {
    const parts = pathname.split('/').filter((part) => part.length > 0)
    const key = parts.length === 0 ? '/' : `/${parts[0]}/${parts.length > 1 ? '…' : ''}`
    this.staticPaths.set(key, (this.staticPaths.get(key) ?? 0) + 1)
  }

  /** @param {number} items */
  recordSessionList(items) {
    this.lastSessionListItems = items
  }

  /**
   * Phase C: one combo `/plugins/??…` answer from the local registry.
   * @param {number} modules
   * @param {number} bytes
   */
  recordModuleBundle(modules, bytes) {
    this.moduleBundles += 1
    this.moduleBundleEntries += modules
    this.moduleBundleBytes += bytes
  }

  /** @returns {Record<string, unknown>} */
  snapshot() {
    /** @param {Map<string, any>} map */
    const totalOf = (value) => {
      if (typeof value === 'number') return value
      if (value !== null && typeof value === 'object' && 'forwarded' in value) return value.forwarded + value.blocked
      if (value !== null && typeof value === 'object' && 'allowed' in value) return value.allowed + value.blocked
      return 0
    }
    /** @param {Map<string, any>} map */
    const sortMap = (map) => Object.fromEntries(
      [...map.entries()].sort((left, right) => totalOf(right[1]) - totalOf(left[1])),
    )
    return {
      startedAt: new Date(this.startedAt).toISOString(),
      uptimeMs: Date.now() - this.startedAt,
      api: sortMap(this.api),
      streams: sortMap(this.streams),
      staticPaths: sortMap(this.staticPaths),
      indexRequests: this.indexRequests,
      tokenExchanges: this.tokenExchanges,
      unauthorized: this.unauthorized,
      muxConnections: this.muxConnections,
      muxConnectionsRejected: this.muxConnectionsRejected,
      lastSessionListItems: this.lastSessionListItems,
      shellCacheHits: this.shellCacheHits,
      pluginCacheHits: this.pluginCacheHits,
      pluginCacheMisses: this.pluginCacheMisses,
      fenceRejections: this.fenceRejections,
      moduleBundles: this.moduleBundles,
      moduleBundleEntries: this.moduleBundleEntries,
      moduleBundleBytes: this.moduleBundleBytes,
      hmrConnections: this.hmrConnections,
      apiPeersMinted: this.apiPeersMinted,
    }
  }
}
