# Extension management and compatibility checkpoint

Reviewed 2026-11-16 against the preserved Electron **44.11.3** baseline and pinned **45.3.2 candidate**, `yauzl` **3.4.0**, and PR #5. At exact 33d0, complete core/source/package and generated 44→45 migration passed on both hosts, including native local/sync isolation/events/quota/restart. The unchanged real package darkens the page but fails its popup file-access query; the next repair and managed-storage checks require fresh native receipts. Universal functionality and full package compatibility remain open.

## Implemented boundary

`browser/extensions.cjs` is the canonical package and lifecycle service. Production injects `browser/extension-runtime.cjs` over the real identity `Session.extensions` object; Node contract tests substitute only the native event/adapter boundary. The raw loader default exists for those isolated contract adapters; the desktop shell must inject `createExtensionLoader`. Package source bytes are not rewritten. Production additionally attaches the authenticated browser-host bridge described below, including a pinned Mozilla Promise facade in extension documents. Neither service contacts marketplaces, requests updates or transmits package inventories.

| Workflow | Behavior |
| --- | --- |
| Inspect unpacked directory | Copies regular files into an owned preview, preserves their bytes and case, rejects links/special files and ambiguous portable paths, parses the manifest, lists declared permissions and content-script match patterns, and detects dotted API references without executing the package. |
| Inspect ZIP | Uses the maintained ZIP parser with lazy entry streaming, size verification, additional CRC verification, path/collision checks and available-disk checks. A single enclosing directory may be removed. No source code or manifest is rewritten. |
| Inspect XPI | Uses the same safe package inspection, explicitly labels publisher/signature trust as unverified, retains signature metadata, and requires acceptance as an unsigned local import. This does not validate a Mozilla signature or confer Firefox store trust. |
| Inspect CRX | Refuses installation with `CRX_SIGNATURE_UNVERIFIED`, including a CRX renamed to ZIP. No header stripping or signature bypass. |
| Accept installation | Requires the preview token, explicit permission acceptance and at least one selected existing identity. The accepted copied tree is hashed again. File access defaults off and requires a separate boolean choice. Changed preview bytes cannot reuse consent. |
| Own package | Moves the approved copy to `extensions/packages/<stable UUID>`. Files and directory entries are flushed before registry commitment. The original source may change or disappear without changing the installed package. |
| Enable / disable | Persists explicit per-identity intent. Enabling uses `session.extensions.loadExtension` and waits for a persistent MV2 background document to finish loading when one is declared; disabling uses `removeExtension` and checks `getExtension`. Failed readiness removes the newly loaded runtime. A failed unload is visibly `disable-failed`, with an explicit possibly-still-running error; re-enabling or receiving a registration event cannot relabel that failure as success. |
| Restart | Validates owned package bytes against consent before reloading. The stable owned path preserves the runtime extension identity across restarts. A disabled identity is not loaded. |
| Additional identity | Requires a new explicit acceptance through `authorizeIdentity`; extensions never enroll another identity automatically. Each identity uses its own persistent Electron session and extension storage. |
| Popup / options | `pageFor` accepts only a declared approved local page in a currently loaded, authorized identity. The result must stay in the loaded extension's own `chrome-extension://` host. The browser owns secure window construction and closes these hosts before disabling/uninstalling. |
| Uninstall | Persists disabled intent, unloads each running identity, removes owned package code, then removes the record. Failed unloading or file removal leaves a retryable record. Existing Chromium extension storage is explicitly retained; data erasure is not claimed. |
| Recovery | Malformed, duplicate-key, newer-schema and externally changed registries are not silently replaced. A missing primary with an existing checkpoint requires explicit recovery. An invalid previous checkpoint is preserved. A rename acknowledged with an I/O failure does not cause package rollback beneath a visible registry record. |

Preview acceptance is tied to owned bytes, not to a mutable source path. Packages with the same digest or explicit publisher identity are not installed as competing runtime instances. No arbitrary extension-count or file-count limit is imposed. Windows-ambiguous names, encrypted archives, links and special files are explicit unsupported inputs rather than silently altered packages.

### Startup and activity

`open()` reads metadata only. The desktop shell uses `restoreIdentity(identity)` before loading that identity's first page. Other inactive identities are not initialized implicitly. An explicit install/enable starts the selected identity immediately; `restore()` remains available when all authorized identities should be restored. Repeated restoration recognizes already-loaded instances and does not repeat their disk verification or `loadExtension` call.

There are no manager polling timers or extension monitoring workers. Native load/unload notifications update runtime presence; registration alone cannot assert readiness. Persistent MV2 startup temporarily observes native background contexts and has one 15-second failure deadline after native registration. This is an event-driven readiness check, with no repeated loads or fixed startup delay. All temporary listeners and the deadline are removed after success or failure. Lazy MV2, MV3, and content-only packages retain the native loader's completion semantics.

Disabled extensions have no manager-started runtime; verifying termination of actual background pages/service workers, and the behavior of content scripts already injected into an existing document, requires the separate native fixture. Disabling does not undo an extension's prior DOM changes. Reloading a page is a distinct user action.

### API used by the shell

```js
const {createExtensionLoader} = require('./extension-runtime.cjs');
const {createExtensionBridge} = require('./extension-bridge.cjs');
const manager = new ExtensionManager({
  directory: path.join(userData, 'extensions'),
  getSession: identitySession,
  getIdentities: () => profiles.map(profile => profile.id),
  loadExtension: createExtensionLoader({app, webContents}),
});
await manager.open();
const bridge = createExtensionBridge({ipcMain, manager, host: extensionHost()});
// identitySession() calls bridge.attachSession(nativeSession) before every load.
await manager.restoreIdentity(activeIdentity);

const preview = await manager.preview(userSelectedAbsolutePath);
const item = await manager.install(preview.token, {
  identities: selectedIdentities,
  permissionsAccepted: true,
  allowFileAccess: false,
  unsignedImportAccepted: explicitUnsignedImportConsent,
});
await manager.setEnabled(item.id, activeIdentity, false);
await manager.authorizeIdentity(item.id, anotherIdentity, {
  permissionsAccepted: true,
  allowFileAccess: false,
});
const optionsURL = manager.pageFor(item.id, anotherIdentity, 'options');
const snapshot = manager.list();
await manager.uninstall(item.id);
await bridge.dispose();
await manager.dispose();
```

The acceptance flags in this example must come from actual user review, not automatic approval. `list()` separates `enabled` intent from `status`, `runtimeId`, and `error` for every identity. `loaded` means the engine confirmed loading and, for a persistent MV2 background, its initial document completed. It does not promise completion of asynchronous extension initialization or establish API compatibility. `compatibility.functionalVerification` remains `not-tested`; a synthetic package passing a native fixture does not prove every extension with similar permissions will function.

## Authenticated browser-host API integration

The current continuation adds `extension-bridge.cjs`, `extension-policy.cjs`, `extension-menus.cjs`, `extension-icons.cjs` and `extension-api.preload.cjs`. The maintained Electron adapter supplied reusable context-menu selection/title rules and an isolated-to-main-world transport design; the insecure principal routing and success-shaped methods identified below were not imported. The browser services remain canonical: tabs and the actual window come from the shell, cookies from the exact native identity Session, and bookmarks/history from their durable services. There is no second extension-only bookmark or history database.

### Principal, grant and lifecycle boundaries

Every request authenticates the native `senderFrame`'s committed `chrome-extension://` URL and actual Session, or the actual native worker object/version/Session. The host resolves that runtime ID to the manager's verified owned package path and enabled identity grant. Caller-supplied extension IDs, identity names, remote sessions or secret tokens are not authority. Granted host patterns and required permissions come from the loaded manifest after package verification, not mutable display metadata in the registry. Optional manifest permissions are displayed but never promoted into accepted host grants.

Authorization is available during a verified managed load so real background startup can call host APIs. Each load has a distinct enrollment epoch. Disabling, failed loading, native unloading or uninstall revokes that epoch before cleanup; failed native removal remains visibly `disable-failed` while browser-host calls and events stay revoked. An old native context cannot borrow a new enrollment after re-enable. Asynchronous replies recheck both the epoch and committed caller origin, so navigation during a cookie read cannot deliver the result to a website. Main-process `host.runOperation` admission covers dispatch through the final check and participates in normal shutdown draining.

The Session preload is limited to actual extension URLs, with origin fallback disabled. Ordinary webpages, content scripts in web-frame worlds, initial empty frames, blob URLs and about pages do not receive this added transport. Native content-script messaging remains native. Expanded content-context APIs require a separate authenticated principal mechanism and are **not** claimed. Frame/worker listeners use weak references and are removed on revocation, worker stop and disposal. No background keepalive, poller, hidden host, worker wake shim or replay queue was added.

Native MV2 background pages and isolated extension windows do not use the same JavaScript context arrangement. The preload checks Electron's actual `process.contextIsolated`: isolated windows transfer the facade through `contextBridge`; native background pages initialize that same facade directly in their existing context with a closure-private transport. This follows the maintained adapter's context routing. It does not change the sandbox, Node integration, context-isolation preferences or the main-process authentication rules. A website fails the URL guard before either path exposes any transport.

`addListener`/`removeListener` use a separate synchronous, authenticated route that only changes in-memory weak subscriptions. Registration is complete when `addListener` returns; the first host event cannot overtake an asynchronous registration request. The other synchronous route performs browser/native tab-ID metadata lookups only. Neither path performs disk work, starts a view, waits for a service or mutates user data. A runtime context lacking the required synchronous transport fails explicitly. Service methods remain asynchronous IPC.

### Implemented subset and explicit limits

| Namespace | Real behavior in this continuation | Material limits |
| --- | --- | --- |
| `tabs` | Identity-filtered get/current/query/create/update/remove/move/reload; actual tab pin, mute, order, activation and lifecycle events. URL/title/favicon/pending URL are filtered by `tabs`, required host grants, or an actual toolbar `activeTab` metadata grant. | Unsupported query/mutation options reject. Creates/updates currently accept HTTP(S) and `about:blank`; arbitrary extension-page tab navigation, multiselection, opener changes, capture/group APIs and complete upstream semantics remain open. |
| Native tab targets | Stable browser IDs translate to native WebContents IDs for messaging, Port connections, MV2 injection and documented scripting targets; incoming native message/Port sender IDs translate back. Optional MV2 injection tab IDs resolve through the same identity's active tab. | A lazy tab without a native context rejects; query and translation never awaken it. Native engine permissions still govern script injection. Toolbar `activeTab` metadata admission does not assert a native scripting grant. |
| `windows` | Reads report the actual single browser window; populated tabs are identity-filtered. Real focus, bounds and supported window-state changes use that window. | No fabricated identity windows. Creating/removing windows, draw-attention and defocusing reject. Complete multiple-window behavior remains open. |
| `permissions` | `getAll` and `contains` query the authenticated enrollment's accepted grants. MV2 host strings are separated from named permissions; scheme/domain/wildcard coverage is checked without representative-URL guesses. | Optional declarations remain ungranted. `request`/`remove` reject without changes. `onAdded`/`onRemoved` are absent until native grant synchronization exists. Query support is not an API-availability claim. |
| `extension.isAllowedFileSchemeAccess` | Reports the authenticated current identity enrollment's explicit file-URL setting, the exact Boolean passed to native loading. Callback and Promise errors use the existing final origin/epoch checks. | A query grants no new access and does not replace host-pattern admission. Other namespace methods remain native or unsupported. Its added implementation still needs the next actual package receipt. |
| `cookies` | Real jar reads/writes/removal and change events require both `cookies` and accepted host access. Cookie store `0` refers only to the authenticated identity. Writes are read back. | Partitioned cookies and unsupported fields reject. Ambiguous same-name cookies at multiple paths are not falsely removed as a single selected cookie. Caller-selected identities and broader cookie domains reject. |
| `bookmarks` | Canonical tree/children/subtree/recent/search/create/update/move/remove operations and events after durable writes. Identity metadata is removed from extension responses. | Service URL admission is credential-free HTTP(S); unsupported schemes are explicit. Tags-only internal changes do not generate false Chrome title/URL events. |
| `history` | Canonical search/visits/add/delete operations, identity-scoped visited/removal events. Adapter search applies Chrome's documented 24-hour/100-result defaults; the UI service remains unrestricted by those defaults. | Paused user recording rejects `addUrl` instead of reporting a write. Partial visit deletion does not falsely emit final-page removal. Broader browser/history behavior still needs native package tests. |
| `contextMenus` | Real native menu templates, hierarchy, visibility, match conditions, selection text, checkbox/radio state and clicks. Unnamed menu IDs are unique across extension documents. A menu captured before its tab closes becomes a denied click. | Only the listed supported contexts/properties are admitted. There is no success-shaped fallback for unsupported menus. A native click integration fixture remains separate from model tests. |
| `action` / `browserAction` | Actual toolbar title, badge text/color, enablement, same-loaded-origin popup route and click events, with per-tab overrides. Manifest defaults and `setIcon` accept verified package PNG paths/maps and 8-bit sRGB ImageData/maps, with real global/tab reset inheritance. | Programmatic popup opening rejects. SVG, animated PNG and other ImageData color/pixel formats explicitly reject. Supported badge colors are RGBA arrays and hexadecimal CSS forms. Full popup lifecycle/accessibility and other CSS color forms remain open. |
| `browser.*` | Mozilla `webextension-polyfill` 0.12.0 wraps the real callback APIs and host methods with Promise/error/message semantics. Chrome callback errors use callback-scoped `runtime.lastError`. | A Promise facade does not implement missing engine APIs or establish Firefox equivalence. Content-world injection, Gecko-only APIs, optional permission synchronization and MV3 worker event wake/lifetime remain open. |

Native `storage.local`, runtime messaging and engine-supported APIs remain native. There is no substitute cloud storage, no success-returning `permissions.remove`, no automatic optional grant approval and no stub that merely accepts a method name. The scanner now identifies implemented host subsets as limited, distinguishes explicit rejections and preserves `functionalVerification: not-tested` for every imported package. Static discovery misses computed calls, aliases and runtime dependencies.

### Permission queries from the accepted enrollment

The first actual unchanged Dark Reader 4.9.135 Windows run at `f76e79d96790d104573cb55cd0b666467da9f4b7` installed the reviewed original ZIP and reached its persistent background document, then recorded `chrome.permissions` as missing through the package's `background/index.js:6356` exception while accessing `onRemoved`. The separate [real-package workflow](https://github.com/Herbertofury/Noxviola/actions/runs/43780643491) did not darken the page. Native alarms registration occurred earlier without that exception, so this repair does not replace native alarms or infer other missing APIs. The unchanged package and original failure artifacts remain the next acceptance test.

The added namespace performs real read-only queries. The principal and post-dispatch checks are exactly those used by other browser-host APIs; neither a request payload nor an old document can choose another identity or reuse a revoked enrollment. `contains` requires every named permission and requested origin to be covered by accepted grants. Optional API/host declarations alone return false. Required API names are reported as grants, independently of whether their implementation is available. Chrome callback results/errors and the unchanged Mozilla Promise facade both use the authenticated transport.

MV2 host entries in `permissions` and MV3 `host_permissions` become origins, with host-permission paths normalized to `/*`. Accepted `content_scripts.matches` are included as scriptable origins while retaining their paths; this does not promote them into cookie or tab-metadata grants. When a query also matches a declared optional explicit host, Chromium's explicit/scriptable classification requires that optional grant too: a scriptable-only match cannot substitute for it. Required explicit coverage takes precedence over an overlapping optional declaration. Coverage requires complete scheme and domain containment, including wildcard subdomains. Scriptable paths use full wildcard-language inclusion rather than matching a sample path or stripping a wildcard. Literal near misses use the same nonbacktracking automaton; valid patterns are not truncated or capped. Explicit file-origin queries require the separate accepted file-access setting. `<all_urls>` retains the standard spelling, but it does not bypass that setting. HTTP, HTTPS, FTP, file, wildcard HTTP(S) and `<all_urls>` patterns are supported; unsupported pattern forms, structured permission arguments and Firefox data-collection query fields reject explicitly. This subset uses the Chromium grant-set model; selecting the Firefox behavior profile does not assert complete Firefox permissions equivalence.

The intended query semantics are informed by [Chrome permissions](https://developer.chrome.com/docs/extensions/reference/api/permissions), [Firefox contains](https://developer.mozilla.org/en-US/docs/Mozilla/Add-ons/WebExtensions/API/permissions/contains), [Firefox getAll](https://developer.mozilla.org/en-US/docs/Mozilla/Add-ons/WebExtensions/API/permissions/getAll), and Chromium 152's [permission API](https://github.com/chromium/chromium/blob/152.0.7977.169/chrome/browser/extensions/api/permissions/permissions_api.cc) and [explicit/scriptable permission handling](https://github.com/chromium/chromium/blob/152.0.7977.169/chrome/browser/extensions/api/permissions/permissions_api_helpers.cc). Noxviola omits unapproved explicit file origins from `getAll`; the pinned Chrome implementation documents a remaining file-origin filtering TODO. No optional-grant store or grant-change event is fabricated. Real request/removal needs user-gesture admission, reviewed consent, durable scopes and matching native enforcement before those methods can be promoted.

### Host integration and packaging contract

`createExtensionBridge({ipcMain, manager, host, nativeImage})` returns `attachSession`, `contextMenuItems(identity, tabId, nativeParams)`, `actionState(identity, tabId)`, `activateAction(identity, runtimeId, tabId)` and `dispose`. Production passes Electron's actual `nativeImage` export for verified PNG decoding. Attach each exact Session **before** native extension loading. Registering the bridge does not enroll any new identity.

The host supplies identity-first `tabs.list/get/create/update/remove/move/reload`, synchronous `tabs.nativeId/browserId` mappings, `windows.getCurrent/getAll/update`, the canonical `bookmarks` and `history` objects, `{identity,event,args}` subscriptions, `actionsChanged`, a same-loaded-origin `openExtensionPage`, and `runOperation(work)` for close admission/draining. Tab descriptors include internal `identity` so the bridge can verify and strip it. `windows` receives the requested `{populate}` option. The host must not create native contents merely to enumerate metadata.

Runtime packaging must retain the five new modules and both `extension-adapter-LICENSE.txt` and `extension-browser-polyfill-LICENSE.txt`, alongside the existing manager and readiness loader. The Mozilla distribution is embedded in the single extension preload to avoid runtime filesystem imports/evaluation in a sandboxed preload. The portable test hashes the exact embedded bytes. No new runtime dependency or native sandbox exception is required.

### Action icon bytes, defaults and lifetime

Package inspection already hashes each file. The manager now retains those hashes and sizes in a private in-memory inventory tied to the accepted load epoch; they are never taken from renderer input or persisted as editable registry authority. `readRuntimeResource(context, resourcePath)` requires an exact inventory entry and current enrollment, rejects linked/replaced directories and nonregular files, opens with the platform's available no-follow/nonblocking flags, checks file/ancestor identities and stable read metadata, compares the actual bytes against the accepted SHA-256, and checks enrollment again. No package bytes are rewritten.

The preload resolves caller paths against the actual document base and transfers ImageData as a stable copied RGBA array with explicit dimensions. Main accepts only the authenticated extension origin and its verified resource inventory. A path can never select a website, another extension, a data URL or arbitrary host file. PNG chunks, checksums and dimensions are validated before the real native decoder; the decoded image is re-encoded to PNG. ImageData uses a small RGBA PNG encoder with asynchronous zlib compression, avoiding Electron's platform-dependent raw bitmap format. Dimensions use Chromium's checked signed-integer RGBA bound, with exact byte length required. No remote fetch, image worker, timer or keepalive is introduced.

`actionState.icon` is `null` or `{variants:[{size,width,height,dataUrl}]}`. Declared sizes and actual bitmap dimensions are both retained; the shell displays a logical 16-pixel image with size-based density candidates and keeps the action name, accessible title and badge. Only host-produced `data:image/png;base64,` images reach this path. A default-icon failure provides a real `iconError`; the readable name remains visible. An explicit setter failure rejects and preserves the previous icon.

Manifest icons decode once per action enrollment; repeated resource reads/decodes share an epoch-bound cache. Per-tab icons override global icons, which override the manifest default. Scalar inputs declare logical size 16, separately retaining their actual bitmap dimensions, following the current [Chrome action contract](https://developer.chrome.com/docs/extensions/reference/api/action#method-setIcon). When both forms exist, ImageData takes precedence, matching the [pinned Chromium implementation](https://github.com/chromium/chromium/blob/152.0.7977.169/extensions/renderer/resources/set_icon.js) and the observed Violentmonkey call. Static PNG and 8-bit sRGB are the current supported image subset. SVG/animated images and wide-gamut/float formats remain open.

The reviewed install choice `apiProfile: 'chromium' | 'firefox'` controls implemented semantic differences. It is persisted by the manager and captured for each enrollment, never read from individual API calls or inferred from use of the `browser` namespace. Legacy/missing choices use Chromium behavior. Preview `apiProfileSuggestion` offers Firefox for XPI and Chromium otherwise, but that is an advisory format hint; users can correct it. Cross-browser manifests and renamed archives do not establish a trusted ecosystem. Choosing a behavior profile neither authenticates a publisher nor widens grants, host patterns or any engine setting.

In the Chromium profile, empty icon setters reject and tab icons survive navigation until closure or another explicit update. In the Firefox profile, null/empty forms clear the relevant override, and a genuine full-document tab commit clears that tab's icon; same-document commits and title/loading changes do not. A main-only `tab-navigation-committed` event identifies the actual tab and document transition. It also invalidates an older pending tab-icon decode so that stale work cannot restore the cleared override. These differences follow the [Chrome](https://developer.chrome.com/docs/extensions/reference/api/action#method-setIcon) and [Firefox](https://developer.mozilla.org/en-US/docs/Mozilla/Add-ons/WebExtensions/API/action/setIcon) references; this is a limited explicit profile, not engine equivalence. Window-specific icon settings still reject.

Concurrent image preparation does not serialize unrelated work. A late earlier result cannot overwrite a newer successful update/reset; a failed later update does not discard an earlier valid result. Before any asynchronous image is applied, the host revalidates the actual sender origin, enrollment and target tab. Revocation, tab closure and disposal release action overrides and owned caches. These contracts are covered in portable tests; native decoder and visible pixel acceptance are separate gates.

### Mozilla distribution provenance

The official [0.12.0 release](https://github.com/mozilla/webextension-polyfill/releases/tag/0.12.0) resolves to source commit `1649d84ad93c6ebb7225a3db44e96c33e6bbb4a7`. The registry archive was downloaded without lifecycle scripts and verified against its published SHA-512 integrity before reading it. Its complete unmodified `dist/browser-polyfill.js` is the marked block inside `extension-api.preload.cjs`. A local wrapper supplies the patched Chrome object and isolates UMD globals so an existing Chromium `browser` alias does not bypass Promise adaptation. This wrapper is Noxviola integration; the marked distribution bytes are unchanged. MPL 2.0 text is retained in `extension-browser-polyfill-LICENSE.txt` and the source remains available in this repository.

| Artifact | Bytes | SHA-256 |
| --- | ---: | --- |
| `webextension-polyfill-0.12.0.tgz` | 43,702 | `f822c1604f588750cf66316e9992ba4571f04c019316ddcbc58010b5b2c78e46` |
| Embedded `dist/browser-polyfill.js` | 38,440 | `cfc53c3525587467c783ef1c6fdefbaf1d60ed197ea2fe0d45899b18069cf496` |
| Upstream `LICENSE` | 16,725 | `1f256ecad192880510e84ad60474eab7589218784b9a50bc7ceee34c2b91f1d5` |

The archive integrity was `sha512-97TBmpoWJEE+3nFBQ4VocyCdLKfw54rFaJ6EVQYLBCXqCIpLSZkwGgASpv4oPt9gdKCJ80RJlcmNzNn008Ag6Q==`. Reference semantics come from primary [Chrome tabs](https://developer.chrome.com/docs/extensions/reference/api/tabs), [MV2 injection signatures](https://developer.chrome.com/docs/extensions/mv2/reference/tabs), [cookies permission rules](https://developer.mozilla.org/en-US/docs/Mozilla/Add-ons/WebExtensions/API/cookies), [activeTab](https://developer.chrome.com/docs/extensions/develop/concepts/activeTab), and the pinned Electron [preload registration](https://github.com/electron/electron/blob/v44.11.3/docs/api/structures/preload-script.md), [frame IPC](https://github.com/electron/electron/blob/v44.11.3/docs/api/structures/ipc-main-invoke-event.md) and [worker IPC](https://github.com/electron/electron/blob/v44.11.3/docs/api/structures/ipc-main-service-worker-invoke-event.md) sources. These specifications define the intended subset; they do not certify native execution.

## Version-specific runtime evidence

The [44.11.3 extension support document](https://github.com/electron/electron/blob/v44.11.3/docs/api/extensions.md) and [44.11.3 lifecycle API document](https://github.com/electron/electron/blob/v44.11.3/docs/api/extensions-api.md) were retrieved from that exact source tag. This matters: the current website already differs from this release in its storage descriptions.

Electron 44.11.3 documents an intentionally incomplete extension API, persistent sessions, explicit loading each application run, unpacked packages, partial tabs semantics, and unsupported `storage.sync` / `storage.managed`. Its documented background manifest support is Manifest V2. A Manifest V3 service worker therefore remains unverified by this documentation and requires an actual pinned-runtime test. The host bridge above supplies a tested subset of browser concepts; multiple-window and complete action behavior still require further integration. An omitted API remains unknown unless a source or a functional test establishes its behavior.

API scanning is advisory: computed calls, aliases, comments, dynamically loaded dependencies and API argument semantics are outside this simple static scan. It is not a claim that all required APIs were found. There is no package allowlist, and the `browser.*` namespace is not rejected wholesale. Exact package/version functionality still needs testing.

### Electron 45.3.2 candidate and native storage

The unchanged Dark Reader 4.9.135 Chrome MV2 package reached a real startup failure on both platforms at source `999428099f5d59d91f7c437ae6eace2cdbe0264a`, [dedicated run 43782744653](https://github.com/Herbertofury/Noxviola/actions/runs/43782744653). Its callback observed two native `storage.sync` errors, then its migration passed `null` into `UserStorage.migrateSiteListsV2` at `background/index.js:3488`, before its later local fallback. The original archive and failures remain preserved. A missing native storage backend is the causal dependency; changing the extension, inventing successful reads or aliasing sync to local would hide it.

Electron [45.3.2](https://github.com/electron/electron/releases/tag/v45.3.2) pins Chromium **156.0.8078.100** and supplies a native sync cache. Its [exact extension documentation](https://github.com/electron/electron/blob/v45.3.2/docs/api/extensions.md) distinguishes these areas:

| Area | Preserved 44.11.3 evidence | 45.3.2 candidate semantics |
| --- | --- | --- |
| `storage.local` | Native local storage. | Native local storage; no host replacement. |
| `storage.sync` | Unsupported by this runtime. | A separate on-disk native area with Chrome sync quotas. Data does not synchronize across devices. |
| `storage.managed` | Unsupported by this runtime. | Empty and read-only, without an enterprise policy provider; writes fail. |

The native [sync cache implementation](https://github.com/electron/electron/blob/v45.3.2/shell/browser/extensions/api/storage/electron_sync_value_store_cache.cc) uses the browser-context storage factory and extension ID, keeps its own storage namespace, and applies total-byte, per-item and item-count quotas. `unlimitedStorage` does not remove those sync limits. Noxviola leaves this implementation native; its preload adds no storage adapter, local alias, cloud service or policy store.

The exact npm pin was acquired normally with `--ignore-scripts`, with no Electron execution. The [45.3.2 registry archive](https://registry.npmjs.org/electron/-/electron-45.3.2.tgz) has integrity `sha512-bPO0MMvJCdKdPfXgd3ES8zupu+ocr6XmSuRGwyZazTiigTz8jE7rwukSkck0iomS6UZeFuCwzu0uanMD/D34uw==`. The package requires Node `>=22.12.0`, satisfied by this project's existing range. Only the Electron dependency version, archive URL and integrity changed in the lockfile. The newer GitHub 45.3.3 release was not an acquired candidate: the ordinary registry returned E404 for it during this review.

Compatibility diagnostics bind storage claims to those exact reviewed versions. Unknown or absent runtimes remain unknown. `45.3.2` inspection shows sync as limited and managed as empty/read-only, with managed writes explicitly unsupported; every package retains `functionalVerification: not-tested`. A restored package's current report is refreshed only after its existing package-digest check succeeds. The saved installation-time report and registry bytes remain intact. Disabled or otherwise uninspected entries retain the runtime version of their saved evidence.

The [45.0 breaking-change review](https://github.com/electron/electron/blob/v45.3.2/docs/breaking-changes.md) found no required weakening of Noxviola's sandbox or permissions:

- Both production preloads require only `electron` and use Web APIs; they do not depend on the removed `events`, `timers`, `url`, `Buffer` or immediate-timer shims. The used IPC listener methods remain available.
- ASAR-backed descriptors are consumed through Node `fs` methods, with no raw descriptor exported to native addons, child-process stdio, sockets or workers. Generated log descriptors belong to ordinary files outside ASAR. Packaged execution must still verify this boundary.
- The renamed `display-capture` permission remains explicitly denied until a genuine device/source picker exists. No previously supported screen-picker workflow is claimed.
- No production tracing or worker Node-integration feature depends on the changed APIs. Upstream web-platform changes and extension background behavior remain native acceptance work.

Promotion requires the complete existing Windows/Linux source and packaged workflows, a separately evidenced generated **44.11.3 → 45.3.2** profile transition, native separate-area/isolation/quota/event/restart checks, and the unchanged Dark Reader workflow. A same-executable seed alone would only prove a same-version restart. Neither portable diagnostics nor static upstream source closes these gates, and no cross-device-sync or whole-browser performance claim is made.

At `33d0a9fc`, the complete Windows/Linux core/package, generated 44→45 migration and native local/sync identity/events/per-item-quota/restart requirements passed with independent artifact and raw-Git readback. The original Dark Reader package passes actual page darkening, then fails a missing file-access query while assembling popup data. Managed storage and the complete original functional workflow still require evidence; these limits keep full candidate promotion open.

### Native message senders and actual browser tabs

At candidate `1346e310`, the unchanged Dark Reader package passed installation, committed-background startup and actual native page darkening on Windows and Linux, then failed popup initialization in [run 43784727817](https://github.com/Herbertofury/Noxviola/actions/runs/43784727817). Its original background console shows the preload's sender-tab translation rejecting the popup's native WebContents ID before the package's data handler can answer. The package itself is unchanged.

Pinned [Electron 45.3.2 `ElectronMessagingDelegate::MaybeGetTabInfo`](https://github.com/electron/electron/blob/v45.3.2/shell/browser/extensions/electron_messaging_delegate.cc) supplies tab metadata for every wrapped WebContents, including standalone extension windows. Its [native lookup](https://github.com/electron/electron/blob/v45.3.2/shell/browser/extensions/electron_extension_tab_util.cc) uses that WebContents ID and BrowserContext. Chrome's [MessageSender contract](https://developer.chrome.com/docs/extensions/reference/api/runtime#type-MessageSender) instead reserves `tab` and its associated `frameId` for a sender in a browser tab.

The repair separates message-source classification from strict tab-ID conversion. Real canonical tabs retain their translated browser IDs, including an extension document opened in a normal browser tab. A standalone extension window or native background may omit the erroneous native tab fields only after its actual live main frame, exact Session, package/runtime, current enrollment epoch and native ownership are verified. Document preloads bind their frames to an enrollment before extension script messaging; registered extension windows also retain their creation epoch. Sender-provided IDs and URLs can corroborate those native facts but cannot establish ownership. Unknown, foreign, stale, destroyed or unsupported child-frame contexts remain rejected. No popup is assigned the active browser tab's ID, and native `id`, `url`, `origin`, document and lifecycle metadata remain intact.

The same sender projection serves native message events and Port facades. It adds no package-specific exception, message broker, API reply, permission grant or package rewrite. Exact unchanged-package acceptance still requires a subsequent hosted result, including its popup, Off/On, Settings and normal close; native worker wake and broader cross-extension messaging remain separate qualification work.

### Persistent MV2 ordering repair

The original [Linux native diagnostic job](https://github.com/Herbertofury/Noxviola/actions/runs/43766771107/job/132973578371) at source `6fccdd2382cd36bcdaefb58a41ef898c35aadb87` passed eight native checks, then failed the first one-shot persistent MV2 message with `Could not establish connection. Receiving end does not exist.` The retained artifact is `14182666487`, SHA-256 `ce4be6e21e7e5566f3b17e74726bb207205a58b858a826c9e2f25c8bab02fe0c`. In Electron 44.11.3 / Chromium 152.0.7977.169, the observed `extension-ready` event was at `22:00:38.764Z`; background navigation began at `.767Z` and `did-finish-load` followed at `.800Z`. Post-failure diagnostics found a committed background document and an installed message listener. The failed receipt remains evidence, not a completed acceptance gate.

At source `5403076440f13cc11458e83f3ce72194d1b6e930`, [Linux native job 132976320709](https://github.com/Herbertofury/Noxviola/actions/runs/43767668070/job/132976320709) passed the repaired initial MV2 message, native background destruction on disable and a fresh message after re-enable. MV3 content-script identity storage and disable/re-enable passed again. The overall gate subsequently failed in a library test expression before library mutations or phase-two restart. Its independent artifact is `14183300884`, SHA-256 `119a27ef872f633647d6352cdf525a9861be8d1ab79789e0a731757486399fd6`. These are scoped generated-fixture results, not third-party package certification or a passing complete runtime gate.

The complete generated-fixture workflow later passed on Windows and Linux at `ac3a92f628519ae14f04a0499a665af8a7d89110` in [native run 43769631926](https://github.com/Herbertofury/Noxviola/actions/runs/43769631926). Both packages install through the actual renderer's selected-identity and consent controls. The gate verifies MV3 content execution and identity-specific storage, persistent MV2 one-shot background messaging, disable/re-enable, stable extension identity and storage after a real process restart, and uninstall stopping future injection and removing the background runtime. Installed-card DOM checks and actual narrow/desktop captures follow the real Install handler. These results cover the two recorded local fixture packages; they do not cover a marketplace corpus, MV3 workers, arbitrary asynchronous initialization, trusted updates or stored extension-data erasure. Exact platform artifact digests remain in the [checkpoint](CHECKPOINT-2026-11-15.md).

The [pinned Electron loader](https://github.com/electron/electron/blob/v44.11.3/shell/browser/extensions/electron_extension_loader.cc) resolves after native registration. Chromium's [registrar](https://github.com/chromium/chromium/blob/152.0.7977.169/extensions/browser/extension_registrar.cc) marks the extension ready while [background-host creation](https://github.com/chromium/chromium/blob/152.0.7977.169/extensions/browser/extension_host.cc) may still be queued. Its [message service](https://github.com/chromium/chromium/blob/152.0.7977.169/extensions/browser/api/messaging/message_service.cc) supplies startup queuing for lazy contexts; that does not make a newly registered persistent background listener ready. Waiting for `extension-ready` alone would preserve this race.

The production helper attaches native observers **before** `loadExtension`, retains a completion that arrives before the promise result, and then matches the returned manifest's actual background document. It requires the same Session object, `backgroundPage` type, runtime ID and committed main-frame URL. An initial empty frame, popup/options page, another identity, or a previous host still closing cannot satisfy it. A preexisting host must start a newly observed main-frame navigation before its completion can count. A completed native host discovered after loading is accepted without delaying it. Document failure, renderer crash, destruction, unload and deadline expiration produce explicit errors and enter the manager's real unload/cleanup path.

The helper never evaluates or probes background code, creates a hidden host, or changes sandbox settings. The unchanged native fixture remains the acceptance test for the repair. Background scripts that install listeners only after their own asynchronous work still need an extension-specific functional test. The bounded efficiency check found no reason for polling, repeated native loads or an ongoing observer: already-completed fresh hosts return immediately and existing confirmed manager loads retain their fast path. No end-to-end speedup is claimed; cold-start and whole-process measurements remain pending native evidence.

## Established runtime candidate evaluated

Candidate: [`electron-chrome-extensions` 4.10.0](https://www.npmjs.com/package/electron-chrome-extensions), from [samuelmaddock/electron-browser-shell](https://github.com/samuelmaddock/electron-browser-shell). The inspected distribution is MIT-licensed; older indexed README text referring to GPL options is not the license of this verified package.

| Artifact | SHA-256 |
| --- | --- |
| `electron-chrome-extensions-4.10.0.tgz` | `7a9966fbafbf66e44327479684116c921f609c45adc9e878436b151e3586c36a` |
| `package/dist/cjs/index.js` | `d9065e17c44fcc02453eda134f2b8b235a968edb1317bd7195e10ee4d8d5efca` |
| `package/LICENSE.md` | `c8e4420327c053bb685506bffc21bf1126e0bca9ea275aee3cda3cdb711f80d9` |

The downloaded archive also matched the registry SHA-512 integrity value before inspection. The complete package was **not installed or executed wholesale** in Noxviola. This continuation selectively adapts its MIT context-menu rules and isolated transport architecture; `extension-adapter-LICENSE.txt` preserves the notice. It has useful real implementations and browser integration hooks, but enabling it unmodified would weaken the permission contract:

| Inspected source | Finding | Required next work |
| --- | --- | --- |
| `dist/cjs/index.js`, `CookiesAPI` around 2024–2079 | Cookie methods register without a required permission option, and handlers directly query/change the identity cookie jar without filtering approved hosts. Cookie change events are broadcast without equivalent admission checks. | Enforce `cookies` plus effective host grants for methods and events; test denial, allowed hosts, optional permission removal and cross-identity isolation using synthetic cookies. |
| `PermissionsAPI.remove` around 2584 | Returns `true` without changing grants or emitting actual revocation behavior. | Implement real revocation and corresponding method/event admission. A success-shaped no-op cannot be adopted. |
| `ExtensionStore.requestPermissions` around 1471 | Returns approval when no host permission callback is supplied. | Require explicit host consent and durable granted scopes; default denial; exercise request cancellation and restart. |
| `ExtensionRouter.onExtensionMessage` around 2460–2480 | Resolves the caller-supplied extension ID against the session, without binding that ID to the sender frame or service-worker origin before dispatch. | Authenticate the actual extension context and session, then authorize each handler. Regression-test forged extension IDs and remote-session action requests. This is a source finding, not a claimed demonstrated exploit. |
| `ExtensionRouter` around 2354–2388 | Deliberately retains background-host and worker references; no complete session disposal API is exposed. | Measure background lifetime and release behavior, test disable/uninstall, and provide lifecycle cleanup before adopting the adapter. |

The current selective integration addresses actual native principals, cookie admission and revocation without importing those unsafe defaults. Contributing the applicable fixes upstream, adding genuinely supported methods and testing pinned real extension packages remain next work. The single-window host deliberately rejects `windows.create` rather than manufacturing a successful result.

## Verification and remaining acceptance

The current focused portable gate is **110/110 passing**: 38 manager contracts, 17 native-readiness loader contracts, 28 authenticated host-router contracts, 17 actual-preload VM contracts, 5 image-helper contracts and 5 permission-policy contracts. These run production source with substituted native boundaries; they are not an Electron execution result. The four new manager cases distinguish legacy/candidate/unknown storage evidence and update restored diagnostics without rewriting registry bytes. Five additional file-access query cases cover accepted false/true values, caller/epoch boundaries, callback/Promise errors and preserved native namespace properties. Seven sender cases preserve canonical IDs, native callback and Port behavior, exact non-tab metadata and document enrollment while rejecting forged, foreign, unowned, child-frame, destroyed and stale contexts. Icon cases verify exact RGBA PNG pixels, declared/actual sizes, default/global/tab inheritance, resource tampering, linked ancestors, restart, in-flight revocation/navigation/tab closure and ordered updates. Profile cases check reviewed persistence without grant changes, scalar sizing, Chromium rejection, Firefox full-document reset, same-document preservation and stale decode invalidation. Permission cases check full pattern coverage, MV2 origin separation, optional/file denial, overlapping explicit/scriptable grants, caller identity, revocation, re-enable, nonbacktracking near misses and genuine callback/Promise failures. The preload tests execute the real sandbox-wrapper source in both isolated and direct contexts, hash the unchanged Mozilla bytes, and normalize inherited ImageData getters before IPC. Existing contracts retain forged-principal, identity, permission, sender, lifecycle, native-ID, event, callback/error, recovery and data-preservation checks.

The new generated native package is `tests/native/fixtures/extension-bridge`. Its required permissions are reviewed through the actual installation controls. It performs one-shot browser-host and native message calls; the created content target sends an explicit ready message to a waiter registered before creation. It checks callback/Promise tab queries, the first created event, mute/reorder/readback, both native ID translation directions, bookmark mutation/event/readback, cookie host and identity denial, foreign-tab denial, error contracts and real action state. It then removes only its generated tab/bookmark/cookie and checks that pre-existing ordered tabs remain. Timed event waits have failure deadlines, no retries or fixed delays. A failed operation retains its step/error and cleanup failures; it cannot become a passing receipt because cleanup succeeded.

The first actual Linux bridge run failed and is preserved: source `2dc77c2a482f6a9d1c84335abfe1e873cb08758a`, [native run 43776366374](https://github.com/Herbertofury/Noxviola/actions/runs/43776366374), job `133003455422`. The fixture passed callback/Promise query checks, then failed `first-tab-event` because `browser.tabs.create` was absent. `phase-1.json.extensionLifecycle` records the causal preload error in both bridge background contexts: Electron rejected `contextBridge` because those native pages were not context-isolated. The earlier query successes were compatible with Electron's built-in subset and did not prove host-bridge installation. Artifact `14186541628` is 812815 bytes with SHA-256 `ee9393040304292a78f32eca5be731beeb3aa264499651b3773bd35a004c078f`. The direct-context repair above preserves the original fixture calls and requires a new exact-source native result; portable tests alone do not close this failure.

The causal background-context repair subsequently passed the generated source-runtime gates on both Linux and Windows at `b31e39824c0e7651b9855034990d4df5326e206f`, [run 43776959473](https://github.com/Herbertofury/Noxviola/actions/runs/43776959473). Those receipts cover the 12-check host bridge workflow and its disable/re-enable, restart and uninstall stages. Packaging then encountered a separate strict-ASAR empty-directory issue; that failure is not an extension compatibility result and is preserved in the checkpoint history.

**The generated native icon workflow passed on Windows and Linux at `3253be620fb8065a59e7be84ee2027e4a6993a19`, [run 43778455094](https://github.com/Herbertofury/Noxviola/actions/runs/43778455094).** The fixture explicitly selects the Firefox behavior profile in the real reviewed installation UI and verifies six one-shot, acknowledged toolbar states: manifest PNG, path-map PNG, global real ImageData, tab ImageData, tab reset and global reset. Each requires actual image state and pixel observation before the fixture advances; a deadline is a failure, never a retry or success substitute. Full-document profile reset has portable and actual main-event integration coverage; this six-stage image fixture does not independently certify all Firefox navigation/window behavior. The pinned upstream [extension corpus](EXTENSION-CORPUS.md) remains partial: the initial permissions failure and later native-sync failure above are preserved, and no complete unchanged Dark Reader workflow has passed yet. MV3 worker lifecycle/wake semantics, complete API unions, trusted marketplace updates and optional-grant changes remain required P1 work. No universal compatibility or whole-browser performance advantage is claimed.

There are no adapter polling tasks, keepalive workers or per-query native view creation. Admission caches are tied to verified runtime epochs and ID translations use existing metadata. These properties avoid unnecessary work; they are not a measured speedup. End-to-end resource, network, packaged-executable and owner-device acceptance remain separately recorded gates.

### Direct-download baseline

An enrolled extension that declares downloads and has host access can request
an HTTP(S) download from its browser identity. The existing browser download
manager owns the real native save dialog, including when the extension passes
`saveAs:false`; this candidate never chooses a path or overwrites automatically.
A relative filename contributes only its leaf to the native suggestion. The
extension can query its own live receipt by numeric ID and subscribe to actual
state changes. General history search, persistence of extension IDs across
restart, automatic subfolders, extension-selected overwrite, and blob/data
downloads are not supported by this slice. Ordinary browser downloads keep
their original path.

The Windows Electron 45.5.0 candidate at runtime revision
`4f741f9` was packaged and launched in a disposable desktop. The unchanged
MediaForge WorkshopTest ZIP from
[MediaForge PR #164](https://github.com/Herbertofury/MediaForge/pull/164)
was selected in the native chooser and admitted only to one synthetic identity.
The sidebar discovered a loopback SVG, used its own Download action, and
reported Saved after the native chooser wrote all 120 original bytes. A
second attempt canceled in the native dialog, showed a retryable cancellation,
and wrote no additional file. The second clean identity had no extension
panel. This is a direct-download slice, not complete Chrome parity, retention
across restart, or MediaForge Workshop release acceptance.

### Generated files from authenticated extension documents

The next slice accepts a Chromium object URL from a live, authenticated
top-level extension document whose runtime ID matches the URL. The existing
native initiating document resolves the Blob and owns the native save action;
service workers, foreign-extension Blob URLs, data URLs and arbitrary paths
are not admitted by this path. The host matches the native item, never tries
session-wide Blob resolution, and retains the same per-extension receipt
and native save prompt as direct downloads. It reports the completed native
byte count; it does not erase history or synchronously read an arbitrary path.

In the packaged Windows Electron 45.5.0 build at `ffe06be`, a real
MediaForge sidebar generated and saved selected-media JSON, whose bytes on disk
matched the actual generated Blob. Native cancellation left no additional file;
retry wrote one correct output. A hidden worker tab exported a mixed ZIP whose
SVG and WebM entries both passed CRC and original-byte comparison after
[the compositor-independent MediaForge fallback fix](https://github.com/Herbertofury/MediaForge/pull/168).
The hidden converter tab also yielded a valid 16×16 GIF covering the full
1,200 ms fixture, including both color states. These show the local output
handoff, not end-to-end adaptive-stream parity, live providers, Firefox
behavior, or permission upgrades.

### Opening another page in the same extension

A visible extension sidebar can open a verified packaged HTML page in
its enrolled browser identity after a native click or keyboard activation.
Electron's raw popup remains denied. The host confirms the package resource
and rechecks the visible panel, browser session, original document and
enrollment before opening a normal browser tab. Hiding the panel, changing
the selected panel, or revoking the extension invalidates the pending open.
This does not add cross-extension navigation, arbitrary file access, or
extra extension permissions.

On packaged Windows Electron 45.5.0, the actual MediaForge sidebar's
**Script Workshop** link had previously done nothing. The candidate opened
Workshop from that same link in a disposable identity. Workshop refused
the wrong expected count for a real Tampermonkey 5.5.1 JSON export, then
restored both synthetic scripts as exact inactive originals. This is one
tested extension flow, not general Chrome Web Store compatibility or a
MediaForge release.
