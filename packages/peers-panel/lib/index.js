/**
 * Host half: intentionally inert.
 *
 * The browser half (`lib/client.js`) is what the phone's official shell loads;
 * the discovery/proxy endpoints live in the Rust Host (`dsh-host`), not in this
 * Node package. A Loader row must mount a Host plugin, so this no-op keeps the
 * row valid.
 */

/** No Host services are required. */
export const inject = []

/** Nothing to install on the Host side. */
export function apply() {}

export default { name: 'peers', inject, apply }
