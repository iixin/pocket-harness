/**
 * Browser-half test: the consolidated `lib/client.js` must register one module
 * under the package id and contribute all three faces (device sidebar row +
 * panel, Android composer buttons, `?session=` deep link).
 *
 *   node --test test/client-bundle.mjs
 *
 * There is no browser here: a fake `window.__ModuleLoader__` captures the
 * registration, and a minimal React/primitives/JSX-runtime table lets `apply()`
 * run without rendering.
 */

import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { dirname, resolve } from 'node:path'
import { test } from 'node:test'
import { fileURLToPath } from 'node:url'
import vm from 'node:vm'

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), '..')

function fakeRequire(name) {
  if (name === 'react') {
    const React = {
      createElement: (type, props, ...children) => ({ type, props, children }),
      useCallback: (fn) => fn,
      useEffect() {},
      useRef: (value) => ({ current: value }),
      useState: (value) => [value, () => {}],
    }
    React.default = React
    return React
  }
  if (name === 'react/jsx-runtime') {
    const jsx = (type, props) => ({ type, props })
    return { jsx, jsxs: jsx, Fragment: Symbol('fragment') }
  }
  if (name === '@deepseek-ai/dsh-client-ui-primitives') {
    const component = (label) => function Primitive() { return label }
    return {
      Button: component('button'),
      IconFlatListOutlineRegular: component('list'),
      IconSettingsOutlineRegular: component('settings'),
    }
  }
  throw new Error(`unexpected require(${JSON.stringify(name)})`)
}

test('one client registration contributes all three faces', () => {
  let registration
  const window = {
    __ModuleLoader__: { load: (value) => { registration = value } },
    nearbyNative: { openSessionsHub() {}, openSettings() {} },
    location: { href: 'http://shell.local/?session=session-42' },
    history: {
      replaceState(_state, _title, url) {
        this.last = url
      },
    },
  }
  const context = vm.createContext({
    window,
    globalThis: { window },
    console: { info() {}, warn() {}, error() {} },
    setTimeout,
    clearTimeout,
    URL,
    Symbol,
    Object,
  })
  const source = readFileSync(resolve(ROOT, 'lib', 'client.js'), 'utf8')
  vm.runInContext(source, context, { filename: 'lib/client.js' })

  assert.ok(registration, 'the bundle must call __ModuleLoader__.load')
  assert.equal(registration.id, 'dsh-mobile-bridge')
  assert.equal(typeof registration.factory, 'function')

  const exports = registration.factory(fakeRequire)
  assert.equal(typeof exports.apply, 'function')
  for (const dependency of ['slots', 'layout', 'sessions', 'uiWorkspace', 'locale']) {
    assert.ok(exports.inject.includes(dependency), `inject must include ${dependency}`)
  }

  const registrations = []
  const effects = []
  const subscriptions = []
  let opened
  const ctx = {
    slots: {
      inject(name, callback) {
        callback()
      },
      register(options, component) {
        registrations.push({ name: options.name, id: options.id, key: options.key, options, component })
      },
    },
    layout: { selectPanel() {} },
    locale: { register: () => () => {} },
    sessions: {
      list: {
        getSnapshot: () => ({ phase: 'ready', byId: { 'session-42': { id: 'session-42' } } }),
        subscribe: (listener) => {
          subscriptions.push(listener)
          return () => {}
        },
      },
    },
    uiWorkspace: { openSession: (id) => { opened = id } },
    effect(callback) {
      effects.push(callback)
      return () => {}
    },
  }

  exports.apply(ctx)

  assert.deepEqual(
    registrations.map((entry) => entry.name).sort(),
    ['conversation.input.left', 'main', 'sidebar.panellist'],
  )
  const sidebar = registrations.find((entry) => entry.name === 'sidebar.panellist')
  assert.equal(sidebar.id, 'devices')
  const main = registrations.find((entry) => entry.name === 'main')
  assert.equal(main.key, 'devices')
  const composer = registrations.find((entry) => entry.name === 'conversation.input.left')
  assert.equal(composer.id, 'phone-bridge')
  assert.ok(effects.length >= 1, 'the deep link registers an effect')

  const disposers = effects.map((effect) => effect()).filter((dispose) => typeof dispose === 'function')
  assert.equal(opened, 'session-42', '?session= selects through uiWorkspace.openSession')
  assert.ok(window.history.last.includes('session') === false, 'the parameter is dropped after opening')
  for (const dispose of disposers.reverse()) dispose()
})
