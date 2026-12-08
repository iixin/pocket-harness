# dsh-mobile-bridge

One DSH bundle for the nearby-agent desktop features that used to be four
separate profile rows (`mobile-gateway`, `devices`, `phone-bridge`,
`session-link`).

## What it contributes

| Half | Capability |
|---|---|
| Host `17872` | agentd-compatible HTTP+SSE projection of DSH sessions, `/auth`, `/pair`, pairing store, diagnostics, optional reverse proxy of the official shell (`desktopUiProxy`) |
| Host `17873` | Mesh identity listener: token-free `GET /api/device`, `POST /api/pair/claim`, everything else forwarded to `17872` |
| Host `17874` | Device discovery/pairing/session broker used by the sidebar panel |
| Client | 「设备」 sidebar panel and conversation view, two Android WebView composer buttons, and the `?session=<id>` deep link |

## Configuration

One `config` object, three sections (`dataDir`, `gateway`, `devices`). Defaults
match the old profile rows. See `cordis.patch.yml` for every key.

## Upgrade from the split installation

The first mount copies a legacy `mobile-gateway` / `devices` `token`,
`pairing.json` and `devices.json` into this bundle's `data/` when the
destination file is missing, so existing phones keep their pairing.

## Distribution

The phone's Rust Host serves this package at `GET /dist/bundle.tgz`; see
`INSTALL.md` for the one-command install and the pairing steps.
