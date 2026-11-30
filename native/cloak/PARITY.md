# Functional coverage and Rust conversion

Reference: [CloakBrowser 0.7.3 at commit
8a5dafd5520f003f4ec646589694f1e943ce83b1](https://github.com/CloakHQ/CloakBrowser/tree/8a5dafd5520f003f4ec646589694f1e943ce83b1).

The owner's current scope permits retaining components before their Rust
conversion and excludes end-user distribution. This implementation therefore
provides three explicit paths: native Rust control APIs, the complete retained
upstream SDK/tool surface, and a caller-supplied Cloak engine for its engine-level
behavior. The existing Servo desktop remains a separate native integration.

## Complete public component preservation

`compat/upstream` contains all **249 tracked source, test, build, documentation and
configuration files** from the pinned reference. Each file is unchanged and
identified by its original Git blob, SHA-256 and byte count in
`compat/manifest.json`. The original documentation images are retained too.
The original MIT and binary-license notices are retained. No executable feature
or SDK integration was omitted because it is not Rust yet.

`noxviola-cloak compat verify` checks the snapshot. The Rust driver also verifies
it before invoking Python, the original server, diagnostics, the Widevine helper,
the built JavaScript CLI or the .NET CLI. Library users can use the complete
retained Python/JavaScript/.NET packages directly. See `compat/README.md`.

## Feature-to-implementation map

| Reference feature | Native Rust implementation | Retained complete behavior / conversion milestone |
| --- | --- | --- |
| Headless/headed and explicit executable launch | `runtime.rs`, typed options and CLI; cancellation and owned cleanup | Original launch families in all three SDKs; R1 |
| Sync/async context and persistent-context APIs | Managed browser, Context and blocking facade; profile leases | Exact returned Playwright/Puppeteer/.NET object surfaces; R1 |
| Fingerprint seeds and option precedence | Stable `.cloakbrowser-seed`, raw/typed merging, all 21 public fingerprint switches | Effect supplied by selected Cloak engine; R6 |
| Engine extras | Raw flags, FakeShadowRoot and license-routing switches | Selected engine's closed-shadow and routing implementation; R6 |
| Profile isolation and portable native storage | Shared process lease, safe session storage, actual Servo storage-root selection | Full rendered desktop and native-engine qualification; R7 |
| Authenticated HTTP/HTTPS/SOCKS proxy | Rust gateway for stock Chromium; native proxy argument for selected Cloak | Cloak's UDP ASSOCIATE, QUIC, transparent proxy and DNS path retained; R6 |
| GeoIP and WebRTC auto | Proxy-aware exit lookup, local MMDB, explicit override precedence, compatible timeout environment | Original database acquisition and refresh; R4 |
| Context geometry and presentation | Viewport, screen, scale, touch/mobile, media preferences, locale and timezone | All additional SDK context options remain available through retained SDKs; R1 |
| Context policy and authentication | Permissions, geolocation, headers, offline, JS, HTTPS errors, CSP, service workers and origin-scoped HTTP credentials | Complete original SDK options; R1 |
| Cookies and authenticated session state | Cookies, localStorage, opt-in IndexedDB schema/codec and context restore | Complete original SDK storage-state methods; R1 |
| Native page/locator actions | Navigation, evaluation, screenshots/PDF, input, CSS queries, selection, focus, visibility/state waits and action methods | Full selectors, frames/OOPIF, element handles, SDK object identity/delegation; R1 |
| Request, routing and observation APIs | Raw CDP and event subscriptions | Original API request contexts, routing/interception, workers, downloads, tracing, HAR and video; R1 |
| Human input | Seeded Fitts/Bézier planner, click/key/wheel timing, presets, cancellation-safe CDP dispatch | Complete per-call configuration, actionability, frame/locator/element-handle interception and all SDK actions; R2 |
| License lookup and denial handling | Parameter/environment/cache precedence, replacement environment, unique status file, pre/post-CDP guards, typed denial codes and cleanup | Original validation, tier/session reporting, key claim, login/logout; R3 |
| Binary/channel/version resolution | Explicit caller binary and compatible executable environment variable; original Noxviola signed-artifact verifier | Complete upstream stable/preview/account-aware resolver, vendor checksum protocol and cache tools; R3 |
| Widevine and diagnostics | Existing CDM discovery/hints, redacted local info/doctor and explicit GeoIP diagnostics | Original acquisition helper, font/system checks and account-aware diagnostics; R3/R4 |
| CDP pool and discovery | Lazy isolated sessions, concurrent launch deduplication, bounded relay, host/origin/token checks, close receipts | Exact original server query/default/forwarded-URL semantics and daemon idle exit; R5 |
| Remote-client target initialization | Recursive autoattach, settings before author scripts, storage once per context, hidden helper targets and client-ID preservation | Original server also retained as executable command; R5 |
| Framework integrations | Standard CDP endpoint and native Rust APIs | All Browser Use, LangChain, Crawl4AI, Crawlee, Scrapling, Selenium, undetected-chromedriver, agent-browser, Stagehand and Lambda sources; R5 |
| Development/deployment tooling | Rust CLI, source verifier and hosted platform workflow | Docker, entrypoint/Xvfb, Nix, Lambda, original tests and build metadata; R5 |
| Source-patched fingerprint engine | Explicit caller-owned Cloak integration; native proxy and option paths preserved | Engine behavior comes from that executable until Rust engine replacement passes R6 |
| End-user distribution | Outside the owner's current scope | Excluded; no signed public browser release is asserted |

The full milestone definitions and acceptance criteria are in
`compat/conversion-milestones.json`. A replacement does not remove its retained
component until that component's complete behavior is accepted.

## Engine conversion specification

The public reference contains wrappers, tooling and tests. Its separately
licensed Chromium executable supplies the described 87 source patches; those
patch implementation sources are not in this repository. The selected external
engine carries these behaviors now. R6 tracks their Rust replacement:

| Surface | Required replacement behavior |
| --- | --- |
| Canvas, WebGL and GPU | Stable seed-dependent output, coherent vendor/renderer/capabilities, extensions and pixel readback |
| Audio and fonts | Stable fingerprint behavior, persona-compatible enumeration/measurement, preserved media quality |
| Hardware and screen | Consistent concurrency, memory, platform/version, display/window/taskbar, pixel ratio and touch values |
| Navigator and automation | Coherent webdriver/plugins/chrome object, UA/client hints, CDP exposure and input behavior |
| WebRTC and network timing | Explicit/automatic egress identity, verified ICE routes and consistent timing without broken API semantics |
| TLS and HTTP | Measured protocol/fingerprint behavior across the complete network path |
| Storage | Portable cookies, quota behavior, actual isolation and durable recovery |
| Proxy and DNS | Native UDP/QUIC, transparent proxy and DNS/DoH behavior across engine requests |
| Speech, shadows and browser controls | Voice enumeration/synthesis, closed-shadow control, search and third-party-cookie options |
| Extensions and media | Real extension APIs, authorized CDM integration and playback |

R7 also tracks the existing Servo stack's non-Rust dependencies, including
SpiderMonkey and platform media/graphics components. Rust orchestration does
not change the implementation language of an external engine.

## Native defaults and exact upstream behavior

The native API keeps sandboxing enabled unless explicitly disabled, preserves a
corrupt seed instead of replacing it, and keeps simulated typos opt-in. The
retained adapters preserve the exact upstream defaults. These differences are
visible choices, not silently discarded features.

The native server rejects unsupported context fields and client-only base-URL
metadata instead of accepting settings it cannot apply. The retained SDKs and
original server remain available for the full upstream option surface. Native
info/doctor distinguishes discovering a key from validating its entitlement.

## Evidence and gates

Source commit `894d0014c554f70143d0b2bdf5f9a8521ea03b8f` passed all seven jobs in
[hosted run 46329060308](https://github.com/Herbertofury/Noxviola/actions/runs/46329060308).
Native contracts passed on Linux (218), macOS (214) and Windows (172), along with
strict Clippy, formatting and optimized builds on each host. All 11 actual
Chrome workflows passed. The retained Python, JavaScript and .NET suites passed
779, 556 and 523 tests respectively; their explicitly skipped engine-dependent
cases are separately recorded.

`VALIDATION.md` and `validation/hosted-894d0014.json` record actual test/build
results and job links. Native wire and process fixtures verify the contracts
they exercise; stock Chrome qualifies the named browser workflows.
Licensed-engine and native rendered-desktop qualification remain separate
conversion acceptance categories.

`parity.json` keeps source preservation, native implementation, external engine
behavior and acceptance distinct. `compat verify` is the source integrity gate.
The stricter `parity --require-complete` gate additionally requires the final
native engine and conversion acceptance; preserving SDK source does not silently
turn that strict native qualification into a pass. No universal detection score
or live service bypass result is inferred from code or fixture tests.

## Primary implementation references

- [Launch/context APIs](compat/upstream/cloakbrowser/browser.py)
- [Python exports](compat/upstream/cloakbrowser/__init__.py)
- [Fingerprint/configuration](compat/upstream/cloakbrowser/config.py)
- [Human behavior](compat/upstream/cloakbrowser/human)
- [CDP server](compat/upstream/bin/cloakserve)
- [Account and license clients](compat/upstream/cloakbrowser/license.py)
- [Binary resolver](compat/upstream/cloakbrowser/download.py)
- [JavaScript SDK](compat/upstream/js/src)
- [.NET SDK](compat/upstream/dotnet/src)
- [Integration examples](compat/upstream/examples/integrations)
