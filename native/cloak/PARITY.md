# CloakBrowser parity contract

Reference: [CloakHQ/CloakBrowser at
8a5dafd5520f003f4ec646589694f1e943ce83b1](https://github.com/CloakHQ/CloakBrowser/tree/8a5dafd5520f003f4ec646589694f1e943ce83b1),
wrapper 0.7.3, inspected November 29, 2026. The complete target remains literal
feature parity implemented in Rust. This checkpoint is **not full parity**.

## Evidence rules

1. A typed configuration field establishes configuration support only.
2. A generated engine switch does not implement the corresponding engine patch.
3. A local protocol/proxy fixture establishes that tested transport contract.
4. A real Chromium run establishes the tested external CDP workflow; it does not
   establish native Servo compatibility or a Rust rendering engine.
5. A detection service result must identify engine build, test, time and result.
   No reCAPTCHA score, Cloudflare result, TLS equivalence or universal detection
   pass is claimed by this change.
6. `parity --require-complete` remains failing until all required engine and
   end-to-end acceptance rows are closed with evidence.

## Control and product coverage

| Reference behavior | Rust implementation | Remaining acceptance or work |
| --- | --- | --- |
| Headless/headed launch; explicit binary; lifecycle | `runtime.rs`, CLI `run` | Run process cancellation, shutdown and persistence tests on hosted browser; Windows/macOS runtime qualification |
| Context and persistent-context convenience | `ManagedBrowser`, `Browser`, `Context` | Full upstream Playwright API/drop-in language bindings are not implemented |
| Sync and async APIs | Async Rust, dedicated blocking Browser/Context/Page/Locator facade and CLI | Real browser acceptance of both Rust execution models; upstream language bindings remain separate |
| Persistent seed and override precedence | `profile.rs`, `config.rs`; `.cloakbrowser-seed` interoperability | Stored seed does not alter native fingerprint surfaces |
| Stable identity and profile ownership | Exclusive OS lease, atomic seed publication, strict path/name checks | Native browser-observed site-storage isolation and migration qualification |
| Portable native profiles | Real Servo storage/session directory selected at startup; legacy default retained | Full rendered native browser acceptance remains open |
| HTTP/HTTPS/SOCKS5 proxies and auth | Native Rust gateway, remote SOCKS DNS, verified HTTPS, explicit bypass | Browser HTTP/HTTPS/WebSocket/WebRTC path verification and per-context proxy qualification |
| GeoIP and explicit locale/timezone precedence | On-demand exit query through proxy, local MMDB reader, country mapping | Real licensed MMDB dataset fixture and live proxy egress validation |
| Explicit and automatic WebRTC IP | Validated engine requirement and shared resolved exit IP | Native ICE/WebRTC implementation and leak-observation tests |
| Context cookies and localStorage import/export | Actual CDP storage APIs and one-time origin initialization | Full IndexedDB storage-state parity and encrypted/native session migration |
| Persistent browser storage | Owned real engine profile with graceful shutdown | Cookies, service worker, IndexedDB, cache and history across real restarts |
| Extensions | Manifest/path validation and external-engine loading switches | Chrome extension API implementation and native Servo compatibility; real restart/extension test |
| Permissions, headers, viewport, locale, timezone, geolocation, media preferences | Typed options and real CDP application on new pages | Renderer-specific coherence, per-context failure isolation and all Playwright context options |
| Human mouse, clicks and drag primitives | Seeded Bézier/Fitts-law plans, real timed CDP dispatch | Additional real-element/frame/drag acceptance and detection-service measurement |
| Human keyboard | Key rollover, modifiers, Unicode, corrected optional typos; cancellation release | Every layout/IME/platform and upstream keyboard override combination |
| Human wheel scrolling | Native notches, exact-total remainder mode, timed wheel dispatch | Full automatic nested-scroller actionability and upstream locator pipeline |
| Locators and isolated-world DOM operations | CSS reads/actions, strict element count and actionability | Role/text/test-ID locators, complete frame chaining and all Playwright methods |
| CDP transport | Concurrent request IDs, session routing, deadlines, bounded events with explicit lag | Protocol interop with every named upstream client |
| Multi-profile CDP service | Rust pool, discovery, authenticated WebSocket forwarding, explicit close, optional idle timer, cleanup receipts and capacity quarantine | Real process pool/Playwright/Puppeteer integration; raw-CDP page defaults are explicitly rejected until a target attachment bridge exists |
| Version/channel/platform and authenticity | Signed version/platform-bound original Noxviola artifact manifest | Production Noxviola release service, trusted release key and published signed artifacts |
| Artifact extraction/cache integrity | Staged verified installation, budgets, complete signed content verification | Real native release bundle and restore/install acceptance on all OS targets |
| Install/update/info/cache management | Verify/install/info CLI; no silent background work | Release-channel discovery, update policy and reviewed cache cleanup CLI |
| Licensing and paid-tier routing | External binary/license remains caller-owned | No Cloak account acquisition or entitlement bypass; original Noxviola needs no Cloak license |
| Widevine and font diagnostics | No proprietary media module bundled | Host CDM integration, font/persona validation and media acceptance |
| Packaging | Rust CLI workflow for Linux/Windows/macOS | Native desktop packages, ARM runners, Docker/Nix/Lambda and signed end-user releases |

## Engine behavior still required

The upstream repository supplies MIT wrappers and a separate proprietary
Chromium binary; the 87 claimed Chromium patch sources are not present there.
The reference distinguishes source patches from JavaScript shims. Noxviola must
implement and test these inside its selected native engine before claiming parity:

| Surface | Required observed behavior |
| --- | --- |
| Canvas | Deterministic seed-dependent pixel results with context/API coherence |
| WebGL/GPU | Vendor/renderer/capabilities, supported extensions and readback noise coherence |
| Audio | Stable audio fingerprint perturbation without broken media or sample corruption |
| Fonts | OS/persona-compatible enumeration, fallback, rendering and measurement |
| Hardware | Hardware concurrency, device memory, platform and platform-version consistency |
| Screen/window | Inner/outer/display/taskbar dimensions, device pixel ratio and touch coherence |
| Navigator/automation | Webdriver/plugins/chrome object, UA/client hints, CDP exposure and input behavior |
| WebRTC | Explicit/automatic egress identity with ICE candidate and route verification |
| Network timing | Seeded timing behavior without violating browser API semantics |
| TLS/HTTP | Measured supported protocol/TLS fingerprint equivalence for the complete request path |
| Storage | Quota reporting, portable cookies, actual session isolation and durable recovery |
| Proxy/DNS | Transparent proxy and DNS/DoH behavior across all engine network paths |
| Speech | Persona-appropriate voice enumeration and synthesis |
| Shadow DOM | Configurable access equivalent to upstream's closed-shadow-root support |
| Search/cookies | Default/custom search, third-party-cookie controls and native browser UI integration |

The existing Servo dependency also uses non-Rust components such as SpiderMonkey
and platform media/graphics libraries. A claim that the entire browser stack is
literally pure Rust needs a dependency/engine replacement qualification, not a
different label on those existing components.

## Deliberate behavior differences

- Sandboxing is enabled by default. `--no-sandbox` is an explicit environment
  option and is never an implicit stealth shortcut.
- A corrupt persisted fingerprint seed is preserved and reported as an error.
  It is not silently replaced with a new identity.
- Invalid signatures, mismatched versions, tampered cached support files and
  unsupported engine capabilities fail visibly.
- No background update polling is introduced. Idle server expiry, when enabled,
  uses an activity-triggered one-shot timer.
- Locale/timezone emulation on a stock external CDP browser is distinguished
  from Cloak's source-level engine behavior.
- Unknown requested context options survive parsing and are rejected by an
  adapter that cannot apply them; unknown launch fields fail parsing.

## Reproducible validation

```sh
cargo test --locked --all-targets
cargo clippy --locked --all-targets -- -D warnings
cargo fmt --all -- --check
cargo test --locked --no-default-features --lib --test profile_contract --test native_profile_contract --test native_session_contract
NOXVIOLA_TEST_BROWSER=/path/to/isolated/chrome cargo test --locked --tests -- --ignored --nocapture --test-threads=1
```

Local browser execution in the development container encountered an OS-level
`socket() failed: Operation not permitted` before Chrome created its endpoint.
That run supplies no browser acceptance evidence. The runtime suite is also
provided as a GitHub Actions job; its exact result must be recorded rather than
assuming success from the workflow file.

## Primary source links

- [Launch and context implementation](https://github.com/CloakHQ/CloakBrowser/blob/8a5dafd5520f003f4ec646589694f1e943ce83b1/cloakbrowser/browser.py)
- [Profile seeds and argument defaults](https://github.com/CloakHQ/CloakBrowser/blob/8a5dafd5520f003f4ec646589694f1e943ce83b1/cloakbrowser/config.py)
- [Human input engine](https://github.com/CloakHQ/CloakBrowser/blob/8a5dafd5520f003f4ec646589694f1e943ce83b1/cloakbrowser/human/engine.py)
- [CDP pool/server](https://github.com/CloakHQ/CloakBrowser/blob/8a5dafd5520f003f4ec646589694f1e943ce83b1/bin/cloakserve)
- [Artifact verification and download](https://github.com/CloakHQ/CloakBrowser/blob/8a5dafd5520f003f4ec646589694f1e943ce83b1/cloakbrowser/download.py)
- [GeoIP behavior](https://github.com/CloakHQ/CloakBrowser/blob/8a5dafd5520f003f4ec646589694f1e943ce83b1/cloakbrowser/geoip.py)
- [Binary license and wrapper distinction](https://github.com/CloakHQ/CloakBrowser/blob/8a5dafd5520f003f4ec646589694f1e943ce83b1/BINARY-LICENSE.md)
