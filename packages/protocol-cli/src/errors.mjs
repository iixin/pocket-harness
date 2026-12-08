/**
 * Error types and the wire-code -> process-exit-code mapping.
 *
 * Every failure that reaches the CLI is a `DshPortsError`: it carries the
 * contract error `code` (when the Host supplied one), a human message, optional
 * JSON-safe details, and the exit code the CLI must return. Remote failure
 * codes come straight from the Host response envelope (PROTOCOL-CONTRACT.md
 * section 6) and are never rewritten, so `--json` callers can branch on them.
 */

/** Stable process exit codes. Keep this table in sync with README.md. */
export const EXIT = Object.freeze({
  /** Command succeeded. */
  OK: 0,
  /** Unclassified local or Host failure. */
  ERROR: 1,
  /** Bad CLI usage, or the Host rejected the request/arguments as invalid. */
  USAGE: 2,
  /** No usable credential, or the Host answered 401. */
  AUTH: 3,
  /** The addressed resource does not exist on the Host. */
  NOT_FOUND: 4,
  /** The Host refused because of a conflicting/busy state (retry later). */
  CONFLICT: 5,
  /** The Host refused access for this principal (trust fence or policy). */
  FORBIDDEN: 6,
  /** A bounded wait or stream idle window elapsed. */
  TIMEOUT: 7,
  /** Transport-level failure: connection refused, TLS, socket, bad envelope. */
  NETWORK: 8,
  /** The endpoint is not implemented/served by this Host. */
  UNAVAILABLE: 9,
})

/**
 * One CLI-visible failure.
 *
 * @property {string} code - contract-looking `namespace/slug` code, or a local `cli/*` code.
 * @property {number} exitCode - process exit code from {@link EXIT}.
 * @property {unknown} [details] - JSON-safe structured payload (Host error details).
 */
export class DshPortsError extends Error {
  /**
   * @param {string} message - human diagnostic.
   * @param {object} [options]
   * @param {string} [options.code] - stable failure code.
   * @param {number} [options.exitCode] - process exit code.
   * @param {unknown} [options.details] - structured details.
   * @param {unknown} [options.cause] - underlying error, kept local only.
   */
  constructor(message, { code = 'cli/error', exitCode = EXIT.ERROR, details, cause } = {}) {
    super(message, cause === undefined ? undefined : { cause })
    this.name = new.target.name
    this.code = code
    this.exitCode = exitCode
    if (details !== undefined) this.details = details
  }

  /** Wire-shaped error body for `--json` output. */
  toJSON() {
    return {
      code: this.code,
      message: this.message,
      ...(this.details === undefined ? {} : { details: this.details }),
    }
  }
}

/** The command line itself is wrong (missing flag, unknown command, bad number). */
export class UsageError extends DshPortsError {
  constructor(message) {
    super(message, { code: 'cli/usage', exitCode: EXIT.USAGE })
  }
}

/** No credential, an expired credential, or the Host answered 401. */
export class AuthError extends DshPortsError {
  constructor(message, options = {}) {
    super(message, { code: options.code ?? 'cli/auth', exitCode: EXIT.AUTH, details: options.details, cause: options.cause })
  }
}

/** The local trust fence answered 403, or policy denied the call. */
export class ForbiddenError extends DshPortsError {
  constructor(message, options = {}) {
    super(message, { code: options.code ?? 'cli/forbidden', exitCode: EXIT.FORBIDDEN, details: options.details, cause: options.cause })
  }
}

/** Transport failure: connection refused, socket closed, unparsable response. */
export class NetworkError extends DshPortsError {
  constructor(message, options = {}) {
    super(message, { code: options.code ?? 'cli/network', exitCode: EXIT.NETWORK, details: options.details, cause: options.cause })
  }
}

/** The Host answered, but not with the documented envelope. */
export class ProtocolError extends DshPortsError {
  constructor(message, options = {}) {
    super(message, { code: options.code ?? 'cli/protocol', exitCode: EXIT.NETWORK, details: options.details, cause: options.cause })
  }
}

/** A bounded wait or idle window elapsed. */
export class TimeoutError extends DshPortsError {
  constructor(message, options = {}) {
    super(message, { code: options.code ?? 'cli/timeout', exitCode: EXIT.TIMEOUT, details: options.details, cause: options.cause })
  }
}

/** A remote endpoint returned `{ok:false,error}`; code/exit map straight through. */
export class RemoteError extends DshPortsError {
  /** @param {{code?: string, message?: string, details?: unknown}} failure - Host error envelope. */
  constructor(failure) {
    const code = typeof failure?.code === 'string' && failure.code.length > 0 ? failure.code : 'gateway/internal'
    super(
      typeof failure?.message === 'string' && failure.message.length > 0 ? failure.message : 'remote call failed',
      { code, exitCode: exitCodeForRemoteCode(code), details: failure?.details },
    )
  }
}

/**
 * Map one contract error code to a process exit code.
 *
 * Documented namespace families (contract section 6) are grouped by what a
 * caller can do about them, not by which package raised them.
 *
 * @param {string} code - `namespace/slug` from the Host (or a local `cli/*`).
 * @returns {number} exit code from {@link EXIT}.
 */
export function exitCodeForRemoteCode(code) {
  if (typeof code !== 'string' || code.length === 0) return EXIT.ERROR
  if (code.startsWith('cli/')) {
    if (code === 'cli/usage') return EXIT.USAGE
    if (code === 'cli/auth') return EXIT.AUTH
    if (code === 'cli/timeout') return EXIT.TIMEOUT
    if (code === 'cli/network' || code === 'cli/protocol') return EXIT.NETWORK
    if (code === 'cli/forbidden') return EXIT.FORBIDDEN
    return EXIT.ERROR
  }
  // Gateway-level codes the contract names explicitly.
  switch (code) {
    case 'gateway/bad-request':
    case 'gateway/input-invalid':
    case 'gateway/arguments-invalid':
      return EXIT.USAGE
    case 'gateway/method-unavailable':
      return EXIT.UNAVAILABLE
    case 'gateway/peer-disposed':
    case 'gateway/service-unavailable':
      return EXIT.NETWORK
    case 'gateway/cancelled':
    case 'session/wait-timeout':
      return EXIT.TIMEOUT
    case 'gateway/protocol':
      return EXIT.NETWORK
    case 'remote-access/denied':
      return EXIT.FORBIDDEN
    case 'session/migration-required':
    case 'session/conflict':
    case 'session/agent-busy':
    case 'session/writer-held':
    case 'session/observation-ended':
      return EXIT.CONFLICT
    case 'session/not-found':
      return EXIT.NOT_FOUND
    default:
      break
  }
  // Namespace families share a shape: `<namespace>/<slug>`.
  if (code.endsWith('/not-found') || code.endsWith('/not-found-session')) return EXIT.NOT_FOUND
  if (code.endsWith('/denied') || code.endsWith('/forbidden')) return EXIT.FORBIDDEN
  if (code.endsWith('/timeout') || code.endsWith('/wait-timeout')) return EXIT.TIMEOUT
  if (code.endsWith('/unavailable')) return EXIT.UNAVAILABLE
  if (code.endsWith('/conflict') || code.endsWith('/busy') || code.endsWith('/held')) return EXIT.CONFLICT
  if (code.endsWith('/invalid') || code.endsWith('/bad-request') || code.endsWith('/argument-invalid')) return EXIT.USAGE
  if (code.endsWith('/protocol') || code.endsWith('/transport') || code.endsWith('/disposed')) return EXIT.NETWORK
  return EXIT.ERROR
}
