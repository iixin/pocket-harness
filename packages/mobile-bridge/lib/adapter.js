/**
 * DSH Host adapter: maps `ctx.sessionController` (the real Host service from
 * `@deepseek-ai/dsh-api-session-controller`) onto the gateway data-source
 * contract.
 *
 * Verified API (see PROBE.md for file/line evidence):
 *   list({}, signal)                          -> { items: SessionSummary[] }
 *   create({ workspaceId?, cwd?, sessionId? }) -> { sessionId, agentPreset? }
 *   events({ address, beforeSeq?, maxMessages? }, signal) -> { records, hasMore, cursor }
 *   follow({ address, assistantStream: true, activate? }, signal)
 *                                             -> AsyncIterable<snapshot|event|assistant-stream>
 *   prompt({ requestId, sessionId, mode, content }, signal) -> { accepted: true }
 *   cancel({ sessionId })                     -> { accepted: true }
 *   state({ sessionId }, signal)              -> { running, ... }
 *
 * Realtime chunks come from the Cordis event `agent/assistant-stream`
 * (`{ agent, frame }`), and running/error state from `api-session/status` and
 * `api-session/error`. Both are listened to with `{ global: true }`, the same
 * way the controller itself listens (history/assistant-stream.ts:17-24,69).
 *
 * Things this adapter CANNOT do without more probing are marked `TODO` and
 * answer the protocol's structured errors instead of pretending:
 *   - question.respond / approval.respond (DSH user-questions / user-approval
 *     services are not injected yet),
 *   - host/approval frames (no verified DSH event carries an approval request
 *     in the shape the phone expects),
 *   - session list `lastSeq`/`createdAt` (not on the list row).
 */

import { randomUUID } from 'node:crypto'

const MAX_SESSIONS_PER_LIST = 200

function textOf(content) {
  if (!Array.isArray(content)) return ''
  return content
    .filter((block) => block?.type === 'text' && typeof block.text === 'string')
    .map((block) => block.text)
    .join('')
}

function countImages(content) {
  if (!Array.isArray(content)) return 0
  return content.filter((block) => block?.type === 'image').length
}

function safeParseJson(raw) {
  if (typeof raw !== 'string' || raw.trim() === '') return {}
  try {
    return JSON.parse(raw)
  } catch {
    return { raw }
  }
}

function notImplemented(message) {
  const error = new Error(message)
  error.code = 'not-implemented'
  return error
}

function translate(error) {
  const code = typeof error?.code === 'string' ? error.code : ''
  if (!code) return error
  // RemoteError codes are namespaced (`session/not-found`); the gateway maps
  // both spellings. Keep the original code when it is already known.
  return Object.assign(new Error(error.message || code), { code })
}

/**
 * @param {object} options
 * @param {object} options.ctx Cordis Context (for Host events only).
 * @param {object} options.sessionController `ctx.sessionController`.
 * @param {object} [options.config] gateway config (model/cwd passthrough).
 * @param {object} [options.logger]
 */
export function createDshAdapter({ ctx, sessionController, config = {}, logger = console }) {
  if (!sessionController || typeof sessionController.follow !== 'function') {
    throw new Error('mobile-gateway: ctx.sessionController is unavailable or has no follow() method')
  }
  const disposers = []
  const emitters = new Map()
  /** Active follow() AbortControllers, aborted by `close()`/`unsubscribe()`. */
  const follows = new Set()
  /** Last follow() failure, surfaced by `diagnostics()` for post-mount triage. */
  let lastFollowError = null
  /** attemptId -> { messageId, sessionId, turn, step } */
  const attempts = new Map()
  let disposed = false

  const emit = (sessionId, frame) => {
    const listener = emitters.get(sessionId)
    if (!listener) return
    try {
      listener(frame)
    } catch (error) {
      logger.warn?.(`[mobile-gateway] frame listener failed: ${error?.message ?? error}`)
    }
  }

  const on = (event, listener) => {
    const dispose = ctx.on(event, listener, { global: true })
    disposers.push(dispose)
  }

  on('api-session/status', (sessionId, running) => {
    emit(sessionId, { type: 'session/status', data: { running: running === true } })
  })

  on('api-session/error', (sessionId, message) => {
    emit(sessionId, { type: 'host/agent-error', data: { message: String(message ?? 'Agent 出错') } })
  })

  // TODO(verified-event-shape): DSH approvals travel through the
  // `dsh-user-approval` service rather than a Session event, so no
  // `host/approval` frame is synthesized yet. Until this is wired, the phone
  // never receives an approval card from DSH (standalone.js does emit one).

  on('agent/assistant-stream', ({ agent, frame } = {}) => {
    const sessionId = agent?.session?.id
    if (!sessionId || !frame) return
    if (frame.type === 'start') {
      attempts.set(frame.attemptId, {
        messageId: `live_${frame.attemptId}`,
        sessionId,
        turn: frame.turn,
        step: frame.step,
      })
      return
    }
    if (frame.type === 'end') {
      // The durable assistant/message or assistant/attempt settles the attempt;
      // the mapping is retired here so a later attempt starts a new bubble.
      attempts.delete(frame.attemptId)
      return
    }
    if (frame.type !== 'chunk') return
    const chunk = frame.chunk
    if (chunk?.type === 'text-delta' && typeof chunk.text === 'string') {
      const attempt = attempts.get(frame.attemptId)
      emit(sessionId, {
        type: 'assistant/chunk',
        data: {
          messageId: attempt?.messageId ?? `live_${frame.attemptId}`,
          delta: chunk.text,
        },
      })
    }
    // reasoning-delta / tool-call-delta are intentionally not forwarded yet;
    // the durable tool/call event carries the full arguments.
  })

  function mapSessionEvent(event) {
    if (!event || typeof event.type !== 'string') return []
    const data = event.data ?? {}
    switch (event.type) {
      case 'user/message':
        return [{
          type: 'user/message',
          data: {
            messageId: data.id ?? `msg_${event.seq}`,
            text: textOf(data.content),
            rpcId: data.source?.rpcId ?? '',
            images: countImages(data.content),
          },
          ts: event.time,
        }]
      case 'assistant/message': {
        const messageId = data.message?.id ?? `msg_${event.seq}`
        // Reuse the live chunk bubble when this commit belongs to it.
        let liveId
        for (const attempt of attempts.values()) {
          if (attempt.turn === data.turn && attempt.step === data.step) {
            liveId = attempt.messageId
            break
          }
        }
        return [{
          type: 'assistant/message',
          data: { messageId: liveId ?? messageId, text: textOf(data.message?.content) },
          ts: event.time,
        }]
      }
      case 'tool/call':
        return [{
          type: 'tool/call',
          data: {
            callId: data.callId ?? `call_${event.seq}`,
            name: data.name ?? 'tool',
            title: data.name ? `${data.name}` : 'tool',
            input: safeParseJson(data.arguments),
          },
          ts: event.time,
        }]
      case 'tool/result':
        return [{
          type: 'tool/result',
          data: {
            callId: data.message?.toolCallId ?? `call_${event.seq}`,
            // The Host's tool-result record does not always name the tool; the
            // phone renders this as the card title, so never send null.
            name: data.name ?? 'tool',
            ok: data.message?.isError !== true,
            output: textOf(data.message?.content),
            view: { kind: 'terminal', wrap: true },
            ...(data.error ? { error: data.error } : {}),
          },
          ts: event.time,
        }]
      case 'turn/start':
        return [{ type: 'turn/start', data: { turnId: `turn_${data.turn ?? event.seq}` }, ts: event.time }]
      case 'turn/end':
        return [{ type: 'turn/end', data: { reason: data.reason ?? 'done' }, ts: event.time }]
      case 'session/title':
        return [{ type: 'session/title', data: { title: data.title ?? '' }, ts: event.time }]
      // Approvals are durable audit events the Host appends itself
      // (`dsh-user-approval/lib/index.js:157-167`), so the phone can watch them
      // without registering an answerer — registering one would risk preempting
      // the desktop's own terminal answerer. The phone is view-only here: the
      // App shows the card and the matching resolution, and `approval.respond`
      // answers with an explicit error pointing at the desktop.
      case 'approval/asked':
        return [{
          type: 'host/approval',
          data: {
            approvalId: String(data.id ?? `approval_${event.seq}`),
            tool: String(data.toolName ?? 'tool'),
            // DSH's ask record carries no command line; the App treats '' as absent.
            command: '',
            reason: String(data.reason ?? ''),
          },
          ts: event.time,
        }]
      case 'approval/decided':
        return [{
          type: 'approval/resolved',
          data: {
            approvalId: String(data.id ?? `approval_${event.seq}`),
            // 'allowed-once' is the only grant (dsh-user-approval/lib/index.js:31).
            approved: data.outcome === 'allowed-once',
          },
          ts: event.time,
        }]
      default:
        // step/start, step/end, system/message, request/header, plugin
        // records and compaction events have no phone representation yet.
        return []
    }
  }

  function mapWireEvent(wire) {
    return mapSessionEvent({ type: wire.type, seq: wire.seq, time: wire.time, data: wire.data })
  }

  return {
    async listSessions() {
      const controller = new AbortController()
      const timer = setTimeout(() => controller.abort(), 30_000)
      try {
        const response = await sessionController.list({}, controller.signal)
        const items = Array.isArray(response?.items) ? response.items : []
        return items.slice(0, MAX_SESSIONS_PER_LIST).map((item, index) => {
          const sessionId = item.sessionId
          return {
            id: sessionId,
            // The title lives in the `title` projection (`time` view), which the
            // list row exposes through `projections.values`; see PROBE.md.
            title: item.projections?.values?.title ?? '新会话',
            kind: index === 0 ? 'main' : 'chat',
            parentId: item.parentSessionId ?? '',
            archived: false,
            archivedAt: 0,
            deletedAt: 0,
            // TODO(list-row): createdAt/lastSeq are not on the Host list row.
            createdAt: item.updatedAt ?? 0,
            updatedAt: item.updatedAt ?? 0,
            running: item.running === true,
            resumable: false,
            interruptPoint: '',
            lastText: '',
            lastSeq: 0,
            taskId: '',
            pinned: false,
          }
        })
      } finally {
        clearTimeout(timer)
      }
    },

    async createSession({ title } = {}) {
      const created = await sessionController.create({})
      const sessionId = created?.sessionId
      if (!sessionId) throw new Error('session.create returned no sessionId')
      if (typeof title === 'string' && title.trim()) {
        // Optional: a title is cosmetic; a failure here must not fail create().
        try {
          await sessionController.rename({ sessionId, title: title.trim() })
        } catch (error) {
          logger.warn?.(`[mobile-gateway] rename after create failed: ${error?.message ?? error}`)
        }
      }
      const sessions = await this.listSessions()
      return sessions.find((session) => session.id === sessionId) ?? {
        id: sessionId,
        title: title?.trim() || '新会话',
        kind: 'chat',
        parentId: '',
        archived: false,
        archivedAt: 0,
        deletedAt: 0,
        createdAt: Date.now(),
        updatedAt: Date.now(),
        running: false,
        resumable: false,
        interruptPoint: '',
        lastText: '',
        lastSeq: 0,
        taskId: '',
        pinned: false,
      }
    },

    async open(sessionId, onFrame) {
      if (disposed) throw new Error('adapter disposed')
      const controller = new AbortController()
      follows.add(controller)
      const iterator = sessionController.follow({
        address: { kind: 'session', sessionId },
        assistantStream: true,
        activate: true,
        maxMessages: 200,
      }, controller.signal)[Symbol.asyncIterator]()

      let first
      try {
        first = await iterator.next()
      } catch (error) {
        controller.abort()
        follows.delete(controller)
        throw translate(error)
      }
      if (first.done) {
        controller.abort()
        follows.delete(controller)
        throw Object.assign(new Error(`session ${sessionId} produced no snapshot`), { code: 'session/not-found' })
      }
      const snapshot = first.value
      const frames = []
      for (const record of snapshot?.records ?? []) {
        if (record?.type === 'event' && record.event) frames.push(...mapWireEvent(record.event))
      }

      emitters.set(sessionId, onFrame)
      const pump = (async () => {
        try {
          for (;;) {
            const next = await iterator.next()
            if (next.done) break
            const value = next.value
            if (value?.type === 'event' && value.event) {
              for (const frame of mapWireEvent(value.event)) {
                onFrame(frame)
              }
            } else if (value?.type === 'assistant-stream') {
              // The global listener above is the single source for chunks; the
              // follow stream's assistant frames would duplicate them.
            }
          }
        } catch (error) {
          if (!controller.signal.aborted && !disposed) {
            lastFollowError = String(error?.message ?? error)
            onFrame({
              type: 'host/agent-error',
              data: { message: `follow failed: ${error?.message ?? error}` },
            })
          }
        } finally {
          follows.delete(controller)
          if (emitters.get(sessionId) === onFrame) emitters.delete(sessionId)
        }
      })()

      return {
        frames,
        unsubscribe: () => {
          controller.abort()
          follows.delete(controller)
          if (emitters.get(sessionId) === onFrame) emitters.delete(sessionId)
          void pump.catch(() => {})
        },
      }
    },

    async prompt({ sessionId, text, rpcId }) {
      const requestId = rpcId || randomUUID().replace(/-/g, '')
      const signal = AbortSignal.timeout(30_000)
      let running = false
      try {
        const state = await sessionController.state({ sessionId }, signal)
        running = state?.running === true
      } catch {
        // A passive state read is best-effort; `queued` is cosmetic.
      }
      try {
        await sessionController.prompt({
          requestId,
          sessionId,
          mode: 'queue',
          content: [{ type: 'text', text }],
        }, AbortSignal.timeout(30_000))
      } catch (error) {
        throw translate(error)
      }
      return { messageId: null, rpcId: requestId, queued: running }
    },

    async cancel({ sessionId }) {
      try {
        const response = await sessionController.cancel({ sessionId })
        return { cancelled: response?.accepted !== false }
      } catch (error) {
        throw translate(error)
      }
    },

    async respondQuestion() {
      // TODO(question.respond): DSH questions are only reachable through the
      // `user-questions/request` waterfall (dsh-user-questions/lib/index.js:708);
      // they append no session events, so observing them means registering an
      // answerer, which would risk preempting the desktop's own answerer. The
      // phone stays view-capable-only once that trade-off is decided.
      throw notImplemented(
        'questions are answered on the desktop in v1; the phone does not receive question frames yet',
      )
    },

    async respondApproval() {
      // Approvals are view-only on the phone in v1. Answering would require
      // being the terminal `approval/request` answerer
      // (dsh-user-approval/lib/index.js:201), which would preempt the desktop's
      // own answerer. The audit events still stream, so the phone shows
      // `host/approval` and the matching `approval/resolved` frame.
      throw notImplemented(
        'approvals are answered on the desktop in v1; the phone shows the card and its outcome',
      )
    },

    /**
     * Report what the adapter found on the live Host. Cheap: it only inspects
     * the service object and local counters, so `GET /api/diagnostics` can call
     * it on demand without touching sessions.
     */
    diagnostics() {
      const expected = ['list', 'create', 'prompt', 'cancel', 'follow', 'events', 'state', 'projections']
      const mounted = expected.filter((name) => typeof sessionController?.[name] === 'function')
      return {
        sessionController: mounted,
        missing: expected.filter((name) => !mounted.includes(name)),
        follows: follows.size,
        disposed,
        lastFollowError,
      }
    },

    async bootstrapInfo() {
      // No extra list() here: the gateway calls listSessions() itself for the
      // same request and picks `activeSessionId` from that snapshot (a second
      // read would double every 2.5 s bootstrap poll against the Host).
      return {
        model: config.model ?? '',
        cwd: config.cwd ?? '',
        capabilities: ['session.events', 'projections', 'cancel', 'tools'],
        repairMode: false,
        projections: {},
        tasks: [],
        captures: [],
      }
    },

    async close() {
      disposed = true
      for (const controller of follows) {
        try {
          controller.abort()
        } catch {
          // ignore
        }
      }
      follows.clear()
      for (const dispose of disposers.splice(0).reverse()) {
        try {
          dispose()
        } catch {
          // ignore
        }
      }
      emitters.clear()
      attempts.clear()
    },
  }
}
