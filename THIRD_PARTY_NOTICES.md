# Third-party notices

This repository's own code is MIT-licensed; see [LICENSE](LICENSE). The
components below keep their own licenses. Nothing here is relicensed.

## DeepSeek Harness official Web UI assets

- **What**: the official DeepSeek Harness Web shell (`dist/**`) and the client
  modules (`lib/client.js`) that the Android app renders inside its WebView.
- **License**: MIT, Copyright (c) 2026 DeepSeek.
- **How it is shipped**: not vendored in this git tree. `apps/android/scripts/extract-official-dist.ps1`
  extracts the assets at build time from a locally installed DeepSeek Harness
  (`resources/app.asar`) into the APK assets. Building or redistributing an APK
  that contains them requires keeping the MIT notice below together with the
  assets. The official distribution also bundles third-party work under its own
  `THIRD_PARTY_NOTICES.md` (for example KaTeX, MIT, and the Montserrat font,
  SIL OFL 1.1); that notice must travel with the extracted assets.
- **Upstream**: <https://github.com/deepseek-ai/deepseek-harness>

```text
MIT License

Copyright (c) 2026 DeepSeek

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

## zxing-core

- **What**: QR-code scanning used by the Android pairing screens.
- **License**: Apache License 2.0.
- **How it is shipped**: resolved by Gradle from the Maven coordinate
  `com.google.zxing:core:3.5.3` (`apps/android/app/build.gradle`). No jar is
  vendored in this repository. Redistributing an APK keeps the Apache-2.0
  notice and license text; see <https://github.com/zxing/zxing> and
  <https://www.apache.org/licenses/LICENSE-2.0>.

## EasyTier

- **What**: mesh/VPN networking used to make phones and computers reachable to
  each other (`tun1`, `10.144.0.0/24`, port `17873`).
- **License**: Apache License 2.0 (upstream project).
- **How it is shipped**: an **external program**, installed and run by the user.
  It is not bundled, linked, or redistributed by this repository or by the APK.
  See <https://github.com/EasyTier/EasyTier>.

## Node.js / Rust dependencies

Rust crates and Node packages are consumed through their normal package
managers (`Cargo.lock`, npm) and keep their upstream licenses. The direct
runtime dependencies are `serde`, `serde_json`, `reqwest` (rustls), `russh`,
`russh-sftp`, `tokio`, `rustls`, `webpki-roots`, `jni` for Rust and no runtime
npm dependencies for the packages in `packages/`.
