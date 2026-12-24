# Check a Noxviola SDK integration

Use this check when wiring up a browser host. It tells you whether the exact SDK source, a consuming Rust crate and its lockfile agree. **It does not open a browser, adopt profiles, change pins or certify a renderer.**

## Which source do I need?

- [Shared process-host SDK](https://github.com/Herbertofury/Noxviola/tree/1839a90d42a20731469970e4b3de0bb4792db7b9/native/core): version 1 request encoding, bounded input and profile naming. It is separate from the standalone Rust reader. The core is GPL-3.0-only. Verify the full distribution boundary before shipping.
- [Source contract](https://github.com/Herbertofury/Noxviola/blob/main/docs/sdk/host-v1.json): the reviewed revision, tree and supported checks. This is not the version number of a stable browser.
- [Mod Workshop](https://github.com/Herbertofury/Mod-Workshop/wiki/Noxviola-Browser) is a real consumer. It supports checking requests through the SDK without launching the host.

## Check before upgrading

Start in Noxviola’s default checkout, using Python 3.11+ and Git. Local `--source` qualification requires Git 2.35.2 or newer so the checker can safely disable [filesystem monitor hooks](https://git-scm.com/docs/git-config#Documentation/git-config.txt-corefsmonitor). It also refuses active checkout filters on tracked SDK source before checking working-tree status, without changing your Git configuration. The first command is offline. For the second, substitute the existing SDK checkout, the consumer's direct Cargo manifest and the workspace lockfile. The SDK checkout must contain `native/core` from the pinned integration commit.

```sh
python tools/check_browser_sdk.py --json
python tools/check_browser_sdk.py --source SDK_ROOT --manifest CONSUMER_CARGO_TOML --lock WORKSPACE_CARGO_LOCK --require request-roundtrip --check-upstream --json
```

The second command makes one read-only GitHub branch check. Omit `--check-upstream` for local-only checks. Look for `source_checked`, `consumer_checked` and, when requested, `upstream_checked`. Each must be true for the check you requested. A missing lock, changed core, wrong revision, branch dependency or unsupported requirement returns exit 2. Reconcile the exact revision and repeat testing rather than editing the lock by hand. If upstream moved, compare the new code, actual capability changes and rollback behavior before accepting it. A moving branch does not update your app automatically.

Run the following **from the SDK checkout**, not from the default branch:

```sh
cargo test --locked --manifest-path native/core/Cargo.toml
cargo clippy --locked --manifest-path native/core/Cargo.toml --all-targets -- -D warnings
```

The SDK tests cover request round trips, distinct profile namespaces, incorrect inputs, recovery and bounded decoding. The CLI will refuse `--require rendering`. Keep the existing compatible backend for accounts, live navigation, extensions, media, accessibility and docking until each workflow has independent runtime evidence. A successful codec test does not grant access to anyone's account or local data.

See the [shared browser technology contract](https://github.com/Herbertofury/Noxviola/blob/main/docs/SHARED-BROWSER-TECHNOLOGY.md) for consumer contributions, license review and promotion requirements.
