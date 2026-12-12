/**
 * Loopback HTTP service behind the desktop 「设备」 panel.
 *
 * Zero dependencies: `node:http` only. The browser cannot call the phone
 * directly (no CORS on the phone, and the page must not be trusted with the
 * phone token), so the Host is the single mediator.
 *
 *   GET  /mesh/api/devices            discovered + paired devices
 *   POST /mesh/api/scan               probe 10.144.0.0/24:17873 (30 s cache)
 *   POST /mesh/api/pair {id,code}     forward the 6-digit code, store the token
 *   GET  /mesh/api/sessions?id=<id>   forward /api/session.list, compact rows
 *   GET  /mesh/api/health             liveness + scan facts
 *
 * Every route requires `Authorization: Bearer <local token>`; OPTIONS is the
 * only unauthenticated method because a CORS preflight cannot carry the header.
 * The token is never written to a response or a log line.
 */

import { createServer } from 'node:http'
import { randomUUID } from 'node:crypto'
import { DEFAULT_DEVICE_PORT, VERSION, tokenMatches } from './config.js'
import { foldHistory, pageHistory } from './history.js'
import { mergeSameAddressStore } from './identity-merge.js'
import { resolveSelfId } from './identity.js'
import { hostsForSubnet, probeDevice, scanSubnet } from './scan.js'
import {
  claimPair,
  fetchPeerSelf,
  fetchSessionHistory,
  fetchSessionState,
  listDeviceSessions,
  openDeviceEvents,
  sendPrompt,
  UpstreamError,
} from './upstream.js'

const API_PREFIX = '/mesh/api/'

/** An error with an HTTP status the client may read. */
class ServerError extends Error {
  constructor(status, code, message) {
    super(message)
    this.name = 'ServerError'
    this.status = status
    this.code = code
  }
}

/** CORS headers: echo the caller's origin (the page is a local trusted peer). */
function corsHeaders(req) {
  const origin = req.headers.origin
  return {
    'access-control-allow-origin': typeof origin === 'string' && origin ? origin : '*',
    'access-control-allow-methods': 'GET, POST, OPTIONS',
    'access-control-allow-headers': 'authorization, content-type',
    'access-control-allow-private-network': 'true',
    'access-control-max-age': '600',
    vary: 'origin',
  }
}

function sendJson(req, res, status, body) {
  const json = JSON.stringify(body)
  res.writeHead(status, {
    ...corsHeaders(req),
    'content-type': 'application/json; charset=utf-8',
    'cache-control': 'no-store',
    'content-length': Buffer.byteLength(json),
  })
  res.end(json)
}

function fail(req, res, status, code, message) {
  sendJson(req, res, status, { ok: false, error: { code, message } })
}

/** Read at most `limit` bytes of JSON object body. */
async function readJsonBody(req, limit) {
  const chunks = []
  let total = 0
  for await (const chunk of req) {
    total += chunk.length
    if (total > limit) throw new ServerError(413, 'body-too-large', '请求体过大')
    chunks.push(chunk)
  }
  if (total === 0) return {}
  let parsed
  try {
    parsed = JSON.parse(Buffer.concat(chunks).toString('utf8'))
  } catch {
    throw new ServerError(400, 'bad-json', '请求体必须是 JSON')
  }
  if (parsed === null || typeof parsed !== 'object' || Array.isArray(parsed)) {
    throw new ServerError(400, 'bad-json', '请求体必须是 JSON 对象')
  }
  return parsed
}

/** Extract a Bearer credential from the Authorization header. */
function bearerOf(req) {
  const header = req.headers.authorization
  if (typeof header !== 'string') return undefined
  const match = /^Bearer\s+(.+)$/i.exec(header.trim())
  return match === null ? undefined : match[1].trim()
}

/** Parse a stored `baseUrl` back into probe coordinates. */
function baseUrlParts(baseUrl) {
  try {
    const url = new URL(baseUrl)
    const port = Number(url.port)
    return {
      host: url.hostname,
      port: Number.isInteger(port) && port > 0 ? port : DEFAULT_DEVICE_PORT,
    }
  } catch {
    return undefined
  }
}

/** Parse one SSE block (`event:` / `id:` / `data:` lines) into an event. */
function parseSseBlock(block) {
  let type = 'message'
  let id = ''
  const data = []
  for (const line of block.split('\n')) {
    if (!line || line.startsWith(':')) continue
    const colon = line.indexOf(':')
    const field = colon === -1 ? line : line.slice(0, colon)
    let value = colon === -1 ? '' : line.slice(colon + 1)
    if (value.startsWith(' ')) value = value.slice(1)
    if (field === 'event') type = value
    else if (field === 'id') id = value
    else if (field === 'data') data.push(value)
  }
  return { type, id, data: data.join('\n') }
}

/** Parse a sequence number from a query parameter or `Last-Event-ID`. */
function seqOf(value) {
  const parsed = Number.parseInt(String(value ?? ''), 10)
  return Number.isFinite(parsed) && parsed > 0 ? parsed : 0
}

/**
 * Build the mesh HTTP service.
 * @param {{config: object, token: string, store: object, pairing?: object, logger?: object, fetchImpl?: Function, now?: Function}} options
 */
export function createMeshServer({
  config,
  token,
  store,
  pairing,
  logger = console,
  fetchImpl = fetch,
  now = Date.now,
}) {
  const startedAt = now()
  // This desktop answers `GET /api/device` on the mesh port, so the scan will
  // find it too. The id is the exact, port-independent key: one listener, one
  // identity. It is also refused by `/mesh/api/pair`.
  const selfId = resolveSelfId(config)
  /** @type {{devices: object[], attempted: number, durationMs: number, scannedAt: number} | null} */
  let scanCache = null
  /** @type {Promise<any> | null} */
  let scanInFlight = null
  /** Liveness of stored devices probed outside a subnet scan: id -> {at, device}. */
  const knownLive = new Map()
  /** Folded transcripts keyed by `deviceId\0sessionId`, refreshed after a TTL. */
  const historyCache = new Map()
  /**
   * What the last `collectDevices` identity merge did (tokens are never part of
   * it): reported by `GET /mesh/api/devices` so the panel and the operator can
   * see that an old identity was folded instead of re-paired.
   * @type {{remapped: object[], needsRepair: object[], addressConflicts: string[]}}
   */
  let lastMigration = { remapped: [], needsRepair: [], addressConflicts: [] }
  let actualPort = config.listenPort
  let started = false

  function baseUrl() {
    return `http://${config.listenHost}:${String(actualPort)}`
  }

  async function scan({ force = false } = {}) {
    if (!force && scanCache !== null && now() - scanCache.scannedAt < config.scanCacheMs) {
      return { ...scanCache, cached: true }
    }
    if (scanInFlight !== null) {
      const result = await scanInFlight
      return { ...result, cached: true }
    }
    const hosts = config.scanHosts.length > 0
      ? config.scanHosts
      : (() => {
        try {
          return hostsForSubnet(config.subnet)
        } catch (error) {
          throw new ServerError(400, 'bad-subnet', error?.message ?? String(error))
        }
      })()
    scanInFlight = scanSubnet({
      hosts,
      port: config.devicePort,
      timeoutMs: config.scanTimeoutMs,
      concurrency: config.scanConcurrency,
      selfIds: [selfId],
      fetchImpl,
      now,
    }).then((result) => {
      scanCache = result
      logger.info?.(
        `[devices] scan: ${result.devices.length} device(s) in ${result.durationMs} ms ` +
        `(${result.attempted} host(s) probed)`,
      )
      return result
    }).finally(() => {
      scanInFlight = null
    })
    return scanInFlight
  }

  /** Probe stored devices that a cache miss cannot tell us about. */
  async function refreshStoredLiveness() {
    // A pairing row written before self-exclusion existed must not resurrect
    // this desktop as an offline device.
    const entries = store.list().filter((entry) => entry.id !== selfId)
    const cacheFresh = scanCache !== null && now() - scanCache.scannedAt < config.scanCacheMs
    const discoveredIds = new Set((scanCache?.devices ?? []).map((device) => device.id))
    const pending = entries.filter((entry) => {
      // A fresh scan already answered liveness for this id.
      if (cacheFresh && discoveredIds.has(entry.id)) return false
      const previous = knownLive.get(entry.id)
      return previous === undefined || now() - previous.at >= config.scanCacheMs
    })
    await Promise.all(pending.map(async (entry) => {
      const parts = baseUrlParts(entry.baseUrl)
      const device = parts === undefined
        ? undefined
        : await probeDevice({
          host: parts.host,
          port: parts.port,
          timeoutMs: config.scanTimeoutMs,
          fetchImpl,
        })
      if (device === undefined) knownLive.delete(entry.id)
      else knownLive.set(entry.id, { at: now(), device })
    }))
    return entries
  }

  /** Merge discovery, stored pairings and live liveness into the panel shape. */
  async function collectDevices() {
    // Belt and braces: the scan already drops selfId, but a cache written by an
    // older build (or a future scan bug) must not reach the panel either.
    const discovered = (scanCache?.devices ?? []).filter((device) => device.id !== selfId)
    // A stored row can belong to a machine that now answers under a *different*
    // id (same `host:port`, new persisted UUID): fold it before merging, so the
    // panel does not list one machine twice and the pairing token survives.
    // `data/devices.json` is rewritten by the store itself.
    lastMigration = mergeSameAddressStore({ store, discovered, logger })
    const stored = await refreshStoredLiveness()
    const storedById = new Map(stored.map((entry) => [entry.id, entry]))
    const needsRepair = new Set(lastMigration.needsRepair.map((entry) => entry.id))
    /** @type {Map<string, object>} */
    const merged = new Map()

    // Panel key: the id is identity, so use it — except when two addresses
    // answer with one id, or two ids answer at one address (identity conflict),
    // where the address is the only fact that tells the two devices apart. See
    // scan.js.
    const rowKey = (device) => (device.identityConflict === true || device.addressConflict === true
      ? (device.addressKey || `${device.id}@${device.host}:${String(device.port)}`)
      : device.id)

    for (const device of discovered) {
      const key = rowKey(device)
      merged.set(key, {
        id: device.id,
        addressKey: device.addressKey || `${device.id}@${device.host}:${String(device.port)}`,
        identityConflict: device.identityConflict === true || device.addressConflict === true,
        addressConflict: device.addressConflict === true,
        needsRepair: false,
        name: device.name,
        baseUrl: device.baseUrl,
        online: true,
        paired: storedById.has(device.id),
        reportedPaired: device.reportedPaired,
        version: device.version,
        sessions: null,
      })
    }

    for (const entry of stored) {
      // A stored row belongs to the discovered row at the same address when its
      // id is ambiguous; otherwise the id alone is exact.
      const storedParts = baseUrlParts(entry.baseUrl)
      const conflictMatch = storedParts === undefined
        ? undefined
        : discovered.find(
          (device) => device.id === entry.id
            && device.identityConflict === true
            && baseUrlParts(device.baseUrl)?.host === storedParts.host,
        )
      const key = conflictMatch !== undefined ? rowKey(conflictMatch) : entry.id
      const existing = merged.get(key)
      if (existing !== undefined) {
        existing.paired = true
        existing.addressKey = existing.addressKey || key
        if (!existing.baseUrl) existing.baseUrl = entry.baseUrl
        continue
      }
      const live = knownLive.get(entry.id)
      merged.set(key, {
        id: entry.id,
        addressKey: key,
        identityConflict: conflictMatch !== undefined,
        addressConflict: false,
        // Kept only because its token could not be attributed: re-pair it.
        needsRepair: needsRepair.has(entry.id),
        name: live?.device.name ?? entry.name,
        baseUrl: live?.device.baseUrl ?? entry.baseUrl,
        online: live !== undefined,
        paired: true,
        reportedPaired: live?.device.reportedPaired === true,
        version: live?.device.version ?? '',
        sessions: null,
      })
    }

    const rows = [...merged.values()]
    await Promise.all(rows.map(async (row) => {
      if (!row.paired || !row.online) return
      const storedRow = store.get(row.id)
      if (storedRow === undefined) return
      try {
        const sessions = await listDeviceSessions({
          baseUrl: row.baseUrl || storedRow.baseUrl,
          token: storedRow.token,
          timeoutMs: config.sessionsCountTimeoutMs,
          fetchImpl,
        })
        row.sessions = sessions.length
      } catch {
        // A count is decoration; never fail the whole list for it.
        row.sessions = null
      }
    }))
    rows.sort((left, right) => {
      if (left.online !== right.online) return left.online ? -1 : 1
      return left.name.localeCompare(right.name)
    })
    return rows
  }

  /**
   * Resolve a device id **or** an `addressKey` (`id@host:port`) from this
   * process's discovery or the pairing store. The address key is what an
   * identity-conflict row sends, so the two ambiguous devices stay addressable.
   */
  function resolveDevice(id) {
    const key = typeof id === 'string' ? id : ''
    const discovered = (scanCache?.devices ?? []).find(
      (device) => device.id === key || device.addressKey === key,
    )
    if (discovered !== undefined) {
      return {
        id: discovered.id,
        name: discovered.name,
        baseUrl: discovered.baseUrl,
        addressKey: discovered.addressKey,
      }
    }
    const live = knownLive.get(key)
    if (live !== undefined) {
      return { id: live.device.id, name: live.device.name, baseUrl: live.device.baseUrl }
    }
    const stored = store.get(key)
    if (stored !== undefined) {
      return { id: stored.id, name: stored.name, baseUrl: stored.baseUrl }
    }
    return undefined
  }

  /** The shared gateway pairing state, safe for the local panel (no tokens). */
  function pairingView(state = pairing.ensureCode()) {
    return {
      ...state,
      deviceRows: pairing.deviceRows(),
    }
  }

  /** Fail with a clear code when the gateway half is not mounted. */
  function requirePairing() {
    if (pairing === undefined) {
      throw new ServerError(501, 'pairing-unavailable', '网关配对没有挂载（gateway 未启用）')
    }
  }

  /** Parse and validate the `{id, allow}` body shared by the allow route. */
  async function allowRequest(req) {
    requirePairing()
    const body = await readJsonBody(req, config.bodyLimitBytes)
    const id = typeof body?.id === 'string' ? body.id.trim() : ''
    if (!id) throw new ServerError(400, 'bad-request', '缺少设备 id')
    if (typeof body?.allow !== 'boolean') throw new ServerError(400, 'bad-request', 'allow 必须是布尔值')
    const updated = pairing.setAllowInbound(id, body.allow)
    if (updated === null) {
      throw new ServerError(404, 'unknown-device', '没有这条网关配对记录（先在手机上配对这台桌面）')
    }
    logger.info?.(`[devices] inbound grant ${updated.allowInbound ? 'on' : 'off'} for ${id}`)
    return updated
  }

  /**
   * Ask a paired device whether it allows this desktop to control it.
   * Never fails the panel: offline/older peers are a normal "unknown".
   */
  async function peerControl(id) {
    if (typeof id !== 'string' || !id) throw new ServerError(400, 'bad-request', '缺少设备 id')
    const stored = store.get(id)
    if (stored === undefined) {
      const device = resolveDevice(id)
      if (device !== undefined) throw new ServerError(409, 'not-paired', '该设备尚未配对')
      throw new ServerError(404, 'unknown-device', '未知设备')
    }
    const answer = await fetchPeerSelf({
      baseUrl: stored.baseUrl,
      token: stored.token,
      timeoutMs: config.peerSelfTimeoutMs,
      fetchImpl,
    })
    logger.info?.(
      `[devices] peer-self id=${id} state=${answer.state}` +
      (answer.peerId ? ` peer=${answer.peerId}` : ''),
    )
    return { id, ...answer }
  }

  async function pair(id, code) {
    if (typeof id !== 'string' || !id) throw new ServerError(400, 'bad-request', '缺少设备 id')
    if (id === selfId) throw new ServerError(400, 'self-device', '不能配对本机（该记录是本机的发现身份）')
    if (typeof code !== 'string' || !/^\d{6}$/.test(code)) {
      throw new ServerError(400, 'bad-code', '配对码必须是 6 位数字')
    }
    const device = resolveDevice(id)
    if (device === undefined || !device.baseUrl) {
      throw new ServerError(404, 'unknown-device', '未找到该设备，请先扫描')
    }
    let claimed
    try {
      claimed = await claimPair({
        baseUrl: device.baseUrl,
        code,
        timeoutMs: config.pairTimeoutMs,
        fetchImpl,
      })
    } catch (error) {
      if (error instanceof UpstreamError && error.code === 'device-status') {
        if ([400, 401, 403].includes(error.upstreamStatus)) {
          throw new ServerError(400, 'pair-rejected', '配对码无效或已过期')
        }
        if (error.upstreamStatus === 404 || error.upstreamStatus === 405) {
          throw new ServerError(502, 'pair-unsupported', '设备接口不支持配对（版本过旧）')
        }
      }
      throw mapUpstream(error, '配对失败')
    }
    const deviceId = claimed.deviceId || device.id
    store.upsert({
      id: deviceId,
      name: claimed.name || device.name,
      baseUrl: device.baseUrl,
      token: claimed.token,
    })
    historyCache.clear()
    logger.info?.(`[devices] paired id=${deviceId} name=${claimed.name || device.name}`)
    const stored = store.get(deviceId)
    return {
      id: deviceId,
      name: stored?.name ?? device.name,
      baseUrl: stored?.baseUrl ?? device.baseUrl,
      paired: true,
      reportedPaired: true,
    }
  }

  async function sessions(id) {
    if (typeof id !== 'string' || !id) throw new ServerError(400, 'bad-request', '缺少设备 id')
    const stored = store.get(id)
    if (stored === undefined) {
      const device = resolveDevice(id)
      if (device !== undefined) throw new ServerError(409, 'not-paired', '该设备尚未配对')
      throw new ServerError(404, 'unknown-device', '未知设备')
    }
    let rows
    try {
      rows = await listDeviceSessions({
        baseUrl: stored.baseUrl,
        token: stored.token,
        timeoutMs: config.sessionsTimeoutMs,
        fetchImpl,
      })
    } catch (error) {
      if (error instanceof UpstreamError && error.code === 'device-status'
        && [401, 403].includes(error.upstreamStatus)) {
        throw new ServerError(502, 'device-unauthorized', '设备令牌失效，请重新配对')
      }
      throw mapUpstream(error, '获取会话失败')
    }
    logger.info?.(`[devices] sessions id=${id}: ${rows.length}`)
    return { deviceId: id, name: stored.name, sessions: rows }
  }

  /**
   * Fetch and fold one session's transcript.
   *
   * The phone has no tail/limit (`lastSeq` only moves forward), and this
   * session's log is 13,748 frames / 2.2 MB, so the full log is fetched once,
   * folded, and cached for a short TTL; paging happens in memory.
   */
  async function historyFor(deviceId, sessionId) {
    const key = `${deviceId}\u0000${sessionId}`
    const cached = historyCache.get(key)
    if (cached !== undefined && now() - cached.at < config.historyCacheMs) {
      return cached.data
    }
    const stored = store.get(deviceId)
    if (stored === undefined) {
      const device = resolveDevice(deviceId)
      if (device !== undefined) throw new ServerError(409, 'not-paired', '该设备尚未配对')
      throw new ServerError(404, 'unknown-device', '未知设备')
    }
    const startedAt = now()
    let frames
    try {
      frames = await fetchSessionHistory({
        baseUrl: stored.baseUrl,
        token: stored.token,
        sessionId,
        timeoutMs: config.historyTimeoutMs,
        fetchImpl,
      })
    } catch (error) {
      if (error instanceof UpstreamError && error.code === 'device-status'
        && [401, 403].includes(error.upstreamStatus)) {
        throw new ServerError(502, 'device-unauthorized', '设备令牌失效，请重新配对')
      }
      throw mapUpstream(error, '获取历史失败')
    }
    const folded = foldHistory(frames)
    const data = { ...folded, deviceId, sessionId }
    historyCache.set(key, { at: now(), data })
    if (historyCache.size > 8) {
      let oldestKey
      let oldestAt = Number.POSITIVE_INFINITY
      for (const [entryKey, entry] of historyCache) {
        if (entry.at < oldestAt) {
          oldestAt = entry.at
          oldestKey = entryKey
        }
      }
      if (oldestKey !== undefined) historyCache.delete(oldestKey)
    }
    logger.info?.(
      `[devices] history id=${deviceId} session=${sessionId}: ` +
      `frames=${frames.length} messages=${folded.messages.length} in ${now() - startedAt} ms`,
    )
    return data
  }

  /** Resolve a paired device or throw the same statuses as the other routes. */
  function storedOrThrow(deviceId) {
    const stored = store.get(deviceId)
    if (stored !== undefined) return stored
    const device = resolveDevice(deviceId)
    if (device !== undefined) throw new ServerError(409, 'not-paired', '该设备尚未配对')
    throw new ServerError(404, 'unknown-device', '未知设备')
  }

  /** Map one event-stream failure to the `event: error` code the client reads. */
  function mapStreamError(error) {
    if (!(error instanceof UpstreamError)) {
      return { code: 'internal', message: '事件流内部错误' }
    }
    if (error.code === 'device-unreachable') {
      return { code: 'device-unreachable', message: '无法连接设备事件流' }
    }
    if (error.code === 'device-timeout') {
      return { code: 'device-timeout', message: '设备事件流超时' }
    }
    if (error.code === 'device-status') {
      if ([401, 403].includes(error.upstreamStatus)) {
        return { code: 'device-unauthorized', message: '设备令牌失效，请重新配对' }
      }
      if (error.upstreamStatus === 404) {
        return { code: 'unknown-session', message: '设备上找不到该会话' }
      }
      return { code: error.upstreamCode || 'device-status', message: error.message }
    }
    return { code: error.code, message: error.message }
  }

  /** Forward one prompt with the phone's native contract. */
  async function promptDevice({ deviceId, sessionId, text }) {
    if (!deviceId) throw new ServerError(400, 'bad-request', '缺少设备 id')
    if (!sessionId) throw new ServerError(400, 'bad-request', '缺少 sessionId')
    if (!text) throw new ServerError(400, 'empty-prompt', '内容不能为空')
    if (text.length > config.promptMaxChars) {
      throw new ServerError(400, 'prompt-too-long', `内容超过 ${String(config.promptMaxChars)} 字符`)
    }
    const stored = storedOrThrow(deviceId)
    const rpcId = `p2_${randomUUID().replaceAll('-', '').slice(0, 20)}`
    let result
    try {
      result = await sendPrompt({
        baseUrl: stored.baseUrl,
        token: stored.token,
        sessionId,
        text,
        rpcId,
        timeoutMs: config.promptTimeoutMs,
        fetchImpl,
      })
    } catch (error) {
      if (error instanceof UpstreamError) {
        if (error.upstreamCode === 'empty-prompt') {
          throw new ServerError(400, 'empty-prompt', '内容不能为空')
        }
        if (error.upstreamCode === 'session-busy') {
          throw new ServerError(409, 'session-busy', '会话正忙，消息未入队')
        }
        if (error.upstreamCode === 'remote-closed') {
          throw new ServerError(409, 'remote-closed', '远程会话已断开，无法继续提问')
        }
        if (error.code === 'device-status' && [401, 403].includes(error.upstreamStatus)) {
          throw new ServerError(502, 'device-unauthorized', '设备令牌失效，请重新配对')
        }
      }
      throw mapUpstream(error, '发送失败')
    }
    logger.info?.(
      `[devices] prompt id=${deviceId} session=${sessionId} queued=${String(result.queued)}`,
    )
    return result
  }

  /** Read `lastSeq`/`running` from the device for reconnect recovery. */
  async function stateOf(deviceId, sessionId) {
    if (!deviceId) throw new ServerError(400, 'bad-request', '缺少设备 id')
    if (!sessionId) throw new ServerError(400, 'bad-request', '缺少 sessionId')
    const stored = storedOrThrow(deviceId)
    try {
      return await fetchSessionState({
        baseUrl: stored.baseUrl,
        token: stored.token,
        sessionId,
        timeoutMs: config.stateTimeoutMs,
        fetchImpl,
      })
    } catch (error) {
      if (error instanceof UpstreamError) {
        if (error.code === 'unknown-session') {
          throw new ServerError(404, 'unknown-session', '设备上找不到该会话')
        }
        if (error.code === 'device-status' && [401, 403].includes(error.upstreamStatus)) {
          throw new ServerError(502, 'device-unauthorized', '设备令牌失效，请重新配对')
        }
      }
      throw mapUpstream(error, '读取会话状态失败')
    }
  }

  /**
   * Proxy the phone's `text/event-stream` to the browser.
   *
   * Frames are forwarded raw (only the public `seq/type/data/ts` fields), with
   * our own 15 s comment heartbeat. A failure is delivered as one
   * `event: error` frame and then the stream closes; the browser reconnects.
   */
  async function proxyEvents(req, res, deviceId, sessionId, lastSeq) {
    res.writeHead(200, {
      ...corsHeaders(req),
      'content-type': 'text/event-stream; charset=utf-8',
      'cache-control': 'no-store, no-transform',
      connection: 'keep-alive',
      'x-accel-buffering': 'no',
    })
    res.flushHeaders?.()
    let closed = false
    const upstreamController = new AbortController()
    const heartbeat = setInterval(() => {
      if (closed) return
      try {
        res.write(': ping\n\n')
      } catch {
        // the socket is gone; the close handler will clean up
      }
    }, config.sseHeartbeatMs)
    const finish = (code, message) => {
      if (closed) return
      closed = true
      clearInterval(heartbeat)
      upstreamController.abort()
      if (code !== undefined) {
        try {
          res.write(`event: error\ndata: ${JSON.stringify({ code, message })}\n\n`)
        } catch {
          // already disconnected
        }
      }
      try {
        res.end()
      } catch {
        // already ended
      }
    }
    res.on('close', () => {
      if (closed) return
      closed = true
      clearInterval(heartbeat)
      upstreamController.abort()
    })

    const stored = store.get(deviceId)
    if (stored === undefined) {
      const device = resolveDevice(deviceId)
      if (device !== undefined) finish('not-paired', '该设备尚未配对')
      else finish('unknown-device', '未知设备')
      return
    }

    let upstream
    try {
      upstream = await openDeviceEvents({
        baseUrl: stored.baseUrl,
        token: stored.token,
        sessionId,
        lastSeq,
        fetchImpl,
        signal: upstreamController.signal,
      })
    } catch (error) {
      if (closed) return
      const mapped = mapStreamError(error)
      finish(mapped.code, mapped.message)
      return
    }
    if (upstream.body === null || typeof upstream.body?.getReader !== 'function') {
      finish('device-response', '设备事件流没有响应体')
      return
    }

    const reader = upstream.body.getReader()
    const decoder = new TextDecoder()
    let buffer = ''
    try {
      while (!closed) {
        const { value, done } = await reader.read()
        if (done) break
        buffer += decoder.decode(value, { stream: true })
        buffer = buffer.replace(/\r\n/g, '\n')
        let boundary
        while ((boundary = buffer.indexOf('\n\n')) >= 0) {
          const block = buffer.slice(0, boundary)
          buffer = buffer.slice(boundary + 2)
          const event = parseSseBlock(block)
          if (event.type !== 'frame') continue
          let frame
          try {
            frame = JSON.parse(event.data)
          } catch {
            continue
          }
          if (frame === null || typeof frame !== 'object') continue
          const seq = Number(frame.seq)
          if (!Number.isFinite(seq)) continue
          if (closed) break
          res.write(`event: frame\nid: ${String(seq)}\ndata: ${JSON.stringify({
            seq,
            type: typeof frame.type === 'string' ? frame.type : '',
            data: frame.data ?? {},
            ts: Number.isFinite(Number(frame.ts)) ? Number(frame.ts) : 0,
          })}\n\n`)
        }
      }
      if (!closed) finish('upstream-closed', '设备事件流已断开，请重连')
    } catch (error) {
      if (closed) return
      if (error?.name === 'AbortError') return
      const mapped = mapStreamError(error)
      finish(mapped.code, mapped.message)
    }
  }

  /** Map one upstream failure onto a local status; never echoes a token. */
  function mapUpstream(error, fallbackMessage) {
    if (!(error instanceof UpstreamError)) {
      logger.error?.(`[devices] unexpected upstream failure: ${error?.stack ?? error}`)
      return new ServerError(500, 'internal', '内部错误')
    }
    if (error.code === 'device-timeout') {
      return new ServerError(504, 'device-timeout', '设备响应超时')
    }
    if (error.code === 'device-unreachable') {
      return new ServerError(502, 'device-unreachable', '无法连接设备')
    }
    if (error.code === 'device-response') {
      return new ServerError(502, 'device-response', '设备返回了无法识别的内容')
    }
    return new ServerError(502, 'device-error', `${fallbackMessage}：${error.message}`)
  }

  async function handle(req, res) {
    const url = new URL(req.url ?? '/', 'http://127.0.0.1')
    const path = url.pathname.length > 1 ? url.pathname.replace(/\/+$/, '') : url.pathname

    if (req.method === 'OPTIONS' && path.startsWith(API_PREFIX)) {
      res.writeHead(204, corsHeaders(req))
      res.end()
      return
    }
    if (!path.startsWith(API_PREFIX)) {
      fail(req, res, 404, 'not-found', '未知路径')
      return
    }
    if (!tokenMatches(token, bearerOf(req))) {
      res.writeHead(401, {
        ...corsHeaders(req),
        'content-type': 'application/json; charset=utf-8',
        'www-authenticate': 'Bearer realm="dsh-devices"',
        'cache-control': 'no-store',
      })
      res.end(JSON.stringify({
        ok: false,
        error: { code: 'unauthorized', message: '缺少或错误的 Authorization: Bearer 令牌' },
      }))
      return
    }

    try {
      if (path === '/mesh/api/health' && req.method === 'GET') {
        sendJson(req, res, 200, {
          ok: true,
          version: VERSION,
          uptimeMs: now() - startedAt,
          listen: { host: config.listenHost, port: actualPort },
          subnet: config.subnet,
          devicePort: config.devicePort,
          identity: selfId,
          scan: {
            scannedAt: scanCache?.scannedAt ?? null,
            attempted: scanCache?.attempted ?? 0,
            devices: scanCache?.devices.length ?? 0,
          },
          paired: store.list().length,
        })
        return
      }
      if (path === '/mesh/api/devices' && req.method === 'GET') {
        const devices = await collectDevices()
        sendJson(req, res, 200, {
          ok: true,
          devices,
          // Same shape the phone's Host reports: an old identity was folded
          // into the id that answers, or it needs a new pairing.
          identityMigration: {
            remapped: lastMigration.remapped,
            needsRepair: lastMigration.needsRepair,
          },
          scannedAt: scanCache?.scannedAt ?? null,
          scanning: scanInFlight !== null,
        })
        return
      }
      if (path === '/mesh/api/scan' && req.method === 'POST') {
        const force = url.searchParams.get('force') === '1'
        const result = await scan({ force })
        const devices = await collectDevices()
        sendJson(req, res, 200, {
          ok: true,
          cached: result.cached === true,
          scannedAt: result.scannedAt,
          scan: {
            attempted: result.attempted,
            found: result.devices.length,
            durationMs: result.durationMs,
          },
          // A scan is when an old identity is folded: report it here too, so the
          // panel can say "已迁移" right after the click that caused it.
          identityMigration: {
            remapped: lastMigration.remapped,
            needsRepair: lastMigration.needsRepair,
          },
          devices,
        })
        return
      }
      if (path === '/mesh/api/pair' && req.method === 'POST') {
        const body = await readJsonBody(req, config.bodyLimitBytes)
        const device = await pair(body.id, body.code)
        sendJson(req, res, 200, { ok: true, device })
        return
      }
      // The desktop 「设备」 panel's control surface. It reads and writes the
      // *gateway's* PairingStore (shared instance, `pairing.json`), so the
      // switch here and the checkbox on `/pair` are one piece of state.
      if (path === '/mesh/api/pairing' && req.method === 'GET') {
        requirePairing()
        sendJson(req, res, 200, { ok: true, pairing: pairingView() })
        return
      }
      if (path === '/mesh/api/pair/regenerate' && req.method === 'POST') {
        requirePairing()
        const state = pairingView(pairing.regenerate())
        logger.info?.(`[devices] pairing code regenerated (${String(state.devices)} paired)`)
        sendJson(req, res, 200, { ok: true, pairing: state })
        return
      }
      if (path === '/mesh/api/pair/allow' && req.method === 'POST') {
        const updated = await allowRequest(req)
        sendJson(req, res, 200, {
          ok: true,
          id: updated.id,
          allowInbound: updated.allowInbound,
          pairing: pairingView(),
        })
        return
      }
      if (path === '/mesh/api/pair/revoke' && req.method === 'POST') {
        requirePairing()
        const body = await readJsonBody(req, config.bodyLimitBytes)
        const id = typeof body?.id === 'string' ? body.id.trim() : ''
        if (!id) throw new ServerError(400, 'bad-request', '缺少设备 id')
        const removed = pairing.revoke(id)
        logger.info?.(`[devices] gateway pairing revoked id=${id} removed=${String(removed)}`)
        sendJson(req, res, 200, { ok: true, removed, pairing: pairingView() })
        return
      }
      if (path === '/mesh/api/peer' && req.method === 'GET') {
        const answer = await peerControl(url.searchParams.get('id') ?? '')
        sendJson(req, res, 200, { ok: true, ...answer })
        return
      }
      if (path === '/mesh/api/sessions' && req.method === 'GET') {
        const result = await sessions(url.searchParams.get('id') ?? '')
        sendJson(req, res, 200, { ok: true, ...result })
        return
      }
      if (path === '/mesh/api/history' && req.method === 'GET') {
        const id = url.searchParams.get('id') ?? ''
        const sessionId = url.searchParams.get('sessionId') ?? ''
        if (!id) throw new ServerError(400, 'bad-request', '缺少设备 id')
        if (!sessionId) throw new ServerError(400, 'bad-request', '缺少 sessionId')
        const data = await historyFor(id, sessionId)
        const beforeRaw = url.searchParams.get('before')
        const before = beforeRaw === null ? null : Number.parseInt(beforeRaw, 10)
        const limitRaw = url.searchParams.get('limit')
        const limit = limitRaw === null ? config.historyPageLimit : Number.parseInt(limitRaw, 10)
        const page = pageHistory(data.messages, {
          before: Number.isFinite(before) ? before : null,
          limit: Number.isFinite(limit) ? limit : config.historyPageLimit,
        })
        sendJson(req, res, 200, {
          ok: true,
          deviceId: id,
          sessionId,
          title: data.title,
          running: data.running,
          updatedAt: data.updatedAt,
          frames: data.frames,
          lastSeq: data.lastSeq ?? 0,
          total: data.messages.length,
          messages: page.messages,
          hasMore: page.hasMore,
          nextBefore: page.nextBefore,
          limit: page.size,
        })
        return
      }
      if (path === '/mesh/api/prompt' && req.method === 'POST') {
        const body = await readJsonBody(req, config.bodyLimitBytes)
        const result = await promptDevice({
          deviceId: typeof body.id === 'string' ? body.id : '',
          sessionId: typeof body.sessionId === 'string' ? body.sessionId : '',
          text: typeof body.text === 'string' ? body.text.trim() : '',
        })
        sendJson(req, res, 200, { ok: true, ...result })
        return
      }
      if (path === '/mesh/api/state' && req.method === 'GET') {
        const state = await stateOf(
          url.searchParams.get('id') ?? '',
          url.searchParams.get('sessionId') ?? '',
        )
        sendJson(req, res, 200, { ok: true, ...state })
        return
      }
      if (path === '/mesh/api/events' && req.method === 'GET') {
        const id = url.searchParams.get('id') ?? ''
        const sessionId = url.searchParams.get('sessionId') ?? ''
        if (!id) throw new ServerError(400, 'bad-request', '缺少设备 id')
        if (!sessionId) throw new ServerError(400, 'bad-request', '缺少 sessionId')
        const lastSeq = Math.max(
          seqOf(req.headers['last-event-id']),
          seqOf(url.searchParams.get('lastSeq')),
        )
        await proxyEvents(req, res, id, sessionId, lastSeq)
        return
      }
      if (path === '/mesh/api/scan') {
        fail(req, res, 405, 'method-not-allowed', '请使用 POST /mesh/api/scan')
        return
      }
      fail(req, res, 404, 'not-found', '未知接口')
    } catch (error) {
      if (res.headersSent) {
        try {
          res.end()
        } catch {
          // already ended
        }
        return
      }
      if (error instanceof ServerError) {
        fail(req, res, error.status, error.code, error.message)
        return
      }
      if (error instanceof UpstreamError) {
        const mapped = mapUpstream(error, '设备调用失败')
        fail(req, res, mapped.status, mapped.code, mapped.message)
        return
      }
      logger.error?.(`[devices] request failed: ${error?.stack ?? error}`)
      fail(req, res, 500, 'internal', '内部错误')
    }
  }

  const server = createServer((req, res) => {
    void handle(req, res).catch((error) => {
      logger.error?.(`[devices] unhandled request error: ${error?.stack ?? error}`)
      if (!res.headersSent) fail(req, res, 500, 'internal', '内部错误')
      else res.destroy()
    })
  })

  return {
    baseUrl,
    /** @returns {Promise<{host:string,port:number,url:string}>} */
    start() {
      if (started) return Promise.resolve({ host: config.listenHost, port: actualPort, url: baseUrl() })
      return new Promise((resolvePromise, reject) => {
        const onError = (error) => {
          server.off('listening', onListening)
          reject(new Error(
            `[devices] cannot listen on ${config.listenHost}:${String(config.listenPort)}: ${error.message}`,
          ))
        }
        const onListening = () => {
          server.off('error', onError)
          const address = server.address()
          actualPort = typeof address === 'object' && address !== null ? address.port : config.listenPort
          started = true
          server.on('error', (error) => {
            logger.error?.(`[devices] listener error: ${error?.message ?? error}`)
          })
          resolvePromise({ host: config.listenHost, port: actualPort, url: baseUrl() })
        }
        server.once('error', onError)
        server.once('listening', onListening)
        server.listen(config.listenPort, config.listenHost)
      })
    },
    async stop() {
      if (!started) return
      started = false
      server.closeAllConnections?.()
      await new Promise((resolvePromise) => server.close(() => resolvePromise(undefined)))
    },
    scan,
    collectDevices,
    pair,
    sessions,
  }
}
