/**
 * Presentation helpers: pure functions that turn contract values into the
 * human-readable lines the CLI prints. No I/O and no wire access, so `--json`
 * callers can ignore this file entirely while `bin/` stays thin.
 */

/**
 * Render a millisecond timestamp as a stable UTC string.
 * @param {unknown} value
 * @returns {string} `YYYY-MM-DD HH:mm:ssZ`, or `-` when unusable.
 */
export function formatTime(value) {
  if (typeof value !== 'number' || !Number.isFinite(value)) return '-'
  const iso = new Date(value).toISOString()
  return `${iso.slice(0, 10)} ${iso.slice(11, 19)}Z`
}

/**
 * Clip one line to `max` characters, marking the cut with an ellipsis.
 * @param {unknown} value
 * @param {number} max
 * @returns {string}
 */
export function clip(value, max = 100) {
  const text = String(value ?? '').replace(/\s+/g, ' ').trim()
  if (text.length <= max) return text
  return `${text.slice(0, Math.max(0, max - 1))}…`
}

/**
 * Render an aligned text table. Widths are computed from cell content; rows
 * are arrays in the same order as `headers`.
 * @param {string[]} headers
 * @param {Array<Array<string>>} rows
 * @returns {string[]} one line per row, header first, or `[]` for no data.
 */
export function table(headers, rows) {
  if (rows.length === 0) return []
  const widths = headers.map((header, index) => Math.max(
    header.length,
    ...rows.map((row) => String(row[index] ?? '').length),
  ))
  const line = (cells) => cells
    .map((cell, index) => {
      const text = String(cell ?? '')
      return index === cells.length - 1 ? text : text.padEnd(widths[index])
    })
    .join('  ')
    .replace(/\s+$/, '')
  return [line(headers), ...rows.map((row) => line(row))]
}

/**
 * The Session title projected by the Host summary.
 * `SessionSummary` has no top-level title; it lives in
 * `projections.values.title` (contract section 7).
 * @param {any} summary
 * @returns {string}
 */
export function sessionTitle(summary) {
  const title = summary?.projections?.values?.title
  return typeof title === 'string' && title.length > 0 ? title : '(untitled)'
}

/**
 * Render one stream frame (`session/follow`, `session/control`,
 * `session/observeState`, `remoteAccess/follow`, `$events`) as a single human
 * line. Every frame family the contract documents has its own compact shape;
 * unknown families fall back to their `type`.
 * @param {any} value - one decoded mux `item` value.
 * @returns {string}
 */
export function frameLine(value) {
  if (value === null || typeof value !== 'object') return `frame ${String(value)}`
  switch (value.type) {
    case 'event': {
      const event = value.event ?? {}
      return `${event.seq ?? '?'} ${event.type ?? 'event'}`
    }
    case 'snapshot': {
      const records = Array.isArray(value.records) ? value.records.length : 0
      const resumed = typeof value.resumedFrom === 'number' ? ` resumedFrom=${value.resumedFrom}` : ''
      return `snapshot cursor=${value.cursor ?? '?'} records=${records} hasMore=${value.hasMore === true} header=${value.header?.id ?? '?'}${resumed}`
    }
    case 'assistant-stream': {
      const frame = value.frame ?? {}
      return `assistant-stream ${frame.type ?? '?'}${frame.attemptId === undefined ? '' : ` attempt=${frame.attemptId}`}`
    }
    case 'baseline': {
      // `session/control` sends `{type:'baseline',value:{projections:{...}}}`;
      // `workspace/follow` sends `{type:'baseline',value:{items,...}}`;
      // `remoteAccess/follow` sends `{type:'baseline',owner,grants}`.
      const projections = value.value?.projections
      if (projections !== null && typeof projections === 'object') {
        return `baseline sessions=${Object.keys(projections).length}`
      }
      const items = value.value?.items
      if (Array.isArray(items)) {
        const sessions = items.reduce((total, item) => total + (Array.isArray(item?.sessionIds) ? item.sessionIds.length : 0), 0)
        return `baseline workspaces=${items.length} sessions=${sessions} archived=${value.value?.archivedSessionIds?.length ?? 0} pinned=${value.value?.pinnedSessionIds?.length ?? 0}`
      }
      const grants = Array.isArray(value.grants) ? ` grants=${value.grants.length}` : ''
      return `baseline owner=${value.owner === true}${grants}`
    }
    case 'projection': {
      const changes = Array.isArray(value.changes) ? value.changes.length : 0
      return `projection ${value.sessionId ?? '?'} seq=${value.seq ?? '?'} changes=${changes}`
    }
    case 'state':
      return stateLine(value)
    case 'ready':
      return value.clientId === undefined
        ? 'ready'
        : `ready clientId=${value.clientId} home=${value.host?.home ?? '?'}`
    case 'emit':
      return `emit ${value.event ?? '?'}`
    case 'waterfall': {
      const eventId = value.eventId ?? '?'
      const agent = value.agentId === undefined ? '' : ` agent=${value.agentId}`
      return `waterfall ${value.event ?? '?'} eventId=${eventId}${agent}`
    }
    case 'upsert': {
      const workspace = value.workspace ?? {}
      const sessions = Array.isArray(workspace.sessionIds) ? workspace.sessionIds.length : 0
      return `upsert ${workspace.workspaceId ?? '?'} title=${JSON.stringify(workspace.title ?? '')} sessions=${sessions}`
    }
    case 'remove':
      return `remove ${value.workspaceId ?? '?'}`
    case 'order':
      return `order workspaces=${Array.isArray(value.workspaceIds) ? value.workspaceIds.length : 0}`
    case 'archived':
      return `archived sessions=${Array.isArray(value.archivedSessionIds) ? value.archivedSessionIds.length : 0}`
    case 'pinned':
      return `pinned sessions=${Array.isArray(value.pinnedSessionIds) ? value.pinnedSessionIds.length : 0}`
    case 'replace': {
      const items = Array.isArray(value.value?.items) ? value.value.items.length : 0
      return `replace workspaces=${items}`
    }
    default:
      // `session/observeState` frames ARE a `SessionState` and carry no `type`.
      if (typeof value.cursor === 'number' && typeof value.active === 'boolean') return stateLine(value)
      return String(value.type ?? 'frame')
  }
}

/**
 * One `SessionState` value as `key=value` pairs.
 * @param {any} value
 * @returns {string}
 */
export function stateLine(value) {
  const queue = Array.isArray(value?.queue) ? value.queue.length : '-'
  const pending = Array.isArray(value?.pendingInput) ? value.pendingInput.join(',') || '-' : '-'
  return `cursor=${value?.cursor ?? '?'} active=${value?.active === true} running=${value?.running === true} queue=${queue} pendingInput=${pending}`
}

/**
 * Flatten a `ModelCatalog` into table rows: one per (provider, model) pair.
 * @param {any} catalog
 * @returns {Array<{provider: string, providerName: string, model: string, name: string, efforts: string, defaultEffort: string}>}
 */
export function modelRows(catalog) {
  const rows = []
  for (const group of Array.isArray(catalog?.groups) ? catalog.groups : []) {
    for (const model of Array.isArray(group?.models) ? group.models : []) {
      const efforts = Array.isArray(model?.reasoning?.efforts) ? model.reasoning.efforts : []
      rows.push({
        provider: String(group?.id ?? '?'),
        providerName: String(group?.name ?? group?.id ?? '?'),
        model: String(model?.id ?? '?'),
        name: String(model?.name ?? model?.id ?? '?'),
        efforts: efforts.map((effort) => String(effort?.id ?? '?')).join('|'),
        defaultEffort: String(model?.reasoning?.defaultEffort ?? '-'),
      })
    }
  }
  return rows
}

/**
 * Format one `ModelCatalog.default` selection.
 * @param {any} selected
 * @returns {string}
 */
export function modelSelection(selected) {
  if (selected === null || typeof selected !== 'object') return '-'
  return `${selected.provider ?? '?'}/${selected.model ?? '?'}`
}

/**
 * Flatten one `WorkspaceBaseline` (`workspace/follow`'s first frame) into rows.
 * `WorkspaceView` carries no session count, so it is derived from `sessionIds`.
 * @param {any} baseline - `{items,archivedSessionIds,pinnedSessionIds}`.
 * @returns {Array<{workspaceId: string, title: string, sessions: number, path: string, updatedAt: string}>}
 */
export function workspaceRows(baseline) {
  return (Array.isArray(baseline?.items) ? baseline.items : []).map((item) => ({
    workspaceId: String(item?.workspaceId ?? ''),
    title: typeof item?.title === 'string' && item.title.length > 0 ? item.title : '(untitled)',
    sessions: Array.isArray(item?.sessionIds) ? item.sessionIds.length : 0,
    path: typeof item?.path === 'string' ? item.path : '',
    updatedAt: typeof item?.updatedAt === 'string' ? item.updatedAt : '',
  }))
}

/**
 * Flatten one message `content` block array into display text.
 * Text and reasoning blocks contribute their text; tool calls become a
 * bracketed marker; unknown blocks are named but not dumped.
 * @param {unknown} content
 * @returns {string}
 */
export function contentText(content) {
  if (!Array.isArray(content)) return ''
  const parts = []
  for (const block of content) {
    if (block === null || typeof block !== 'object') continue
    if (block.type === 'text' || block.type === 'reasoning') {
      if (typeof block.text !== 'string' || block.text.length === 0) continue
      parts.push(block.type === 'text' ? block.text : `[reasoning] ${block.text}`)
      continue
    }
    if (block.type === 'tool-call') {
      parts.push(`[tool-call ${String(block.name ?? '?')}]`)
      continue
    }
    parts.push(`[${String(block.type ?? 'block')}]`)
  }
  return parts.join(' ').replace(/\s+/g, ' ').trim()
}

/**
 * Reduce one `SessionEventEntry` into a compact message row, or `null` when
 * the event is log noise for a message listing (turn/step markers, approvals,
 * projection internals).
 *
 * @param {any} record - one entry of `session/events` `records`.
 * @returns {null | {seq: number, type: string, role: string, text: string}}
 */
export function summarizeRecord(record) {
  if (record === null || typeof record !== 'object' || record.type !== 'event') return null
  const event = record.event
  if (event === null || typeof event !== 'object' || typeof event.type !== 'string') return null
  const data = event.data ?? {}
  switch (event.type) {
    case 'user/message':
    case 'system/message':
    case 'developer/message': {
      // These event payloads ARE the message (`data.content`), unlike
      // `assistant/message` which wraps it as `data.message`.
      const role = event.type.slice(0, event.type.indexOf('/'))
      return { seq: event.seq, type: event.type, role, text: contentText(data.content) }
    }
    case 'assistant/message': {
      return { seq: event.seq, type: event.type, role: 'assistant', text: contentText(data.message?.content) }
    }
    case 'tool/call':
      return {
        seq: event.seq,
        type: event.type,
        role: 'tool',
        text: `${String(data.name ?? '?')}(${clip(data.arguments ?? '', 120)})`,
      }
    case 'tool/result': {
      const message = data.message
      const text = contentText(message?.content)
      const failed = data.error !== undefined || message?.isError === true ? ' (error)' : ''
      return { seq: event.seq, type: event.type, role: 'tool', text: `${text}${failed}` }
    }
    case 'approval/asked':
    case 'approval/decided':
    case 'approval/policy':
      return { seq: event.seq, type: event.type, role: 'approval', text: clip(JSON.stringify(data), 100) }
    default:
      return null
  }
}
