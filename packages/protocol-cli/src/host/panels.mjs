/**
 * Phase C: the **degraded panel catalogues**, localized.
 *
 * Phase A/B answered `gateway/method-unavailable` for these endpoints, so the
 * official UI degraded the panels with a red error. Phase C answers each one
 * with a valid, empty-or-static value of the real shape (captured from the live
 * Host in `test/probe-host-c.mjs`), so the panels open normally:
 *
 * | endpoint | answer |
 * |---|---|
 * | `commands/list` | the real six command descriptors (static) |
 * | `skills/list` | the eight installed skill descriptors (static, no host paths) |
 * | `llm/listProviders` | the two registered DeepSeek routes |
 * | `llm/listConfigurableProviders` | the two declared routes |
 * | `schedule/catalog` | `[]` |
 * | `dynamicCordisRunner/inventory` | `[]` |
 * | `dynamicCordisRunner/syncInspectManifest` | `null` |
 * | `account/watch` (stream) | one `snapshot` frame (`signed-out`) then hold |
 * | `terminal/watch` (stream) | one empty set then hold |
 * | `job/list` (stream) | one `{type:'rows',jobs:[]}` then hold |
 *
 * Semantics are missing by design (a local Host has no commands to run, no
 * jobs, no terminals, no account). The shapes are not: the panels render, and
 * no `method-unavailable` reaches the UI.
 */

/**
 * The composer's slash-command catalogue. These are the live Host's own
 * descriptors (shape: `{definitionId,name,description,input?}`); executing one
 * is a conversation message, which the local pipeline echoes.
 */
export const LOCAL_COMMANDS = Object.freeze([
  Object.freeze({ definitionId: '@deepseek-ai/dsh-command-compact', name: 'compact', description: 'Compact older conversation history' }),
  Object.freeze({ definitionId: '@deepseek-ai/dsh-session-log-export', name: 'export', description: 'Download this Session log as a ZIP archive' }),
  Object.freeze({ definitionId: '@deepseek-ai/dsh-command-feedback', name: 'feedback', description: 'Record feedback about this session', input: Object.freeze({ hint: '<text>' }) }),
  Object.freeze({ definitionId: '@deepseek-ai/dsh-command-goal', name: 'goal', description: 'Set or view the goal for a long-running task', input: Object.freeze({ hint: '[<objective>|clear|edit <objective>|pause|resume]', attachments: true }) }),
  Object.freeze({ definitionId: '@deepseek-ai/dsh-permission-presets', name: 'permission', description: 'Switch the permission preset (sandbox mode + approval policy)', input: Object.freeze({ hint: '<preset>' }) }),
  Object.freeze({ definitionId: '@deepseek-ai/dsh-plan-mode', name: 'plan', description: 'Enter or leave plan mode', input: Object.freeze({ hint: '[off|message]', attachments: true }) }),
])

/** `llm/listProviders` — the routes this build registers. */
export const LOCAL_PROVIDERS = Object.freeze([
  Object.freeze({ id: 'deepseek-official', name: 'DeepSeek' }),
  Object.freeze({ id: 'deepseek-account', name: 'DeepSeek Account' }),
])

/** `llm/listConfigurableProviders` — the declared (registered or dormant) routes. */
export const LOCAL_CONFIGURABLE_PROVIDERS = Object.freeze([
  Object.freeze({ provider: 'deepseek-official', displayName: 'DeepSeek', settingsNs: 'llm-deepseek', settingsPath: [] }),
  Object.freeze({ provider: 'deepseek-account', displayName: 'DeepSeek Account', settingsNs: 'llm-deepseek-account', settingsPath: [] }),
])

/** `account/watch`'s opening frame (the live Host's own links). */
export const LOCAL_ACCOUNT_STATE = Object.freeze({
  type: 'snapshot',
  state: Object.freeze({
    status: 'signed-out',
    links: Object.freeze({
      usageUrl: 'https://platform.deepseek.com/usage',
      topUpUrl: 'https://platform.deepseek.com/top_up',
    }),
    attempt: null,
  }),
})

/**
 * The user-invocable skill catalogue (`skills/list`). Names/descriptions come
 * from the live Host's installed skills; absolute `path` values are omitted on
 * purpose (optional per the wire schema) so the static answer carries no host
 * paths.
 */
export const LOCAL_SKILLS = Object.freeze([
  Object.freeze({ name: 'android-dev', description: 'Build Android apps with the wslc image (Rust JNI .so and APK/AAR via Gradle).', modelInvocable: true }),
  Object.freeze({ name: 'diagnose-windows-sandbox-acl', description: 'Use on Windows for unexpected DSH sandbox access denials: workspace writes or listing fail, or an ordinarily readable path cannot be read.', modelInvocable: true }),
  Object.freeze({ name: 'dsh-doc', description: 'Use when a task needs facts about DeepSeek Harness (DSH) itself, such as how a feature, setting, plugin, agent preset, tool, or Cordis API of the running installation works; and when upgrading a plugin or profile to a newer DSH release.', modelInvocable: true }),
  Object.freeze({ name: 'office', description: 'Create or edit Office files; inspect Office files and PDFs. Load before rendering, conversion, or recalculation.', modelInvocable: true }),
  Object.freeze({ name: 'office-docx', description: 'Create, read, edit, and validate Word documents (.docx).', modelInvocable: true }),
  Object.freeze({ name: 'office-pptx', description: 'Create, read, edit, and validate PowerPoint presentations (.pptx).', modelInvocable: true }),
  Object.freeze({ name: 'office-xlsx', description: 'Read, create, edit, and validate Excel workbooks, data, and formulas (.xlsx).', modelInvocable: true }),
  Object.freeze({ name: 'rust-dev', description: 'Build ordinary Rust projects with the wslc images (glibc native, musl static, extra cross targets).', modelInvocable: true }),
])

/**
 * Unary panel endpoints and their answers.
 * @type {Record<string, (args: Record<string, unknown>) => unknown>}
 */
const UNARY = Object.freeze({
  'commands/list': () => LOCAL_COMMANDS,
  'skills/list': () => ({ skills: LOCAL_SKILLS }),
  'llm/listProviders': () => LOCAL_PROVIDERS,
  'llm/listConfigurableProviders': () => LOCAL_CONFIGURABLE_PROVIDERS,
  'schedule/catalog': () => [],
  'dynamicCordisRunner/inventory': () => [],
  'dynamicCordisRunner/syncInspectManifest': () => null,
})

/** Stream panel endpoints realized locally. */
export const PANEL_STREAMS = Object.freeze(new Set([
  'account/watch',
  'terminal/watch',
  'job/list',
]))

/** Unary panel endpoints realized locally. */
export const PANEL_UNARY = Object.freeze(new Set(Object.keys(UNARY)))

/**
 * @param {string} method
 * @param {Record<string, unknown>} args
 * @returns {{handled: boolean, value?: unknown}}
 */
export function panelCall(method, args) {
  const handler = UNARY[method]
  if (handler === undefined) return { handled: false }
  return { handled: true, value: handler(args ?? {}) }
}

/**
 * @param {AbortSignal|undefined} signal
 * @returns {Promise<void>}
 */
function hold(signal) {
  return new Promise((resolve) => {
    if (signal?.aborted === true) {
      resolve()
      return
    }
    signal?.addEventListener('abort', () => resolve(), { once: true })
  })
}

/**
 * Build the local stream factory for one panel endpoint. Every stream sends its
 * opening value (whole-set semantics) and then stays open until cancelled -
 * exactly what the official panels expect from a watch stream.
 * @param {string} endpoint
 * @returns {(args: Record<string, unknown>, context: {signal: AbortSignal}) => AsyncGenerator<unknown, void, undefined>}
 */
export function panelStream(endpoint) {
  if (endpoint === 'account/watch') {
    return async function* accountWatch(_args, { signal }) {
      yield LOCAL_ACCOUNT_STATE
      await hold(signal)
    }
  }
  if (endpoint === 'terminal/watch') {
    return async function* terminalWatch(_args, { signal }) {
      yield []
      await hold(signal)
    }
  }
  if (endpoint === 'job/list') {
    return async function* jobList(_args, { signal }) {
      yield { type: 'rows', jobs: [] }
      await hold(signal)
    }
  }
  return async function* unsupported(_args, { signal }) {
    await hold(signal)
  }
}
