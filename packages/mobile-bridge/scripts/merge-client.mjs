/**
 * Build `lib/client.js` from the three browser halves kept in `src/client/`.
 *
 * DSH allows exactly one `./client` bundle per package, so the device sidebar
 * panel, the Android composer buttons and the `?session=` deep link are merged
 * into one `window.__ModuleLoader__.load` registration whose `id` is the
 * package name. Each half stays in its own IIFE, which keeps their local names
 * (`apply`, `LOG`, …) from colliding.
 *
 *   node scripts/merge-client.mjs
 */

import { readFileSync, writeFileSync } from 'node:fs'
import { dirname, join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), '..')

/** Everything inside a `window.__ModuleLoader__.load({...})` factory wrapper. */
function factoryBody(file) {
  const text = readFileSync(file, 'utf8')
  const start = text.indexOf('const module = { exports: {} }')
  if (start < 0) throw new Error(`${file}: factory start not found`)
  const end = text.lastIndexOf('return module.exports')
  if (end < 0) throw new Error(`${file}: factory end not found`)
  const lines = text.slice(start, end).split('\n')
  // The generated wrappers open with the same three boilerplate lines; the
  // merged module already owns one `exports`, so each half drops its own.
  const boilerplate = /^(?:const module = \{ exports: \{\} \}|const exports = module\.exports|Object\.defineProperty\(exports, Symbol\.toStringTag)/
  while (lines.length > 0 && (lines[0] === '' || boilerplate.test(lines[0].trim()))) lines.shift()
  return lines.join('\n').trimEnd()
}

/**
 * @param {string} variable IIFE result variable
 * @param {string} source source file
 * @param {string} returned object literal returned from the IIFE
 */
function half(variable, source, returned) {
  const body = factoryBody(join(ROOT, 'src', 'client', source))
    .split('\n')
    .map((line) => (line.length === 0 ? line : `      ${line}`))
    .join('\n')
  return `    /* ------------------------------------------------------------------ */
    /* ${variable} (src/client/${source}) */
    /* ------------------------------------------------------------------ */
    const ${variable} = (() => {
${body}
      return ${returned}
    })()
`
}

const output = `/**
 * dsh-mobile-bridge — generated browser bundle. Do not edit by hand:
 *   node scripts/merge-client.mjs
 *
 * One package can declare only one \`./client\` bundle, so this file registers
 * all three browser faces under the package id:
 *
 * - 「设备」 sidebar panel (discovery, pairing, sessions, live conversation);
 * - two Android WebView composer buttons (session hub / phone settings);
 * - the \`?session=<id>\` deep link into the official web shell.
 */

window.__ModuleLoader__.load({
  id: 'dsh-mobile-bridge',
  factory: (require) => {
    const module = { exports: {} }
    const exports = module.exports
    Object.defineProperty(exports, Symbol.toStringTag, { value: 'Module' })

${half('devices', 'devices.js', '{ apply, createStreamState }')}
${half('phoneBridge', 'phone-bridge.js', '{ apply }')}
${half('sessionLink', 'session-link.js', '{ apply }')}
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
          console.warn(\`[mobile-bridge] \${name} apply failed\`, error)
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
`

writeFileSync(join(ROOT, 'lib', 'client.js'), output)
console.log(`wrote lib/client.js (${output.length} bytes)`)
