<p align="center">
  <img src="https://herbertofury.github.io/Noxviola/assets/noxviola-mascot.png" width="300" alt="Noxviola’s purple fox mascot curled around a teal globe">
</p>

<h1 align="center">Noxviola</h1>
<p align="center"><strong>Make the web yours.</strong><br>A personal, customizable browser in development.</p>

<p align="center">
  <a href="https://herbertofury.github.io/Noxviola/">Browser website</a> ·
  <a href="https://github.com/Herbertofury/Noxviola/pull/5">Experimental browser source</a> ·
  <a href="https://github.com/Herbertofury/Noxviola/releases">Release status</a>
</p>

## A browser for your worlds

Noxviola is being developed around named browsing identities, a local-first collection of favorites and media references, and an account organizer for non-secret metadata. Expressive themes, optional tools and a leaner browsing experience are core goals.

Enderloom is the starting point. Technology choices will be evaluated against real compatibility, privacy, resource use and performance requirements, rather than promises of being faster or lighter without evidence.

## Flagship direction: Noxviola Extension Forge

**Rust-first browser extensions, with backwards compatibility and verified automatic optimization.** The planned extension platform will support Rust-authored plugins and preserve ordinary Chromium/Firefox extension compatibility through tested host adapters. A local converter will analyze existing JavaScript/TypeScript extensions, generate eligible Rust/WebAssembly implementations, and retain a candidate only after equivalent functionality, permission boundaries and measurable performance improvements are proven. Original implementations remain available with transparent fallback and rollback. No universal conversion, performance gain or shipped runtime is claimed yet.

**Forge Studio** is the planned integrated extension-development workspace: create and edit Rust or standard WebExtensions, build and reload into isolated live website test panes, inspect runtime behavior, benchmark and optimize, and package extensions without leaving Noxviola. It expands developer mode into a complete local development environment; runtime and UI acceptance are required before release claims.

**Forge Scripts & Styles** is the planned built-in userscript and userstyle platform, targeting Greasemonkey, Tampermonkey, Violentmonkey, ScriptCat, FireMonkey and Stylus feature parity: existing script formats and GM APIs, catalog imports, live site customization, background/scheduled scripts, migration, backups and verified Rust acceleration. No third-party manager should be needed for qualified workflows. Feature parity remains an implementation and runtime acceptance goal.

[Flagship implementation and acceptance roadmap](https://github.com/Herbertofury/Noxviola/issues/20)

## Current status

The public website is live. The experimental browser implementation is in **draft PR #5**, not merged into this branch. There is **no stable browser release**. Logic and packaging checks are not native acceptance; real browsing, session isolation, media support, security and performance still require verification.

## Project continuity

The assistant’s full cross-project backlog is maintained on one [Assistant-Backlog wiki page](https://github.com/Herbertofury/Noxviola/wiki/Assistant%E2%80%90Backlog). Historical records and files remain preserved; this front-page refresh does not remove them or mark unfinished work complete.

Never commit private profiles, account records, credentials or personal collections to this public repository.


## Shared browser technology

Noxviola is also the **canonical reusable browser engine and host SDK** for the owned application portfolio, including Mod Workshop, Mod Organizer variants and Enderloom. See [the owner contract and pinned migration sources](docs/SHARED-BROWSER-TECHNOLOGY.md). The first native consumer-host candidate is [source commit 2122e9f](https://github.com/Herbertofury/Noxviola/commit/2122e9f14f844fbbb8b4d2dd00a24e7b59382787); this is not a stable release or a verified embedded browser.
