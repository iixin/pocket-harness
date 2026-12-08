/**
 * Phone bridge for the official DSH web shell.
 *
 * The shell is rendered inside the nearby-agent Android WebView, which installs
 * `window.nearbyNative` (`MainActivity.NativeBridge`). This browser plugin adds
 * two composer buttons that forward a tap to a native method:
 *
 * - 「手机 · 全部会话」 -> `nearbyNative.openSessionsHub()` (same path as the top
 *   「全部会话」 tab, i.e. `MainActivity.openHub()`);
 * - 「手机设置」       -> `nearbyNative.openSettings()`.
 *
 * The two entries are independent: each button is contributed only when the
 * WebView exposes the native method it forwards to, so losing `openSessionsHub`
 * must not take the settings entry down with it (and vice versa). In a desktop
 * browser there is no bridge at all, so `apply()` returns before touching any
 * slot and no UI is contributed.
 */

window.__ModuleLoader__.load({
  id: 'dsh-plugin-phone-bridge',
  factory: (require) => {
    const module = { exports: {} }
    const exports = module.exports
    Object.defineProperty(exports, Symbol.toStringTag, { value: 'Module' })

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
    return module.exports
  }
})
