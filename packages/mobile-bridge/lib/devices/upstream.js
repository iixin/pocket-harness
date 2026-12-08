/**
 * Upstream device calls (phone side).
 *
 * Contract (confirmed against the live phone and the mobile-gateway envelope):
 *
 *   GET  /api/device                 -> {id,name,paired,port,version}
 *   POST /api/pair/claim {code}      -> {token,deviceId,name}
 *   POST /api/session.list           -> {ok:true,value:[...]} (or a bare array)
 *
 * Everything except `/api/device` needs `Authorization: Bearer <device token>`.
 * This module never logs a request or a response body: a pairing response holds
 * the token.
 */

/** A failure worth mapping to an HTTP status rather than a stack trace. */
export class UpstreamError extends Error {
  constructor(code, message, { status = 0, cause, upstreamCode = '' } = {}) {
    super(message)
    this.name = 'UpstreamError'
    this.code = code
    this.upstreamStatus = status
    this.upstreamCode = upstreamCode
    this.cause = cause
  }
}

/** JSON request with a hard deadline; never throws a raw fetch error. */
async function requestJson(url, { method, token, body, timeoutMs, fetchImpl = fetch }) {
  const headers = { accept: 'application/json' }
  if (body !== undefined) headers['content-type'] = 'application/json'
  if (token) headers.authorization = `Bearer ${token}`
  let response
  try {
    response = await fetchImpl(url, {
      method,
      headers,
      body: body === undefined ? undefined : JSON.stringify(body),
      signal: AbortSignal.timeout(timeoutMs),
    })
  } catch (error) {
    if (error?.name === 'TimeoutError' || error?.name === 'AbortError') {
      throw new UpstreamError('device-timeout', '设备响应超时', { cause: error })
    }
    throw new UpstreamError('device-unreachable', '无法连接设备', { cause: error })
  }
  let text = ''
  try {
    text = await response.text()
  } catch (error) {
    throw new UpstreamError('device-response', '读取设备响应失败', {
      status: response.status,
      cause: error,
    })
  }
  let data
  if (text) {
    try {
      data = JSON.parse(text)
    } catch (error) {
      throw new UpstreamError('device-response', '设备返回的不是 JSON', {
        status: response.status,
        cause: error,
      })
    }
  }
  if (!response.ok) {
    const message = typeof data?.error?.message === 'string'
      ? data.error.message
      : `设备返回 HTTP ${String(response.status)}`
    throw new UpstreamError('device-status', message, {
      status: response.status,
      upstreamCode: typeof data?.error?.code === 'string' ? data.error.code : '',
    })
  }
  return data
}

/** Peel the mobile-gateway `{ok,value}` envelope when present. */
function unwrap(data) {
  if (data === null || typeof data !== 'object') return data
  if (Object.hasOwn(data, 'value') && Object.hasOwn(data, 'ok')) return data.value
  return data
}

/**
 * Pair this desktop with a device.
 * @returns {Promise<{token:string, deviceId:string, name:string}>}
 */
export async function claimPair({ baseUrl, code, timeoutMs = 5000, fetchImpl = fetch }) {
  const data = unwrap(await requestJson(`${baseUrl}/api/pair/claim`, {
    method: 'POST',
    body: { code },
    timeoutMs,
    fetchImpl,
  }))
  if (data === null || typeof data !== 'object') {
    throw new UpstreamError('device-response', '配对响应缺少内容')
  }
  const token = typeof data.token === 'string' ? data.token.trim() : ''
  if (!token) throw new UpstreamError('device-response', '配对响应中没有 token')
  return {
    token,
    deviceId: typeof data.deviceId === 'string' && data.deviceId ? data.deviceId : '',
    name: typeof data.name === 'string' ? data.name : '',
  }
}

/** Coerce one upstream session row into the compact list this desktop shows. */
export function normalizeSession(row) {
  if (row === null || typeof row !== 'object') return undefined
  const id = typeof row.id === 'string' && row.id
    ? row.id
    : typeof row.sessionId === 'string' ? row.sessionId : ''
  if (!id) return undefined
  const title = typeof row.title === 'string' && row.title.trim()
    ? row.title.trim()
    : typeof row.name === 'string' && row.name.trim() ? row.name.trim() : '(未命名会话)'
  const updatedAt = row.updatedAt ?? row.updated_at ?? row.lastActivityAt ?? null
  const running = row.running === true
    || row.busy === true
    || row.status === 'running'
    || row.state === 'running'
  return {
    id,
    title,
    updatedAt: typeof updatedAt === 'number' || typeof updatedAt === 'string' ? updatedAt : null,
    running,
  }
}

/**
 * Extract the row array from a `session.list` body.
 *
 * Real device (paired PLK110, 2026-11-22): `{ok:true,value:[...]}` — a **flat
 * array** under `value`, with rows carrying many more fields than we render.
 * Compatibility: a bare array, `{sessions:[...]}`, or `{value:{sessions:[...]}}`.
 *
 * @param {unknown} payload parsed JSON body
 * @returns {object[] | undefined} rows, or undefined when the shape is unknown
 */
export function sessionRows(payload) {
  if (Array.isArray(payload)) return payload
  if (payload === null || typeof payload !== 'object') return undefined
  if (Array.isArray(payload.value)) return payload.value
  if (Array.isArray(payload.sessions)) return payload.sessions
  if (payload.value !== null && typeof payload.value === 'object') {
    if (Array.isArray(payload.value.sessions)) return payload.value.sessions
  }
  return undefined
}

/**
 * Ask one paired device whether it allows this desktop to control it.
 *
 * The peer answers `GET /peers/api/self` with the token it issued to us:
 * `{id, name, paired, youMayControl}`. The page cannot make that cross-origin
 * call itself (and must never see the token), so the Host relays it.
 *
 * "unknown" is a first-class answer: an older phone build has no such route, an
 * offline peer cannot answer, and a 3 s deadline is not a verdict. 401/403 is
 * different — the peer revoked the token (对方已解除).
 *
 * @returns {Promise<{state:'yes'|'no'|'unknown'|'revoked', peerId:string, name:string}>}
 */
export async function fetchPeerSelf({ baseUrl, token, timeoutMs = 3000, fetchImpl = fetch }) {
  let response
  try {
    response = await fetchImpl(`${baseUrl}/peers/api/self`, {
      method: 'GET',
      headers: {
        accept: 'application/json',
        authorization: `Bearer ${token}`,
      },
      signal: AbortSignal.timeout(timeoutMs),
    })
  } catch {
    return { state: 'unknown', peerId: '', name: '' }
  }
  if (response.status === 401 || response.status === 403) {
    return { state: 'revoked', peerId: '', name: '' }
  }
  if (!response.ok) {
    // 404 = this peer build has no control-policy endpoint yet.
    return { state: 'unknown', peerId: '', name: '' }
  }
  const data = await response.json().catch(() => null)
  if (data === null || typeof data !== 'object') {
    return { state: 'unknown', peerId: '', name: '' }
  }
  return {
    state: data.youMayControl === true ? 'yes' : data.youMayControl === false ? 'no' : 'unknown',
    peerId: typeof data.id === 'string' ? data.id : '',
    name: typeof data.name === 'string' ? data.name : '',
  }
}

/**
 * Send one prompt to the device.
 *
 * The phone's contract (`nearby-agent/agent/src/server.rs:3308`) is
 * `{sessionId, text, rpcId}` — it does **not** accept a `mode` or a content
 * array; `agent::submit_prompt` queues automatically while a turn is running.
 *
 * @returns {Promise<{messageId: string|null, rpcId: string, queued: boolean}>}
 */
export async function sendPrompt({
  baseUrl,
  token,
  sessionId,
  text,
  rpcId,
  timeoutMs = 10_000,
  fetchImpl = fetch,
}) {
  const payload = unwrap(await requestJson(`${baseUrl}/api/session.prompt`, {
    method: 'POST',
    token,
    body: { sessionId, text, rpcId },
    timeoutMs,
    fetchImpl,
  }))
  if (payload === null || typeof payload !== 'object') {
    throw new UpstreamError('device-response', 'session.prompt 响应缺少内容')
  }
  return {
    messageId: typeof payload.messageId === 'string' ? payload.messageId : null,
    rpcId: typeof payload.rpcId === 'string' ? payload.rpcId : rpcId,
    queued: payload.queued === true,
  }
}

/**
 * Read one session's `lastSeq`/`running` from the device's session list.
 * @returns {Promise<{sessionId:string,title:string,running:boolean,lastSeq:number,updatedAt:unknown}>}
 */
export async function fetchSessionState({
  baseUrl,
  token,
  sessionId,
  timeoutMs = 5_000,
  fetchImpl = fetch,
}) {
  const payload = unwrap(await requestJson(`${baseUrl}/api/session.list`, {
    method: 'POST',
    token,
    body: {},
    timeoutMs,
    fetchImpl,
  }))
  const rows = Array.isArray(payload)
    ? payload
    : Array.isArray(payload?.sessions) ? payload.sessions : []
  const row = rows.find((item) => item !== null && typeof item === 'object' && item.id === sessionId)
  if (row === undefined) {
    throw new UpstreamError('unknown-session', '设备上找不到该会话', { status: 404 })
  }
  return {
    sessionId,
    title: typeof row.title === 'string' ? row.title : '',
    running: row.running === true,
    lastSeq: Number.isFinite(Number(row.lastSeq)) ? Number(row.lastSeq) : 0,
    updatedAt: row.updatedAt ?? null,
  }
}

/**
 * Open the device's SSE stream.
 *
 * The returned `Response.body` is the live `text/event-stream`; the caller owns
 * parsing and cancellation (`signal`). Non-2xx answers keep their error code.
 */
export async function openDeviceEvents({
  baseUrl,
  token,
  sessionId,
  lastSeq = 0,
  fetchImpl = fetch,
  signal,
}) {
  const query = new URLSearchParams({ sessionId: String(sessionId) })
  if (lastSeq > 0) query.set('lastSeq', String(lastSeq))
  let response
  try {
    response = await fetchImpl(`${baseUrl}/api/events?${query.toString()}`, {
      method: 'GET',
      headers: {
        accept: 'text/event-stream',
        authorization: `Bearer ${token}`,
      },
      signal,
    })
  } catch (error) {
    if (error?.name === 'AbortError') throw error
    throw new UpstreamError('device-unreachable', '无法连接设备事件流', { cause: error })
  }
  if (!response.ok) {
    let data
    try {
      data = JSON.parse(await response.text())
    } catch {
      data = undefined
    }
    throw new UpstreamError(
      'device-status',
      typeof data?.error?.message === 'string' ? data.error.message : `设备返回 HTTP ${String(response.status)}`,
      {
        status: response.status,
        upstreamCode: typeof data?.error?.code === 'string' ? data.error.code : '',
      },
    )
  }
  return response
}

/**
 * Fetch a session's full frame log from the device.
 *
 * Contract (confirmed against the real phone and `nearby-agent/agent/src/
 * server.rs:2255`): `GET /api/session.history?sessionId=<sid>&lastSeq=<n>`
 * returns `{ok:true,value:{frames:[{seq,type,data,ts}]}}` with every frame
 * whose `seq > lastSeq`. There is no tail/limit parameter.
 *
 * @returns {Promise<object[]>} frames
 */
export async function fetchSessionHistory({
  baseUrl,
  token,
  sessionId,
  lastSeq = 0,
  timeoutMs = 20_000,
  fetchImpl = fetch,
}) {
  const query = new URLSearchParams({ sessionId: String(sessionId) })
  if (lastSeq > 0) query.set('lastSeq', String(lastSeq))
  const payload = unwrap(await requestJson(`${baseUrl}/api/session.history?${query.toString()}`, {
    method: 'GET',
    token,
    timeoutMs,
    fetchImpl,
  }))
  const frames = payload !== null && typeof payload === 'object' ? payload.frames : undefined
  if (!Array.isArray(frames)) {
    throw new UpstreamError('device-response', '历史响应中没有 frames 数组')
  }
  return frames
}

/**
 * List a paired device's sessions, compacted for the desktop panel.
 * @returns {Promise<object[]>}
 */
export async function listDeviceSessions({ baseUrl, token, timeoutMs = 5000, fetchImpl = fetch }) {
  // The phone's server rejects a bodyless POST with `415 Unsupported Media
  // Type` + a plain-text body ("Expected request with Content-Type:
  // application/json"), which surfaces as an unparseable device-response. The
  // contract is a JSON object body; `{}` is enough.
  const payload = await requestJson(`${baseUrl}/api/session.list`, {
    method: 'POST',
    token,
    body: {},
    timeoutMs,
    fetchImpl,
  })
  const rows = sessionRows(payload)
  if (rows === undefined) {
    throw new UpstreamError('device-response', '会话列表既不是数组，也没有 value/sessions 数组')
  }
  return rows.map(normalizeSession).filter((row) => row !== undefined)
}
