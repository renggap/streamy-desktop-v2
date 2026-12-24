# Streamy Desktop v2

Windows desktop app (Tauri 2 + Rust + Svelte 5) that streams the microphone (with DeepFilterNet3 noise suppression) or a local-file playlist (switchable live) to SHOUTcast v2 (DNAS2) and Icecast servers over Ultravox 2.1 or ICE/1.0, plus an MP3 recorder with its own quality setting. Updates itself silently from GitHub Releases. Faithfully ported from Streamy Android.

## Hard Rules & Principles

- **LAME is LGPL.** Vendored under `crates/streamy-lame/vendor/lame` (encoder-only subset of LAME 4.1: `include/` + `libmp3lame/*.c,*.h` + `libmp3lame/vector/lame_intrin.h`, plus `configMS.h`/`config_unix.h`; no `mpglib`). Kept as a separate dynamically-loaded/shared library (`libmp3lame.dll` on Windows, `.so` for Linux dev). `config.h` is never committed next to the sources: `build.rs`, `CMakeLists.txt` and `scripts/build-lame-dll.ps1` copy the platform's `config_*.h` into the build dir first on the include path (upstream `Makefile.MSVC` recipe). Preserves `crates/streamy-lame/lame_notice.txt` and relinkability instructions in `scripts/README-relink.md`.
- **Protocol behavior is pinned by golden vectors and live tests.** Ultravox handshake, XTEA cipher, ADTS-wrapped AAC, and in-stream `0x902` XML metadata are pinned byte-for-byte by golden vectors (`UvoxXteaTest`).
- **Teardown & idempotency discipline.** Single idempotent teardown paths, race guards, bounded joins (500 ms) on network closes, no leaked sockets, threads, or encoder handles.
- **Secrets stay in Credential Manager / env only.** Passwords never logged in plaintext. Windows Credential Manager stores passwords per profile ID. Logs redact Basic auth tokens and password fields.

---

## Architecture & Layout

```
streamy-desktop-v2/
  Cargo.toml                       Cargo workspace root
  crates/
    streamy-core/                  Platform-neutral core (builds & tests on Linux and Windows)
      src/core/                    XTEA, Ultravox framing, ADTS, WireSafety, AudioConfigRules,
                                   DjProtocol, backoff ladder, LevelTap, TeardownState
      src/net/                     UvoxClient, IcecastSourceClient, StreamTransport
      src/audio/                   AudioSource trait, pipeline, rubato resample, stream sinks
                                   (pass-through or re-encoding), symphonia file decoder, playlist
                                   player, mic/playlist switch, DeepFilterNet3 mic processor (dfn3_rs)
      src/session/                 stream_session, record_session
      tests/                       Golden vector unit tests, mock servers, session lifecycle
    streamy-lame/                  Vendored LAME 4.1 (encoder-only) + safe Rust FFI wrapper
  src-tauri/                       Windows desktop shell
    src/audio_cpal.rs              WASAPI AudioSource via cpal: noise suppression + rubato resampling
    src/audio_out.rs               Speaker monitoring of the playlist (cpal output)
    src/power.rs                   SetThreadExecutionState sleep inhibitor
    src/secrets.rs                 Windows Credential Manager via keyring
    src/storage/                   SQLite profiles (rusqlite) & atomic JSON preferences
    src/commands.rs                Tauri IPC command handlers
    src/events.rs                  Tauri UI event emitters
    src/tray.rs                    System tray menu & window minimize-to-tray
    src/logging.rs                 Tracing rolling file logger with credential redaction
    src/updater.rs                 Background auto-update from GitHub Releases (installs when idle)
  src/                             Svelte 5 + Vite + TypeScript + Tailwind v4 UI (JokoUI style: light, dark accent)
    src/i18n/                      Strict 1:1 translation dictionaries (en, id)
    src/lib/store.svelte.ts        Single app store: status polling + events, actions, toasts
    src/lib/errors.ts              Maps backend error codes/messages to friendly, translated text
    src/lib/components/            Sidebar, on-air hero, source switch, playlist, mic, servers, settings
  scripts/                         LAME build & relinking scripts, release.mjs (version bump + tag)
  docs/                            Design documentation & porting roadmap
```

---

## Building & Verification

### Prerequisites
- **Rust:** Stable 1.80+ (`x86_64-pc-windows-msvc` on Windows; standard toolchain on Linux)
- **Node.js:** v24+
- **Linux dev packages:** `libasound2-dev libwebkit2gtk-4.1-dev build-essential`

### 1. Run Workspace Tests (Core + LAME + Desktop)
```bash
cargo test --workspace
```
Runs 60 automated unit, golden vector, mock server, and concurrency tests.

### 2. Verify i18n Key Parity (English / Indonesian)
```bash
npm run test:i18n
```
Asserts 100% key parity between English and Indonesian dictionaries with no empty translations.

### 3. Frontend Unit Tests
```bash
npm test
```
Vitest runs the store logic in `src/**/*.test.ts` (server selection, settings reload on failed save).

### 4. Verify Frontend Typecheck & Build
```bash
npm run check
npm run build
```
Runs `svelte-check` with TypeScript validation and Vite production bundling.

### 4. Build Windows NSIS Installer (on Windows)
```powershell
./scripts/build-lame-dll.ps1
npm run tauri build
```
Generates a per-user NSIS installer in `src-tauri/target/release/bundle/nsis/` bundling the app, `lame_enc.dll`, and WebView2 bootstrapper.

### 5. Publish a release (auto-update)
```bash
npm run release -- 2.1
git push origin HEAD v2.1
```
Versions are `major.minor` (shown as `v2.1` in the sidebar; stored as `2.1.0`). The tag starts `.github/workflows/release.yml`, which builds, signs and publishes the installer plus `latest.json` as a GitHub Release. Installed apps check shortly after launch and every 6 hours, download in the background, and install quietly (then reopen) only when nothing is on air, recording, mic-testing or playing.

Signing: the updater's public key is in `src-tauri/tauri.conf.json`. The private key must be in the repository secret `TAURI_SIGNING_PRIVATE_KEY` (and `TAURI_SIGNING_PRIVATE_KEY_PASSWORD` if it has one); never commit it. Losing it means installed apps can no longer verify updates.

---

## LGPL Relinking & Replacement

In compliance with the GNU LGPL v2.1 for LAME MP3 Encoder:
- The LAME encoder is compiled as a standalone dynamic library (`libmp3lame.dll`).
- End-users can compile their own custom or modified LAME DLL using `scripts/build-lame-dll.ps1` and drop it into the application installation directory.
- Detailed relinking instructions are provided in `scripts/README-relink.md` and accessible directly in the app's **Settings > License & Relinking (LGPL)** tab.

---

## Manual QA Verification Matrix (Windows)

| Test Case | Procedure | Expected Result |
| :--- | :--- | :--- |
| **1. Mic check** | Pick the input device in the Microphone card, click **Test mic**, speak. | Meter shows live level on a −60…0 dB scale with peak hold; CLIP lights above −0.5 dBFS. Gain slider (−30…+12 dB) and Mute take effect immediately. |
| **2. Broadcast to DNAS 2** | Add a *SHOUTcast source* server, click **Go live**. | Status pill goes Off air → Connecting → On air; time and bytes sent count up. A wrong password shows a plain-language error with Retry and Details. |
| **3. AzuraCast DJ** | Add a *DJ / streamer* server with *AzuraCast / Icecast*, DJ user, password, DJ port 8005, mount `/`. | Goes live; listeners hear the stream. |
| **4. Now playing** | Type a title in Now playing, press Enter (before or while live). | Before going live: queued and sent on connect. While live: "Title updated for listeners." |
| **5. Server kill & reconnect** | Stop the server while live. | Pill shows **Reconnecting (attempt n)** and a hint; resumes On air when the server returns. |
| **6. Stop mid-backoff** | Click **Cancel** while reconnecting. | Stops at once and returns to Off air; no further attempts. |
| **7. Record** | Click **Record** idle (mic-only file) and while live (records the broadcast), or tick *Record every broadcast automatically*. | MP3 lands in the recordings folder; timer and size update; Open folder works. |
| **8. Close to tray** | Close the window while live or recording. | Window hides; broadcast continues; tray tooltip shows the state; left-click restores. Closing while idle quits. |
| **9. Sleep inhibition** | Broadcast for 30 minutes with sleep enabled. | The PC stays awake until the broadcast and recording both stop. |
| **10. Credentials** | Save a server with a password, restart. | Password lives in Credential Manager; the editor shows "Saved · leave empty to keep"; deleting the server removes it. |
| **11. Language** | Settings › General › Bahasa Indonesia. | Every card and dialog switches language instantly, no reload. |
| **12. Playlist** | Add MP3/WAV/FLAC/OGG/M4A files (Add files or drag onto the window), play, seek, reorder, remove. | Tracks show title and length; playback is heard in the speakers when *Hear in speakers* is on; auto-advance and repeat work; the queue survives a restart. |
| **13. Source switch** | Go live on Microphone, switch to Playlist and back while live. | Switch is instant with no reconnect; listeners hear only the selected source; with *Send each track's title* on, each new track updates the title. |
| **14. No mic** | Unplug the mic, select Playlist, go live. | Broadcast starts from the playlist; the Microphone tile shows it is unavailable; pausing the playlist sends silence instead of dropping the connection. |
| **15. Noise suppression** | Run a fan near the mic, Test mic, switch Noise suppression Off → Low → Medium → High (also while live). | Fan noise drops at each step without clicks or dropouts; speech stays clear; the playlist is never processed. |
| **16. Recording quality** | Set 320 kbps Stereo, go live on a 64 kbps mono server, Record. Then set it to match the server and record again. | First file is 320 kbps stereo 44.1 kHz; the second is the broadcast's own frames (64 kbps mono). Standalone recordings use the setting too. |
| **17. Auto-update** | Install an older release, publish a newer tag, launch and leave the app idle. | Sidebar shows "Downloading v… · n%", then "Updating to v…"; the app closes and reopens on the new version with settings, servers and playlist intact. While on air it waits ("v… ready"). |
| **18. Multi-server** | On Servers, tick two servers with the same bitrate/channels/sample rate, Go live. Then tick a third with a different bitrate. | Both go On air together with one encoder; the Servers page shows a Live badge per server. The mismatched third is refused up front ("audio settings differ") and nothing connects. Stop one server while live: that badge turns Failed, the broadcast stays On air on the other. Type a title while live: every server's listeners see it, and one toast reports the combined verdict ("Title updated" only if all servers took it). Two DNAS v2 streams on one server with different Stream IDs: each gets the title on its own sid. |

---

## License

- Streamy Desktop: [MIT License](LICENSE)
- LAME MP3 Encoder: [GNU LGPL v2.1](crates/streamy-lame/lame_notice.txt)
