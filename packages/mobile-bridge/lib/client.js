/**
 * dsh-mobile-bridge — generated browser bundle. Do not edit by hand:
 *   node scripts/merge-client.mjs
 *
 * One package can declare only one `./client` bundle, so this file registers
 * all three browser faces under the package id:
 *
 * - 「设备」 sidebar panel (discovery, pairing, sessions, live conversation);
 * - two Android WebView composer buttons (session hub / phone settings);
 * - the `?session=<id>` deep link into the official web shell.
 */

window.__ModuleLoader__.load({
  id: 'dsh-mobile-bridge',
  factory: (require) => {
    const module = { exports: {} }
    const exports = module.exports
    Object.defineProperty(exports, Symbol.toStringTag, { value: 'Module' })

    /* ------------------------------------------------------------------ */
    /* devices (src/client/devices.js) */
    /* ------------------------------------------------------------------ */
    const devices = (() => {
          const ReactNS = require('react')
          const React = ReactNS !== null && ReactNS !== undefined && typeof ReactNS.createElement === 'function'
            ? ReactNS
            : ReactNS?.default
          const h = React.createElement
          const { useCallback, useEffect, useRef, useState } = React

          const PANEL_ID = 'devices'
          const LOG = '[devices]'
          const BOOT_MISSING =
            '未收到 Host 的启动数据（__DSH_DEVICES_BOOT__）。新插件首次部署需要重启桌面 App 才会注入。'

          /* ------------------------------------------------------------------ */
          /* transport                                                           */
          /* ------------------------------------------------------------------ */

          function bootInfo() {
            const boot = globalThis.__DSH_DEVICES_BOOT__
            if (boot === null || typeof boot !== 'object') return null
            if (typeof boot.baseUrl !== 'string' || !boot.baseUrl) return null
            if (typeof boot.token !== 'string' || !boot.token) return null
            return boot
          }

          /** One authenticated call to the Host mesh service. */
          async function request(path, { method = 'GET', body } = {}) {
            const boot = bootInfo()
            if (boot === null) throw new Error(BOOT_MISSING)
            let response
            try {
              response = await fetch(`${boot.baseUrl}${path}`, {
                method,
                headers: {
                  accept: 'application/json',
                  authorization: `Bearer ${boot.token}`,
                  ...(body === undefined ? {} : { 'content-type': 'application/json' }),
                },
                body: body === undefined ? undefined : JSON.stringify(body),
                ...(typeof AbortSignal !== 'undefined' && typeof AbortSignal.timeout === 'function'
                  ? { signal: AbortSignal.timeout(10_000) }
                  : {}),
              })
            } catch (error) {
              console.warn(`${LOG} request failed`, error)
              const failure = new Error(
                error?.name === 'TimeoutError' || error?.name === 'AbortError'
                  ? '桌面设备服务响应超时（127.0.0.1:17874）'
                  : '无法连接桌面设备服务（127.0.0.1:17874）',
              )
              failure.code = 'network'
              throw failure
            }
            const text = await response.text().catch(() => '')
            let data = null
            if (text) {
              try {
                data = JSON.parse(text)
              } catch {
                data = null
              }
            }
            if (!response.ok || data === null || data.ok === false) {
              const message = typeof data?.error?.message === 'string'
                ? data.error.message
                : `设备服务返回 HTTP ${String(response.status)}`
              const failure = new Error(message)
              failure.code = typeof data?.error?.code === 'string' ? data.error.code : `http-${response.status}`
              failure.status = response.status
              throw failure
            }
            return data
          }

          /* ------------------------------------------------------------------ */
          /* live stream (SSE via fetch + ReadableStream, never EventSource)     */
          /* ------------------------------------------------------------------ */

          const MAX_TEXT = 12_000
          const MAX_TOOL_OUTPUT = 1_200

          /** Clip a string for one transcript item. */
          function clipText(value, limit) {
            const text = typeof value === 'string' ? value : ''
            return text.length <= limit ? text : `${text.slice(0, limit)}\n…（已截断）`
          }

          /** Render an unknown tool input as a short string. */
          function toolInputPreview(input) {
            if (input === undefined || input === null) return ''
            if (typeof input === 'string') return clipText(input, 600)
            try {
              return clipText(JSON.stringify(input), 600)
            } catch {
              return ''
            }
          }

          /** Parse one SSE block into `{type,id,data}`. */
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

          /** Yield parsed SSE events from a fetch `ReadableStream`. */
          async function* readSseEvents(body) {
            const reader = body.getReader()
            const decoder = new TextDecoder()
            let buffer = ''
            try {
              while (true) {
                const { value, done } = await reader.read()
                if (done) break
                buffer += decoder.decode(value, { stream: true })
                buffer = buffer.replace(/\r\n/g, '\n')
                let boundary
                while ((boundary = buffer.indexOf('\n\n')) >= 0) {
                  const block = buffer.slice(0, boundary)
                  buffer = buffer.slice(boundary + 2)
                  const event = parseSseBlock(block)
                  if (event.type === 'message' && event.data === '') continue
                  yield event
                }
              }
            } finally {
              try {
                await reader.cancel()
              } catch {
                // the stream is already gone
              }
            }
          }

          /**
           * Incremental transcript reducer.
           *
           * Frames are applied in seq order; duplicates (reconnect replay) are
           * skipped by seq and by item id. `assistant/chunk` merges into the current
           * assistant item, `assistant/message` replaces its text, tool/result
           * updates the call's status, and `session/status` drives the running flag.
           */
          function createStreamState(seedMessages, { running = false, title = '', lastSeq = 0 } = {}) {
            const items = []
            const assistants = new Map()
            const tools = new Map()
            const users = new Set()
            const systems = new Set()
            let currentRunning = running === true
            let currentTitle = typeof title === 'string' ? title : ''
            let currentSeq = Number.isFinite(Number(lastSeq)) ? Number(lastSeq) : 0

            function index(item) {
              items.push(item)
              if (item.role === 'assistant') assistants.set(item.id, item)
              else if (item.role === 'tool') tools.set(item.id, item)
              else if (item.role === 'user') users.add(item.id)
              else if (item.role === 'system') systems.add(item.id)
            }

            function rebuild(messages) {
              items.length = 0
              assistants.clear()
              tools.clear()
              users.clear()
              systems.clear()
              for (const message of messages ?? []) index({ ...message })
            }

            function finalizeRunningTools(output) {
              for (const item of items) {
                if (item.role === 'tool' && item.status === 'running') {
                  item.status = 'error'
                  if (!item.output) item.output = output
                }
              }
            }

            function pushSystem(id, text, ts) {
              if (systems.has(id)) return
              index({ id, role: 'system', text, ts })
            }

            function apply(frame) {
              const seq = Number(frame?.seq)
              if (!Number.isFinite(seq)) return false
              if (seq <= currentSeq) return false
              currentSeq = seq
              const data = frame?.data ?? {}
              const ts = typeof frame?.ts === 'number' ? frame.ts : 0
              switch (frame?.type) {
                case 'session/title':
                  if (typeof data.title === 'string') currentTitle = data.title
                  break
                case 'session/status':
                  currentRunning = data.running === true
                  if (!currentRunning) {
                    finalizeRunningTools('会话已停止，未完成的工具调用已标记失败。')
                  }
                  break
                case 'user/message': {
                  const id = typeof data.messageId === 'string' ? data.messageId : `user_${seq}`
                  if (!users.has(id)) {
                    index({
                      id,
                      role: 'user',
                      text: clipText(data.text, MAX_TEXT),
                      truncated: typeof data.text === 'string' && data.text.length > MAX_TEXT,
                      attachments: Array.isArray(data.attachments)
                        ? data.attachments.length
                        : Math.max(0, Number(data.images) || 0),
                      ts,
                    })
                  }
                  break
                }
                case 'message/deleted': {
                  const indexOf = items.findIndex((item) => item.role === 'user' && item.id === data.messageId)
                  if (indexOf >= 0) {
                    const [removed] = items.splice(indexOf, 1)
                    if (removed !== undefined) users.delete(removed.id)
                  }
                  break
                }
                case 'assistant/chunk': {
                  const id = typeof data.messageId === 'string' ? data.messageId : ''
                  if (!id) break
                  let item = assistants.get(id)
                  if (item === undefined) {
                    item = { id, role: 'assistant', text: '', truncated: false, ts }
                    index(item)
                    assistants.set(id, item)
                  }
                  if (item.text.length < MAX_TEXT) {
                    item.text = clipText(item.text + (typeof data.delta === 'string' ? data.delta : ''), MAX_TEXT)
                  }
                  break
                }
                case 'assistant/message': {
                  const id = typeof data.messageId === 'string' ? data.messageId : ''
                  if (!id) break
                  let item = assistants.get(id)
                  if (item === undefined) {
                    item = { id, role: 'assistant', text: '', truncated: false, ts }
                    index(item)
                    assistants.set(id, item)
                  }
                  item.text = clipText(data.text, MAX_TEXT)
                  item.truncated = typeof data.text === 'string' && data.text.length > MAX_TEXT
                  item.ts = ts
                  item.streaming = false
                  break
                }
                case 'tool/call': {
                  const id = typeof data.callId === 'string' ? data.callId : `tool_${seq}`
                  if (tools.has(id)) break
                  const item = {
                    id,
                    role: 'tool',
                    name: typeof data.name === 'string' ? data.name : 'tool',
                    title: typeof data.title === 'string' ? data.title : typeof data.name === 'string' ? data.name : 'tool',
                    status: 'running',
                    input: toolInputPreview(data.input),
                    inputTruncated: false,
                    output: '',
                    outputTruncated: false,
                    ts,
                  }
                  index(item)
                  tools.set(id, item)
                  break
                }
                case 'tool/result': {
                  const id = typeof data.callId === 'string' ? data.callId : ''
                  const output = clipText(data.output, MAX_TOOL_OUTPUT)
                  const item = tools.get(id)
                  if (item !== undefined) {
                    item.status = data.ok === true ? 'done' : 'error'
                    item.output = output
                    item.outputTruncated = typeof data.output === 'string' && data.output.length > MAX_TOOL_OUTPUT
                    item.ts = ts
                  } else {
                    const late = {
                      id: id || `tool_${seq}`,
                      role: 'tool',
                      name: 'tool',
                      title: 'tool',
                      status: data.ok === true ? 'done' : 'error',
                      input: '',
                      inputTruncated: false,
                      output,
                      outputTruncated: false,
                      ts,
                    }
                    index(late)
                    tools.set(late.id, late)
                  }
                  break
                }
                case 'host/agent-error':
                  pushSystem(`err_${seq}`, typeof data.message === 'string' ? data.message : 'Agent 出错', ts)
                  break
                case 'repair/diagnosis':
                  pushSystem(`diagnosis_${seq}`, typeof data.text === 'string' ? data.text : '修复诊断', ts)
                  break
                case 'repair/rollback':
                  pushSystem(`rollback_${seq}`, typeof data.text === 'string' ? data.text : '本次修复未生效，已自动回滚。', ts)
                  break
                case 'context/compacted':
                  if ((data.source === 'manual' || data.source === 'tool') && data.compacted !== false) {
                    const dropped = Number(data.droppedCount ?? data.dropped ?? 0) || 0
                    pushSystem(
                      `compact_${seq}`,
                      `以上 ${String(dropped)} 条已压缩为摘要（${String(data.before ?? '?')} → ${String(data.after ?? '?')} tokens）`,
                      ts,
                    )
                  }
                  break
                case 'turn/end':
                  finalizeRunningTools('工具调用随本轮结束，结果未落盘，已标记失败。')
                  break
                default:
                  break
              }
              return true
            }

            function snapshot() {
              return {
                messages: [...items],
                running: currentRunning,
                title: currentTitle,
                lastSeq: currentSeq,
              }
            }

            rebuild(seedMessages)
            return { apply, snapshot, rebuild, get running() { return currentRunning }, get lastSeq() { return currentSeq } }
          }

          /** Map a prompt failure code to a human sentence. */
          function promptErrorMessage(failure) {
            switch (failure?.code) {
              case 'empty-prompt': return '内容不能为空'
              case 'session-busy': return '会话正忙，消息未入队，请稍后重试'
              case 'remote-closed': return '远程会话已断开，无法继续提问'
              case 'device-unauthorized': return '设备令牌失效，请在设备卡片重新配对'
              case 'prompt-too-long': return failure.message || '内容过长'
              case 'device-timeout': return '设备响应超时，请重试'
              case 'network': return failure.message || '无法连接桌面设备服务'
              default: return failure?.message || '发送失败'
            }
          }

          /** Fatal stream codes stop auto-reconnect; everything else retries. */
          const FATAL_STREAM_CODES = new Set([
            'device-unauthorized',
            'not-paired',
            'unknown-device',
            'unknown-session',
          ])

          /** Human sentence for a fatal stream error. */
          function streamErrorMessage(code, fallback) {
            if (code === 'device-unauthorized') return '设备令牌失效，请重新配对'
            if (code === 'not-paired') return '该设备尚未配对，请先在设备卡片配对'
            if (code === 'unknown-device') return '未知设备'
            if (code === 'unknown-session') return '设备上找不到该会话'
            return fallback || '事件流不可用'
          }

          /* ------------------------------------------------------------------ */
          /* formatting                                                          */
          /* ------------------------------------------------------------------ */

          function formatTime(value) {
            if (value === null || value === undefined || value === '') return ''
            let stamp = value
            if (typeof stamp === 'number' && stamp < 1e12) stamp *= 1000
            const date = typeof stamp === 'number' ? new Date(stamp) : new Date(String(stamp))
            if (Number.isNaN(date.getTime())) return ''
            try {
              return date.toLocaleString('zh-CN', {
                month: '2-digit',
                day: '2-digit',
                hour: '2-digit',
                minute: '2-digit',
              })
            } catch {
              return date.toISOString()
            }
          }

          /* ------------------------------------------------------------------ */
          /* styles (alias variables only; no primitives, no stylesheet import)  */
          /* ------------------------------------------------------------------ */

          const S = {
            page: {
              height: '100%',
              boxSizing: 'border-box',
              overflowY: 'auto',
              background: 'var(--dsw-alias-bg-base)',
              color: 'var(--dsw-alias-label-primary)',
              padding: '24px 28px 56px',
            },
            header: {
              display: 'flex',
              alignItems: 'flex-start',
              justifyContent: 'space-between',
              gap: '16px',
              marginBottom: '6px',
            },
            titleButton: {
              appearance: 'none',
              border: 'none',
              background: 'transparent',
              padding: '0',
              margin: '0',
              color: 'var(--dsw-alias-label-primary)',
              fontSize: '18px',
              fontWeight: '600',
              lineHeight: '1.4',
              cursor: 'pointer',
            },
            subtitle: {
              margin: '4px 0 0',
              color: 'var(--dsw-alias-label-tertiary)',
              fontSize: '12px',
              lineHeight: '1.5',
            },
            metaLine: {
              display: 'flex',
              flexWrap: 'wrap',
              alignItems: 'center',
              gap: '8px',
              color: 'var(--dsw-alias-label-tertiary)',
              fontSize: '12px',
              margin: '10px 0 18px',
            },
            primaryButton: {
              appearance: 'none',
              border: '1px solid transparent',
              borderRadius: '8px',
              padding: '6px 14px',
              fontSize: '13px',
              fontWeight: '500',
              lineHeight: '1.4',
              cursor: 'pointer',
              background: 'var(--dsw-alias-button-primary-fill)',
              color: 'var(--dsw-alias-label-primary-foreground)',
              flex: 'none',
            },
            ghostButton: {
              appearance: 'none',
              border: '1px solid var(--dsw-alias-border-l2)',
              borderRadius: '8px',
              padding: '5px 12px',
              fontSize: '12px',
              fontWeight: '500',
              lineHeight: '1.4',
              cursor: 'pointer',
              background: 'transparent',
              color: 'var(--dsw-alias-label-primary)',
              flex: 'none',
            },
            disabled: { opacity: '0.5', cursor: 'default' },
            input: {
              boxSizing: 'border-box',
              width: '112px',
              padding: '6px 10px',
              borderRadius: '8px',
              border: '1px solid var(--dsw-alias-border-l2)',
              background: 'var(--dsw-alias-bg-base)',
              color: 'var(--dsw-alias-label-primary)',
              fontSize: '13px',
              letterSpacing: '2px',
              outline: 'none',
            },
            list: { display: 'flex', flexDirection: 'column', gap: '10px' },
            card: {
              boxSizing: 'border-box',
              display: 'flex',
              flexDirection: 'column',
              gap: '10px',
              padding: '14px 16px',
              borderRadius: '12px',
              border: '1px solid var(--dsw-alias-border-l2)',
              background: 'var(--dsw-alias-bg-layer-1)',
            },
            cardHead: {
              display: 'flex',
              alignItems: 'center',
              gap: '8px',
              flexWrap: 'wrap',
            },
            deviceName: { fontSize: '14px', fontWeight: '600', lineHeight: '1.4' },
            badgeOk: {
              borderRadius: '999px',
              padding: '1px 8px',
              fontSize: '11px',
              lineHeight: '1.6',
              color: 'var(--dsw-alias-state-success-primary)',
              background: 'var(--dsw-alias-bg-layer-2)',
            },
            badgeMuted: {
              borderRadius: '999px',
              padding: '1px 8px',
              fontSize: '11px',
              lineHeight: '1.6',
              color: 'var(--dsw-alias-label-secondary)',
              background: 'var(--dsw-alias-bg-layer-2)',
            },
            // Identity conflicts are warnings, not errors of this panel: both rows
            // stay usable, the user only has to pick which one to open.
            badgeDanger: {
              borderRadius: '999px',
              padding: '1px 8px',
              fontSize: '11px',
              lineHeight: '1.6',
              color: 'var(--dsw-alias-state-error-primary)',
              background: 'var(--dsw-alias-bg-layer-2)',
            },
            onlineText: {
              marginLeft: 'auto',
              fontSize: '11px',
              color: 'var(--dsw-alias-label-tertiary)',
            },
            meta: {
              display: 'flex',
              flexWrap: 'wrap',
              gap: '6px 14px',
              color: 'var(--dsw-alias-label-tertiary)',
              fontSize: '12px',
              lineHeight: '1.5',
            },
            pairRow: { display: 'flex', alignItems: 'center', gap: '8px', flexWrap: 'wrap' },
            controlRow: {
              display: 'flex',
              alignItems: 'center',
              gap: '8px',
              flexWrap: 'wrap',
            },
            switchLabel: {
              display: 'flex',
              alignItems: 'center',
              gap: '5px',
              fontSize: '12px',
              lineHeight: '1.6',
              whiteSpace: 'nowrap',
              cursor: 'pointer',
            },
            peerOk: {
              borderRadius: '999px',
              padding: '1px 8px',
              fontSize: '11px',
              lineHeight: '1.6',
              whiteSpace: 'nowrap',
              color: 'var(--dsw-alias-state-success-primary)',
              background: 'var(--dsw-alias-bg-layer-2)',
            },
            peerBad: {
              borderRadius: '999px',
              padding: '1px 8px',
              fontSize: '11px',
              lineHeight: '1.6',
              whiteSpace: 'nowrap',
              color: 'var(--dsw-alias-state-error-primary)',
              background: 'var(--dsw-alias-bg-layer-2)',
            },
            peerUnknown: {
              borderRadius: '999px',
              padding: '1px 8px',
              fontSize: '11px',
              lineHeight: '1.6',
              whiteSpace: 'nowrap',
              color: 'var(--dsw-alias-label-tertiary)',
              background: 'var(--dsw-alias-bg-layer-2)',
            },
            codeCard: {
              boxSizing: 'border-box',
              display: 'flex',
              flexDirection: 'column',
              gap: '6px',
              padding: '12px 16px',
              margin: '0 0 16px',
              borderRadius: '12px',
              border: '1px solid var(--dsw-alias-border-l2)',
              background: 'var(--dsw-alias-bg-layer-1)',
            },
            codeHead: {
              display: 'flex',
              alignItems: 'center',
              gap: '10px',
              flexWrap: 'wrap',
            },
            codeLabel: {
              fontSize: '12px',
              color: 'var(--dsw-alias-label-secondary)',
              whiteSpace: 'nowrap',
            },
            codeValue: {
              fontFamily: 'ui-monospace, SFMono-Regular, Menlo, Consolas, monospace',
              fontSize: '20px',
              fontWeight: '700',
              letterSpacing: '0.14em',
              lineHeight: '1.3',
              fontVariantNumeric: 'tabular-nums',
              color: 'var(--dsw-alias-label-primary)',
            },
            codeMeta: {
              fontSize: '11px',
              lineHeight: '1.6',
              color: 'var(--dsw-alias-label-tertiary)',
            },
            codeNotice: {
              fontSize: '11px',
              lineHeight: '1.6',
              color: 'var(--dsw-alias-label-tertiary)',
            },
            orphanRow: {
              display: 'flex',
              alignItems: 'center',
              gap: '8px',
              flexWrap: 'wrap',
              padding: '10px 14px',
              borderRadius: '10px',
              border: '1px dashed var(--dsw-alias-border-l2)',
            },
            hint: { color: 'var(--dsw-alias-state-warn-label)', fontSize: '12px', lineHeight: '1.5' },
            empty: {
              display: 'flex',
              flexDirection: 'column',
              gap: '8px',
              padding: '28px 24px',
              borderRadius: '12px',
              border: '1px dashed var(--dsw-alias-border-l2)',
              color: 'var(--dsw-alias-label-secondary)',
              fontSize: '13px',
              lineHeight: '1.7',
            },
            banner: {
              display: 'flex',
              alignItems: 'flex-start',
              gap: '8px',
              padding: '8px 12px',
              marginBottom: '12px',
              borderRadius: '8px',
              borderLeft: '3px solid var(--dsw-alias-state-error-primary)',
              background: 'var(--dsw-alias-bg-layer-1)',
              color: 'var(--dsw-alias-label-secondary)',
              fontSize: '12px',
              lineHeight: '1.6',
            },
            notice: {
              display: 'flex',
              gap: '8px',
              padding: '8px 12px',
              marginBottom: '12px',
              borderRadius: '8px',
              borderLeft: '3px solid var(--dsw-alias-state-success-primary)',
              background: 'var(--dsw-alias-bg-layer-1)',
              color: 'var(--dsw-alias-label-secondary)',
              fontSize: '12px',
              lineHeight: '1.6',
            },
            sessionRow: {
              display: 'flex',
              alignItems: 'flex-start',
              gap: '10px',
              padding: '10px 14px',
              borderRadius: '10px',
              border: '1px solid var(--dsw-alias-border-l2)',
              background: 'var(--dsw-alias-bg-layer-1)',
              cursor: 'default',
            },
            sessionTitle: {
              fontSize: '13px',
              fontWeight: '500',
              lineHeight: '1.5',
              color: 'var(--dsw-alias-label-primary)',
              overflow: 'hidden',
              textOverflow: 'ellipsis',
              whiteSpace: 'nowrap',
            },
            sessionMeta: {
              display: 'flex',
              gap: '10px',
              color: 'var(--dsw-alias-label-tertiary)',
              fontSize: '11px',
              lineHeight: '1.5',
            },
            runningDot: {
              width: '7px',
              height: '7px',
              marginTop: '6px',
              borderRadius: '50%',
              background: 'var(--dsw-alias-state-success-primary)',
              flex: 'none',
            },
            idleDot: {
              width: '7px',
              height: '7px',
              marginTop: '6px',
              borderRadius: '50%',
              border: '1px solid var(--dsw-alias-border-l2)',
              flex: 'none',
            },
            conversationPage: {
              height: '100%',
              boxSizing: 'border-box',
              display: 'flex',
              flexDirection: 'column',
              overflow: 'hidden',
              background: 'var(--dsw-alias-bg-base)',
              color: 'var(--dsw-alias-label-primary)',
              padding: '18px 22px 14px',
            },
            conversationHeader: {
              flex: 'none',
              display: 'flex',
              alignItems: 'flex-start',
              gap: '10px',
              paddingBottom: '10px',
              borderBottom: '1px solid var(--dsw-alias-border-l2)',
            },
            conversationTitleWrap: { minWidth: '0', flex: '1 1 auto' },
            conversationTitle: {
              margin: '0',
              fontSize: '15px',
              fontWeight: '600',
              lineHeight: '1.4',
              color: 'var(--dsw-alias-label-primary)',
              overflow: 'hidden',
              textOverflow: 'ellipsis',
              whiteSpace: 'nowrap',
            },
            conversationMeta: {
              margin: '4px 0 0',
              display: 'flex',
              flexWrap: 'wrap',
              alignItems: 'center',
              gap: '8px',
              color: 'var(--dsw-alias-label-tertiary)',
              fontSize: '11px',
              lineHeight: '1.5',
            },
            runningBadge: {
              borderRadius: '999px',
              padding: '0 7px',
              fontSize: '10px',
              lineHeight: '1.8',
              color: 'var(--dsw-alias-state-success-primary)',
              background: 'var(--dsw-alias-bg-layer-2)',
            },
            conversationScroll: {
              flex: '1 1 auto',
              minHeight: '0',
              overflowY: 'auto',
              display: 'flex',
              flexDirection: 'column',
              gap: '10px',
              padding: '12px 2px 14px',
            },
            conversationFooter: {
              flex: 'none',
              borderTop: '1px solid var(--dsw-alias-border-l2)',
              paddingTop: '8px',
              color: 'var(--dsw-alias-label-tertiary)',
              fontSize: '11px',
              lineHeight: '1.6',
            },
            streamBanner: {
              flex: 'none',
              margin: '6px 0 0',
              padding: '6px 10px',
              borderRadius: '8px',
              background: 'var(--dsw-alias-bg-layer-2)',
              color: 'var(--dsw-alias-state-warn-label)',
              fontSize: '11px',
              lineHeight: '1.5',
            },
            streamError: {
              flex: 'none',
              margin: '6px 0 0',
              padding: '6px 10px',
              borderRadius: '8px',
              borderLeft: '3px solid var(--dsw-alias-state-error-primary)',
              background: 'var(--dsw-alias-bg-layer-1)',
              color: 'var(--dsw-alias-label-secondary)',
              fontSize: '11px',
              lineHeight: '1.5',
            },
            composer: {
              flex: 'none',
              display: 'flex',
              flexDirection: 'column',
              gap: '6px',
              paddingTop: '8px',
              borderTop: '1px solid var(--dsw-alias-border-l2)',
            },
            composerRow: { display: 'flex', alignItems: 'flex-end', gap: '8px' },
            composerInput: {
              flex: '1 1 auto',
              minHeight: '38px',
              maxHeight: '120px',
              resize: 'none',
              boxSizing: 'border-box',
              padding: '9px 11px',
              borderRadius: '10px',
              border: '1px solid var(--dsw-alias-border-l2)',
              background: 'var(--dsw-alias-bg-layer-1)',
              color: 'var(--dsw-alias-label-primary)',
              fontFamily: 'inherit',
              fontSize: '13px',
              lineHeight: '1.5',
              outline: 'none',
            },
            composerNote: {
              color: 'var(--dsw-alias-label-tertiary)',
              fontSize: '10px',
              lineHeight: '1.5',
            },
            composerError: {
              color: 'var(--dsw-alias-state-error-primary)',
              fontSize: '11px',
              lineHeight: '1.5',
            },
            messageRow: { display: 'flex', flexDirection: 'column', gap: '3px', flex: 'none' },
            userMessageRow: { alignItems: 'flex-end' },
            assistantMessageRow: { alignItems: 'flex-start' },
            bubble: {
              maxWidth: '78%',
              boxSizing: 'border-box',
              padding: '9px 13px',
              borderRadius: '12px',
              fontSize: '13px',
              lineHeight: '1.65',
              whiteSpace: 'pre-wrap',
              wordBreak: 'break-word',
            },
            userBubble: {
              background: 'var(--dsw-alias-button-primary-fill)',
              color: 'var(--dsw-alias-label-primary-foreground)',
              borderBottomRightRadius: '4px',
            },
            assistantBubble: {
              background: 'var(--dsw-alias-bg-layer-1)',
              border: '1px solid var(--dsw-alias-border-l2)',
              color: 'var(--dsw-alias-label-primary)',
              borderBottomLeftRadius: '4px',
            },
            messageTime: {
              padding: '0 4px',
              color: 'var(--dsw-alias-label-tertiary)',
              fontSize: '10px',
              lineHeight: '1.4',
            },
            attachmentNote: {
              marginTop: '6px',
              paddingTop: '5px',
              borderTop: '1px solid var(--dsw-alias-border-l2)',
              color: 'var(--dsw-alias-label-tertiary)',
              fontSize: '11px',
            },
            systemRow: { display: 'flex', justifyContent: 'center', flex: 'none' },
            systemText: {
              maxWidth: '88%',
              textAlign: 'center',
              color: 'var(--dsw-alias-state-warn-label)',
              fontSize: '11px',
              lineHeight: '1.6',
            },
            toolCard: {
              alignSelf: 'stretch',
              flex: 'none',
              border: '1px solid var(--dsw-alias-border-l2)',
              background: 'var(--dsw-alias-bg-layer-1)',
              borderRadius: '10px',
              overflow: 'hidden',
            },
            toolHead: {
              width: '100%',
              display: 'flex',
              alignItems: 'center',
              gap: '8px',
              padding: '7px 11px',
              border: 'none',
              background: 'transparent',
              color: 'inherit',
              fontFamily: 'inherit',
              fontSize: 'inherit',
              cursor: 'pointer',
              textAlign: 'left',
            },
            toolName: {
              flex: 'none',
              fontFamily: 'ui-monospace, SFMono-Regular, Menlo, Consolas, monospace',
              fontSize: '11px',
              color: 'var(--dsw-alias-label-secondary)',
            },
            toolTitle: {
              flex: '1 1 auto',
              minWidth: '0',
              fontSize: '12px',
              color: 'var(--dsw-alias-label-primary)',
              overflow: 'hidden',
              textOverflow: 'ellipsis',
              whiteSpace: 'nowrap',
            },
            toolStatus: { flex: 'none', fontSize: '10px' },
            toolChevron: {
              flex: 'none',
              fontSize: '10px',
              color: 'var(--dsw-alias-label-tertiary)',
            },
            toolBody: {
              display: 'flex',
              flexDirection: 'column',
              gap: '8px',
              padding: '8px 11px 10px',
              borderTop: '1px solid var(--dsw-alias-border-l2)',
            },
            toolSectionLabel: {
              marginBottom: '3px',
              color: 'var(--dsw-alias-label-tertiary)',
              fontSize: '10px',
            },
            toolPre: {
              margin: '0',
              maxHeight: '220px',
              overflow: 'auto',
              padding: '7px 9px',
              borderRadius: '6px',
              background: 'var(--dsw-alias-bg-layer-2)',
              color: 'var(--dsw-alias-label-secondary)',
              fontSize: '11px',
              lineHeight: '1.55',
              whiteSpace: 'pre-wrap',
              wordBreak: 'break-word',
            },
            footer: {
              marginTop: '22px',
              color: 'var(--dsw-alias-label-tertiary)',
              fontSize: '11px',
              lineHeight: '1.6',
            },
          }

          function buttonStyle(kind, disabled) {
            const base = kind === 'primary' ? S.primaryButton : S.ghostButton
            return disabled ? { ...base, ...S.disabled } : base
          }

          /* ------------------------------------------------------------------ */
          /* components                                                          */
          /* ------------------------------------------------------------------ */

          /** Sidebar row glyph: a small monitor, drawn with the current ink. */
          function DevicesIcon({ size = 16 }) {
            const edge = typeof size === 'number' && size > 0 ? size : 16
            return h('svg', {
              width: edge,
              height: edge,
              viewBox: '0 0 16 16',
              fill: 'none',
              stroke: 'currentColor',
              strokeWidth: 1.4,
              strokeLinecap: 'round',
              strokeLinejoin: 'round',
              'aria-hidden': 'true',
            },
              h('rect', { x: 2.2, y: 2.6, width: 11.6, height: 8.2, rx: 1.6 }),
              h('path', { d: 'M5.6 13.6h4.8M8 10.8v2.8' }),
            )
          }

          function Banner({ tone, children }) {
            return h('div', { style: tone === 'error' ? S.banner : S.notice, role: tone === 'error' ? 'alert' : 'status' },
              h('span', null, children))
          }

          /** Host part of a stored baseUrl: `http://10.144.0.3:17873` -> `10.144.0.3`. */
          function hostOfBaseUrl(baseUrl) {
            if (typeof baseUrl !== 'string' || baseUrl.length === 0) return ''
            try {
              return new URL(baseUrl).hostname
            } catch {
              return ''
            }
          }

          /** `mm:ss` for the pairing code countdown. */
          function formatRemaining(ms) {
            const total = Math.max(0, Math.ceil(ms / 1000))
            const minutes = String(Math.floor(total / 60)).padStart(2, '0')
            const seconds = String(total % 60).padStart(2, '0')
            return `${minutes}:${seconds}`
          }

          /**
           * Match each discovery row with the gateway pairing row behind it.
           *
           * The two stores are independent: the panel lists phones this desktop
           * paired with (devices.json), the control grant lives in the gateway's
           * pairing.json, keyed by the id the phone reported when it claimed the
           * desktop. Three keys, strongest first:
           *
           * 1. the peer answered `/peers/api/self` and named its own id;
           * 2. the claim was recorded from the same EasyTier address as `baseUrl`;
           * 3. exactly one device and one gateway row are left over (single-phone
           *    installs whose claim predates the recorded address).
           *
           * Anything still unmatched is returned so the panel can render it rather
           * than making a granted device unreachable.
           */
          function matchControlRows(devices, deviceRows, peerAccess) {
            const byDevice = {}
            const used = new Set()
            for (const device of devices) {
              const peerId = peerAccess?.[device.id]?.peerId
              if (typeof peerId !== 'string' || peerId.length === 0) continue
              const row = deviceRows.find((entry) => entry.id === peerId)
              if (row !== undefined && !used.has(row.id)) {
                byDevice[device.id] = row
                used.add(row.id)
              }
            }
            for (const device of devices) {
              if (device.paired !== true || byDevice[device.id] !== undefined) continue
              const host = hostOfBaseUrl(device.baseUrl)
              if (host.length === 0) continue
              const row = deviceRows.find((entry) => (
                entry.peerAddress === host && !used.has(entry.id)
              ))
              if (row !== undefined) {
                byDevice[device.id] = row
                used.add(row.id)
              }
            }
            const leftoverRows = deviceRows.filter((row) => !used.has(row.id))
            const leftoverDevices = devices.filter((device) => (
              device.paired === true && byDevice[device.id] === undefined
            ))
            if (leftoverRows.length === 1 && leftoverDevices.length === 1) {
              byDevice[leftoverDevices[0].id] = leftoverRows[0]
              used.add(leftoverRows[0].id)
            }
            return {
              byDevice,
              unmatchedRows: deviceRows.filter((row) => !used.has(row.id)),
            }
          }

          /** Read-only label for "对方允许我控制". */
          function peerAccessLabel(access) {
            if (access === 'yes') return '对方允许我控制 ✓'
            if (access === 'no') return '对方允许我控制 ✗'
            if (access === 'revoked') return '对方已解除'
            return '对方允许我控制 未知'
          }

          function peerAccessStyle(access) {
            if (access === 'yes') return S.peerOk
            if (access === 'no' || access === 'revoked') return S.peerBad
            return S.peerUnknown
          }

          function DeviceCard({
            device,
            controlRow,
            peer,
            busy,
            code,
            pairing,
            pairError,
            onCode,
            onPair,
            onOpen,
            onToggleAllow,
            onRevoke,
          }) {
            const paired = device.paired === true
            const allow = controlRow?.allowInbound === true
            const access = peer?.state ?? 'unknown'
            const revoked = access === 'revoked'
            // Symmetric with the phone panel's 「查看界面」: pairing alone is not
            // enough — the local grant must be on, and a peer that explicitly said
            // "no" or revoked cannot be driven.
            const canOpen = paired && allow && !revoked && access !== 'no'
            const openHint = !paired
              ? '先配对'
              : controlRow === undefined
                ? '手机还没有输入本机配对码；在手机「设备」里配对这台桌面后才能授权'
                : !allow
                  ? '本机还没有打开「允许它控制我」，会话按钮已禁用'
                  : revoked
                    ? '对方已解除配对'
                    : access === 'no'
                      ? '对方没有允许本机控制它'
                      : `查看 ${device.name || device.id} 的会话`
            const open = () => {
              if (canOpen) onOpen(device)
            }
            const status = !paired
              ? { text: '未配对', style: S.badgeMuted }
              : allow
                ? { text: '已配对 · 已授权', style: S.badgeOk }
                : { text: '已配对 · 未授权', style: S.badgeMuted }
            return h('article', {
              style: {
                ...S.card,
                ...(canOpen ? { cursor: 'pointer' } : {}),
              },
              ...(canOpen
                ? {
                  role: 'button',
                  tabIndex: 0,
                  'aria-label': `查看 ${device.name} 的会话`,
                  onClick: open,
                  onKeyDown: (event) => {
                    if (event.key === 'Enter' || event.key === ' ') {
                      event.preventDefault()
                      open()
                    }
                  },
                }
                : {}),
            },
              h('div', { style: S.cardHead },
                h('span', {
                  style: {
                    width: '8px',
                    height: '8px',
                    borderRadius: '50%',
                    flex: 'none',
                    background: device.online
                      ? 'var(--dsw-alias-state-success-primary)'
                      : 'var(--dsw-alias-label-dimmed)',
                  },
                  'aria-hidden': 'true',
                }),
                h('strong', { style: S.deviceName }, device.name || device.id),
                // Several ids at one address (two live processes) or one id at several
                // addresses (a copied identity.json): both rows stay, labelled.
                device.addressConflict === true
                  ? h('span', { style: S.badgeDanger, 'data-conflict': 'address', title: '同一个地址上有两个设备身份在应答' }, '地址冲突')
                  : device.identityConflict === true
                    ? h('span', { style: S.badgeDanger, 'data-conflict': 'identity', title: '同一个设备 id 出现在两个地址上' }, '身份冲突')
                    : null,
                h('span', { style: status.style, 'data-control-status': status.text }, status.text),
                h('span', { style: S.onlineText }, device.online ? '在线' : '离线'),
              ),
              h('div', { style: S.meta },
                h('span', null, device.id),
                device.version ? h('span', null, `v${device.version}`) : null,
                h('span', null, device.baseUrl || '—'),
                h('span', null, device.paired
                  ? (device.sessions === null ? '会话数未知' : `${String(device.sessions)} 个会话`)
                  : '配对后可读取会话'),
              ),
              device.online && device.paired && device.reportedPaired === false
                ? h('div', { style: S.hint }, '设备侧显示未配对：令牌可能已失效，可重新配对')
                : null,
              !device.paired
                ? h('div', { style: S.pairRow, onClick: (event) => event.stopPropagation() },
                  h('input', {
                    style: S.input,
                    inputMode: 'numeric',
                    autoComplete: 'one-time-code',
                    maxLength: 6,
                    placeholder: '6 位配对码',
                    'aria-label': `输入 ${device.name} 的 6 位配对码`,
                    value: code,
                    onChange: (event) => onCode(device.id, event.target.value),
                    onKeyDown: (event) => {
                      if (event.key === 'Enter') {
                        event.preventDefault()
                        onPair(device)
                      }
                    },
                  }),
                  h('button', {
                    type: 'button',
                    style: buttonStyle('primary', pairing),
                    disabled: pairing,
                    onClick: () => onPair(device),
                  }, pairing ? '配对中…' : '配对'),
                )
                : h('div', {
                  style: S.controlRow,
                  onClick: (event) => event.stopPropagation(),
                },
                h('label', {
                  style: {
                    ...S.switchLabel,
                    ...(controlRow === undefined ? S.disabled : {}),
                  },
                  title: controlRow === undefined
                    ? '手机还没有输入本机配对码（在手机「设备」面板里配对这台桌面），本行暂时没有可授权的记录'
                    : '允许这台设备读取并驱动本机（独立于配对，立即生效）',
                },
                h('input', {
                  type: 'checkbox',
                  checked: allow,
                  disabled: busy || controlRow === undefined,
                  'data-allow-toggle': controlRow?.id ?? device.id,
                  'aria-label': `允许 ${device.name || device.id} 控制本机`,
                  onChange: (event) => onToggleAllow(device, controlRow, event.target.checked),
                }),
                h('span', null, '允许它控制我'),
                ),
                h('span', {
                  style: peerAccessStyle(access),
                  title: access === 'yes'
                    ? '对方允许本机控制它'
                    : access === 'no'
                      ? '对方没有允许本机控制它'
                      : access === 'revoked'
                        ? '对方已解除配对（令牌失效）'
                        : '对方还没有上报（旧版手机端没有 /peers/api/self，或当前离线）',
                  'data-peer-access': access,
                }, peerAccessLabel(access)),
                h('span', { style: { flex: '1' } }),
                h('button', {
                  type: 'button',
                  style: buttonStyle('ghost', !canOpen),
                  disabled: !canOpen,
                  title: openHint,
                  onClick: () => onOpen(device),
                }, '查看会话'),
                h('button', {
                  type: 'button',
                  style: buttonStyle('ghost', busy || controlRow === undefined),
                  disabled: busy || controlRow === undefined,
                  title: controlRow === undefined ? '没有可解除的网关配对记录' : '解除它与本机的控制配对',
                  onClick: () => onRevoke(device, controlRow),
                }, '解除'),
                ),
              device.paired && controlRow === undefined
                ? h('div', { style: S.hint },
                  '这台手机还没有配对这台桌面：在手机「设备」面板输入上面的本机配对码配对后，本行才能授权/解除。')
                : null,
              pairError ? h('div', { style: S.hint, role: 'alert' }, pairError) : null,
            )
          }

          /** One collapsed tool call; expanding shows the trimmed input/output. */
          function ToolRow({ item }) {
            const [open, setOpen] = useState(false)
            const tone = item.status === 'done'
              ? 'var(--dsw-alias-state-success-primary)'
              : item.status === 'error'
                ? 'var(--dsw-alias-state-error-primary)'
                : 'var(--dsw-alias-brand-primary)'
            const label = item.status === 'done' ? '完成' : item.status === 'error' ? '失败' : '运行中'
            return h('div', {
              style: S.toolCard,
              'data-device-message': 'tool',
              'data-message-role': 'tool',
              'data-tool-status': item.status,
            },
            h('button', {
              type: 'button',
              style: S.toolHead,
              'aria-expanded': open,
              onClick: () => setOpen((value) => !value),
            },
            h('span', {
              style: { width: '6px', height: '6px', borderRadius: '50%', background: tone, flex: 'none' },
              'aria-hidden': 'true',
            }),
            h('span', { style: S.toolName }, item.name || 'tool'),
            h('span', { style: S.toolTitle }, item.title || ''),
            h('span', { style: { ...S.toolStatus, color: tone } }, label),
            h('span', { style: S.toolChevron }, formatTime(item.ts)),
            h('span', { style: S.toolChevron, 'aria-hidden': 'true' }, open ? '▾' : '▸'),
            ),
            open
              ? h('div', { style: S.toolBody },
                item.input
                  ? h('div', null,
                    h('div', { style: S.toolSectionLabel }, '输入'),
                    h('pre', { style: S.toolPre }, item.input),
                  )
                  : null,
                h('div', null,
                  h('div', { style: S.toolSectionLabel }, '输出'),
                  h('pre', { style: S.toolPre }, item.output || '（无输出）'),
                ),
              )
              : null,
            )
          }

          /** One transcript item: user/assistant bubble, system notice, or tool row. */
          function MessageRow({ item }) {
            if (item.role === 'system') {
              return h('div', {
                style: S.systemRow,
                'data-device-message': 'system',
                'data-message-role': 'system',
              }, h('div', { style: S.systemText }, item.text))
            }
            if (item.role === 'tool') return h(ToolRow, { item })
            const isUser = item.role === 'user'
            return h('div', {
              style: { ...S.messageRow, ...(isUser ? S.userMessageRow : S.assistantMessageRow) },
              'data-device-message': item.role,
              'data-message-role': item.role,
            },
            h('div', { style: { ...S.bubble, ...(isUser ? S.userBubble : S.assistantBubble) } },
              item.text || (isUser ? '（空消息）' : ''),
              isUser && Number(item.attachments) > 0
                ? h('div', { style: S.attachmentNote }, `附件 ×${String(item.attachments)}（本轮只读，不渲染图片）`)
                : null,
            ),
            h('div', { style: S.messageTime }, formatTime(item.ts)),
            )
          }

          /** Read-only conversation for one session, inside the same main panel. */
          function ConversationView({
            device,
            session,
            state,
            stream,
            onBack,
            onRetry,
            onLoadEarlier,
            onFrameBatch,
            onStreamStatus,
          }) {
            const scrollRef = useRef(null)
            const previousHeightRef = useRef(0)
            const previousTopRef = useRef(0)
            const previousClientRef = useRef(0)
            const initializedRef = useRef(false)
            const lastSeqRef = useRef(Number(state.data?.lastSeq) || 0)
            const [draft, setDraft] = useState('')
            const [sending, setSending] = useState(false)
            const [sendError, setSendError] = useState('')
            const [sendNotice, setSendNotice] = useState('')
            const data = state.data
            const count = data?.messages?.length ?? 0

            useEffect(() => {
              const next = Number(state.data?.lastSeq) || 0
              if (next > lastSeqRef.current) lastSeqRef.current = next
            }, [state.data?.lastSeq])

            useEffect(() => {
              const element = scrollRef.current
              if (element === null || state.status !== 'ready') return
              if (!initializedRef.current) {
                initializedRef.current = true
                element.scrollTop = element.scrollHeight
                previousHeightRef.current = element.scrollHeight
                previousTopRef.current = element.scrollTop
                previousClientRef.current = element.clientHeight
                return
              }
              const wasNearBottom =
                previousHeightRef.current - previousTopRef.current - previousClientRef.current < 80
              if (wasNearBottom) element.scrollTop = element.scrollHeight
              else if (element.scrollHeight > previousHeightRef.current) {
                // Prepending an earlier page keeps the reader on the same message.
                element.scrollTop += element.scrollHeight - previousHeightRef.current
              }
              previousHeightRef.current = element.scrollHeight
              previousTopRef.current = element.scrollTop
              previousClientRef.current = element.clientHeight
            }, [state.status, count])

            useEffect(() => {
              if (state.status !== 'ready') return undefined
              const boot = bootInfo()
              if (boot === null) {
                onStreamStatus({ status: 'error', message: BOOT_MISSING, code: 'no-boot' })
                return undefined
              }
              let stopped = false
              let controller = null
              let retryTimer = null
              let flushTimer = null
              let pending = []
              let attempt = 0

              const flush = () => {
                flushTimer = null
                if (pending.length === 0) return
                const batch = pending
                pending = []
                onFrameBatch(batch)
              }
              const queue = (frame) => {
                pending.push(frame)
                if (flushTimer === null) flushTimer = setTimeout(flush, 60)
              }
              const clearTimers = () => {
                if (retryTimer !== null) {
                  clearTimeout(retryTimer)
                  retryTimer = null
                }
                if (flushTimer !== null) {
                  clearTimeout(flushTimer)
                  flushTimer = null
                }
              }
              const schedule = (message, code) => {
                if (stopped) return
                flush()
                attempt += 1
                const delay = Math.min(8000, 1000 * 2 ** (attempt - 1))
                onStreamStatus({
                  status: 'reconnecting',
                  message: message || '连接已断开，正在重连…',
                  code: code || 'upstream-closed',
                  attempt,
                  retryInMs: delay,
                })
                if (retryTimer !== null) clearTimeout(retryTimer)
                retryTimer = setTimeout(() => {
                  retryTimer = null
                  void open()
                }, delay)
              }
              const open = async () => {
                if (stopped) return
                controller = new AbortController()
                if (attempt === 0) {
                  onStreamStatus({ status: 'connecting', message: '', code: '', attempt: 0, retryInMs: 0 })
                }
                let response
                try {
                  response = await fetch(
                    `${boot.baseUrl}/mesh/api/events?id=${encodeURIComponent(device.id)}` +
                    `&sessionId=${encodeURIComponent(session.id)}` +
                    `&lastSeq=${String(lastSeqRef.current)}`,
                    {
                      headers: {
                        authorization: `Bearer ${boot.token}`,
                        accept: 'text/event-stream',
                      },
                      signal: controller.signal,
                    },
                  )
                } catch (failure) {
                  if (stopped || failure?.name === 'AbortError') return
                  schedule('无法连接设备事件流，正在重连…', 'device-unreachable')
                  return
                }
                if (!response.ok) {
                  let payload = null
                  try {
                    payload = await response.json()
                  } catch {
                    payload = null
                  }
                  const code = typeof payload?.error?.code === 'string' ? payload.error.code : `http-${response.status}`
                  const message = typeof payload?.error?.message === 'string' ? payload.error.message : '事件流连接失败'
                  if (FATAL_STREAM_CODES.has(code)) {
                    onStreamStatus({ status: 'error', message: streamErrorMessage(code, message), code })
                    return
                  }
                  schedule(message, code)
                  return
                }
                attempt = 0
                onStreamStatus({ status: 'live', message: '', code: '', attempt: 0, retryInMs: 0 })
                try {
                  for await (const event of readSseEvents(response.body)) {
                    if (stopped) return
                    if (event.type === 'frame') {
                      let frame
                      try {
                        frame = JSON.parse(event.data)
                      } catch {
                        continue
                      }
                      const seq = Number(frame?.seq)
                      if (!Number.isFinite(seq) || seq <= lastSeqRef.current) continue
                      lastSeqRef.current = seq
                      queue(frame)
                    } else if (event.type === 'error') {
                      let payload = null
                      try {
                        payload = JSON.parse(event.data)
                      } catch {
                        payload = null
                      }
                      const code = typeof payload?.code === 'string' ? payload.code : 'upstream-closed'
                      const message = typeof payload?.message === 'string' ? payload.message : '设备事件流已断开'
                      if (FATAL_STREAM_CODES.has(code)) {
                        flush()
                        onStreamStatus({ status: 'error', message: streamErrorMessage(code, message), code })
                        return
                      }
                      schedule(message, code)
                      return
                    }
                  }
                  if (!stopped) schedule('连接已断开，正在重连…', 'upstream-closed')
                } catch (failure) {
                  if (stopped || failure?.name === 'AbortError') return
                  schedule('事件流读取失败，正在重连…', 'upstream-closed')
                }
              }
              void open()
              return () => {
                stopped = true
                clearTimers()
                controller?.abort()
              }
            }, [state.status, device.id, session.id, onFrameBatch, onStreamStatus])

            const send = async () => {
              const text = draft.trim()
              if (!text || sending) return
              setSending(true)
              setSendError('')
              setSendNotice('')
              try {
                const result = await request('/mesh/api/prompt', {
                  method: 'POST',
                  body: { id: device.id, sessionId: session.id, text },
                })
                setDraft('')
                setSendNotice(result.queued ? '已加入队列，等待设备执行…' : '已发送，等待设备回显…')
                setTimeout(() => setSendNotice(''), 5000)
              } catch (failure) {
                setSendError(promptErrorMessage(failure))
              } finally {
                setSending(false)
              }
            }

            const title = data?.title || session.title || session.id
            const streamBanner = stream.status === 'connecting'
              ? '正在连接实时事件流…'
              : stream.status === 'reconnecting'
                ? `重连中…${stream.attempt > 1 ? `（第 ${String(stream.attempt)} 次）` : ''}` +
                  `${stream.retryInMs ? ` · ${String(Math.max(1, Math.ceil(stream.retryInMs / 1000)))}s 后重试` : ''}`
                : ''
            return h('main', {
              style: S.conversationPage,
              'data-devices-panel': 'true',
              'data-device-conversation': session.id,
              'aria-label': `${title} 的历史消息`,
            },
            h('div', { style: S.conversationHeader },
              h('button', {
                type: 'button',
                style: S.ghostButton,
                onClick: onBack,
                'aria-label': '返回会话列表',
              }, '← 会话'),
              h('div', { style: S.conversationTitleWrap },
                h('h2', { style: S.conversationTitle, title }, title),
                h('div', { style: S.conversationMeta },
                  h('span', null, device.name || device.id),
                  state.status === 'ready'
                    ? h('span', null, `共 ${String(data.total)} 条 · 已显示 ${String(count)} 条`)
                    : null,
                  state.status === 'ready' && data.running ? h('span', { style: S.runningBadge }, '运行中') : null,
                  state.status === 'ready' ? h('span', null, `${String(data.frames)} 帧`) : null,
                  state.status === 'ready' && stream.status === 'live'
                    ? h('span', { style: { color: 'var(--dsw-alias-state-success-primary)' } }, '● 实时')
                    : null,
                ),
              ),
              h('button', {
                type: 'button',
                style: buttonStyle('ghost', false),
                onClick: onRetry,
                title: '重新读取历史',
              }, '刷新'),
            ),
            streamBanner
              ? h('div', { style: S.streamBanner, role: 'status', 'data-stream-status': stream.status }, streamBanner)
              : null,
            stream.status === 'error'
              ? h('div', { style: S.streamError, role: 'alert' }, stream.message)
              : null,
            h('div', { style: S.conversationScroll, ref: scrollRef, role: 'log', 'data-device-scroll': 'true' },
              state.status === 'loading'
                ? h('div', { style: { ...S.empty, borderStyle: 'solid' } }, '正在读取会话历史…')
                : null,
              state.status === 'error'
                ? h('div', { style: S.banner, role: 'alert' },
                  h('span', null, state.error || '读取历史失败'),
                  h('button', { type: 'button', style: { ...S.ghostButton, marginLeft: 'auto' }, onClick: onRetry }, '重试'),
                )
                : null,
              state.status === 'ready' && data.hasMore
                ? h('button', {
                  type: 'button',
                  style: { ...S.ghostButton, alignSelf: 'center' },
                  disabled: state.loadingEarlier,
                  onClick: onLoadEarlier,
                }, state.loadingEarlier ? '加载更早…' : `加载更早（还有 ${String(data.nextBefore)} 条）`)
                : null,
              state.status === 'ready' && data.messages.length === 0
                ? h('div', { style: { ...S.empty, borderStyle: 'solid' } }, '这个会话还没有可显示的消息。')
                : null,
              state.status === 'ready'
                ? data.messages.map((item) => h(MessageRow, { key: item.id, item }))
                : null,
            ),
            h('div', { style: S.composer },
              sendError ? h('div', { style: S.composerError, role: 'alert', 'data-send-error': 'true' }, sendError) : null,
              h('div', { style: S.composerRow },
                h('textarea', {
                  style: S.composerInput,
                  rows: 2,
                  value: draft,
                  placeholder: '回复这个会话…（Enter 发送，Shift+Enter 换行）',
                  'aria-label': '输入消息',
                  'data-device-composer': 'true',
                  onChange: (event) => setDraft(event.target.value),
                  onKeyDown: (event) => {
                    if (event.key === 'Enter' && !event.shiftKey) {
                      event.preventDefault()
                      void send()
                    }
                  },
                }),
                h('button', {
                  type: 'button',
                  style: buttonStyle('primary', sending || draft.trim().length === 0),
                  disabled: sending || draft.trim().length === 0,
                  'data-device-send': 'true',
                  onClick: () => { void send() },
                }, sending ? '发送中…' : '发送'),
              ),
              h('div', { style: S.composerNote },
                sendNotice
                  || (stream.status === 'live'
                    ? '实时连接中 · 消息与工具状态来自手机 session.events'
                    : '发送走 session.prompt；流式走 /mesh/api/events'),
              ),
            ),
            )
          }

          function SessionsView({ device, state, onBack, onRetry, onOpenSession }) {
            return h('section', { 'aria-label': `${device.name} 的会话列表` },
              h('div', { style: { ...S.header, alignItems: 'center', marginBottom: '14px' } },
                h('div', { style: { display: 'flex', alignItems: 'center', gap: '10px', minWidth: '0' } },
                  h('button', {
                    type: 'button',
                    style: S.ghostButton,
                    onClick: onBack,
                    'aria-label': '返回设备列表',
                  }, '← 返回'),
                  h('h2', {
                    style: { margin: '0', fontSize: '16px', fontWeight: '600' },
                  }, `${device.name} 的会话`),
                ),
                state.status === 'ready'
                  ? h('span', { style: S.onlineText }, `${String(state.rows.length)} 个`)
                  : null,
              ),
              state.status === 'loading'
                ? h('div', { style: { ...S.empty, borderStyle: 'solid' } }, '正在读取会话列表…')
                : null,
              state.status === 'error'
                ? h('div', { style: S.banner, role: 'alert' },
                  h('span', null, state.error || '读取失败'),
                  h('button', { type: 'button', style: { ...S.ghostButton, marginLeft: 'auto' }, onClick: onRetry }, '重试'),
                )
                : null,
              state.status === 'ready' && state.rows.length === 0
                ? h('div', { style: { ...S.empty, borderStyle: 'solid' } }, '这台设备还没有会话。')
                : null,
              state.status === 'ready' && state.rows.length > 0
                ? h('div', { style: S.list },
                  state.rows.map((row) => h('button', {
                    key: row.id,
                    type: 'button',
                    style: {
                      ...S.sessionRow,
                      width: '100%',
                      appearance: 'none',
                      fontFamily: 'inherit',
                      textAlign: 'left',
                      cursor: 'pointer',
                    },
                    title: '打开会话',
                    'data-session-id': row.id,
                    onClick: () => onOpenSession(row),
                  },
                  h('span', { style: row.running ? S.runningDot : S.idleDot, 'aria-hidden': 'true' }),
                  h('div', { style: { minWidth: '0', flex: '1' } },
                    h('div', { style: S.sessionTitle }, row.title),
                    h('div', { style: S.sessionMeta },
                      h('span', null, row.id),
                      row.running ? h('span', null, '运行中') : null,
                      formatTime(row.updatedAt) ? h('span', null, formatTime(row.updatedAt)) : null,
                    ),
                  ),
                  h('span', {
                    style: { color: 'var(--dsw-alias-label-tertiary)', fontSize: '16px', flex: 'none' },
                    'aria-hidden': 'true',
                  }, '›'),
                  ),
                  ),
                )
                : null,
            )
          }

          function DevicesPanel({ openPanel }) {
            const [boot] = useState(() => bootInfo() !== null)
            const [devices, setDevices] = useState([])
            const [loading, setLoading] = useState(true)
            const [scanning, setScanning] = useState(false)
            const [scannedAt, setScannedAt] = useState(null)
            const [error, setError] = useState(null)
            const [notice, setNotice] = useState(null)
            const [codes, setCodes] = useState({})
            const [pairingId, setPairingId] = useState(null)
            const [pairErrors, setPairErrors] = useState({})
            // Gateway pairing state: the same rows `/pair` and the gateway enforce on.
            const [pairState, setPairState] = useState({ status: 'loading', data: null, error: '' })
            const [peerAccess, setPeerAccess] = useState({})
            const [busyControlId, setBusyControlId] = useState('')
            const [rotatingCode, setRotatingCode] = useState(false)
            const [codeNotice, setCodeNotice] = useState('')
            const [clock, setClock] = useState(() => Date.now())
            const expiredReloaded = useRef(false)
            const [selected, setSelected] = useState(null)
            const [sessionState, setSessionState] = useState({ status: 'idle', rows: [], error: null })
            const [conversation, setConversation] = useState(null)
            const [stream, setStream] = useState({
              status: 'idle',
              message: '',
              code: '',
              attempt: 0,
              retryInMs: 0,
            })
            const liveRef = useRef(null)
            const autoScanned = useRef(false)
            const selectedRef = useRef(null)
            selectedRef.current = selected

            const applyDevices = useCallback((rows, stamp) => {
              setDevices(Array.isArray(rows) ? rows : [])
              setScannedAt(typeof stamp === 'number' ? stamp : null)
            }, [])

            const loadSessions = useCallback(async (device) => {
              setSelected(device)
              setSessionState({ status: 'loading', rows: [], error: null })
              try {
                const data = await request(`/mesh/api/sessions?id=${encodeURIComponent(device.id)}`)
                setSessionState({ status: 'ready', rows: data.sessions ?? [], error: null })
              } catch (failure) {
                setSessionState({ status: 'error', rows: [], error: failure?.message ?? String(failure) })
              }
            }, [])

            const openConversation = useCallback(async (device, session) => {
              liveRef.current = null
              setStream({ status: 'idle', message: '', code: '', attempt: 0, retryInMs: 0 })
              setConversation({
                device,
                session,
                status: 'loading',
                error: null,
                data: null,
                loadingEarlier: false,
              })
              try {
                const data = await request(
                  `/mesh/api/history?id=${encodeURIComponent(device.id)}` +
                  `&sessionId=${encodeURIComponent(session.id)}`,
                )
                liveRef.current = createStreamState(data.messages, {
                  running: data.running,
                  title: data.title,
                  lastSeq: data.lastSeq,
                })
                setConversation({
                  device,
                  session,
                  status: 'ready',
                  error: null,
                  data,
                  loadingEarlier: false,
                })
              } catch (failure) {
                setConversation({
                  device,
                  session,
                  status: 'error',
                  error: failure?.message ?? String(failure),
                  data: null,
                  loadingEarlier: false,
                })
              }
            }, [])

            const onFrameBatch = useCallback((frames) => {
              const live = liveRef.current
              if (live === null) return
              let changed = false
              for (const frame of frames) changed = live.apply(frame) || changed
              if (!changed) return
              const snapshot = live.snapshot()
              setConversation((previous) => {
                if (previous === null || previous.data === null) return previous
                return {
                  ...previous,
                  data: {
                    ...previous.data,
                    messages: snapshot.messages,
                    running: snapshot.running,
                    title: snapshot.title || previous.data.title,
                    lastSeq: snapshot.lastSeq,
                    total: Math.max(previous.data.total, snapshot.messages.length),
                  },
                }
              })
            }, [])

            const onStreamStatus = useCallback((next) => {
              setStream(next)
            }, [])

            const loadEarlier = useCallback(async () => {
              if (conversation === null || conversation.status !== 'ready' || conversation.loadingEarlier) return
              const data = conversation.data
              if (data === null || data.hasMore !== true || data.nextBefore === null) return
              setConversation((previous) => (
                previous === null ? previous : { ...previous, loadingEarlier: true, error: null }
              ))
              try {
                const page = await request(
                  `/mesh/api/history?id=${encodeURIComponent(conversation.device.id)}` +
                  `&sessionId=${encodeURIComponent(conversation.session.id)}` +
                  `&before=${String(data.nextBefore)}`,
                )
                const pageMessages = page.messages ?? []
                const live = liveRef.current
                const currentMessages = live !== null
                  ? live.snapshot().messages
                  : (conversation.data?.messages ?? [])
                const merged = [...pageMessages, ...currentMessages]
                if (live !== null) live.rebuild(merged)
                setConversation((previous) => {
                  if (previous === null || previous.data === null) return previous
                  return {
                    ...previous,
                    loadingEarlier: false,
                    data: {
                      ...previous.data,
                      messages: merged,
                      hasMore: page.hasMore === true,
                      nextBefore: page.nextBefore ?? null,
                      total: typeof page.total === 'number' ? page.total : previous.data.total,
                    },
                  }
                })
              } catch (failure) {
                setConversation((previous) => (
                  previous === null
                    ? previous
                    : { ...previous, loadingEarlier: false, error: failure?.message ?? String(failure) }
                ))
              }
            }, [conversation])

            const retryConversation = useCallback(() => {
              if (conversation === null) return
              void openConversation(conversation.device, conversation.session)
            }, [conversation, openConversation])

            const reload = useCallback(async () => {
              try {
                const data = await request('/mesh/api/devices')
                applyDevices(data.devices, data.scannedAt)
                setError(null)
                return data.devices ?? []
              } catch (failure) {
                setError(failure?.message ?? String(failure))
                return []
              } finally {
                setLoading(false)
              }
            }, [applyDevices])

            const runScan = useCallback(async () => {
              setScanning(true)
              setNotice(null)
              try {
                const data = await request('/mesh/api/scan', { method: 'POST' })
                applyDevices(data.devices, data.scannedAt)
                setError(null)
                const found = Array.isArray(data.devices) ? data.devices.length : 0
                setNotice(`扫描完成：发现 ${String(found)} 台设备${data.cached ? '（30 秒内缓存）' : ''}`)
              } catch (failure) {
                setError(failure?.message ?? String(failure))
              } finally {
                setScanning(false)
              }
            }, [applyDevices])

            const loadPairing = useCallback(async () => {
              try {
                const data = await request('/mesh/api/pairing')
                const next = data.pairing ?? null
                setPairState({ status: 'ready', data: next, error: '' })
                return next
              } catch (failure) {
                setPairState((previous) => ({
                  // Keep the last known code visible; only the meta line reports the
                  // failure. A panel without the code degrades, it does not go blank.
                  status: 'error',
                  data: previous.data,
                  error: failure?.message ?? String(failure),
                }))
                return null
              }
            }, [])

            const loadPeerAccess = useCallback(async (rows) => {
              const paired = rows.filter((device) => device?.paired === true)
              if (paired.length === 0) {
                setPeerAccess({})
                return
              }
              const entries = await Promise.all(paired.map(async (device) => {
                try {
                  const data = await request(`/mesh/api/peer?id=${encodeURIComponent(device.id)}`)
                  return [device.id, {
                    state: typeof data.state === 'string' ? data.state : 'unknown',
                    peerId: typeof data.peerId === 'string' ? data.peerId : '',
                  }]
                } catch {
                  return [device.id, { state: 'unknown', peerId: '' }]
                }
              }))
              setPeerAccess(Object.fromEntries(entries))
            }, [])

            const setAllowInbound = useCallback(async (device, row, next) => {
              if (row === undefined || busyControlId !== '') return
              setBusyControlId(row.id)
              setNotice(null)
              // Optimistic: the round trip is loopback; a failed write is reverted.
              setPairState((previous) => previous.data === null
                ? previous
                : {
                  ...previous,
                  data: {
                    ...previous.data,
                    deviceRows: previous.data.deviceRows.map((entry) => (
                      entry.id === row.id ? { ...entry, allowInbound: next } : entry
                    )),
                  },
                })
              try {
                const data = await request('/mesh/api/pair/allow', {
                  method: 'POST',
                  body: { id: row.id, allow: next },
                })
                if (data.pairing !== undefined && data.pairing !== null) {
                  setPairState({ status: 'ready', data: data.pairing, error: '' })
                }
                setNotice(next
                  ? `已允许 ${device.name || device.id} 控制本机（下一次请求即生效）`
                  : `已不再允许 ${device.name || device.id} 控制本机（下一次请求即 403）`)
              } catch (failure) {
                setPairState((previous) => previous.data === null
                  ? previous
                  : {
                    ...previous,
                    data: {
                      ...previous.data,
                      deviceRows: previous.data.deviceRows.map((entry) => (
                        entry.id === row.id ? { ...entry, allowInbound: !next } : entry
                      )),
                    },
                  })
                setError(failure?.message ?? String(failure))
              } finally {
                setBusyControlId('')
              }
            }, [busyControlId])

            const revokeControl = useCallback(async (device, row) => {
              if (row === undefined || busyControlId !== '') return
              const name = device.name || device.id
              const question = `解除「${name}」对本机的控制配对？它会立刻失去访问令牌，需要重新输入本机配对码。`
              if (typeof window.confirm === 'function' && !window.confirm(question)) return
              setBusyControlId(row.id)
              setNotice(null)
              try {
                const data = await request('/mesh/api/pair/revoke', {
                  method: 'POST',
                  body: { id: row.id },
                })
                if (data.pairing !== undefined && data.pairing !== null) {
                  setPairState({ status: 'ready', data: data.pairing, error: '' })
                }
                setNotice(`已解除「${name}」的控制配对`)
                await reload()
              } catch (failure) {
                setError(failure?.message ?? String(failure))
              } finally {
                setBusyControlId('')
              }
            }, [busyControlId, reload])

            const localCode = typeof pairState.data?.code === 'string' ? pairState.data.code : ''
            const codeDisplay = localCode.length === 0
              ? (pairState.status === 'error' ? '读取失败' : '读取中…')
              : `${localCode.slice(0, 3)} ${localCode.slice(3)}`

            const copyCode = useCallback(async () => {
              if (localCode.length === 0) return
              try {
                await navigator.clipboard.writeText(localCode)
                setCodeNotice('已复制')
              } catch {
                // Electron clipboard permissions can be missing; fall back to a
                // temporary selection so a manual copy still works.
                try {
                  const area = document.createElement('textarea')
                  area.value = localCode
                  document.body.appendChild(area)
                  area.select()
                  document.execCommand('copy')
                  area.remove()
                  setCodeNotice('已复制')
                } catch {
                  setCodeNotice('复制失败，请手动选择')
                }
              }
            }, [localCode])

            const rotateCode = useCallback(async () => {
              if (rotatingCode) return
              setRotatingCode(true)
              setCodeNotice('')
              try {
                const data = await request('/mesh/api/pair/regenerate', { method: 'POST' })
                setPairState({ status: 'ready', data: data.pairing ?? null, error: '' })
                setCodeNotice('已换新码')
              } catch (failure) {
                setCodeNotice(failure?.message ?? String(failure))
              } finally {
                setRotatingCode(false)
              }
            }, [rotatingCode])

            const pairDevice = useCallback(async (device) => {
              const code = String(codes[device.id] ?? '').trim()
              if (!/^\d{6}$/.test(code)) {
                setPairErrors((previous) => ({ ...previous, [device.id]: '请输入 6 位数字配对码' }))
                return
              }
              setPairingId(device.id)
              setPairErrors((previous) => ({ ...previous, [device.id]: '' }))
              try {
                const data = await request('/mesh/api/pair', {
                  method: 'POST',
                  body: { id: device.id, code },
                })
                setCodes((previous) => ({ ...previous, [device.id]: '' }))
                setNotice(`已配对：${data.device?.name ?? device.name}`)
                await reload()
                if (selectedRef.current !== null && selectedRef.current.id === device.id) {
                  await loadSessions({ ...device, paired: true })
                }
              } catch (failure) {
                setPairErrors((previous) => ({
                  ...previous,
                  [device.id]: failure?.message ?? String(failure),
                }))
              } finally {
                setPairingId(null)
              }
            }, [codes, loadSessions, reload])

            useEffect(() => {
              if (!boot) {
                setError(BOOT_MISSING)
                setLoading(false)
                return undefined
              }
              let alive = true
              void loadPairing()
              void (async () => {
                const rows = await reload()
                if (!alive) return
                if (rows.length === 0 && !autoScanned.current) {
                  autoScanned.current = true
                  await runScan()
                }
              })()
              return () => {
                alive = false
              }
            }, [boot, loadPairing, reload, runScan])

            // The code expires on its own; a one-second clock keeps the countdown
            // honest without re-fetching the state, and rotates at zero.
            useEffect(() => {
              const timer = setInterval(() => setClock(Date.now()), 1000)
              return () => clearInterval(timer)
            }, [])

            // The phone may claim the code while this panel is open; a slow poll
            // keeps the displayed code (and the paired count) from going stale.
            useEffect(() => {
              if (!boot) return undefined
              const timer = setInterval(() => { void loadPairing() }, 30000)
              return () => clearInterval(timer)
            }, [boot, loadPairing])

            useEffect(() => {
              void loadPeerAccess(devices)
            }, [devices, loadPeerAccess])

            const controlMatch = matchControlRows(
              devices,
              pairState.data?.deviceRows ?? [],
              peerAccess,
            )
            const expiresAt = Number(pairState.data?.expiresAt) || 0
            const remainingMs = expiresAt > 0 ? expiresAt - clock : 0
            useEffect(() => {
              if (pairState.status !== 'ready' || expiresAt === 0) return
              if (remainingMs > 0) {
                expiredReloaded.current = false
                return
              }
              if (expiredReloaded.current) return
              expiredReloaded.current = true
              void loadPairing()
            }, [pairState.status, expiresAt, remainingMs, loadPairing])

            const codeMeta = pairState.status === 'loading'
              ? '正在读取网关配对状态…'
              : pairState.status === 'error'
                ? `读取失败：${pairState.error}`
                : localCode.length === 0
                  ? '网关没有提供配对码（配对功能未启用）'
                  : `剩余 ${formatRemaining(remainingMs)} 秒 · 一次性，配对成功后自动换新码 · 网关已配对 ${String(pairState.data?.devices ?? 0)} 台`

            const scannedLabel = scannedAt === null ? '尚未扫描' : `上次扫描 ${formatTime(scannedAt)}`

            if (conversation !== null) {
              return h(ConversationView, {
                key: `${conversation.device.id}:${conversation.session.id}`,
                device: conversation.device,
                session: conversation.session,
                state: conversation,
                stream,
                onBack: () => {
                  liveRef.current = null
                  setStream({ status: 'idle', message: '', code: '', attempt: 0, retryInMs: 0 })
                  setConversation(null)
                },
                onRetry: retryConversation,
                onLoadEarlier: () => { void loadEarlier() },
                onFrameBatch,
                onStreamStatus,
              })
            }

            return h('main', { style: S.page, 'data-devices-panel': 'true' },
              h('div', { style: S.header },
                h('div', null,
                  h('button', {
                    type: 'button',
                    style: S.titleButton,
                    onClick: () => {
                      try {
                        openPanel?.()
                      } catch (failure) {
                        console.warn(`${LOG} selectPanel failed`, failure)
                      }
                    },
                    title: '设备面板',
                  }, '设备'),
                  h('p', { style: S.subtitle }, '局域网内的「连接桌面 DSH」设备'),
                ),
                h('button', {
                  type: 'button',
                  style: buttonStyle('primary', scanning),
                  disabled: scanning,
                  onClick: () => { void runScan() },
                }, scanning ? '扫描中…' : '扫描'),
              ),
              h('div', { style: S.metaLine },
                h('span', null, scannedLabel),
                h('span', null, `· ${String(devices.length)} 台`),
                h('span', null, '· 10.144.0.0/24 : 17873'),
              ),
              // This device's own pairing code: the phone types it to pair *this*
              // desktop, which is what creates the gateway row the switch below edits.
              h('section', { style: S.codeCard, 'data-device-paircode': 'true' },
                h('div', { style: S.codeHead },
                  h('span', { style: S.codeLabel }, '本机设备 · 配对码'),
                  h('code', {
                    style: S.codeValue,
                    title: '在手机「设备」面板输入这个码；一次性，配对成功后自动换新码',
                    'data-pair-code': localCode.length > 0 ? 'set' : 'empty',
                  }, codeDisplay),
                  h('button', {
                    type: 'button',
                    style: buttonStyle('ghost', localCode.length === 0),
                    disabled: localCode.length === 0,
                    onClick: () => { void copyCode() },
                  }, '复制'),
                  h('button', {
                    type: 'button',
                    style: buttonStyle('ghost', rotatingCode || localCode.length === 0),
                    disabled: rotatingCode || localCode.length === 0,
                    onClick: () => { void rotateCode() },
                  }, rotatingCode ? '换新中…' : '换一个'),
                  codeNotice.length > 0
                    ? h('span', { style: S.codeNotice }, codeNotice)
                    : null,
                ),
                h('div', { style: S.codeMeta }, codeMeta),
              ),
              error !== null ? h(Banner, { tone: 'error' }, error) : null,
              notice !== null ? h(Banner, { tone: 'notice' }, notice) : null,
              selected !== null
                ? h(SessionsView, {
                  device: selected,
                  state: sessionState,
                  onBack: () => {
                    setSelected(null)
                    setSessionState({ status: 'idle', rows: [], error: null })
                  },
                  onRetry: () => { void loadSessions(selected) },
                  onOpenSession: (row) => { void openConversation(selected, row) },
                })
                : null,
              selected === null && loading
                ? h('div', { style: { ...S.empty, borderStyle: 'solid' } }, '正在读取设备…')
                : null,
              selected === null && !loading && devices.length === 0
                ? h('div', { style: S.empty },
                  h('strong', { style: { color: 'var(--dsw-alias-label-primary)', fontSize: '13px' } }, '未发现设备'),
                  h('span', null, '确认手机已打开「连接桌面 DSH」，并与这台电脑在同一网络，然后点右上角「扫描」。'),
                  !boot ? h('span', { style: S.hint }, BOOT_MISSING) : null,
                )
                : null,
              selected === null && devices.length > 0
                ? h('div', { style: S.list },
                  devices.map((device) => h(DeviceCard, {
                    key: device.id,
                    device,
                    controlRow: controlMatch.byDevice[device.id],
                    peer: peerAccess[device.id] ?? { state: 'unknown', peerId: '' },
                    busy: busyControlId !== '' && (
                      busyControlId === controlMatch.byDevice[device.id]?.id
                    ),
                    code: codes[device.id] ?? '',
                    pairing: pairingId === device.id,
                    pairError: pairErrors[device.id] || '',
                    onCode: (id, value) => {
                      const digits = String(value).replace(/\D/gu, '').slice(0, 6)
                      setCodes((previous) => ({ ...previous, [id]: digits }))
                    },
                    onPair: (target) => { void pairDevice(target) },
                    onOpen: (target) => { void loadSessions(target) },
                    onToggleAllow: (target, row, next) => { void setAllowInbound(target, row, next) },
                    onRevoke: (target, row) => { void revokeControl(target, row) },
                  })),
                )
                : null,
              selected === null && controlMatch.unmatchedRows.length > 0
                ? h('section', { 'aria-label': '仅网关配对的控制记录' },
                  h('h2', {
                    style: {
                      margin: '20px 0 8px',
                      fontSize: '13px',
                      fontWeight: '600',
                      color: 'var(--dsw-alias-label-secondary)',
                    },
                  }, `仅网关配对的控制记录（${String(controlMatch.unmatchedRows.length)}）`),
                  h('div', { style: S.list },
                    controlMatch.unmatchedRows.map((row) => h('div', {
                      key: `gateway-${row.id}`,
                      style: S.orphanRow,
                      'data-control-orphan': row.id,
                    },
                    h('strong', { style: S.deviceName }, row.name || row.id),
                    h('span', { style: { ...S.badgeMuted, ...(row.allowInbound ? S.badgeOk : {}) } },
                      row.allowInbound ? '已配对 · 已授权' : '已配对 · 未授权'),
                    h('span', {
                      style: { fontSize: '11px', color: 'var(--dsw-alias-label-tertiary)' },
                      title: row.peerAddress ? `配对来源 ${row.peerAddress}` : '配对来源未记录',
                    }, row.id),
                    h('span', { style: { flex: '1' } }),
                    h('label', {
                      style: { ...S.switchLabel, ...(busyControlId !== '' ? S.disabled : {}) },
                      title: '允许这台设备读取并驱动本机（独立于配对，立即生效）',
                    },
                    h('input', {
                      type: 'checkbox',
                      checked: row.allowInbound === true,
                      disabled: busyControlId !== '',
                      'data-allow-toggle': row.id,
                      'aria-label': `允许 ${row.name || row.id} 控制本机`,
                      onChange: (event) => {
                        void setAllowInbound(
                          { id: row.id, name: row.name },
                          row,
                          event.target.checked,
                        )
                      },
                    }),
                    h('span', null, '允许它控制我'),
                    ),
                    h('button', {
                      type: 'button',
                      style: buttonStyle('ghost', busyControlId !== ''),
                      disabled: busyControlId !== '',
                      onClick: () => { void revokeControl({ id: row.id, name: row.name }, row) },
                    }, '解除'),
                    )),
                  ),
                )
                : null,
              h('p', { style: S.footer },
                selected === null
                  ? '点击设备查看会话；进入会话可查看历史、发送消息并接收实时更新。'
                  : '点会话进入对话；发送与实时更新已开启。',
              ),
            )
          }

          /* ------------------------------------------------------------------ */
          /* plugin body                                                         */
          /* ------------------------------------------------------------------ */

          /**
           * Register the sidebar entry and its main panel.
           * @param ctx - client runtime with `slots` and `layout`
           */
          function apply(ctx) {
            try {
              ctx.slots.inject('sidebar.panellist', () => ctx.slots.register({
                name: 'sidebar.panellist',
                // A list slot identifies each contribution by id; the sidebar reads
                // it as both the row key and the main-panel id.
                id: PANEL_ID,
                order: 30,
                label: '设备',
                inject: () => ({}),
              }, DevicesIcon))

              ctx.slots.inject('main', () => ctx.slots.register({
                name: 'main',
                key: PANEL_ID,
                inject: () => ({
                  openPanel: () => ctx.layout.selectPanel(PANEL_ID),
                }),
              }, DevicesPanel))
            } catch (error) {
              // A plugin failure must never take the shell down with it.
              console.warn(`${LOG} apply failed`, error)
            }
          }

          exports.apply = apply
          exports.inject = ['slots', 'layout']
          exports.__test = { createStreamState }
      return { apply, createStreamState }
    })()

    /* ------------------------------------------------------------------ */
    /* phoneBridge (src/client/phone-bridge.js) */
    /* ------------------------------------------------------------------ */
    const phoneBridge = (() => {
          const { jsx, jsxs } = require('react/jsx-runtime')
          const primitives = require('@deepseek-ai/dsh-client-ui-primitives')

          const NS = 'phone-bridge'
          const LOG = '[phone-bridge]'
          // `conversation.input.left` is a **list** slot (conversation's SlotMap declares
      // `activity` as `kind: 'single'`), so other plugins can contribute alongside us.
      // Registering into the single `activity` slot throws as soon as another plugin
      // (voice-stream) owns it, which is why the buttons never appeared.
      const SLOT = 'conversation.input.left'
          const LABEL_SESSIONS = '手机 · 全部会话'
          const LABEL_SETTINGS = '手机设置'

          const zh = { sessions: LABEL_SESSIONS, settings: LABEL_SETTINGS }
          const en = { sessions: 'Phone · all sessions', settings: 'Phone settings' }

          /**
           * First icon name the primitives actually export. The icon names differ
           * between shell builds, and `jsx(undefined)` would throw inside the host's
           * renderer, so every candidate is optional and a glyph fallback is used.
           */
          function pickIcon(names) {
            const set = primitives === undefined || primitives === null ? {} : primitives
            for (const name of names) {
              const candidate = set[name]
              if (candidate !== undefined && candidate !== null) {
                return candidate
              }
            }
            return undefined
          }

          // Verified present in this shell build's primitives
          // (`dsh-web-frontend/dist/assets/index-*.js`); the rest are fallbacks for
          // other builds. `jsx(undefined)` would throw, so the glyph below covers the
          // case where none of them exist.
          const SessionsIcon = pickIcon([
            'IconFlatListOutlineRegular',
            'IconChecklistOutlineRegular',
            'IconQueueOutlineRegular',
            'IconLayersOutlineRegular'
          ])
          const SettingsIcon = pickIcon([
            'IconSettingsOutlineRegular',
            'IconSlidersTwoOutlineRegular',
            'IconGearOutlineRegular'
          ])

          /** Small stroke glyphs used only when no primitives icon is available. */
          const GLYPH = {
            sessions:
              'M5.5 4.5h8M5.5 8h8M5.5 11.5h8M2.6 4.5h.01M2.6 8h.01M2.6 11.5h.01',
            settings:
              'M2.5 5h11M2.5 11h11M6.2 5a1.6 1.6 0 1 1-3.2 0 1.6 1.6 0 0 1 3.2 0zM13 11a1.6 1.6 0 1 1-3.2 0 1.6 1.6 0 0 1 3.2 0z'
          }

          function Glyph({ path }) {
            return jsx('svg', {
              width: 16,
              height: 16,
              viewBox: '0 0 16 16',
              fill: 'none',
              stroke: 'currentColor',
              strokeWidth: 1.4,
              strokeLinecap: 'round',
              strokeLinejoin: 'round',
              'aria-hidden': 'true',
              children: jsx('path', { d: path })
            })
          }

          /**
           * One composer button. The native object is re-read on every tap because a
           * page can outlive a WebView bridge replacement.
           */
          function actionButton({ kind, label, method, icon, glyph }) {
            return jsx(primitives.Button, {
              type: 'button',
              size: 'sm',
              'aria-label': label,
              title: label,
              'data-phone-bridge': kind,
              style: {
                flex: 'none',
                width: '28px',
                height: '28px',
                padding: '0',
                borderRadius: '50%'
              },
              onClick: () => {
                try {
                  const native = window.nearbyNative
                  if (native === undefined || native === null || typeof native[method] !== 'function') {
                    console.warn(`${LOG} native bridge lacks ${method}`)
                    return
                  }
                  native[method]()
                } catch (error) {
                  console.warn(`${LOG} ${method} failed`, error)
                }
              },
              children: icon === undefined ? jsx(Glyph, { path: glyph }) : jsx(icon, { size: 16 })
            })
          }

          /**
           * Which native entry points this WebView exposes. The two buttons are
           * independent: a bridge with only one method contributes only that button.
           */
          function availableEntries() {
            const native = window.nearbyNative
            return {
              sessions: Boolean(native) && typeof native.openSessionsHub === 'function',
              settings: Boolean(native) && typeof native.openSettings === 'function'
            }
          }

          function PhoneBridgeButtons() {
            // Re-read on every render: the native interface is the source of truth,
            // and the two entries must never depend on each other.
            const available = availableEntries()
            const children = []
            if (available.sessions) {
              children.push(actionButton({
                kind: 'sessions',
                label: LABEL_SESSIONS,
                method: 'openSessionsHub',
                icon: SessionsIcon,
                glyph: GLYPH.sessions
              }))
            }
            if (available.settings) {
              children.push(actionButton({
                kind: 'settings',
                label: LABEL_SETTINGS,
                method: 'openSettings',
                icon: SettingsIcon,
                glyph: GLYPH.settings
              }))
            }
            return jsxs('span', {
              'data-phone-bridge': 'activity',
              style: {
                display: 'inline-flex',
                alignItems: 'center',
                gap: '6px',
                flex: 'none'
              },
              children
            })
          }

          /**
           * Contribute the buttons only where the Android bridge exists. An empty
           * bridge contributes nothing; a partial bridge contributes just the
           * entries it can actually forward to.
           * @param ctx - Client runtime owning slots and locale dictionaries.
           */
          function apply(ctx) {
            try {
              const available = availableEntries()
              if (!available.sessions && !available.settings) {
                return
              }
              if (!available.sessions || !available.settings) {
                console.warn(`${LOG} partial native bridge`, available)
              }
              try {
                ctx.effect(() => ctx.locale.register(NS, { zh, en }))
              } catch (error) {
                console.warn(`${LOG} locale registration skipped`, error)
              }
              ctx.slots.inject(SLOT, () => ctx.slots.register({
                name: SLOT,
                // A `list` slot identifies each contribution by id; omitting it makes
                // register() throw ("requires options.id").
                id: 'phone-bridge',
                locale: NS,
                inject: () => ({})
              }, PhoneBridgeButtons))
            } catch (error) {
              // A plugin failure must never take the shell down with it.
              console.warn(`${LOG} apply failed`, error)
            }
          }

          exports.apply = apply
          exports.inject = ['slots', 'locale']
      return { apply }
    })()

    /* ------------------------------------------------------------------ */
    /* sessionLink (src/client/session-link.js) */
    /* ------------------------------------------------------------------ */
    const sessionLink = (() => {
          const PARAM = 'session'
          const LOG = '[session-link]'
          /** Give up when the Session never appears in the list (deleted or foreign id). */
          const GIVE_UP_MS = 8000

          /** The requested Session id, or undefined when the URL has none. */
          function requestedSession() {
            try {
              const value = new URL(window.location.href).searchParams.get(PARAM)
              return value === null || value === '' ? undefined : value
            } catch {
              return undefined
            }
          }

          /** Remove the parameter from the address bar without adding history entries. */
          function stripParam() {
            try {
              const url = new URL(window.location.href)
              if (!url.searchParams.has(PARAM)) return
              url.searchParams.delete(PARAM)
              const search = url.searchParams.toString()
              window.history.replaceState(null, '', `${url.pathname}${search === '' ? '' : `?${search}`}${url.hash}`)
            } catch {
              // A URL we cannot rewrite is not worth failing the navigation over.
            }
          }

          /** Whether the Session list already knows this id. */
          function listed(ctx, sessionId) {
            try {
              const state = ctx.sessions?.list?.getSnapshot?.()
              if (state === undefined) return false
              if (state.byId?.[sessionId] !== undefined) return true
              // A pending list answers "not yet"; a ready one is authoritative.
              return state.phase !== 'pending' && state.phase !== 'loading'
            } catch {
              return false
            }
          }

          /**
           * Select the linked Session once the list can resolve it.
           * @param ctx - browser plugin context.
           */
          function apply(ctx) {
            const sessionId = requestedSession()
            if (sessionId === undefined) return

            ctx.effect(() => {
              let settled = false
              let inFlight = false
              let attempt = 0

              const finish = (result) => {
                if (settled) return
                settled = true
                if (result === 'opened') {
                  stripParam()
                  console.info(`${LOG} opened ${sessionId}`)
                } else {
                  // Unknown id: drop it too, or every reload retries a dead link.
                  stripParam()
                  console.warn(`${LOG} gave up on ${sessionId}: ${result}`)
                }
              }

              const tryOpen = () => {
                // `openSession` writes Session state, which notifies this very
                // subscription synchronously; without this gate the retry re-enters
                // itself and overflows the stack.
                if (settled || inFlight) return
                attempt += 1
                if (!listed(ctx, sessionId)) {
                  return
                }
                inFlight = true
                try {
                  ctx.uiWorkspace.openSession(sessionId)
                  finish('opened')
                } catch (error) {
                  finish(`openSession failed: ${error?.message ?? error}`)
                } finally {
                  inFlight = false
                }
              }

              // Retry on every list change, and once more after the deadline for the
              // unknown-id case.
              const dispose = ctx.sessions.list.subscribe(tryOpen)
              const giveUp = setTimeout(() => {
                if (!settled) finish(attempt === 0 ? 'list never loaded' : 'not in the list')
              }, GIVE_UP_MS)
              tryOpen()

              return () => {
                clearTimeout(giveUp)
                dispose()
              }
            }, 'session-link: ?session= deep link')
          }

          exports.apply = apply
          exports.inject = ['sessions', 'uiWorkspace']
      return { apply }
    })()

    /**
     * Run every face. One failing face must never take the others (or the
     * shell) down with it.
     * @param ctx - client runtime with slots/layout/sessions/uiWorkspace/locale
     */
    function apply(ctx) {
      for (const [name, half] of [
        ['devices', devices],
        ['phone-bridge', phoneBridge],
        ['session-link', sessionLink],
      ]) {
        try {
          half.apply(ctx)
        } catch (error) {
          console.warn(`[mobile-bridge] ${name} apply failed`, error)
        }
      }
    }

    exports.apply = apply
    // Every service the three halves need; Cordis waits for all of them.
    exports.inject = ['slots', 'layout', 'sessions', 'uiWorkspace', 'locale']
    exports.__test = { createStreamState: devices.createStreamState }
    return module.exports
  },
})
