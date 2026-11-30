# Retained CloakBrowser adapters

This directory keeps the upstream components available while their Rust
replacements are developed. `upstream/` contains **249 unmodified source,
test, configuration and documentation files** from CloakBrowser commit
`8a5dafd5520f003f4ec646589694f1e943ce83b1`, version **0.7.3**. The import includes
every tracked functional component. The documentation images are also retained; no tracked upstream file is excluded.

The original MIT license and the separate browser-binary license are retained.
No browser engine, license key, GeoIP database or Widevine CDM binary is included.
The selected engine and its normal entitlement checks remain authoritative.
End-user distribution is outside this task.

## Available components

| Component | Preserved implementation |
| --- | --- |
| Python API | All synchronous/asynchronous launch, context and persistent-context functions; builders; guards; original Playwright objects and their complete API |
| JavaScript API | Playwright and Puppeteer entry points, builders, guards, TypeScript declarations and original client objects |
| .NET API | Main SDK, CLI, generated interface delegation, wrappers and tests |
| Human input | Complete Python, JavaScript, Puppeteer and .NET actionability, selector, frame, locator, element-handle, mouse, keyboard and scroll machinery |
| Storage and inherited SDK features | Original SDK storage-state support, frames, requests, routing, workers, events, downloads, tracing, HAR and video APIs |
| Account and engine acquisition | Normal license validation, account information, login/logout, key claim, version/channel resolution, integrity verification, installation and cache operations |
| GeoIP and media | Database acquisition/refresh, exit-IP resolution, Widevine discovery and the original explicit fetch helper |
| CDP service | Original `cloakserve`, including query configuration, profile reuse, public URL handling, session idle cleanup and daemon idle exit |
| Integrations | Browser Use, LangChain, Crawl4AI, Crawlee, Scrapling, Selenium, undetected-chromedriver, agent-browser, Stagehand and AWS Lambda |
| Development/deployment tools | Original tests, Dockerfile/entrypoint, Nix definitions, Lambda entry point, diagnostics and build metadata |

The Rust control path is independent of these runtimes. Installing a Python,
Node or .NET adapter is optional. Selecting a compatibility command explicitly
invokes that retained component; it does not silently replace the Rust API.

## Python

Use an environment dedicated to this project:

```sh
python3 -m venv .venv
.venv/bin/python -m pip install -r native/cloak/compat/python-requirements.lock
.venv/bin/python -m pip install --no-deps -e native/cloak/compat/upstream
```

Windows uses `.venv\Scripts\python.exe`. Dependencies are version-pinned in
`python-requirements.lock`; the upstream package's original metadata remains
unchanged. Existing Python programs can continue using the upstream imports:

```python
from cloakbrowser import launch, launch_async, launch_persistent_context

# Normal upstream licensing and executable selection apply.
browser = launch(headless=True)
page = browser.new_page()
page.goto("https://example.com")
browser.close()
```

The Rust CLI verifies the snapshot before dispatching a retained entry point:

```sh
noxviola-cloak compat verify
noxviola-cloak compat --interpreter .venv/bin/python python info --quick --json
noxviola-cloak compat --interpreter .venv/bin/python python --help
noxviola-cloak compat --interpreter .venv/bin/python serve --help
```

`python` forwards to `python -m cloakbrowser`; `serve`, `test` and
`fetch-widevine` forward to the corresponding preserved scripts. Account,
network and acquisition commands run only when explicitly invoked. Arguments
are passed directly to the interpreter, without shell interpolation.

## JavaScript and .NET

Build JavaScript from its original lockfile:

```sh
cd native/cloak/compat/upstream/js
npm ci --ignore-scripts
npm run build
npm test
```

Use the built `dist/index.js` or `dist/puppeteer.js` from an application, or
install this local package through the application's package manager. The Rust
CLI command `noxviola-cloak compat js --help` invokes the built upstream CLI.
Source verification does not claim that generated output or a supplied Node
interpreter has been attested.

The .NET SDK and source generator are kept as buildable projects:

```sh
dotnet build native/cloak/compat/upstream/dotnet/CloakBrowser.sln -c Release
dotnet test native/cloak/compat/upstream/dotnet/CloakBrowser.sln -c Release --no-build
noxviola-cloak compat dotnet --help
```

An application can reference the preserved `CloakBrowser.csproj` directly.
The original browser tests explicitly require a configured real engine.

## Portable source selection and integrity

`--source-root` or `NOXVIOLA_COMPAT_ROOT` selects the `upstream` directory.
Without an override, the Rust CLI checks an adjacent `compat/upstream` bundle
and then its source checkout. A missing explicit path is an error; it never
silently selects another copy.

`manifest.json` records the upstream Git blob, SHA-256, byte count and executable
mode for every preserved file. The native verifier checks each file's bytes and
rejects links or reparse points in the snapshot paths. `.gitattributes` prevents
checkout line-ending conversion from changing these audited bytes. Verification
is an integrity preflight for the source files; external dependencies, generated
builds, interpreters and the engine are separately qualified.

## Rust conversion milestones

See `conversion-milestones.json` for the retained implementation and acceptance
criteria for each replacement. A component stays available until its replacement
passes the relevant upstream contracts and real browser workflows. Conversion
does not remove the source adapter or narrow its public surface prematurely.
