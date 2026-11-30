# CloakBrowser reference and attribution

The Rust contract in this directory was independently implemented against the
public CloakBrowser wrapper API at commit
`8a5dafd5520f003f4ec646589694f1e943ce83b1` (November 29, 2026).
The country-to-locale mapping, persistent seed format, launch precedence and
behavioral reference are adapted from that MIT-licensed source. Preserve this
notice in distributions of the Rust implementation.

The complete public wrapper, adapter, human-input, integration and tooling source
is retained unmodified in `compat/upstream`. `compat/manifest.json` records all
249 imported source files and their original Git blobs and SHA-256 hashes. The
retained source uses the MIT license below; its browser binary has the separate
original terms in `compat/upstream/BINARY-LICENSE.md`.

## Playwright storage interoperability

`src/storage_script.js` adapts the IndexedDB storage collector, restorer and
structured-value codec from Microsoft Playwright 1.65.0. The acquired package
was verified against the SHA-512 integrity value in the pinned upstream
JavaScript lockfile. Microsoft Playwright is licensed under Apache-2.0. Preserve
`licenses/PLAYWRIGHT-APACHE-2.0.txt` and `licenses/PLAYWRIGHT-NOTICE.txt` with this
adapted source. The Rust schema and integration make explicit where browser
JavaScript is used to access the browser's IndexedDB API.

The empty-file-selection behavior in `src/automation.rs` also uses Playwright
1.65.0's `setInputFiles` behavior as a compatibility reference. Its DOM operation
is independently written: assign an empty `DataTransfer` file list and dispatch
the corresponding input/change events.

Other Rust, Python, Node and .NET dependencies keep their individual licenses.
In particular, the Windows no-replace publication helper uses pinned
`renamest` 0.1.3 (MIT OR Apache-2.0); the owned-process wrapper uses pinned
`process-wrap` 11.0.0. Dependency lockfiles identify the exact selected versions.

No proprietary CloakBrowser binary or Chromium patches are included. A separately
installed external engine retains its own license. The Rust control plane does
not make a C++ browser engine Rust or establish its fingerprint behavior.

## CloakBrowser MIT license

Copyright (c) 2026 CloakHQ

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
