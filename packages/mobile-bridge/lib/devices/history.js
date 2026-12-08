/**
 * Fold a phone session frame log into the compact transcript the desktop panel
 * renders.
 *
 * The phone's `session.history` returns every frame (`{seq,type,data,ts}`), and
 * for a long session that is mostly deltas: the examined session had 13,748
 * frames / 2.2 MB, of which 12,307 were `assistant/chunk`. The SPA folds them in
 * `nearby-agent/web/src/conversation.ts`; this module mirrors the parts that
 * matter for a read-only transcript:
 *
 *   user/message       -> user bubble
 *   assistant/chunk    -> concatenated assistant text
 *   assistant/message  -> authoritative assistant text (overwrites chunks)
 *   tool/call + result -> one collapsible tool row
 *   session/status     -> running flag
 *   host/agent-error,
 *   repair/*, manual
 *   context/compacted  -> system notice
 *
 * Everything else (projections, turn markers, prompts, task results) is dropped:
 * the panel shows a conversation, not the event log.
 */

const MAX_TEXT = 12_000
const MAX_TOOL_OUTPUT = 1_200
const MAX_TOOL_INPUT = 600

/** Clip one string and tell the caller whether it was cut. */
function clip(value, limit) {
  if (typeof value !== 'string') return { text: '', truncated: false }
  if (value.length <= limit) return { text: value, truncated: false }
  return { text: `${value.slice(0, limit)}\n…（已截断）`, truncated: true }
}

/** Render an unknown tool input as a short readable string. */
function inputPreview(input) {
  if (input === undefined || input === null) return { text: '', truncated: false }
  if (typeof input === 'string') return clip(input, MAX_TOOL_INPUT)
  try {
    return clip(JSON.stringify(input), MAX_TOOL_INPUT)
  } catch {
    return { text: '', truncated: false }
  }
}

/**
 * Fold frames into compact messages.
 * @param {Array<{seq:number,type:string,data:object,ts:number}>} frames
 * @returns {{title: string, running: boolean, updatedAt: number, frames: number, messages: object[]}}
 */
export function foldHistory(frames) {
  const items = []
  const assistants = new Map()
  const tools = new Map()
  let running = false
  let title = ''
  let updatedAt = 0
  let lastSeq = 0

  for (const frame of frames) {
    const data = frame?.data ?? {}
    const ts = typeof frame?.ts === 'number' ? frame.ts : 0
    if (ts > updatedAt) updatedAt = ts
    if (Number.isFinite(Number(frame?.seq)) && Number(frame.seq) > lastSeq) lastSeq = Number(frame.seq)
    switch (frame?.type) {
      case 'session/title':
        if (typeof data.title === 'string') title = data.title
        break
      case 'session/status':
        running = data.running === true
        break
      case 'user/message': {
        const text = clip(data.text, MAX_TEXT)
        const attachments = Array.isArray(data.attachments)
          ? data.attachments.length
          : Math.max(0, Number(data.images) || 0)
        items.push({
          id: typeof data.messageId === 'string' ? data.messageId : `user_${frame.seq}`,
          role: 'user',
          text: text.text,
          truncated: text.truncated,
          attachments,
          ts,
        })
        break
      }
      case 'message/deleted': {
        const index = items.findIndex(
          (item) => item.role === 'user' && item.id === data.messageId,
        )
        if (index >= 0) items.splice(index, 1)
        break
      }
      case 'assistant/chunk': {
        const id = typeof data.messageId === 'string' ? data.messageId : ''
        if (!id) break
        let item = assistants.get(id)
        if (item === undefined) {
          item = { id, role: 'assistant', text: '', truncated: false, ts }
          assistants.set(id, item)
          items.push(item)
        }
        if (item.text.length < MAX_TEXT) {
          item.text = (item.text + (typeof data.delta === 'string' ? data.delta : '')).slice(0, MAX_TEXT)
        }
        break
      }
      case 'assistant/message': {
        const id = typeof data.messageId === 'string' ? data.messageId : ''
        if (!id) break
        let item = assistants.get(id)
        if (item === undefined) {
          item = { id, role: 'assistant', text: '', truncated: false, ts }
          assistants.set(id, item)
          items.push(item)
        }
        const text = clip(data.text, MAX_TEXT)
        item.text = text.text
        item.truncated = text.truncated
        item.ts = ts
        item.streaming = false
        break
      }
      case 'tool/call': {
        const id = typeof data.callId === 'string' ? data.callId : `tool_${frame.seq}`
        const input = inputPreview(data.input)
        const item = {
          id,
          role: 'tool',
          name: typeof data.name === 'string' ? data.name : 'tool',
          title: typeof data.title === 'string' ? data.title : typeof data.name === 'string' ? data.name : 'tool',
          status: 'running',
          input: input.text,
          inputTruncated: input.truncated,
          output: '',
          outputTruncated: false,
          ts,
        }
        tools.set(id, item)
        items.push(item)
        break
      }
      case 'tool/result': {
        const id = typeof data.callId === 'string' ? data.callId : ''
        const output = clip(data.output, MAX_TOOL_OUTPUT)
        const existing = tools.get(id)
        if (existing !== undefined) {
          existing.status = data.ok === true ? 'done' : 'error'
          existing.output = output.text
          existing.outputTruncated = output.truncated
          existing.ts = ts
        } else {
          const item = {
            id: id || `tool_${frame.seq}`,
            role: 'tool',
            name: 'tool',
            title: 'tool',
            status: data.ok === true ? 'done' : 'error',
            input: '',
            inputTruncated: false,
            output: output.text,
            outputTruncated: output.truncated,
            ts,
          }
          items.push(item)
        }
        break
      }
      case 'host/agent-error': {
        items.push({
          id: `err_${frame.seq}`,
          role: 'system',
          text: typeof data.message === 'string' ? data.message : 'Agent 出错',
          ts,
        })
        break
      }
      case 'repair/diagnosis': {
        items.push({
          id: `diagnosis_${frame.seq}`,
          role: 'system',
          text: typeof data.text === 'string' ? data.text : '修复诊断',
          ts,
        })
        break
      }
      case 'repair/rollback': {
        items.push({
          id: `rollback_${frame.seq}`,
          role: 'system',
          text: typeof data.text === 'string' ? data.text : '本次修复未生效，已自动回滚。',
          ts,
        })
        break
      }
      case 'context/compacted': {
        if ((data.source === 'manual' || data.source === 'tool') && data.compacted !== false) {
          const dropped = Number(data.droppedCount ?? data.dropped ?? 0) || 0
          items.push({
            id: `compact_${frame.seq}`,
            role: 'system',
            text: `以上 ${String(dropped)} 条已压缩为摘要（${String(data.before ?? '?')} → ${String(data.after ?? '?')} tokens）`,
            ts,
          })
        }
        break
      }
      default:
        break
    }
  }

  // A stream that never received its final message is still shown as text; a
  // tool call with no result must not spin forever once the session is idle.
  if (!running) {
    for (const item of items) {
      if (item.role === 'tool' && item.status === 'running') {
        item.status = 'error'
        if (!item.output) item.output = '工具结果未完成（进程重启或任务中断），已标记失败。'
      }
    }
  }
  // Drop assistant placeholders that never produced text (e.g. a chunk-less
  // message that was only a tool call).
  const messages = items.filter(
    (item) => !(item.role === 'assistant' && item.text.length === 0),
  )
  return { title, running, updatedAt, frames: frames.length, lastSeq, messages }
}

/**
 * Take one page from the end of a transcript.
 *
 * The phone exposes no tail/limit (`lastSeq` only streams forward), so the Host
 * folds the whole log once and pages in memory. The first page is the end of
 * the conversation; `before` walks towards the start.
 *
 * @param {object[]} messages full compact transcript
 * @param {{before?: number|null, limit?: number}} options
 * @returns {{messages: object[], hasMore: boolean, nextBefore: number|null, start: number, end: number}}
 */
export function pageHistory(messages, { before = null, limit = 50 } = {}) {
  const total = messages.length
  const numericLimit = Number(limit)
  const size = Number.isFinite(numericLimit) && numericLimit > 0
    ? Math.min(200, Math.floor(numericLimit))
    : numericLimit === 0 || (Number.isFinite(numericLimit) && numericLimit < 0)
      ? 1
      : 50
  const rawEnd = before === null || before === undefined ? total : Math.floor(Number(before))
  const end = Number.isFinite(rawEnd) ? Math.max(0, Math.min(total, rawEnd)) : total
  const start = Math.max(0, end - size)
  return {
    messages: messages.slice(start, end),
    hasMore: start > 0,
    nextBefore: start > 0 ? start : null,
    start,
    end,
    size,
  }
}
