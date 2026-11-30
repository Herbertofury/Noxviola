# Implementation and compatibility validation

Reference: CloakBrowser 0.7.3 at
`8a5dafd5520f003f4ec646589694f1e943ce83b1`. Publication is tracked in
[PR #19](https://github.com/Herbertofury/Noxviola/pull/19). The current owner scope
retains components before Rust conversion and excludes end-user distribution.

## Completed hosted qualification

Implementation commit
[`894d0014c554f70143d0b2bdf5f9a8521ea03b8f`](https://github.com/Herbertofury/Noxviola/commit/894d0014c554f70143d0b2bdf5f9a8521ea03b8f)
passed **all seven jobs** in
[run 46329060308](https://github.com/Herbertofury/Noxviola/actions/runs/46329060308).
The independent foundation workflow passed both jobs in
[run 46329060169](https://github.com/Herbertofury/Noxviola/actions/runs/46329060169).
Exact job IDs, step conclusions, browser gate names and development artifact
digests are preserved in
[`validation/hosted-894d0014.json`](validation/hosted-894d0014.json).

| Hosted gate | Verified result |
| --- | --- |
| Linux X64 native contracts | 218 passed, 0 failed; separate profile-only configuration 43 passed |
| macOS ARM64 native contracts | 214 passed, 0 failed; separate profile-only configuration 43 passed |
| Windows X64 native contracts | 172 passed, 0 failed; separate profile-only configuration 40 passed |
| Formatting, strict Clippy and optimized CLI build | Passed on all three native platforms |
| Actual Chrome workflows | 11 passed, 0 failed, 0 ignored on Chrome 158.0.8127.36 |
| Original Python contracts | 779 passed, 0 failed; 124 slow/browser cases explicitly deselected |
| Original JavaScript build and contracts | Build passed; 556 passed, 0 failed; 73 browser cases explicitly skipped |
| Original .NET build and contracts | Build passed; 523 passed, 0 failed; 59 browser cases explicitly skipped |
| Native IndexedDB payload model | 6 passed, 0 failed, 0 skipped |
| Native state/controller foundation | 70 passed on each of Linux and Windows |

The eleven browser tests are ignored only in the normal native invocations and
are all executed in the dedicated browser job. Platform-specific test counts
vary because Unix process/FIFO fixtures and Windows path fixtures are explicitly
conditional. Counts use each Cargo target's final summary, excluding nested
child-process probes. Profile-only cases overlap the full suites and platform
runs overlap each other; these counts must not be summed as unique cases.

The real browser gates cover synchronous operation, isolated contexts, locator
chains and file selection, keyboard/Unicode/double-click/multi-page wheel input,
input cancellation, persistent restart, managed drop, remote defaults before
author scripts, server close/relaunch and process budgets, and IndexedDB state
restoration into a fresh context. Development CLI archives were uploaded for
all three platforms with seven-day retention. End-user distribution remains
outside this qualification.

## Source preservation

An independent review checked all **249 tracked upstream files**, totaling
**8,180,896 bytes**, against the original commit. Every file's byte count,
SHA-256 and Git blob hash matched. No original tracked path is missing and there
are no extra manifest paths. The original SDKs, tests, tools, integration
examples, build metadata, documentation images and license notices are retained.

The native source verifier rejects changed or missing files and linked/reparse
paths. Its tests also exercise direct argument preservation, actual child exit
status, public CLI verification, and help without interpreter execution.
Verification covers the preserved source; installed interpreters, dependencies,
generated builds and the caller's browser are separate inputs.

## Local native verification

The publication suite uses Linux x86_64 and pinned Rust **1.100.1**. Normal tests
exercise real files and process locks, independent child processes, loopback
HTTP/TLS/SOCKS servers, WebSocket CDP endpoints and the actual native session
storage source. They are distinct from browser-engine acceptance.

| Gate | Result at the expanded checkpoint |
| --- | --- |
| Complete native Rust suite | 218 passed, 0 failed; 11 explicit actual-browser gates ignored locally |
| Native profile dependency path, runtime disabled | 43 passed, 0 failed; overlaps the complete suite |
| Strict Clippy, all targets | Passed with warnings denied |
| Formatting and diff whitespace checks | Passed |
| Compatibility driver | Source integrity, direct arguments, child exit status and no-interpreter help checks passed |
| Storage browser payload model | 6 passed using pinned fake-indexeddb 6.2.4 |

The final local aggregate and completed hosted results are recorded in
`parity.json`. The 43 local tests of the profile feature configuration
must not be added to the full-suite count as independent cases.

The native session tests compile the existing desktop's actual `session.rs` and
exercise queued saves, shutdown/drain, lease ownership and storage isolation.
They do not load the desktop graphics/media stack.

## Retained SDK verification

| Component | Completed result |
| --- | --- |
| JavaScript package | Original pinned-lockfile build passed locally and in hosted CI |
| Full original JavaScript suite | 556 passed; 73 browser-dependent cases explicitly skipped, both locally and in hosted CI |
| Python suite without live-browser or external-DNS cases | 775 passed locally; 128 deselected: 124 browser/slow cases and four external-DNS cases |
| Python suite including external-DNS cases | 779 passed in hosted CI; 124 browser/slow cases deselected |
| Python update contracts | 65 passed locally after removing an inappropriate test-run update-freeze environment override |
| Python and JavaScript CLI entry points | Actual retained CLI help successfully executed through the Rust supervisor |
| .NET | Hosted solution build passed; 523 tests passed, 59 browser cases skipped, 0 failed |
| Native IndexedDB browser payload | All 6 model tests passed locally and in hosted CI |

The retained SDK results above are from implementation commit `894d0014` and
[workflow run 46329060308](https://github.com/Herbertofury/Noxviola/actions/runs/46329060308).
The Python job is `141554435806`, JavaScript/storage job `141554435746`, and .NET
job `141554435752`. The preserved .NET source emitted three CS8629 nullable
warnings and zero build errors.

The first Python run supplied `CLOAKBROWSER_AUTO_UPDATE=false`, which correctly
changed the behavior of five update tests. Removing that test-run override
restored their expected behavior; the retained source was not changed. Four
Lambda URL-validation cases require public DNS for `example.com`; that DNS
lookup is unavailable in the local execution environment. Those four original
tests all passed in hosted CI.

The IndexedDB model tests verify tagged-value serialization, null/falsy values,
Date, BigInt, typed arrays, Map/Set cycles and reference identity, compound indexes,
empty stores, omitted versus empty state, validation before mutation and an
aborted transaction after an individual write succeeded. The integrated real
browser test is separately retained and is not replaced by that model.

## Hosted baseline and causal fixes

The originally approved file tree
`fcaee64a7884b732dd232a8ec8241c49aebffdc7` was published as commit
`7b543ba0b4e473ef5fb6cee6afcbd6aaa6b9d69e`. The GitHub API changed commit metadata
while preserving exactly the approved tree from local `aa4fd0dd`.

- [Initial native workflow](https://github.com/Herbertofury/Noxviola/actions/runs/46325160875): Linux normal tests, profile feature tests, formatting, Clippy and optimized CLI build passed. Three other paths exposed concrete issues addressed in the expanded implementation.
- [Initial foundation workflow](https://github.com/Herbertofury/Noxviola/actions/runs/46325180562): the existing native state/controller regression jobs passed on Linux and Windows.

| Observed issue | Causal correction | Additional evidence |
| --- | --- | --- |
| macOS test compile used unavailable `rustix::fs::mkfifoat` | Use the host's supported POSIX `mkfifo` command in the named-pipe fixture | Same cleanup behavior retained; no test removed |
| Windows artifact publication replaced a competing empty directory | Use pinned `renamest::rename_exclusive`, which calls `MoveFileExW` without replacement/copy flags | Original no-replace test retained; independent source review; no overwrite fallback |
| Chrome close reported forced cleanup after its leader exited | Wait for owned helper exit events during the graceful phase, before bounded forced cleanup | Real FIFO-gated descendant test; retained strict browser close assertion |
| A process disappeared during Linux inventory | Treat `ESRCH`, like `ENOENT`, as observed disappearance | Runtime suite repeated successfully; other errors still fail verification |

The initial real Chrome run completed synchronous storage and screenshot work,
then failed its strict successful/unforced close assertion. That failure is
retained as evidence; fixture results do not retroactively turn it into a pass.
The updated hosted workflow reruns the complete real-browser suite with
`--no-fail-fast`, so every independent browser gate can report its result.

The expanded implementation at `56781199` passed eight of eleven real-browser
workflows on Chrome **158.0.8127.36**, including both real lifecycle checks,
synchronous browser use, isolated contexts, remote defaults before page scripts,
and IndexedDB restoration. Its complete native matrix identified additional
platform and integration issues. The completed qualification above verifies the
following causal repairs:

| Observed issue | Causal correction and regression |
| --- | --- |
| macOS license tests rejected the platform's `/var` ancestor alias | Resolve the selected existing parent before creating the private status directory; retain rejection of a linked root and parent traversal |
| Windows profile acquisition queried a bare verbatim volume prefix | Carry the prefix until its root component forms a real directory; test canonical/standard path aliases, shared locks, seed reopening and preserved engine data |
| Windows reported an enforced competing lock as generic I/O | Recognize the native error supplied by `fs2::lock_contended_error()` in both lock APIs; retain unrelated I/O errors and verify actual contention/release |
| Windows normalized `..` out of a traversal-test path before the call | Construct the literal path with `OsString`, assert that `ParentDir` survives, and verify rejection without mutation inside one owned temporary root |
| A fake browser announced readiness before opening its shutdown FIFO | Open the reader first; a deterministic immediate-close regression failed before the fix and passed after it, with strict shutdown receipts unchanged |
| Wheel commands stalled because public pages inherited hidden helper behavior | Keep public pages active for compositor acknowledgements, including after another tab opens; keep storage helpers hidden |
| An empty native file path list left an existing file selection in Chrome | Assign an empty browser `FileList` and dispatch input/change events; retain the real selection-length and file-content assertions |
| Remote `Browser.close` could acknowledge before discovery observed teardown | Reserve closing before forwarding, account for concurrent requests, and retain one independent cleanup owner through reply, rejection, disconnect and explicit shutdown |

The existing native foundation regression workflow at `56781199` passed all
**70 tests on each of Linux and Windows** in
[run 46327204026](https://github.com/Herbertofury/Noxviola/actions/runs/46327204026).

## Hosted qualification scope

`.github/workflows/native-cloak.yml` runs:

- Native contracts, profile-only configuration, formatting, strict Clippy and
  optimized CLI builds on Linux, Windows and macOS.
- All 11 actual-browser workflow tests on an isolated installed Chrome using
  fresh temporary profiles.
- The original Python contracts, including the four DNS cases.
- The original JavaScript build/tests and the native storage payload model tests.
- The original .NET build and SDK delegation/behavior tests.

A host or browser that fails to start causes a failure. Tests requiring a
licensed Cloak engine remain explicitly identified by the preserved SDKs; no key
or browser binary is committed or substituted. The standard hosted browser job
qualifies stock-Chromium CDP workflows, not Cloak's proprietary engine patches.

## Process and state guarantees exercised

Unix process groups keep the leader identity reserved while observing live
members through pidfds or kqueue. Windows uses a suspended-before-assignment Job
Object and verifies its active process count. Graceful close allows helper exit;
forced cleanup remains bounded. Unverified cleanup retains the profile lease
and reports uncertainty. A Unix descendant that deliberately leaves the owned
process group is outside that containment scope.

The retained-command runner uses the same owned supervisor. Tests verify the
actual exit code, cleanup when its caller is cancelled, and argument fidelity.
Unix interruption is forwarded through the reserved group identity; Windows
uses the owned job rather than claiming unsupported console-signal delivery.

Storage restores once per isolated context. Internal helper pages remain hidden
from remote clients, including a second client that independently pauses them.
The relay fixture uses a one-command budget to verify that internal resume traffic
cannot deadlock behind client backpressure. The native browser gates additionally
check settings before first author script, cross-context isolation, locator/key/
file actions, and IndexedDB round-trip through the public Context API.

Five additional real-child/socket server regressions cover accepted and rejected
remote closes, immediate profile reuse, client disconnect, explicit shutdown
takeover, simultaneous closes from two connections, duplicate IDs and tracking
overflow. Both direct and context-defaults relay paths run each case. Cleanup
ownership is independent of the requesting connection, and capacity/profile
ownership remains retained until verified teardown.

## Reproduction

From `native/cloak` with the pinned toolchain:

```sh
cargo test --locked --all-targets --no-fail-fast
cargo test --locked --no-default-features --lib --test profile_contract --test native_profile_contract --test native_session_contract
cargo clippy --locked --all-targets -- -D warnings
cargo fmt --all -- --check
cargo build --locked --release
NOXVIOLA_TEST_BROWSER=/path/to/chrome cargo test --locked --tests --no-fail-fast -- --ignored --nocapture --test-threads=1
cargo run --locked -- compat verify
```

Retained language commands and the exact dependency setup are documented in
`compat/README.md`. The machine-readable conversion gates remain in
`compat/conversion-milestones.json`; final native-engine qualification is a
separate gate from source preservation and stock-browser API acceptance.

## Workspace preservation

Work uses one canonical checkout, one Rust toolchain/cache and one Cargo target.
Task-owned caches and test outputs are excluded from Git; the preserved upstream
snapshot is intentional source, not a duplicate build environment. The committed
qualification record identifies the tested source and public CI evidence so
verification does not depend on retaining a local build cache.
