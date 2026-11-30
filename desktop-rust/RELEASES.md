# Release & Build Process — Keyboard Helper (Desktop)

Source of truth for how releases are cut, how OTA works, and what to verify
before tagging. Read this before making any release-related change.

Repo: `github.com/IgorSterkhov/snippets_helper`. Desktop app lives in
`desktop-rust/`.

---

## 1. Release channels

Two tag prefixes. Pick the right one based on what changed.

### `v<semver>` — full release
Triggers both the native build (.dmg / .exe / .nsis) **and** the frontend OTA
zip. Use when:
- Anything in `desktop-rust/src-tauri/` changed (Rust code, deps, tauri.conf).
- First release of a new semver (even if content is unchanged).
- You want a native installer for users to download fresh.

### `f-<YYYYMMDD-N>` — frontend-only OTA
Skips the native build entirely. Use when:
- Only files under `desktop-rust/src/` changed (JS / CSS / HTML / assets).
- Rust + deps are untouched.
- You want users' running apps to update in ~2 seconds without reinstall.

Tag convention: `f-YYYYMMDD-N` where `N` is a sequence counter for the day
(e.g. `f-20260421-1`, `f-20260421-2`).

**What users see:**
- A `v*` release goes to the native updater (`tauri-plugin-updater`) → shows
  "Download & Install" for a new .dmg/.exe.
- Every release (either flavour) publishes a frontend manifest → shows
  "Apply" in the sync indicator, reloads WebView with the new bundle.
- For `f-*` releases the `latest.json` from the last `v*` release is
  carried forward, so the native updater never 404s.

### Semver bump policy

Pick the semantic version before choosing the tag channel:

- **Patch** (`X.Y.Z+1`) — bug fixes, small UI polish, copy/help updates, and
  narrow behavior fixes that do not add a new workflow or IPC/API surface.
- **Minor** (`X.Y+1.0`) — new modules, new visible workflows, new provider
  integrations, new API/Tauri command surface, synced data features, or
  substantial cross-module behavior. Example: adding the AI Agent module and
  DeepSeek/Telegram control surface is a minor release, not a hotfix.
- **Major** (`X+1.0.0`) — incompatible local DB/API/sync protocol changes,
  removed workflows, breaking migrations, or changes that require explicit
  user data migration planning.

The tag channel is still a delivery mechanism:

- A frontend-only change may use `f-*` only if it does not require a native
  version bump and does not change IPC signatures.
- A minor/major bump, or any change in `desktop-rust/src-tauri/`, must use
  `vX.Y.Z`.

---

## 2. Cutting a release — step by step

### 2.1 Sanity checks before tagging
```bash
# Rust compiles?
cd desktop-rust/src-tauri && cargo check
# Frontend tests pass?
cd ../src && python3 dev-test.py        # expects all smoke tests to PASS
# Help release history includes the tag you are about to publish?
grep -F "<TAG>" release-history.md
```
If either fails, fix before tagging.

`desktop-rust/src/release-history.md` is the Help modal's release-history
source for frontend OTA bundles. Update it before every `v*` or `f-*` tag; CI
fails the release if the current tag is missing from that file.

### 2.1.1 Recommended Codex approval prefixes

Desktop releases repeatedly need a small, predictable set of commands. Prefer
these scoped approval prefixes over broad shell approvals:

```text
["wget"]
["git", "commit"]
["git", "tag"]
["git", "add", "desktop-rust/CHANGELOG.md"]
["git", "add", "desktop-rust/src-tauri/Cargo.toml"]
["git", "add", "desktop-rust/src-tauri/Cargo.lock"]
["git", "add", "desktop-rust/src-tauri/tauri.conf.json"]
["git", "add", "desktop-rust/RELEASES.md"]
["python3", "dev-test.py"]
```

Do not approve a general `/bin/bash -lc` prefix for release work. Pushes that
embed `GIT_SSH_COMMAND=...` and tag names should remain explicit per command,
especially `git push origin vX.Y.Z`.

### 2.2 For a `v*` release
```bash
# 1. Bump version in BOTH files to the same value
#    desktop-rust/src-tauri/Cargo.toml       -> version = "X.Y.Z"
#    desktop-rust/src-tauri/tauri.conf.json  -> "version": "X.Y.Z"
# 2. Refresh Cargo.lock
cd desktop-rust/src-tauri && cargo check
# 3. Update desktop-rust/CHANGELOG.md (add a section at the top)
# 4. Commit + tag + push
cd /repo/root
git add desktop-rust/src-tauri/Cargo.toml \
        desktop-rust/src-tauri/tauri.conf.json \
        desktop-rust/src-tauri/Cargo.lock \
        desktop-rust/CHANGELOG.md \
        <other changed files>
git commit -m "<one-line subject> (vX.Y.Z)"
git tag vX.Y.Z
git push
git push origin vX.Y.Z
```

### 2.3 For a `f-*` release
No version bump needed. The bundled native `.dmg` stays pinned to whichever
`v*` release is latest; the `f-*` release only produces a new frontend bundle.
```bash
git add desktop-rust/src/<changed files>
# Include this whenever the visible Help release history changes.
git add desktop-rust/src/release-history.md desktop-rust/CHANGELOG.md
git commit -m "<one-line subject>"
TAG="f-$(date +%Y%m%d)-1"     # bump -1 → -2 if releasing multiple on the same day
git tag "$TAG"
git push
git push origin "$TAG"
```

### 2.4 Verifying the release landed
- GitHub Actions: `https://github.com/IgorSterkhov/snippets_helper/actions`
- Full release: the tag page should have 5–7 assets (.dmg, .exe, frontend
  zip, `frontend-version.json`, `latest.json`, etc.).
- Frontend-only: three assets (`frontend-*.zip`, `frontend-version.json`,
  `latest.json`).
- Quick smoke test from the shell. Prefer the tag-specific URL you just
  released, because `/releases/latest` may be easy to confuse with the carried
  native `latest.json` on `f-*` releases:
  ```bash
  wget -qO- https://github.com/IgorSterkhov/snippets_helper/releases/download/<TAG>/frontend-version.json
  # must return JSON whose version ends with the released frontend SHA
  ```
- For `f-*` releases, `latest.json` is expected to stay on the most recent
  native `v*` version; the frontend manifest is the file that must change.

---

## 3. What CI does (`.github/workflows/release-desktop.yml`)

```
v* tag:   preflight ──► create-release ──► release (macos + windows) ──► release-frontend
f-* tag:  preflight ──► release SKIPPED ─────────────────────────────► release-frontend
main:     preflight SKIPPED ──► release (cache-seed only)
```

`preflight` first requires an exact `## <TAG> (` heading in the frontend Help
release history. Native `v*` tags also require the tag version to match
`Cargo.toml`, `Cargo.lock`, and `tauri.conf.json`. It then runs the frontend
browser smoke suite for both tag types; native tags additionally run locked
Rust check/tests on Ubuntu with disposable voice sidecar stubs, the real
standalone MCP helper, and a scoped read/stop/restart subprocess test. A failed
preflight blocks release creation and frontend asset packaging; the `main`
cache-seed path remains independent. The frontend packaging job repeats the
release-history check as defense in depth.

Key steps in `release-frontend`:
1. Compute version = `<NATIVE>-f<sha>`. For `f-*` tags, `<NATIVE>` is read
   from the most recent `v*` tag so the two stay in sync.
2. Verify `desktop-rust/src/release-history.md` mentions the current tag. This
   makes the Help modal history a release gate instead of an easy-to-forget
   manual follow-up.
3. Overwrite `desktop-rust/src/frontend-version.json` with that value, then
   zip the `src/` tree (minus dev-only files `dev.html`, `dev-mock.js`,
   `dev-test.py`, `__pycache__/`).
4. Sign the zip with `rsign2` using `secrets.TAURI_SIGNING_PRIVATE_KEY`
   (same key as native updater).
5. Write `frontend-version.json` manifest with version / url / signature
   (base64 of the `.sig` file contents) / sha256.
6. For `f-*` tags, copy the most recent `v*` release's `latest.json` into
   this release so the native updater endpoint keeps resolving.
7. Upload everything to the tag's GitHub release.

**Never edit the pubkey, endpoints, or sign command without reading §7.**

### 3.1 Sidecar binary cache diagnostics

The native release job builds `whisper-server` and `llama-server` sidecar
binaries before Tauri packaging. The slow block is usually
`Build llama-server from source (for Gemma post-processing)`, especially on
macOS with Metal enabled.

`keyboard-helper-mcp` is not a voice sidecar. Build it from the same source
revision and Rust target as the desktop app, regardless of voice cache hits.
For a source checkout, run `python3 scripts/build_mcp_bridge.py --test` from
`desktop-rust/` before building the Tauri crate (add `--release` for a native
package). The script stages the executable in `src-tauri/binaries/`. It keeps
the helper's Cargo outputs separate from Tauri's sidecar copies. Native
installers include this console binary beside the desktop executable; never
add it to an OTA zip or give the renderer a shell-execute capability for it.

The `Cache sidecar binaries` step only skips those builds when
`steps.sidecars-cache.outputs.cache-hit == 'true'`. If the later
`Build whisper-server from source` or `Build llama-server from source` steps
run, the cache was missed.

Check the cache state via the Actions caches API, not release artifacts:

```bash
wget -qO- 'https://api.github.com/repos/IgorSterkhov/snippets_helper/actions/caches?per_page=100'
```

Look for keys like:

```text
sidecars-macOS-whisper-...-llama-...-v2
sidecars-Windows-whisper-...-llama-...-v2
```

Important finding from the `v1.3.27` release investigation:

- `WHISPER_CPP_VERSION` and `LLAMA_CPP_VERSION` were unchanged from
  `v1.3.26`, but macOS still rebuilt `llama-server`.
- The caches API showed sidecar caches under tag refs such as
  `refs/heads/refs/tags/v1.3.26` and `refs/heads/refs/tags/v1.3.27`, not under
  `main`.
- A tag-scoped cache from `v1.3.26` is not enough to make `v1.3.27` fast.
  The workflow comments expect a main-branch seed cache, but `on.push.paths`
  only triggers that seed when `desktop-rust/WHISPER_CPP_VERSION`,
  `desktop-rust/LLAMA_CPP_VERSION`, or the workflow file changes. A normal
  release bump commit does not seed sidecar caches on `main`.

If a future full release spends a long time on macOS `llama-server`, first
verify whether a `main`-scoped sidecar cache exists. If not, expect the first
tag for that sidecar key to be slow. Fixing this properly likely means adding
`restore-keys` and/or a manual `workflow_dispatch` seed-cache path instead of
assuming every main push primes the cache.

---

## 4. Local development & testing

### 4.0 Linux host prerequisites
On Debian-like hosts, `cargo check` for Tauri/WebKit needs native system
headers in addition to the Rust toolchain:

```bash
sudo apt-get install -y pkg-config libgtk-3-dev libwebkit2gtk-4.1-dev \
  libayatana-appindicator3-dev librsvg2-dev patchelf libxdo-dev libasound2-dev
```

If `cargo` is not on `PATH` on the shared host, use the rustup-installed binary:

```bash
/home/aster/.cargo/bin/cargo check
```

### 4.1 Browser mock (fast UI iteration, no Rust)
```bash
cd desktop-rust/src && python3 -m http.server 8000
# Visit http://localhost:8000/dev.html
```
- `dev-mock.js` stubs ~95 Tauri commands against `localStorage` with
  pre-populated fixtures.
- Reset state: DevTools → `localStorage.clear(); location.reload()`.
- When adding a new Tauri command, mirror it in `dev-mock.js` or the browser
  dev page will log `[mock] Unhandled command: <name>`.

### 4.2 CDP smoke tests
```bash
cd desktop-rust/src && python3 dev-test.py
```
Launches headless Chrome against the browser mock and runs the CDP smoke
suite. Must stay green before any tag.

Requires `google-chrome` and Python `websockets`. On Debian:

```bash
sudo apt-get install -y python3-websockets
```

If `pip` is unavailable and system install is not possible, a temporary
workaround is to download/extract the Debian package and run with `PYTHONPATH`
pointing at its `usr/lib/python3/dist-packages`.

### 4.3 Docker (real Tauri / WebKit build)
```bash
cd desktop-rust
./dev-docker.sh dev            # cargo tauri dev with X11 forwarding
./dev-docker.sh build          # AppImage production build
./dev-docker.sh shell          # interactive shell in the container
./dev-docker.sh test           # cargo check + test in an isolated source copy
./dev-docker.sh rebuild        # rebuild the image from scratch
```
Image is based on Debian bookworm + webkit2gtk-4.1 + Rust + `cargo-tauri`
+ xvfb/imagemagick/python3-pil for headless screenshot tests.
The `test` mode mounts the repository read-only, copies it inside the disposable
container without ignored build/cache directories, and creates Linux-only
sidecar stubs in that copy. Generated Tauri metadata and sidecar files never
touch the worktree.

### 4.4 `KH_FORCE_SHOW` env var
The main window is hidden by default (user reveals with Alt+Space). Set
`KH_FORCE_SHOW=1` when launching the binary to force it visible on startup
— handy for headless CI tests, or when debugging "why isn't my window
showing up".

---

## 5. OTA architecture in one page

### 5.1 Custom URI scheme `khapp://`
The main window loads `khapp://localhost/index.html`. The scheme handler
(in `desktop-rust/src-tauri/src/lib.rs`) checks the override directory
first and falls back to bundled assets via `app.asset_resolver()`.

### 5.2 State files (under `app_data_dir/`)
| File | Purpose |
| --- | --- |
| `frontend-current.txt` | Pointer — version string currently applied |
| `frontend-<version>/` | Extracted zip for each known version |
| `frontend-prev.txt` | Version to roll back to on failure |
| `frontend-tentative.txt` | Marker: last apply not yet confirmed |

### 5.3 Install / update lifecycle
1. `check_frontend_update` fetches `frontend-version.json` from the latest
   GitHub release.
2. If the version differs, UI shows a toast + click-to-apply button.
3. `download_frontend_update` pulls the zip, verifies the minisign
   signature (`PublicKey::from_base64(PUBKEY)` — *not* `::decode`), verifies
   sha256, extracts to `frontend-<version>/`.
4. `apply_frontend_update` saves the current pointer as `prev`, writes the
   new pointer + a `tentative` marker, then reloads the WebView.
5. Frontend JS calls `confirm_frontend_boot` ~5s after DOMContentLoaded.
   The Rust command removes the tentative marker — boot considered healthy.
6. If the app launches and `tentative` is still present after 30s (the
   watchdog in `spawn_boot_watchdog`), Rust reverts to `prev` and reloads.
   If `prev` is missing, it drops the override entirely and falls back to
   the bundled frontend.

### 5.4 Manual controls
- **Status bar** — sync indicator (bottom-right) click runs the check +
  apply; also shows combined version label.
- **Settings → Updates → Frontend (hot update)** — "Check frontend update",
  "Apply", "Revert to previous".

---

## 6. Important files

| Path | Purpose |
| --- | --- |
| `src-tauri/src/commands/ota.rs` | OTA commands (check / download / apply / revert / watchdog) |
| `src-tauri/src/lib.rs` | Registers `khapp://` scheme, wires setup hooks |
| `src-tauri/tauri.conf.json` | Window URL, CSP, updater endpoint, native version |
| `src-tauri/Cargo.toml` | Native version, dependencies |
| `src/frontend-version.json` | Bundled frontend version — CI overwrites at build time |
| `src/components/status-bar.js` | Version label + update checks + apply flow |
| `src/main.js` | DOMContentLoaded wiring, `confirm_frontend_boot` call |
| `CHANGELOG.md` | Human-readable release notes |
| `.github/workflows/release-desktop.yml` | CI pipeline (both tag prefixes) |

---

## 7. Known gotchas (lessons from prior releases)

- **`PublicKey::decode` vs `PublicKey::from_base64`** — the hard-coded
  pubkey is a bare base64 string, not a minisign key-file. `decode`
  fails with "Bad pubkey: Invalid encoding in minisign data". Use
  `from_base64`. Bug shipped in v0.9.6 and fixed in v0.9.7.
- **Manifest `signature` field is base64-encoded** raw `.sig` content.
  The Rust side must `base64::decode` before calling
  `Signature::decode(&sig_text)`.
- **Minisign `verify(..., prehashed=true)`** — `rsign2` signs with the
  prehashed flag, so verification must pass `true` as the third arg.
- **CI must stamp `src/frontend-version.json` before `tauri-action`** in
  the native job; otherwise the bundled version lies about itself. This
  was broken in v0.9.6 and fixed in v0.9.8.
- **`release-frontend` must always publish the manifest.** Skipping
  it (old "no src change → skip" logic) breaks the
  `/latest/download/frontend-version.json` endpoint. Fixed in v0.9.8.
- **`latest.json` must live in the latest release.** `f-*` releases
  carry it forward from the previous `v*` release (see step 5 in §3).
- **Don't amend the v-release commit after tagging.** The tag points
  at a specific SHA; amending detaches it.
- **Matching `v` and `src-tauri/tauri.conf.json version`** — both must be
  the same string as the tag suffix. Mismatch breaks tauri-action.
- **`cargo fmt --check` is not currently a clean release gate.** The existing
  Rust tree has broad formatting drift from current `rustfmt`. Until a
  dedicated formatting-only cleanup lands, use `cargo check`, focused Rust
  tests, and JS/CDP smoke tests as the practical release gates. Do not
  reformat all Rust files as part of an unrelated feature.
- **Mass executable-bit noise can appear in the worktree.** If hundreds of
  files show as modified but `git diff --numstat` is mostly `0 0` and
  `git diff --summary` says `mode change 100644 => 100755`, it is permission
  noise rather than content changes. Diagnose with:

  ```bash
  git diff --summary
  git diff --numstat
  ```

  Clear the noise for tracked modified files with:

  ```bash
  git ls-files -m -z | xargs -0 chmod -x
  ```

- **Windows: always spawn subprocesses with `CREATE_NO_WINDOW`.** Any
  `std::process::Command::new("git"|"rg"|"grep"|"cmd"|"node"|…)` spawned
  from the Tauri GUI on Windows pops a black console window for the
  lifetime of the subprocess. For a repeated call (search, status
  refresh) this shows as a flickering window and blocks input. Use the
  `spawn()` helper in `commands/repo_search.rs`:

  ```rust
  fn spawn(program: &str) -> std::process::Command {
      let mut c = std::process::Command::new(program);
      #[cfg(windows)]
      {
          use std::os::windows::process::CommandExt;
          const CREATE_NO_WINDOW: u32 = 0x0800_0000;
          c.creation_flags(CREATE_NO_WINDOW);
      }
      c
  }
  ```

  **Rule:** in any new Rust code that shells out, call `spawn(program)`
  — never `Command::new(program)` directly. If the spawn lives in a
  different module, duplicate the helper there with the same name. Unix
  doesn't need this (GUI apps don't get a console attached), the
  `#[cfg(windows)]` guard covers that. Bug shipped as flickering cmd
  windows in v1.2.0 for search, partially fixed in v1.2.4 for the
  Manage tab, fully fixed in v1.2.6.
- **`spawn_blocking` is lazy inside an iterator.** `repos.iter().map(|r|
  task::spawn_blocking(move || …))` returns an iterator where the
  closures only run when polled. If you then `for h in handles { h.await
  }`, you're forcing serial execution — each spawn doesn't start until
  the previous awaits. Always `.collect::<Vec<_>>()` the handles first,
  then loop-await, so all tasks run in parallel. Shipped as the slow
  Manage-tab refresh in v1.2.0, fixed in v1.2.4.
- **`open_in_editor` and shell PATH.** On Windows, `code` is often
  `code.cmd`, which `Command::new("code")` can't find (Rust doesn't
  consult PATHEXT). On macOS, GUI-launched apps inherit launchd's
  minimal PATH, not the user's `.zprofile`. Spawn through the shell:
  `cmd /C "…"` on Windows, `$SHELL -lc "…"` on Unix. See
  `commands/repo_search.rs::open_in_editor`.
- **`tokio::task::spawn_blocking` is required around blocking Rust
  calls** inside `async` Tauri commands — otherwise the Tauri async
  runtime deadlocks when another invoke arrives while a slow
  filesystem/git call is in flight.
- **Camel-case vs snake-case params.** Tauri v2 auto-translates Rust
  snake_case param names to camelCase on the JS side. Rust fn
  `update_repo(old_name, group_id)` is called from JS as
  `invoke('update_repo', { oldName, groupId })` — **not**
  `old_name/group_id`. The mismatch fails silently at best, at worst
  with "missing required key `oldName`". Same applies to the browser
  mock: destructure camelCase. Bug shipped in v1.1.0 group-edit flow,
  fixed in v1.1.x OTA.
- **`check_for_update` must skip `f-*` tags.** `/releases/latest`
  returns the most recent release regardless of tag prefix, which can
  be a frontend-only `f-*` release without native assets. The native
  updater must walk `/releases` and pick the most recent `v*` tag that
  carries the platform installer. Bug shipped in v1.2.2 ("You are up
  to date" pointing at `f-20260422-6`), fixed in v1.2.3.

---

## 8. Signing keys

- **Public key** (pinned in code): `ota.rs` → `PUBKEY`, plus
  `tauri.conf.json` → `plugins.updater.pubkey` (base64-wrapped). Both
  must point at the same key.
- **Private key** (in CI): GitHub secret `TAURI_SIGNING_PRIVATE_KEY`,
  empty password. Used by both `tauri-action` (native `latest.json`
  signing) and the `release-frontend` job (frontend zip signing).
- **If the private key leaks**, every active user's app has the old
  pubkey burnt in → the only recovery is publishing a new native build
  (`v*`) with a rotated key, manually installed by each user. Nothing to
  do about users who don't upgrade. Keep the key safe.

---

## 9. Debugging in production

- The app writes a `crash.log` to `app_data_dir` on Rust panics at startup.
- `KH_FORCE_SHOW=1 /Applications/Keyboard\ Helper.app/Contents/MacOS/keyboard-helper`
  — starts the app with window visible + stdout attached, useful when a
  global-hotkey registration is failing silently.
- To wipe an OTA-ed frontend and fall back to bundled:
  ```bash
  rm -rf "~/Library/Application Support/keyboard-helper/frontend-"*
  rm "~/Library/Application Support/keyboard-helper/frontend-current.txt"
  ```

---

## 10. When not to release

- Staging is out of sync with remote (`git status` shows anything
  unexpected under tracked files).
- `cargo check` or `dev-test.py` is red.
- A previous tag's CI is still running — don't stack releases; wait.
- You're editing signing keys, tauri.conf endpoints, or CI secrets —
  stop and discuss with the user first.

---

## 11. Whisper voice input

### 11.1 Updating whisper.cpp

1. Check `github.com/ggml-org/whisper.cpp/releases` for the latest stable tag.
2. Update `desktop-rust/WHISPER_CPP_VERSION` (e.g. `v1.7.4`).
3. Locally run `./desktop-rust/scripts/fetch-whisper-bin.sh` to verify the build works and produces `whisper-server-<target-triple>` under `desktop-rust/src-tauri/binaries/`.
4. Update model SHA256 values in `desktop-rust/src-tauri/src/whisper/catalog.rs` only if upstream re-uploaded the ggml models on HuggingFace (independent cadence from whisper.cpp releases).
5. Commit both files, tag a new `v-*` release.

### 11.2 Known gotchas

- **macOS Accessibility permission** is required for Cmd+V simulation. On first auto-paste, macOS prompts the user; if denied, the app silently falls back to clipboard-only and shows a toast.
- **Microphone permission (macOS TCC)** is requested on the first `whisper_start_recording` call. If the user denies, `cpal` reports "no input device" — handled with an error toast that deep-links to System Settings.
- **whisper-server is built from source** in CI (cmake) because upstream prebuilt zips do not reliably include a `whisper-server` binary. Build time: ~4-6 min on GitHub runners.
- **Models are NOT bundled.** On first Whisper-tab visit users install a model via onboarding (~500MB for `small`). Without a model, `whisper_start_recording` returns an error.
- **Idle unload** happens 5 minutes (settings-configurable) after the last transcript — prevents long-running RAM/VRAM use. If the app is closed while the server is running, it's killed with the app.
- **Sidecar macOS thread-affinity:** `cpal::Stream` is marked `!Send` conservatively. We wrap it in `SendRecorder(unsafe impl Send)` serialised through `tokio::sync::Mutex`. On macOS this could theoretically violate CoreAudio thread affinity — report any crashes at recording start as a critical bug.

### 11.3 Manual integration checklist (run before every `v-*` tag)

- [ ] macOS: fresh install → mic permission prompt on first Record
- [ ] macOS: Accessibility permission prompt on first auto-paste
- [ ] Cold launch → click Record → overlay shows "Loading model" then "Recording"
- [ ] Speak, Stop → transcript pastes into the previously-focused window
- [ ] Wait 5 min → `ps | grep whisper-server` shows no process
- [ ] Hotkey (Ctrl+Alt+Space) from another window → overlay + inject
- [ ] Click "Unload now" in settings → whisper-server SIGTERM'd immediately
- [ ] Delete a model → file removed from `app_data/whisper-models/`
- [ ] Postprocess rules on/off reflects in history `text_raw` column (populated only when rules change the text)
- [ ] LLM-postprocess with a bogus endpoint → falls back to raw text silently
