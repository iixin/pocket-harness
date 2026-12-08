# Mobile bridge

`dsh-mobile-bridge` merges the four desktop plugins that powered the
nearby-agent phone experience into one bundle.

## Surfaces

- **Session gateway** (`127.0.0.1:17872`): the agentd-compatible HTTP+SSE API
  the phone's old SPA speaks, `/auth` token→cookie exchange, `/pair` with
  per-device tokens, `/api/health`, `/api/diagnostics`, and an opt-in reverse
  proxy of the official desktop shell (`desktopUiProxy`).
- **Mesh identity** (`0.0.0.0:17873`): token-free `GET /api/device` plus
  `POST /api/pair/claim`; every other path is forwarded to the gateway so a
  paired phone can load the desktop shell over the mesh.
- **Device broker** (`127.0.0.1:17874`): scans `10.144.0.0/24:17873`, pairs
  with a 6-digit code, lists sessions, replays history, sends prompts and
  relays the live SSE stream. It backs the 「设备」 sidebar panel.
- **Browser bundle** (`lib/client.js`): the device sidebar panel, the two
  Android WebView composer buttons (全部会话 / 手机设置), and `?session=<id>`
  selecting a Session through `uiWorkspace.openSession`.

## Configuration

A single profile row with one `config` object:

```yaml
config:
  dataDir: './data'
  gateway:
    listenPort: 17872
    desktopUiProxy: true
    peersListenPort: 17873
    peersName: yixin
  devices:
    listenPort: 17874
    subnet: '10.144.0.0/24'
```

`dataDir` is shared: the gateway token file, `pairing.json` and
`devices.json` all live there, so the phone and the panel use one secret.

## Upgrade path

On mount, a missing `data/token`, `data/pairing.json` or `data/devices.json`
is copied from a sibling `mobile-gateway` / `devices` data directory when it
exists. Existing pairings therefore survive the consolidation.

## Distribution

The phone APK ships this package under `assets/dist/`; its Rust Host exposes it
at `GET /dist/manifest.json`, `GET /dist/bundle.tgz` (Bearer required) and
`GET /dist/install.md`. `INSTALL.md` in this package is the same guide.

## Revocation

There are two independent credentials in a pairing:

- the **desktop token** minted by `POST /api/pair/claim` and held by the phone;
- the **phone token/code** minted by the phone's Rust Host (`files/rhost`) and
  held by the desktop.

Desktop revocation:

- `POST /pair/revoke` (desktop page, loopback Host header only) revokes every
  row, rotates the 6-digit code and closes open SSE streams;
- `POST /api/pair/revoke {id}` revokes one device; `{all:true}` is equivalent to
  `/pair/revoke`;
- `/pair` renders a 「吊销全部」 button and a per-device 「解除」 button.

Phone revocation (`设置 → 解除配对所有设备`):

- `agentd` rotates the long-term mesh token in memory (`SettingsStore.resetPairing`),
  so the old bearer is rejected on the very next request;
- the Rust Host's `POST /__host/pair/reset` empties `files/rhost/peers.json`,
  rejects every browser cookie issued before the reset, and rotates the code
  used by `GET /?token=` and `/dist/bundle.tgz`.

Both directions were exercised against the real device and the running desktop
process; see `<工作区>\dispatch\revoke\`.

## Platform notes

`docs/PLATFORMS.md` lists the Windows/macOS/Linux audit, the platform-injected
default data directory, permission semantics and the items that still need a
real OS to verify.

## Limitations

- Desktop-only: the row is gated on `process.versions.electron`.
- `webRoot` only matters when `desktopUiProxy` is off; the bundle ships no SPA.
- Discovery needs the EasyTier mesh; on an emulator use
  `adb forward tcp:17873 tcp:17873` (the scanner also probes loopback).
