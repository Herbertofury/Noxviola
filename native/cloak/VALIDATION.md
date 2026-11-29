# Rust parity implementation validation

Date: November 29, 2026. Reference wrapper: CloakBrowser 0.7.3 at
`8a5dafd5520f003f4ec646589694f1e943ce83b1`. This is a development checkpoint,
not a full-parity release. [PARITY.md](PARITY.md) records the remaining product
and engine requirements.

## Evidence boundaries

Local execution uses Linux x86_64 and Rust 1.100.1. The normal tests use fresh
synthetic profiles, real filesystem locks and independent child processes,
loopback HTTP/TLS/SOCKS servers, and local WebSocket CDP fixtures. Those fixtures
exercise implemented code and transport behavior; they do not establish that a
rendering engine implements CloakBrowser's source patches.

The native session contracts compile the actual desktop `session.rs` and execute
its worker, persistence and lease paths without loading the graphics stack.
They verify named storage roots, stable identity, exclusive process ownership,
queued-save completion, linked-path rejection, and renderer lease retention.
They do not qualify real cookies, authenticated sessions, media or rendering.

## Rust implementation checks

| Check | Local result |
| --- | --- |
| Complete default-feature crate suite | 158 passed, 0 failed, 8 real-browser tests explicitly ignored |
| Native profile dependency path, runtime features disabled | 35 passed, 0 failed |
| Strict Clippy on all host targets | Passed with warnings denied |
| Rust formatting | Passed |
| Optimized Linux x86_64 CLI build | Passed; version and parity-gate smoke checks passed |
| Windows and macOS profile paths and exact containment module/tests | Cross-target strict Clippy passed; execution pending |

The 35 profile-path tests are a separate feature-configuration gate and overlap
with the complete suite; they are not counted twice. The suite covers signed
artifact tampering and archive boundaries, authenticated proxy traffic, exact
seed persistence, human input plans, concurrent CDP messages, cancellation,
scoped child-process termination, blocking API ownership and public CLI output.

The local `noxviola-cloak` 0.1.0 executable is 9,789,584 bytes. Its SHA-256 is
`d0783c5f6823996aa43deb2a6b4ac26f360be6bad0961109ef8a00b68e70ad80`.
It is an unsigned development CLI build, not a native browser distribution or
a signed end-user release.

The first combined run exposed a test that tried to force cleanup uncertainty
with a one-nanosecond timeout. Cleanup could legitimately finish first. That
timing assumption was removed: the replacement synchronously reaps only the
announced test-owned PID before yielding, then verifies the real unverified
cleanup path and retained profile lock. The corrected case passed six
independent runs, followed by the complete passing suite.

## Existing foundation regression gates

| Suite | Result |
| --- | --- |
| `native/core` | 8 passed, 0 failed |
| `native/import-enderloom` | 5 passed, 0 failed |
| `native/hermes`, package `talaria-core` | 57 passed, 0 failed |

These 70 baseline tests include exact unknown-data preservation, corruption and
recovery rules, import without source mutation, duplicate tabs, 100-tab restore,
controller event/command behavior and native input forwarding. The underlying
foundation files were not rewritten by this change.

## Cross-platform source checks

The native profile dependency path passes strict Clippy for Windows GNU and
Apple Darwin targets with runtime features disabled. The exact
`runtime/process_tree.rs` module and its platform-specific tests also pass
cross-target strict Clippy through a small temporary harness using the same
Tokio and pinned platform dependencies. This checks the actual Job Object,
process-group metadata and exit-notification API integration without
substituting a mock for the module. These checks are not platform execution or
complete native desktop builds.

Windows process ownership pins process-wrap 11.0.0. Its job assignment suspends
the child until assignment; its wait verifies the job's active-process count.
The preceding 10.0.1 implementation was rejected during source review because
its wait could return before job emptiness was established. The production
dependency graph does not retain that rejected version.

Unix shutdown receipts explicitly report `unix_process_group` scope. The leader
identity remains reserved during Linux group verification, PID handles identify
live members, and a bounded kernel readiness wait observes their exit. A Unix
group does not contain a descendant that deliberately changes groups. Failure
to verify termination retains the lease and reports cleanup uncertainty.

The macOS path uses a scoped process-group inventory, process birth identities
and bounded `NOTE_EXIT` notifications. It distinguishes an already clean group
from one requiring forced cleanup. Three native tests cover clean leader exit,
an exited leader whose real descendant remains alive, and a valid empty
inventory after a preceding syscall error. A Windows native test
cancels a job wait while a real descendant survives its leader, then requires
verified job termination. These platform-specific tests are normal CI tests,
not ignored browser tests; their actual execution is still pending.

## Task preservation and cleanup

The implementation remains in one canonical Git checkout on its task branch.
Generated outputs use one shared Cargo target and cache. The redundant
task-owned target directory (473,845,760 allocated bytes) and an unused duplicate
toolchain (653,434,880 allocated bytes) were removed after verifying ownership
and lack of active use. The pinned toolchain, cross-target libraries, shared
cache, reference checkout and current build outputs are retained for continued
work. Source, unpublished commits, existing project files and user profiles
were preserved. These measurements describe removed allocated file storage,
not a whole-machine free-space benchmark.

## Real browser and native desktop acceptance

The explicit browser suite contains eight tests: CDP storage/input/export,
three human-input paths, persistent and disposable runtime ownership,
multi-profile service behavior, and synchronous Rust storage/screenshot/close.
They require `NOXVIOLA_TEST_BROWSER` and fresh isolated profiles.

The local browser attempt used official Chrome for Testing 158.0.8127.88. The
downloaded archive SHA-256 was
`59e3b43f8b3aaa292238fbdcfb36a93127debd53e212510dcdc2cc8812b4b57e`.
Chrome failed during process-singleton startup with
`socket() failed: Operation not permitted`, before publishing a CDP endpoint.
No browser assertion passed in that attempt. The operating-system restriction
was not bypassed.

The local desktop dependency preflight found no GStreamer, Fontconfig, Wayland
or X11 development packages through `pkg-config`. A complete Servo/Slint desktop
build and rendered native acceptance are not claimed by this checkpoint.

`.github/workflows/native-cloak.yml` prepares Linux, Windows and macOS contract,
formatting, Clippy and CLI build jobs, plus an explicit real-browser job. None
of those hosted jobs has run for this unpublished branch. The native platform
matrix and the eight browser tests remain open until their actual results are
recorded.

## Reproduction

Run from `native/cloak` with the pinned toolchain:

```sh
cargo test --locked --all-targets
cargo test --locked --no-default-features --lib --test profile_contract --test native_profile_contract --test native_session_contract
cargo clippy --locked --all-targets -- -D warnings
cargo fmt --all -- --check
cargo build --locked --release
NOXVIOLA_TEST_BROWSER=/path/to/isolated/chrome cargo test --locked --tests -- --ignored --nocapture --test-threads=1
```

The executable's `parity --require-complete` command intentionally exits 3 while
the required engine and runtime acceptance remains incomplete. A successful
build or test fixture cannot change that release gate to true.
