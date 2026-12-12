/**
 * Cordis plugin entry for the DSH Desktop profile.
 *
 * It mounts one fixed-port HTTP+SSE server and adapts `ctx.sessionController`.
 * The whole directory is self-contained and relocatable: no absolute paths and
 * no npm dependencies (`package.json` has no `dependencies` field). The only
 * Host modules used are reached through `ctx`, never `import`.
 *
 * Lifecycle: Electron calls `shutdown.shutdown(0)` and then `process.exit()`,
 * so the listener hangs off a `ctx.effect` disposer which calls
 * `server.close()` + `closeAllConnections()` (see gateway.stop()).
 */

import { dirname, join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import { createGateway, normalizeConfig } from './gateway.js'
import { createDshAdapter } from './adapter.js'
import { createDesktopUiProxy } from './desktop-ui-proxy.js'
import { createPeersIdentityServer } from './peers-identity.js'
import { sharedPairingStore } from './pairing.js'
import { sharedDeviceIdentity } from './device-identity.js'

const MODULE_ROOT = resolve(dirname(fileURLToPath(import.meta.url)), '..')

/**
 * Cordis service requirements.
 *
 * Only `sessionController` is required: the gateway's own API depends on it, and
 * that dependency is already proven on this machine. `webServer` and
 * `connection` are read lazily through `ctx.get()` for the desktop-UI proxy, so
 * a naming drift in those services degrades the proxy to a clear 503 instead of
 * preventing the whole plugin from mounting (which would also take down the
 * phone's session hub).
 */
export const inject = ['sessionController']

/**
 * Read a service without declaring it as a mount requirement.
 *
 * Cordis' context proxy throws `cannot get property "<name>" without inject` for
 * a service that is not injected (`cordis/lib/index.js:1253-1262`), so the plain
 * property read must be guarded. `ctx.get(name)` is the documented inject-free
 * accessor (`cordis/lib/index.js:1340-1349`).
 */
function serviceOf(ctx, name) {
  if (ctx === undefined || ctx === null) return undefined
  try {
    const value = ctx.get?.(name)
    if (value !== undefined) return value
  } catch {
    // fall through to the guarded property read
  }
  try {
    return Reflect.get(ctx, name)
  } catch {
    return undefined
  }
}

/**
 * Resolve the official shell's origin and launch token from the Host.
 *
 * `ctx.connection.authenticatedUrl(base)` mints the tokenized URL the Electron
 * main process uses (`dsh-desktop-host/lib/index.js:515`), so the proxy can hand
 * the phone the same authenticated shell without ever exposing the token in UI.
 *
 * @returns {{origin: string, token: string} | null}
 */
function resolveDesktopUi(ctx) {
  const webServer = serviceOf(ctx, 'webServer')
  const connection = serviceOf(ctx, 'connection')
  const port = webServer?.port
  if (typeof port !== 'number' || port <= 0) return null
  const base = `http://127.0.0.1:${String(port)}`
  let authenticated
  try {
    authenticated = connection?.authenticatedUrl?.(base)
  } catch {
    return null
  }
  if (typeof authenticated !== 'string' || authenticated.length === 0) return null
  try {
    const parsed = new URL(authenticated)
    return {
      origin: `${parsed.protocol}//${parsed.host}`,
      token: parsed.searchParams.get('token') ?? '',
    }
  } catch {
    return null
  }
}

/** Exported for tests: must never throw, whatever the Host context does. */
export { resolveDesktopUi }

/**
 * Plugin config schema.
 *
 * Cordis resolves plugin config through the **Standard Schema** interface:
 * `cordis/lib/index.js:244-250` calls `runtime.Config['~standard'].validate()`
 * and requires a *synchronous* `{ value }` (or `{ issues }`) result. A plain
 * callable without `~standard` makes the row throw at mount time, so the
 * interface is the load-bearing part; the callable form stays for tests and for
 * callers that use it directly.
 *
 * @param {object} value raw row config from cordis.patch.yml
 */
export function Config(value = {}) {
  return normalizeConfig(value)
}

/** Older callers and this package's tests use `.parse`. */
Config.parse = normalizeConfig

/** Standard Schema v1 (`~standard`); see https://standardschema.dev. */
Config['~standard'] = {
  version: 1,
  vendor: 'dsh-mobile-bridge',
  /**
   * @param {unknown} value raw config
   * @returns {{ value: object }} normalized config (never async, never throws)
   */
  validate(value) {
    return { value: normalizeConfig(value ?? {}) }
  },
}

/**
 * Mount the gateway.
 * @param {object} ctx Cordis Context with `sessionController`.
 * @param {object} [rawConfig] row config.
 * @returns {undefined | (() => Promise<void>)} extra disposer (ctx.effect owns it too)
 */
export function apply(ctx, rawConfig = {}) {
  const logger = ctx.logger ?? console
  const config = normalizeConfig(rawConfig)

  if (!ctx.sessionController) {
    // `inject` should make this impossible; never throw into Cordis if a
    // profile mounts the row without the Session controller.
    logger.error?.('[mobile-bridge:gateway] ctx.sessionController is missing; gateway not started')
    return undefined
  }

  const dataDir = config.dataDir ? resolve(config.dataDir) : join(MODULE_ROOT, 'data')
  const tokenFile = config.tokenFile
    ? resolve(MODULE_ROOT, config.tokenFile)
    : join(dataDir, 'token')
  const webRoot = config.webRoot ? resolve(MODULE_ROOT, config.webRoot) : ''

  const adapter = createDshAdapter({
    ctx,
    sessionController: ctx.sessionController,
    config: { model: config.model, cwd: config.cwd },
    logger,
  })

  const desktopUi = config.desktopUiProxy
    ? createDesktopUiProxy({ resolveUpstream: () => resolveDesktopUi(ctx), logger })
    : undefined

  // Desktop pairing: a 6-digit code (shown at /pair on the loopback listener)
  // exchanges for per-device tokens. It lives beside the gateway token so a
  // restart keeps existing pairings; the code itself is short-lived. The
  // instance is shared with the 「设备」 panel's host half, so both surfaces read
  // and write the *same* rows (`pairing.json`) instead of keeping two stores.
  //
  // The persistent identity is resolved first: the first call per data directory
  // also remaps legacy `desktop-<name>-<hash>` rows to the new UUID, which must
  // happen before the pairing/device stores read their files.
  const identity = sharedDeviceIdentity({
    dataDir,
    name: config.peersName || undefined,
    logger,
  })
  const pairing = sharedPairingStore({ dataDir, logger })

  const gateway = createGateway({
    ...config,
    // The gateway resolves relative webRoot against cwd first; hand it an
    // absolute path so a relocated package keeps working.
    webRoot,
    tokenFile,
    dataDir,
    logger,
    desktopUi,
    pairing,
    source: adapter,
  })

  /** Mesh-side identity listener (see peers-identity.js), when configured. */
  let peersIdentity = null

  const startTask = gateway.start().then(async (info) => {
    logger.info?.(
      `[mobile-bridge:gateway] ready at ${info.url} ` +
      `(tokenFile=${info.ephemeralToken ? 'ephemeral' : tokenFile}, ` +
      `pairingCode=${info.pairingCode ? 'enabled' : 'disabled'})`,
    )
    logger.info?.(
      `[mobile-bridge:gateway] pairing code (desktop only) at ${info.url}/pair` +
      (config.peersListenPort > 0
        ? `; phone claims via POST :${config.peersListenPort}/api/pair/claim`
        : '; set peersListenPort to expose the claim endpoint to the mesh'),
    )
    if (info.ephemeralToken) {
      logger.warn?.(
        '[mobile-bridge:gateway] token is ephemeral: set config.tokenFile (default ./data/token) ' +
        'or config.token so the phone can re-pair after a restart',
      )
    }
    // One cheap self-check at mount. Without it, a wrong service, a throwing
    // list() or a missing SPA dist all present the same way — "the phone shows
    // nothing" — and the only clue would be a 500 inside an app we cannot see.
    void Promise.resolve()
      .then(() => adapter.listSessions())
      .then((sessions) => {
        logger.info?.(`[mobile-bridge:gateway] host probe ok: ${sessions.length} session(s)`)
      })
      .catch((error) => {
        logger.error?.(`[mobile-bridge:gateway] host probe failed: ${error?.message ?? error}`)
      })
    void gateway
      .diagnostics()
      .then((report) => {
        logger.info?.(
          `[mobile-bridge:gateway] spa index.html=${report.indexHtml ? 'found' : 'MISSING'} ` +
          `webRoot=${report.webRoot ?? '(none)'} desktopUiProxy=${report.desktopUi}`,
        )
      })
      .catch(() => {
        // diagnostics is best-effort; never let it affect startup
      })
    // Mesh-side identity listener for the phone's peer discovery. It owns
    // `GET /api/device` (token-free) and forwards everything else to this
    // gateway, so a paired phone can load the desktop shell over the mesh.
    if (info && config.peersListenPort > 0) {
      try {
        peersIdentity = createPeersIdentityServer({
          dataDir,
          name: config.peersName || undefined,
          id: identity.id,
          host: config.peersListenHost,
          port: config.peersListenPort,
          forwardPort: info.port,
          version: '0.1.0',
          pairing,
          logger,
        })
        await peersIdentity.start()
      } catch (error) {
        peersIdentity = null
        logger.error?.(`[peers-identity] failed to start: ${error?.message ?? error}`)
      }
    }
    return info
  }).catch((error) => {
    // A busy port or a bad bind must not take the Host down.
    logger.error?.(`[mobile-bridge:gateway] failed to start: ${error?.stack ?? error}`)
    return undefined
  })

  ctx.effect(() => {
    let stopped = false
    return async () => {
      if (stopped) return
      stopped = true
      try {
        await startTask
      } catch {
        // start() already logged; nothing to unwind.
      }
      try {
        await gateway.stop()
      } catch (error) {
        logger.warn?.(`[mobile-bridge:gateway] shutdown failed: ${error?.message ?? error}`)
      }
      try {
        await peersIdentity?.stop()
      } catch (error) {
        logger.warn?.(`[peers-identity] shutdown failed: ${error?.message ?? error}`)
      }
      try {
        await adapter.close()
      } catch (error) {
        logger.warn?.(`[mobile-bridge:gateway] adapter close failed: ${error?.message ?? error}`)
      }
      logger.info?.('[mobile-bridge:gateway] stopped')
    }
  }, 'mobile-bridge: HTTP+SSE listener')

  return undefined
}

export default { name: 'mobile-bridge', inject, Config, apply }
