# AGENTS.md

Guide for coding agents working in this repository. Human-facing overview lives in `README.md`; design decisions in `docs/PLAN-final.md`.

## What this is

Streamy Desktop v2: Windows desktop app (Tauri 2 + Rust + Svelte 5) that streams a microphone (DeepFilterNet3 noise suppression) or a local-file playlist to SHOUTcast v2 (DNAS2) / SHOUTcast v1 / Icecast (AzuraCast DJ), plus an MP3 recorder with its own quality setting. Silent auto-update from GitHub Releases. Ported from Streamy Android.

Dev machine is Linux; the product is Windows-only. Keep the Windows-specific shell in `src-tauri/`; everything else must build and test on Linux.

## Layout

```
Cargo.toml                  workspace: crates/streamy-core, crates/streamy-lame, src-tauri
crates/streamy-core/        platform-neutral core (Linux + Windows)
  src/core/                 xtea, framing (Ultravox/ADTS), wire_safety, audio_config_rules,
                            backoff, level, teardown_state
  src/net/                  uvox (Ultravox 2.1), icecast, shoutcast_v1, fallback, transport, client
  src/audio/                source trait, pipeline, resample (rubato), sink (MP3 direct/encode),
                            decoder (symphonia), player, switch (mic<->playlist), denoise (DeepFilterNet3)
  src/session/              stream_session (lifecycle, reconnect, title ack, N destinations), record_session
  tests/                    golden vectors, mock servers, session/transport lifecycle, env-gated live test
crates/streamy-lame/        vendored LAME 4.1 (encoder-only subset) + safe Rust FFI wrapper
src-tauri/                  Windows shell: audio_cpal (WASAPI in), audio_out (speaker monitor),
                            power, secrets (Credential Manager), storage/ (SQLite + prefs JSON),
                            commands.rs (IPC), events.rs, tray.rs, logging.rs, updater.rs
src/                        Svelte 5 + Vite + TS + Tailwind v4 UI
  src/i18n/                 en.ts, id.ts (strict 1:1 parity), index.svelte.ts
  src/lib/store.svelte.ts   single store: 1 s status polling + events, actions, toasts
  src/lib/errors.ts         maps backend error text -> friendly translated message
  src/lib/components/       Sidebar, OnAirHero, SourceSwitch, PlaylistPanel, ServersPage, ...
scripts/                    build-lame-dll.ps1, release.mjs, test-i18n.mjs, README-relink.md
docs/PLAN-final.md          locked decisions and porting roadmap
```

Generated: `src-tauri/gen/schemas/`, `dist/`, `target/`, `src-tauri/target/`, `node_modules/`, `dist-release/`. Never commit `*.dll`, `*.so`, `*.exe`, `config.h` next to LAME sources, or any key/credential.

## Hard rules

1. **LAME is LGPL.** Stays a separate dynamically loaded library (`libmp3lame.dll`). `build.rs` copies `configMS.h` / `config_unix.h` into `OUT_DIR` as `config.h`; never commit `config.h` under `vendor/lame/`. Keep `crates/streamy-lame/lame_notice.txt`, `scripts/README-relink.md`, and the NSIS hook (`src-tauri/windows/hooks.nsh`) that ships/removes the DLL next to the exe.
2. **Protocol behavior is pinned.** Ultravox handshake, XTEA cipher, ADTS AAC, in-stream `0x902` metadata, DJ port chain, fallback stickiness, v1 reconnect are locked by golden vectors and mock-server tests. Do not change wire bytes without updating the pins and saying why.
3. **Teardown discipline.** Single idempotent teardown path per session, generation counters for stale callbacks, race guards, bounded joins (300-500 ms) on socket closes. No leaked sockets, threads, cpal streams, or `lame_close`-less encoder handles.
4. **Secrets never in plaintext.** Passwords live in Windows Credential Manager keyed by profile ID (`src-tauri/src/secrets.rs`); SQLite stores only a reference. Never log passwords or Basic auth tokens; `logging.rs::redact_credentials` is the safety net, not an excuse. Signing private key (`TAURI_SIGNING_PRIVATE_KEY`) is a repo secret only.
5. **i18n parity.** Every new UI string goes in both `src/i18n/en.ts` and `src/i18n/id.ts` with the same key. `npm run test:i18n` enforces it in CI.
6. **Frontend/backend types mirror.** `src/types.ts` and `src/lib/api.ts` mirror serde names and event names from `src-tauri/src/commands.rs` and `events.rs`. Rename one side, rename the other.
7. **Windows-first cfg.** Windows-only code uses `#[cfg(windows)]` with a working non-Windows fallback so `cargo test --workspace` passes on Linux.

## Commands

```bash
cargo test --workspace          # all Rust tests (core + LAME + desktop), Linux and Windows
npm run test:i18n               # en/id key parity, no empty strings
npm test                        # vitest: store logic (src/**/*.test.ts)
npm run check                   # svelte-check + tsc
npm run build                   # Vite production bundle -> dist/
npm run tauri dev               # run the app (needs LAME .so on Linux, see below)
```

Windows installer (Windows only):
```powershell
./scripts/build-lame-dll.ps1    # MSVC build of libmp3lame.dll -> target/lame-dist/, src-tauri/windows/
npm run tauri build             # NSIS installer -> src-tauri/target/release/bundle/nsis/
```

Release:
```bash
npm run release -- 2.6          # bumps package.json, tauri.conf.json, src-tauri/Cargo.toml, Cargo.lock; commits; tags v2.6
git push origin HEAD v2.6       # tag push starts .github/workflows/release.yml
```

Versions are `major.minor` (stored as `major.minor.0`). Release workflow rejects a tag that does not match `tauri.conf.json`. Store build is `workflow_dispatch` only (`tauri.store.conf.json`, perMachine NSIS, no updater signature).

Run all checks before claiming done: `cargo test --workspace && npm run test:i18n && npm test && npm run check && npm run build`.

## Environment-gated tests

`crates/streamy-core/tests/live_tests.rs` runs a real DNAS2 handshake only when `STREAMY_TEST_HOST` / `STREAMY_TEST_PASSWORD` (or `STREAMY_LIVE_*`) are set; otherwise it prints "skipping" and passes. Do not make it fail when unset.

## Conventions

- **Rust:** `parking_lot::Mutex` over std, `thiserror` for error enums, `tracing` for logs. Tauri commands return `Result<T, String>`; the frontend maps error text in `src/lib/errors.ts` (first regex wins, bare `snake_case` codes hide the detail). Add a new code to both `commands.rs` and `RULES` in `errors.ts`.
- **Sessions:** `stream_session.rs` owns lifecycle (`Profile -> AudioPipeline -> [StreamTransport -> SourceClient; one per selected server]`), backoff ladder from `core/backoff.rs`, 250 ms level-drop throttle, generation counter on every start. All selected servers share one encoder; the first profile's clamped `AudioConfig` is the format and any server whose clamped config differs is refused with `audio_config_mismatch` before anything connects. Aggregate `StreamState` is best-of across destinations (any Live wins; Error only when all failed); per-server bytes/state live in `StreamStats.servers`. Title pushes fan out to every destination; the UI gets ONE aggregated `TitleAck` per user push (`pending_verdict`, `ok` only if every live destination answered ok, 10 s deadline). The v1 leg's `admin.cgi?mode=updinfo` carries `&sid=N` for DNAS v2 stream N (v1 DNAS has no sid; `sid=1` sends nothing). `record_session.rs` reuses the same pipeline fan-out.
- **Tests:** unit tests inline with `#[cfg(test)]`; integration tests in `crates/streamy-core/tests/`. Protocol tests compare byte vectors. Mock servers bind ephemeral ports and must tolerate Windows RST races (see `v1_client_tests.rs` for the listener-rebind pattern) and Windows' sequential ephemeral ports: stray dials from other tests land on a mock listener, so mocks must ignore connections without a real login and never exit on a connection count.
- **Frontend:** Svelte 5 runes (`$state`, `$derived`), no stores from `svelte/store`. Single app store in `store.svelte.ts`; components read from it, do not duplicate state. UI text via `t("key")`, never hardcoded English. Tailwind v4 utility classes, JokoUI-style light theme with dark accent.
- **Commits:** imperative, lowercase, scoped prefix (`Playlist: ...`, `release: v2.5`, `fix(ci): ...`). One concern per commit.
- **Dependencies:** stdlib/platform first. Rust deps must be pure-Rust or already present in the lockfile; no new system codecs (symphonia only). Node deps need a reason beyond convenience.

## CI

`.github/workflows/ci.yml` on push/PR to `main`: Linux (`cargo test --workspace`, `npm ci`, i18n, svelte-check, Vite build) and Windows (MSVC LAME DLL, `cargo test --workspace`, `tauri build`, artifact upload). Both must stay green; Windows-only paths must still compile on Linux via `cfg`.

## Manual QA

Full Windows matrix is in `README.md` (18 cases: mic, DNAS2, AzuraCast DJ, now playing, reconnect, record, tray, sleep, credentials, language, playlist, source switch, no mic, noise suppression, recording quality, auto-update, multi-server). Touching streaming, recording, or UI flows means walking the relevant rows.
