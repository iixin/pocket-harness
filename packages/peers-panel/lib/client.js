/**
 * Browser half of the phone's «设备» panel.
 *
 * The panel lists the DSH hosts the in-process Rust Host discovered on the
 * EasyTier mesh (`GET /peers/api/devices`) and lets the user open one device's
 * UI. The UI is loaded from the **same origin** through the Host's reverse proxy
 * (`/peers/api/proxy/<deviceId>/…`), so an ordinary iframe is fine and no
 * cross-origin request or token ever reaches the browser.
 *
 * **Pairing and control are two different things.** Pairing exchanges a token
 * ("we know each other"). 「允许它控制我」 is a separate runtime grant stored by
 * the Host in `files/rhost/control-policy.json`; it defaults to **off** and
 * toggles immediately without touching the pairing token or the other side.
 * The matching question "may I control it?" is decided by the peer and shown
 * read-only, probed through `GET <proxy>/<deviceId>/peers/api/self`.
 *
 * Slots (verified against this shell build, same pattern as the profile's
 * phone-bridge/devices plugins):
 *
 * - `sidebar.panellist` is a **list** slot: the registration needs `id`, and the
 *   sidebar reads `order` and `label` from it;
 * - `main` is a root-scoped **keyed** slot: the same id must be registered as
 *   `key`, otherwise selecting the row throws.
 */

window.__ModuleLoader__.load({
  id: 'dsh-plugin-peers',
  factory: (require) => {
    const module = { exports: {} }
    const exports = module.exports
    Object.defineProperty(exports, Symbol.toStringTag, { value: 'Module' })

    const ReactNS = require('react')
    const React = ReactNS !== null && ReactNS !== undefined && typeof ReactNS.createElement === 'function'
      ? ReactNS
      : ReactNS?.default
    const h = React.createElement
    const { useCallback, useEffect, useState } = React

    const PANEL_ID = 'peers'
    const LOG = '[peers]'
    const DEVICES_PATH = '/peers/api/devices'
    const SCAN_PATH = '/peers/api/scan'
    const PROXY_PREFIX = '/peers/api/proxy/'
    const PAIR_STATE_PATH = '/__host/pair/state'
    const PAIR_ROTATE_PATH = '/__host/pair/rotate'
    const ALLOW_PATH = '/peers/api/allow'
    const UNPAIR_PATH = '/peers/api/unpair'
    const PEER_SELF_PATH = '/peers/api/self'

    const C = {
      border: 'var(--dsw-alias-border-secondary, rgba(128,128,128,0.35))',
      dim: 'var(--dsw-alias-text-secondary, rgba(128,128,128,0.95))',
      danger: 'var(--dsw-alias-state-error-primary, #d9534f)',
      ok: 'var(--dsw-alias-state-success-primary, #2e9e5b)',
    }

    /** Same-origin JSON helper; the shell's cookie authenticates the call. */
    async function requestJson(path, options) {
      const response = await fetch(path, {
        credentials: 'same-origin',
        cache: 'no-store',
        ...options,
      })
      const text = await response.text()
      let data = null
      if (text.length > 0) {
        try {
          data = JSON.parse(text)
        } catch {
          data = null
        }
      }
      if (!response.ok) {
        const message = data?.error?.message ?? data?.error ?? response.statusText
        throw new Error(`${response.status} ${message}`)
      }
      return data ?? {}
    }

    /**
     * Ask the **peer** whether it allows this phone to control it.
     *
     * The query goes through the Host's same-origin proxy so the device token
     * never reaches the page. `unknown` is a first-class answer: an older
     * desktop build has no `/peers/api/self` yet, and an offline peer simply
     * cannot answer. A 401/403 means the peer revoked the pairing token
     * (对方已解除), which is a different state from "not yet known".
     */
    async function fetchPeerSelf(device) {
      const controller = typeof AbortController === 'function' ? new AbortController() : null
      const timer = controller !== null
        ? setTimeout(() => controller.abort(), 4000)
        : null
      try {
        const response = await fetch(
          `${PROXY_PREFIX}${encodeURIComponent(device.id)}${PEER_SELF_PATH}`,
          {
            credentials: 'same-origin',
            cache: 'no-store',
            signal: controller === null ? undefined : controller.signal,
          },
        )
        if (response.status === 401) {
          return { state: 'revoked' }
        }
        if (!response.ok) {
          return { state: 'unknown' }
        }
        const data = await response.json().catch(() => null)
        if (data === null || typeof data !== 'object') {
          return { state: 'unknown' }
        }
        return {
          state: data.youMayControl === true ? 'yes' : data.youMayControl === false ? 'no' : 'unknown',
        }
      } catch {
        return { state: 'unknown' }
      } finally {
        if (timer !== null) clearTimeout(timer)
      }
    }

    function chip(text, color, title) {
      return h('span', {
        title,
        style: {
          flex: 'none',
          fontSize: '11px',
          lineHeight: '18px',
          padding: '0 7px',
          borderRadius: '9px',
          border: `1px solid ${color ?? C.border}`,
          color: color ?? C.dim,
        },
      }, text)
    }

    function button(text, onClick, disabled, title) {
      return h('button', {
        type: 'button',
        title,
        disabled: disabled === true,
        onClick,
        style: {
          font: 'inherit',
          fontSize: '13px',
          padding: '5px 12px',
          borderRadius: '7px',
          border: `1px solid ${C.border}`,
          background: 'transparent',
          color: 'inherit',
          cursor: disabled === true ? 'default' : 'pointer',
          opacity: disabled === true ? 0.55 : 1,
        },
      }, text)
    }

    /** One labeled checkbox; the label is the switch's accessible name. */
    function allowSwitch(checked, disabled, onChange) {
      return h('label', {
        title: '这是本机自己的开关：允许这台设备控制我。与配对无关，随时可改。',
        style: {
          display: 'inline-flex',
          alignItems: 'center',
          gap: '6px',
          fontSize: '12px',
          cursor: disabled === true ? 'default' : 'pointer',
          opacity: disabled === true ? 0.55 : 1,
          whiteSpace: 'nowrap',
        },
      }, [
        h('input', {
          key: 'input',
          type: 'checkbox',
          checked: checked === true,
          disabled: disabled === true,
          onChange: (event) => onChange(event.target.checked),
          style: { width: '14px', height: '14px', margin: 0, accentColor: '#2e9e5b' },
        }),
        h('span', { key: 'label' }, '允许它控制我'),
      ])
    }

    /** Sidebar row icon only (the sidebar owns the row itself). */
    function PeersIcon({ size = 16 }) {
      const edge = typeof size === 'number' && size > 0 ? size : 16
      return h('svg', {
        width: edge,
        height: edge,
        viewBox: '0 0 16 16',
        fill: 'none',
        stroke: 'currentColor',
        strokeWidth: 1.3,
        strokeLinecap: 'round',
        strokeLinejoin: 'round',
        'aria-hidden': 'true',
      }, [
        h('rect', { key: 'a', x: 1.8, y: 2.4, width: 10.4, height: 7.2, rx: 1.4 }),
        h('path', { key: 'b', d: 'M4.4 12.4h5.2M7 9.6v2.8' }),
        h('rect', { key: 'c', x: 11.4, y: 7.2, width: 2.8, height: 6.4, rx: 0.9 }),
      ])
    }

    function DeviceRow({ device, peer, busy, onOpen, onPair, onToggleAllow, onUnpair }) {
      const paired = device.paired === true
      const allow = device.allowInbound === true
      const access = peer?.state ?? 'unknown'
      const revoked = access === 'revoked'
      const canOpen = paired && access === 'yes' && !revoked
      const openTitle = !paired
        ? '先在本行完成配对'
        : revoked
          ? '对方已解除配对；请先「解除」本机记录再重新配对'
          : access === 'yes'
            ? `打开 ${device.name || device.id} 的界面`
            : access === 'no'
              ? '对方没有允许本机控制它'
              : '未知：对方尚未上报是否允许（旧版桌面端没有 /peers/api/self）'
      const peerLabel = access === 'yes'
        ? '对方允许我控制 ✓'
        : access === 'no'
          ? '对方允许我控制 ✗'
          : access === 'revoked'
            ? '对方已解除'
            : '对方允许我控制 未知'
      const peerColor = access === 'yes' ? C.ok : access === 'no' || access === 'revoked' ? C.danger : C.dim
      const status = !paired
        ? chip('未配对', C.dim)
        : allow
          ? chip('已配对 · 已授权', C.ok)
          : chip('已配对 · 未授权', C.dim)
      return h('div', {
        style: {
          display: 'flex',
          flexDirection: 'column',
          gap: '8px',
          width: '100%',
          padding: '10px 12px',
          borderRadius: '9px',
          border: `1px solid ${C.border}`,
        },
      }, [
        h('div', {
          key: 'top',
          style: { display: 'flex', alignItems: 'center', gap: '8px', minWidth: 0 },
        }, [
          h('span', {
            key: 'dot',
            title: device.online === true ? '在线' : '离线',
            style: {
              flex: 'none',
              width: 8,
              height: 8,
              borderRadius: '50%',
              background: device.online === true ? C.ok : C.dim,
            },
          }),
          h('span', {
            key: 'name',
            style: { flex: 'none', maxWidth: '45%', overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap', fontSize: '14px', fontWeight: 600 },
          }, device.name || device.id),
          h('span', {
            key: 'host',
            title: device.baseUrl ?? '',
            style: { flex: 1, minWidth: 0, overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap', fontSize: '11px', color: C.dim },
          }, `${device.host ?? ''}${device.port ? `:${device.port}` : ''}`),
          chip(device.online === true ? '在线' : '离线', device.online === true ? C.ok : C.dim),
          status,
          // Two kinds of identity conflict, both kept as separate rows:
          // several ids at one address (two live processes) and one id at
          // several addresses (a copied identity.json).
          device.addressConflict === true
            ? chip('地址冲突', C.danger, '同一个地址上有两个设备身份在应答；两行都保留，请确认要连哪一台')
            : device.identityConflict === true
              ? chip('身份冲突', C.danger, '同一个设备 id 出现在两个地址上（复制了 identity.json）')
              : null,
          // Kept (not deleted) because its old token could not be attributed.
          device.needsRepair === true
            ? chip('需要重新配对', C.danger, '旧身份的配对令牌无法自动归属到当前身份；令牌仍保留，未删除')
            : null,
        ]),
        paired
          ? h('div', {
              key: 'controls',
              style: { display: 'flex', alignItems: 'center', gap: '8px', flexWrap: 'wrap' },
            }, [
              allowSwitch(allow, busy || revoked, (next) => onToggleAllow(device, next)),
              chip(peerLabel, peerColor, peerLabel),
              h('span', { key: 'spacer', style: { flex: 1 } }),
              button(
                '查看界面',
                () => onOpen(device),
                busy || !canOpen,
                openTitle,
              ),
              button('解除', () => onUnpair(device), busy, `解除与 ${device.name || device.id} 的配对`),
            ])
          : h('div', {
              key: 'controls',
              style: { display: 'flex', alignItems: 'center', gap: '8px', flexWrap: 'wrap' },
            }, [
              h('span', { key: 'hint', style: { fontSize: '11px', color: C.dim } },
                '未配对：先与对方交换令牌；配对不会自动授予控制权。'),
              h('span', { key: 'spacer', style: { flex: 1 } }),
              button('配对', () => onPair(device), busy),
            ]),
      ])
    }

    /** Rows worth rendering: never this Host's own identity. */
    function visibleDevices(data) {
      const rows = Array.isArray(data?.devices) ? data.devices : []
      const selfId = typeof data?.selfId === 'string' ? data.selfId : ''
      return selfId ? rows.filter((device) => device?.id !== selfId) : rows
    }

    function PeersPanel({ openPanel }) {
      const [devices, setDevices] = useState([])
      const [loading, setLoading] = useState(true)
      const [scanning, setScanning] = useState(false)
      const [scanned, setScanned] = useState(false)
      const [error, setError] = useState('')
      const [notice, setNotice] = useState('')
      const [opened, setOpened] = useState(null)
      const [pairTarget, setPairTarget] = useState(null)
      const [pairCode, setPairCode] = useState('')
      const [pairing, setPairing] = useState(false)
      const [pairError, setPairError] = useState('')
      // Local pairing code + this device's paired count (`/__host/pair/state`).
      const [pairState, setPairState] = useState(null)
      const [rotating, setRotating] = useState(false)
      const [codeNotice, setCodeNotice] = useState('')
      // deviceId -> {state: 'yes'|'no'|'unknown'|'revoked'}
      const [peerAccess, setPeerAccess] = useState({})
      const [busyId, setBusyId] = useState('')

      const loadPairState = useCallback(async () => {
        try {
          const data = await requestJson(PAIR_STATE_PATH)
          setPairState(data)
          return data
        } catch {
          // The code header is auxiliary; never take the device list down.
          return null
        }
      }, [])

      const refreshPeerAccess = useCallback(async (rows) => {
        const paired = rows.filter((device) => device?.paired === true)
        if (paired.length === 0) {
          setPeerAccess({})
          return
        }
        const entries = await Promise.all(paired.map(async (device) => {
          const answer = await fetchPeerSelf(device)
          return [device.id, answer]
        }))
        setPeerAccess(Object.fromEntries(entries))
      }, [])

      const load = useCallback(async () => {
        setLoading(true)
        try {
          const data = await requestJson(DEVICES_PATH)
          const rows = visibleDevices(data)
          setDevices(rows)
          // The pairing form belongs to one row. If a refresh reports that row
          // as paired (e.g. the desktop finished pairing first) or the row is
          // gone, close it so a later refresh cannot resurrect a stale form.
          setPairTarget((current) => {
            if (current === null) return null
            const row = rows.find((device) => device.id === current.id)
            return row !== undefined && row.paired !== true ? current : null
          })
          if (typeof data?.scannedAt === 'number' && data.scannedAt > 0) setScanned(true)
          setError('')
          void refreshPeerAccess(rows)
          return data
        } catch (failure) {
          setError(failure?.message ?? String(failure))
          return null
        } finally {
          setLoading(false)
        }
      }, [refreshPeerAccess])

      const scan = useCallback(async () => {
        setScanning(true)
        setNotice('')
        try {
          const data = await requestJson(SCAN_PATH, { method: 'POST' })
          const rows = visibleDevices(data)
          setDevices(rows)
          setPairTarget((current) => {
            if (current === null) return null
            const row = rows.find((device) => device.id === current.id)
            return row !== undefined && row.paired !== true ? current : null
          })
          setScanned(true)
          setError('')
          const found = rows.length
          setNotice(`扫描完成：发现 ${String(found)} 台设备`)
          void refreshPeerAccess(rows)
          if (typeof openPanel === 'function') {
            try {
              openPanel()
            } catch {
              // The sidebar already selected us; a failure here is harmless.
            }
          }
        } catch (failure) {
          setError(failure?.message ?? String(failure))
        } finally {
          setScanning(false)
        }
      }, [openPanel, refreshPeerAccess])

      useEffect(() => {
        void load()
        void loadPairState()
      }, [load, loadPairState])

      // The code rotates on its own every 10 minutes; keep the header honest.
      useEffect(() => {
        const timer = setInterval(() => { void loadPairState() }, 30000)
        return () => clearInterval(timer)
      }, [loadPairState])

      /** Open the pairing form for one discovered (unpaired) device. */
      const startPair = useCallback((device) => {
        // A paired row must never expose the pairing form again, even if a
        // stale caller still holds the old row object.
        if (device.paired === true) return
        setPairTarget(device)
        setPairCode('')
        setPairError('')
        setNotice('')
        setOpened(null)
      }, [])

      /**
       * Ask the Host to claim the desktop with the 6-digit code. The Host does
       * the cross-network POST and stores the returned token; the browser never
       * sees the token.
       */
      const submitPair = useCallback(async () => {
        if (pairTarget === null || pairing) return
        const code = String(pairCode).replace(/\D/gu, '')
        if (code.length !== 6) {
          setPairError('请输入桌面显示的 6 位配对码')
          return
        }
        setPairing(true)
        setPairError('')
        try {
          const result = await requestJson('/peers/api/pair', {
            method: 'POST',
            headers: { 'content-type': 'application/json' },
            body: JSON.stringify({
              id: pairTarget.id,
              name: pairTarget.name,
              baseUrl: pairTarget.baseUrl,
              port: pairTarget.port,
              code,
            }),
          })
          const paired = result?.device ?? {}
          const pairedId = typeof paired.id === 'string' && paired.id.length > 0 ? paired.id : pairTarget.id
          // Pairing grants nothing: the new row is paired but 未授权 until the
          // user turns the switch on. Flip both fields right away; the
          // follow-up `/peers/api/devices` may still be in a /24 rescan.
          setDevices((rows) => rows.map((device) => (device.id === pairedId
            ? {
                ...device,
                paired: true,
                allowInbound: false,
                name: paired.name || device.name,
                baseUrl: paired.baseUrl || device.baseUrl,
                port: typeof paired.port === 'number' && paired.port > 0 ? paired.port : device.port,
              }
            : device)))
          setNotice(`配对成功：${paired.name || pairTarget.name || pairTarget.id}（列表已自动刷新）`)
          setPairTarget(null)
          setPairCode('')
          await load()
          void loadPairState()
          void refreshPeerAccess([{ id: pairedId, paired: true, baseUrl: paired.baseUrl || pairTarget.baseUrl }])
        } catch (failure) {
          setPairError(failure?.message ?? String(failure))
        } finally {
          setPairing(false)
        }
      }, [pairTarget, pairCode, pairing, load, loadPairState, refreshPeerAccess])

      /** Toggle the Host-side inbound grant; pairing rows are untouched. */
      const toggleAllow = useCallback(async (device, next) => {
        if (busyId !== '') return
        setBusyId(device.id)
        setNotice('')
        // Optimistic: the round trip is local, and a failed write is reverted.
        setDevices((rows) => rows.map((row) => (row.id === device.id ? { ...row, allowInbound: next } : row)))
        try {
          const answer = await requestJson(ALLOW_PATH, {
            method: 'POST',
            headers: { 'content-type': 'application/json' },
            body: JSON.stringify({ id: device.id, allow: next }),
          })
          setDevices((rows) => rows.map((row) => (row.id === device.id
            ? { ...row, allowInbound: answer?.allowInbound === true }
            : row)))
          setNotice(next
            ? `已允许 ${device.name || device.id} 控制本机（下一次请求即生效）`
            : `已不再允许 ${device.name || device.id} 控制本机（下一次请求即 403）`)
        } catch (failure) {
          setDevices((rows) => rows.map((row) => (row.id === device.id ? { ...row, allowInbound: !next } : row)))
          setError(failure?.message ?? String(failure))
        } finally {
          setBusyId('')
        }
      }, [busyId])

      /** Remove this device's pairing token (the grant row goes with it). */
      const unpair = useCallback(async (device) => {
        if (busyId !== '') return
        const name = device.name || device.id
        const confirmed = typeof window.confirm === 'function'
          ? window.confirm(`解除与「${name}」的配对？会删除本机保存的对方令牌；控制开关也会失效。`)
          : true
        if (!confirmed) return
        setBusyId(device.id)
        setNotice('')
        try {
          await requestJson(UNPAIR_PATH, {
            method: 'POST',
            headers: { 'content-type': 'application/json' },
            body: JSON.stringify({ id: device.id }),
          })
          setDevices((rows) => rows.map((row) => (row.id === device.id
            ? { ...row, paired: false, allowInbound: false }
            : row)))
          setPeerAccess((current) => ({ ...current, [device.id]: { state: 'unknown' } }))
          setNotice(`已解除与 ${name} 的配对`)
          await load()
          void loadPairState()
        } catch (failure) {
          setError(failure?.message ?? String(failure))
        } finally {
          setBusyId('')
        }
      }, [busyId, load, loadPairState])

      const localCode = typeof pairState?.code === 'string' ? pairState.code : ''

      const copyLocalCode = useCallback(async () => {
        if (localCode.length === 0) return
        try {
          await navigator.clipboard.writeText(localCode)
          setCodeNotice('已复制')
        } catch {
          // WebView clipboard permission can be missing; fall back to a
          // temporary selection so the user can still copy manually.
          try {
            const area = document.createElement('textarea')
            area.value = localCode
            document.body.appendChild(area)
            area.select()
            document.execCommand('copy')
            area.remove()
            setCodeNotice('已复制')
          } catch {
            setCodeNotice('复制失败，请长按选择')
          }
        }
      }, [localCode])

      const rotateLocalCode = useCallback(async () => {
        if (rotating) return
        setRotating(true)
        setCodeNotice('')
        try {
          await requestJson(PAIR_ROTATE_PATH, { method: 'POST' })
          await loadPairState()
          setCodeNotice('已换新码')
        } catch (failure) {
          setCodeNotice(failure?.message ?? String(failure))
        } finally {
          setRotating(false)
        }
      }, [rotating, loadPairState])

      // The pairing form belongs to one row and is only valid while that row is
      // still listed and unpaired. Once a refresh (or the pair response) moves
      // the row to 已配对, the form disappears instead of lingering.
      const pairDevice = pairTarget === null
        ? null
        : devices.find((device) => device.id === pairTarget.id) ?? null
      const pairFormVisible = pairDevice !== null && pairDevice.paired !== true

      if (opened !== null) {
        const source = `${PROXY_PREFIX}${encodeURIComponent(opened.id)}/`
        return h('div', {
          style: { display: 'flex', flexDirection: 'column', height: '100%', minHeight: '100vh', padding: 0 },
        }, [
          h('div', {
            key: 'bar',
            style: {
              display: 'flex',
              alignItems: 'center',
              gap: '8px',
              flexWrap: 'wrap',
              padding: '6px 10px',
              borderBottom: `1px solid ${C.border}`,
            },
          }, [
            button('返回', () => setOpened(null)),
            h('span', { key: 'name', style: { fontSize: '14px', fontWeight: 600 } }, opened.name || opened.id),
            h('span', { key: 'host', style: { fontSize: '11px', color: C.dim } }, opened.baseUrl || ''),
            opened.paired === true
              ? chip('已配对', C.ok)
              : chip('未配对 · 上游可能要求鉴权', C.danger),
          ]),
          h('iframe', {
            key: 'frame',
            title: `device-ui-${opened.id}`,
            src: source,
            style: { flex: 1, minHeight: 0, width: '100%', border: '0', background: '#fff' },
          }),
        ])
      }

      return h('div', {
        style: { display: 'flex', flexDirection: 'column', gap: '12px', padding: '14px', height: '100%' },
      }, [
        h('div', {
          key: 'head',
          style: { display: 'flex', alignItems: 'center', gap: '8px', flexWrap: 'wrap' },
        }, [
          h('span', { key: 'title', style: { fontSize: '15px', fontWeight: 600 } }, '我的设备'),
          h('span', { key: 'count', style: { fontSize: '12px', color: C.dim } }, `${devices.length} 台`),
          h('span', { key: 'spacer', style: { flex: 1 } }),
          button(scanning ? '扫描中…' : '扫描', () => { void scan() }, scanning || loading),
          button(loading ? '刷新中…' : '刷新', () => {
            void load()
            void loadPairState()
          }, loading || scanning),
        ]),
        h('div', {
          key: 'code',
          style: {
            display: 'flex',
            alignItems: 'center',
            gap: '8px',
            flexWrap: 'wrap',
            padding: '10px 12px',
            borderRadius: '9px',
            border: `1px solid ${C.border}`,
          },
        }, [
          h('span', { key: 'label', style: { fontSize: '12px', color: C.dim } }, '本机配对码'),
          h('span', {
            key: 'value',
            title: '桌面端配对时输入这个码；它每 10 分钟自动轮换',
            style: { fontSize: '18px', fontWeight: 600, letterSpacing: '0.12em', fontVariantNumeric: 'tabular-nums' },
          }, localCode.length > 0 ? localCode : '读取中…'),
          button('复制', () => { void copyLocalCode() }, localCode.length === 0),
          button(rotating ? '换新中…' : '换一个', () => { void rotateLocalCode() }, rotating || localCode.length === 0),
          codeNotice.length > 0
            ? h('span', { key: 'notice', style: { fontSize: '11px', color: C.dim } }, codeNotice)
            : null,
        ]),
        h('div', { key: 'sub', style: { fontSize: '12px', color: C.dim } },
          '扫描 EasyTier 网段 10.144.0.0/24:17873。配对只是互相认识；「允许它控制我」是单独的运行时开关（默认关，立即生效），「对方允许我控制」由对方决定、这里只读。'),
        error && error.length > 0
          ? h('div', { key: 'err', style: { fontSize: '12px', color: C.danger, whiteSpace: 'pre-wrap' } }, error)
          : null,
        notice && notice.length > 0
          ? h('div', { key: 'ok', style: { fontSize: '12px', color: C.dim } }, notice)
          : null,
        pairFormVisible
          ? h('div', {
              key: 'pair',
              style: {
                display: 'flex',
                flexDirection: 'column',
                gap: '8px',
                padding: '12px',
                borderRadius: '9px',
                border: `1px solid ${C.ok}`,
              },
            }, [
              h('div', { key: 'title', style: { fontSize: '14px', fontWeight: 600 } },
                `配对 ${pairDevice.name || pairDevice.id}`),
              h('div', { key: 'hint', style: { fontSize: '12px', color: C.dim } },
                '在桌面上打开 http://127.0.0.1:17872/pair 查看 6 位配对码（一次性，带倒计时）。配对成功后还需在本行单独打开「允许它控制我」。'),
              h('div', { key: 'row', style: { display: 'flex', alignItems: 'center', gap: '8px', flexWrap: 'wrap' } }, [
                h('input', {
                  key: 'code',
                  value: pairCode,
                  inputMode: 'numeric',
                  autoComplete: 'one-time-code',
                  maxLength: 6,
                  placeholder: '6 位配对码',
                  autoFocus: true,
                  onChange: (event) => setPairCode(String(event.target.value).replace(/\D/gu, '').slice(0, 6)),
                  onKeyDown: (event) => {
                    if (event.key === 'Enter') void submitPair()
                  },
                  style: {
                    font: 'inherit',
                    fontSize: '18px',
                    letterSpacing: '0.18em',
                    width: '10em',
                    padding: '6px 10px',
                    borderRadius: '8px',
                    border: `1px solid ${C.border}`,
                    background: 'transparent',
                    color: 'inherit',
                  },
                }),
                button(pairing ? '配对中…' : '确认配对', () => { void submitPair() }, pairing),
                button('取消', () => {
                  setPairTarget(null)
                  setPairCode('')
                  setPairError('')
                }, pairing),
              ]),
              pairError.length > 0
                ? h('div', { key: 'pair-error', style: { fontSize: '12px', color: C.danger, whiteSpace: 'pre-wrap' } }, pairError)
                : null,
            ])
          : null,
        loading && devices.length === 0
          ? h('div', { key: 'loading', style: { fontSize: '13px', color: C.dim } }, '正在读取设备列表…')
          : null,
        h('div', {
          key: 'list',
          style: { display: 'flex', flexDirection: 'column', gap: '8px' },
        }, devices.length === 0
          ? [
              h('div', { key: 'empty', style: { fontSize: '13px', color: C.dim } },
                scanned
                  ? '未发现其他设备。确认对方在线并已开启「设备发现」，然后点「扫描」重试。'
                  : '还没有发现设备。确认双方在同一个 EasyTier 网段，然后点「扫描」。'),
            ]
          : devices.map((device) => h(DeviceRow, {
              // Key by addressKey: when an id is listed at two addresses (a
              // copied identity.json) the id alone is not unique.
              key: device.addressKey || device.id,
              device,
              peer: peerAccess[device.id],
              busy: busyId !== '' && busyId === device.id,
              onOpen: (target) => {
                setPairTarget(null)
                setOpened(target)
              },
              onPair: startPair,
              onToggleAllow: toggleAllow,
              onUnpair: unpair,
            }))),
      ])
    }

    /**
     * Contribute the sidebar entry and its panel.
     * @param ctx - client runtime with `slots` and `layout`
     */
    function apply(ctx) {
      try {
        ctx.slots.inject('sidebar.panellist', () => ctx.slots.register({
          name: 'sidebar.panellist',
          // A list slot identifies each contribution by id; the sidebar reads
          // it as both the row key and the main-panel id.
          id: PANEL_ID,
          order: 31,
          label: '设备',
          inject: () => ({}),
        }, PeersIcon))

        ctx.slots.inject('main', () => ctx.slots.register({
          name: 'main',
          key: PANEL_ID,
          inject: () => ({
            openPanel: () => ctx.layout.selectPanel(PANEL_ID),
          }),
        }, PeersPanel))
      } catch (error) {
        // A plugin failure must never take the shell down with it.
        console.warn(`${LOG} apply failed`, error)
      }
    }

    exports.apply = apply
    exports.inject = ['slots', 'layout']
    return module.exports
  },
})
