# peers-panel

Phone-side 「设备」 panel for the nearby-agent official DSH shell.

- `lib/client.js` — browser half: a `sidebar.panellist` **list** contribution
  (`id: 'peers'`, `label: '设备'`) plus the keyed `main` panel (`key: 'peers'`).
  The panel lists `GET /peers/api/devices`, forces `POST /peers/api/scan`, and
  opens a device's UI in a **same-origin** iframe under
  `/peers/api/proxy/<deviceId>/` (the phone's Rust Host reverse-proxies it; no
  cross-origin iframe and no token in the browser).
- `lib/index.js` — inert Host half; the real endpoints live in the Rust Host
  (`crates/crates/host/src/peers.rs`).
- `tools/embed.mjs` — embeds `lib/client.js` as base64 into
  `crates/crates/host/assets/client-modules.json` (`bundles` + batch URL +
  `boot.entries`) and replaces the desktop-only `dsh-plugin-devices` browser
  half, which has no Host half on the phone and only showed a "missing boot
  data" error there.

Rebuild after editing `lib/client.js`:

```powershell
node tools\embed.mjs
..\..\apps\android\scripts\build-apk.ps1 -Abi arm64,x86_64
```

Caveat: `packages/protocol-cli/tools/capture-client-modules.mjs --live` regenerates the
module table from a live desktop Host and would drop this embedded bundle until
`embed.mjs` runs again.
