# CloakBrowser reference and attribution

The Rust contract in this directory was independently implemented against the
public CloakBrowser wrapper API at commit
`8a5dafd5520f003f4ec646589694f1e943ce83b1` (November 29, 2026).
The country-to-locale mapping, persistent seed format, launch precedence and
behavioral reference are adapted from that MIT-licensed source. Preserve this
notice in distributions of the Rust implementation.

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
