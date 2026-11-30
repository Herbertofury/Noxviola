# Noxviola Rust browser automation

`noxviola-cloak` is the Rust implementation of Noxviola's browser automation,
identity, proxy, input and engine-control layer. It builds on the existing
native browser branch and includes a checksum-verified compatibility bundle
that preserves every public functional component from CloakBrowser 0.7.3.

Use the native Rust API for implemented Rust workflows and the retained Python,
JavaScript or .NET adapters for the complete upstream SDK surface. The selected
external engine is explicit. The caller supplies Cloak Chromium and its normal
license when choosing its source-patched engine behavior. Existing Servo storage
integration remains available independently.

[PARITY.md](PARITY.md) maps features to their working implementation paths;
[compat/README.md](compat/README.md) documents the retained adapters. Each
replacement is tracked in
[compat/conversion-milestones.json](compat/conversion-milestones.json).
End-user distribution is excluded from this task.

[VALIDATION.md](VALIDATION.md) records the passed Linux, Windows and macOS gates,
all 11 real-browser workflows, retained SDK suites and conversion acceptance
criteria. The exact qualified source and job records are in
[validation/hosted-894d0014.json](validation/hosted-894d0014.json).

## Build and run

Rust 1.100.1 is pinned in `rust-toolchain.toml`. The native Rust API and commands
do not require Python, Node, Electron or .NET. Explicit `compat` commands use the
corresponding installed interpreter or SDK.

```sh
cargo +1.100.1 build --locked --release --manifest-path native/cloak/Cargo.toml
cargo +1.100.1 test --locked --manifest-path native/cloak/Cargo.toml
cargo +1.100.1 run --locked --manifest-path native/cloak/Cargo.toml -- --help
```

The executable is `native/cloak/target/release/noxviola-cloak` (`.exe` on Windows).
Its JSON outputs are suitable for agent/CLI integrations. Nothing polls for
browser or artifact updates in the background.

```sh
noxviola-cloak profile --root ./noxviola-data/profiles --name work
noxviola-cloak plan --config launch.json
noxviola-cloak info --executable /path/to/selected/browser
noxviola-cloak compat verify
noxviola-cloak parity
```

`parity` reports separate native, retained-source and external-engine coverage.
`parity --require-complete` additionally enforces the final native-engine
conversion and acceptance gate. `compat verify` verifies that every retained
source file matches the pinned upstream snapshot.

## Complete retained SDK and tool surface

The preserved source includes all Python, JavaScript/Playwright,
JavaScript/Puppeteer and .NET launch APIs, human-action wrappers, SDK delegation,
account/resolver tools, GeoIP acquisition, media helpers, CDP service, integration
examples, deployment metadata and original tests. Nothing is dropped because its
Rust conversion is a later milestone.

```sh
noxviola-cloak compat --interpreter /path/to/venv/python python info --quick --json
noxviola-cloak compat --interpreter /path/to/venv/python serve --help
noxviola-cloak compat js --help
noxviola-cloak compat dotnet --help
```

The complete source and language build commands are in
[compat/README.md](compat/README.md). The Rust driver verifies the source hashes,
passes arguments without a shell and supervises the retained command's process
lifetime. Credentials and browser binaries are supplied through the normal
upstream mechanisms; they are not embedded in the snapshot.

## One-shot browser jobs

Select an engine explicitly. `chromium` is for ordinary CDP compatibility and
runtime testing. It refuses source-level fingerprint requirements it cannot
implement. `cloak-chromium` uses a separately installed lawful Cloak binary; its
license and C++ implementation remain external to Noxviola.

```sh
noxviola-cloak run --engine chromium --executable /path/to/chrome \
  --url https://example.com --screenshot ./capture.png --pdf ./capture.pdf

noxviola-cloak run --engine chromium --executable /path/to/chrome \
  --profile ./noxviola-data/profiles/work --config launch.json \
  --url https://example.com --storage-state-out ./work-state.json
```

Without `--profile`, the actor creates a disposable session directory and
removes it after the process exits. Named directories and all pre-existing
profile contents are preserved. A process-lifetime OS lock prevents two
Noxviola sessions writing the same profile at once. Explicit close, failed
startup, cancellation and Drop all have a managed cleanup path.

Shutdown receipts name their termination scope. Unix launches own a separate
process group and keep its leader identity reserved while verifying that group;
processes that deliberately leave the group are outside that guarantee.
Windows launches use an atomically assigned Job Object and wait for its active
process count to reach zero. An unverifiable shutdown retains the profile lease
and reports uncertainty instead of allowing another writer to reuse it.

Screenshots and PDFs use create-new semantics: an existing output is not
silently overwritten. Treat exported storage state as sensitive account data.
The CLI's launch receipt omits proxy credentials and reports that external
engine fingerprint parity is unverified.

### Example configuration

```json
{
  "headless": true,
  "stealth_args": false,
  "timezone": "America/Denver",
  "locale": "en-US",
  "context": {
    "viewport": {"width": 1440, "height": 900},
    "color_scheme": "dark",
    "reduced_motion": "reduce"
  }
}
```

Proxy may be a URL string or an object with `server`, `username`, `password`,
and `bypass`. The Rust gateway supports HTTP, HTTPS and SOCKS5 upstream proxies,
including authenticated SOCKS5 with remote DNS. This gateway keeps credentials
off the stock Chromium command line. A selected Cloak engine instead receives
its normalized native proxy argument, preserving its authenticated proxy,
SOCKS5 UDP/QUIC and transparent-proxy implementation. Prepared plans and receipts
remain redacted. HTTPS upstream certificates and hostnames are verified;
failure never silently switches to a direct connection. Chrome's documented
proxy bypass behavior still applies to explicitly bypassed destinations.

GeoIP resolves the actual exit through the configured proxy, applies a local
MaxMind city database, and keeps explicit timezone/locale choices. It is
on-demand and time-bounded. The database is caller supplied with
`--geoip-database`; no unsigned background database download occurs.

## Multi-profile CDP service

```sh
noxviola-cloak serve --engine chromium --executable /path/to/chrome \
  --data-dir ./noxviola-data --bind 127.0.0.1:9222 --max-sessions 8
```

The service creates a browser only when a client first requests a profile.
`/json/version?seed=work` and `/json/list?seed=work` provide CDP discovery;
`POST /profiles/work/close` closes that profile. Concurrent requests for the
same key share one launch. The first accepted configuration owns that key
until the profile closes. Profile retention is explicit with `--keep-profiles`;
`--idle-seconds` enables an optional activity-driven expiry timer.

Bearer authentication is read from `NOXVIOLA_CDP_TOKEN`, or the environment
variable named by `--token-env`. Send it in the `Authorization` header. Tokens
are excluded from URLs, process arguments and debug output. Non-loopback
binding requires authentication; request host and origin checks remain active.
The Rust CDP client accepts the same token through `CdpOptions::bearer_token`.

Raw CDP clients create their own targets. A private target bridge initializes
supported viewport, screen, storage, permissions, headers, authentication,
locale/timezone and media settings before author scripts run. It initializes
storage once per client-created context. Helper targets remain private, and the
relay coordinates debugger pauses with Playwright/Puppeteer autoattachment.
Request-ID remapping preserves each client's IDs. `--max-in-flight-commands`
bounds tracked commands on the context-defaults relay and outstanding
`Browser.close` requests on every relay. Other direct-relay commands use socket
backpressure. Duplicate outstanding close IDs and excess close tracking produce
explicit connection errors. Client-only `base_url` metadata and unknown
unsupported settings produce explicit errors.

Remote close reserves the profile before its acknowledgement reaches the client.
Discovery waits for verified teardown before reusing that profile key. A single
cleanup task survives client disconnects and explicit shutdown; concurrent close
rejections cannot make another accepted close appear available again.

`serve --geoip-database` supplies the native resolver's database. Cloak's native
timezone and locale switches remain in the selected external engine process.

Shutdown reports distinguish verified cleanup, forced termination, unsuccessful
process exits and cleanup failures. An unverified cleanup retains its capacity
reservation, and server shutdown reports the unresolved resources. A failed
cleanup is never counted as a successful close.

## Native Servo profile integration

The existing native desktop now uses the same profile lease and seed format:

```sh
hermes-desktop --portable --profile work
hermes-desktop --user-data-dir /portable/noxviola --profile personal
```

Each selection changes the actual Servo engine storage directory and session
file root. The old default directory is retained for existing users. Existing
mixed-identity session restoration remains rejected until tab-level isolation
is implemented. The native desktop does not claim that storing a seed
implements canvas, WebGL, audio or other fingerprint patches.

The desktop depends on this crate with `default-features = false`, so external
CDP networking, archive tooling and server dependencies are not pulled into
the native profile/bootstrap dependency path.

## Rust API

```rust
use noxviola_cloak::runtime::{launch, LaunchRequest};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut request = LaunchRequest::new("/path/to/chrome", "./runtime");
    request.profile = Some("./profiles/work".into());
    let session = launch(request).await?;
    let page = session.context().new_page().await?;
    page.goto("https://example.com").await?;
    println!("{}", page.title().await?);
    session.close().await?;
    Ok(())
}
```

`Browser`, `Context`, `Page` and CSS locators expose navigation, isolated
contexts/worlds, cookies, localStorage and optional IndexedDB storage-state
restoration, permissions, viewport,
locale/timezone, screenshots/PDF, page input, selectors and raw protocol calls.
The raw `CdpClient` routes concurrent request IDs and reports command deadlines,
transport failure and event lag explicitly. It does not drop events silently.

### Synchronous Rust API

```rust
use noxviola_cloak::blocking::{self, LaunchRequest};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let session = blocking::launch(LaunchRequest::new("/path/to/chrome", "./runtime"))?;
    let page = session.context().new_page()?;
    page.goto("https://example.com")?;
    println!("{}", page.title()?);
    let shutdown = session.close_with_report()?;
    println!("{shutdown:?}");
    Ok(())
}
```

The `blocking` module delegates to the same automation and runtime code. One
owned executor serves a browser family; contexts, pages and locators keep it
alive, and independent caller threads can issue concurrent operations. The
module also exposes storage-state helpers and synchronous input-plan dispatch.
Calls made inside an entered Tokio runtime return `BlockingError::AsyncContext`;
use the async API there or move synchronous work to a dedicated thread. Explicit
close returns cleanup errors. `Drop` schedules owned cleanup and cannot return
an error to its caller.

`HumanPlanner` produces reproducible input plans with Bézier/Fitts-law motion,
click holds, keyboard rollover, Unicode text, optional corrected typos,
whole-notch scrolling and an explicit remainder mode. `Page::run_input_plan`
dispatches actual CDP input on scheduled deadlines. Cancellation releases held
buttons/modifiers, and per-page serialization prevents competing plans from
interleaving. Mathematical plans alone do not establish detection-service scores.

## Signed artifact installation

Use a trusted pinned Ed25519 public key and detached signature over the exact
release JSON bytes. The signature binds the requested version, platform,
archive and complete installation contents. Verification fails closed.

```sh
noxviola-cloak artifact verify --manifest release.json --signature release.sig \
  --public-key BASE64_PUBLIC_KEY --version 0.1.0 --platform linux-x64 \
  --archive noxviola.tar.gz

noxviola-cloak artifact install --manifest release.json --signature release.sig \
  --public-key BASE64_PUBLIC_KEY --version 0.1.0 --platform linux-x64 \
  --archive noxviola.tar.gz --cache ./noxviola-data/engines
```

This installs original Noxviola artifacts under their signing policy. It does
not download, relicense or redistribute CloakBrowser's proprietary engine.

## Real browser tests

The normal suite uses local synthetic fixtures, real loopback TCP/TLS proxies,
filesystem operations and independent processes. The ignored runtime suite
requires an isolated browser executable and always creates fresh profiles:

```sh
NOXVIOLA_TEST_BROWSER=/path/to/chrome \
  cargo +1.100.1 test --locked --manifest-path native/cloak/Cargo.toml --tests --no-fail-fast -- \
  --ignored --nocapture --test-threads=1
```

These tests are also wired into `.github/workflows/native-cloak.yml`. A browser
that fails before startup is not a successful or skipped runtime qualification.
No test uses the user's browser session or account data.

The native profile dependency path is tested separately with
`--no-default-features`. The existing state, importer and browser-controller
suites remain independent acceptance gates.

See [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md) for source attribution.
