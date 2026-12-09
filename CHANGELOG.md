# Changelog

All notable changes to CodexStatus are documented here.

## [0.6.34] - 2026-12-09

- Replace directory/SQLite-based Gemini conversation activity detection with pure read-only Win32 process counter monitoring (`src/gemini/activity.rs`: `CreateToolhelp32Snapshot`, `OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION)`, `GetProcessTimes`, and `GetProcessIoCounters`), eliminating all access to private Orca/`agy` data directories, SQLite WALs, and transcript files.
- Prevent self-triggering and short-lived probe false positives: register CodexStatus-spawned `agy.exe` child PIDs via `OwnAgyPidGuard` until process termination/reaping, require a first-seen baseline before comparing deltas, enforce calibrated joint thresholds (`delta_cpu >= 60 ms && delta_write >= 64 KiB`) on matching `(pid, creation_time)` pairs, and preserve in-flight external activity (`pending_due_at` and existing baselines) across fetch completions so concurrent conversation turns still refresh after cooldown.
- Enable `Refresh on Open` (`展开面板刷新`, 10-minute interval) by default for new installations (`Settings::default()`), while preserving existing users' persisted `settings.json` preferences (including explicit `refreshOnExpandEnabled: false`) without forced overwrites—existing users can enable it in one click from the `Settings…` (`设置…`) window.
- Soften transient headless timeout handling: only explicit `SignInRequired` errors immediately engage `sign_in_hold`, while single `TimedOut` and transient execution failures follow exponential backoff and pause automatic/expand refreshes only after 3 consecutive failures (recoverable via manual refresh).
- Harden wake-from-sleep and timeout edge cases: sync the external `agy.exe` process baseline in `handle_system_resume` (`src/app.rs`) to prevent post-resume reconnect bursts from triggering spurious refreshes, inspect captured `stdout`/`stderr` on `run_isolated_agy` timeouts (`src/gemini/fetcher.rs`) for accidental model-turn latches and interactive sign-in prompts before returning `TimedOut`, and remove dead `is_timed_out()` helper code.

## [0.6.33] - 2026-12-04

- Switch Gemini / Claude quota collection from the persistent hidden ConPTY `agy.exe` host and `--statusline-bridge` to compliant short-lived headless `agy -p /usage --output-format json --print-timeout 20s` execution (`src/gemini/fetcher.rs`), releasing ~230 MB of resident memory while leaving global `~/.gemini/antigravity-cli/settings.json` untouched.
- Add headless safety and isolation hardening: `agy >= 1.1.11` semver gating cached by `(path, mtime)`, model-turn safety latch, strict `SUCCESS`-aware sign-in detection (preventing normal auth logs in `stderr` from triggering false `SignInRequired` holds), static Windows proxy + loopback `NO_PROXY` passthrough, fixed `temp_dir()` working directory, and `IsolatedChild` `JOB_OBJECT_LIMIT_ACTIVE_PROCESS = 1` + `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` + 28 s hard timeout to block `--bg-updater` console flashes and guarantee full cleanup.
- Retain Plan A per-session activity-driven refreshes (`15–45s` anchored buffer, `8–14m` random cooldown, zero idle heartbeat), `Refresh on Open`, 30 s manual refresh debounce with cooldown pulse, and local expiration roll-to-100%; symmetrically sync the activity baseline on fetch failures and automatically pause auto/expand refreshes after timeouts or 3 consecutive failures until a manual refresh succeeds.
- Remove the obsolete "Built-in agy service" (`内置 agy 服务`) row from the standalone Settings window (`src/ui/settings_layout.rs`, `src/ui/direct2d/settings_window.rs`, `src/app/settings_window.rs`) so Gemini and Codex share the same compact window height.
- Safely clean up obsolete v0.6.32 ConPTY/bridge artifacts (`agy-statusline-settings.json`, `bridge.cmd`, and empty `agy-workspace/`) on startup with symlink/junction reparse-point protection while preserving all user data files, remain 100% backward-compatible with legacy `geminiHostEnabled` keys in `settings.json`, and exit silently with status 0 if invoked with the retired `--statusline-bridge` argument.

## [0.6.32] - 2026-11-30

- Add a standalone Direct2D (with GDI fallback) `Settings…` (`设置…`) window (`src/ui/settings_layout.rs`, `src/ui/direct2d/settings_window.rs`, `src/app/settings_window.rs`) hosting provider switching, refresh controls, built-in `agy` service management, appearance/theme, interface language (`Auto` / `中文` / `English`), low-quota alert threshold, tray primary quota display, Start with Windows, and manual update check, with full light/dark/high-contrast and Per-Monitor DPI v2 support.
- Simplify the tray right-click menu (`src/app/menu.rs`) into a flat 7-item top-level menu (`Codex`, `Gemini`, `Refresh now`, `Open usage page`, `Settings…`, `Check for updates`, `Exit`) with zero submenus.
- Consolidate `Refresh on Open` (`展开面板刷新`) in the settings window into a single-step 5-way capsule (`Off` / `1m` / `5m` / `10m` / `15m`) while preserving the previously configured interval when toggled off.
- Harden settings window lifecycle and messaging: release `StateBorrow` before invoking `DefWindowProcW` and forward system/modal messages (`WM_NCLBUTTONDOWN`, `WM_SYSCOMMAND`, `WM_SYSKEYDOWN`, `WM_SYSCHAR`) without holding state borrows; handle `WM_DPICHANGED` statelessly with monitor work-area clamping; cache `startup_enabled` across `WM_PAINT` and refresh on open/activate/toggle; add a 3.5 s auto-dismiss timer for transient footer feedback synced with update checks and built-in `agy` startup results; sync settings window state when `reset_panel.busy` changes; and update user-facing `agy` error/balloon messages to point to `Settings…` (`设置…`).

## [0.6.31] - 2026-11-30

- Filter out empty and relative `PATH` segments (`is_absolute()`) in Codex executable discovery (`src/app_server.rs`) so `codex.exe` / `codex.cmd` / `node.exe` are never resolved from the current working directory, matching `resolve_agy_binary`.
- Sync `ActivityRefreshScheduler`'s activity baseline when the Gemini fast-sync window ends (`poll_gemini_fast_sync`) to absorb any self-generated activity produced during `/usage`.
- Enforce last-attempt backoff and unresponsive suppression on automatic and expand-panel refreshes: record `ProviderSlot::last_refresh_attempt` on every refresh attempt so `Refresh on Open` respects the configured interval even after failed attempts without a snapshot, and suppress both automatic activity refreshes and expand-panel refreshes while the built-in `agy` host is flagged unresponsive (3 consecutive misses; explicit manual refresh and host restart remain available).
- Back up unparseable `settings.json` files to `settings.corrupt-<unix_ts>.json` (best-effort) before falling back to `Settings::default()`.
- Update `installer/CodexStatus.iss` to make `Start with Windows` an optional `[Tasks]` entry skipped on upgrades (`Check: not IsUpgrade`) while retaining `uninsdeletevalue` cleanup, preventing over-installs from re-enabling startup after users disable it from the tray menu.
- Polish UI details and documentation: disable (`MF_GRAYED`) the `1` / `5` / `10` / `15` min interval items when `Refresh on Open` is off (preserving the checked selection), unify remaining user-facing update/startup error dialogs to `AgentStatus`, document backward system-clock behavior on monotonic activity baselines, and clarify that disabling Gemini auto-refresh stops periodic directory polling (host startup still captures an initial baseline once).
- Add regression test coverage for `PATH` absolute filtering, corrupt settings backup, exact camelCase serialization keys for refresh switches, `toggle_gemini_auto_refresh` / unresponsive suppression, and a full-branch decision matrix for `Refresh on Open` across both Codex and Gemini.

## [0.6.30] - 2026-11-30

- Eliminate Gemini activity-refresh self-triggering by switching `detect_agy_activity_mtime()` from top-level summary files (`conversation_summaries.db*`, `jetbox_summaries_proto.pb`) to per-session signals under `%USERPROFILE%\.gemini\antigravity-cli\`: non-empty `conversations/*.db-wal` files (`is_file() && len() > 0`) and `brain/<id>/.system_generated/logs/transcript.jsonl` probed across the deduplicated union of active WAL sessions and the Top-16 most recently modified `conversations/<id>.db` prefilter candidates (using path-based `std::fs::metadata` to avoid stale Windows NTFS `DirEntry` timestamps, clamping future clock skew, and explicitly excluding `history.jsonl`, `*.db`, `*.db-shm`, `transcript_full.jsonl`, and `chunks/`).
- Add two persisted refresh controls in the tray `Refresh & alerts` (`刷新与提醒`) menu with backward-compatible `settings.json` defaults:
  - `Gemini Auto-Refresh (Activity)` (`Gemini 自动刷新（活动触发）`, default on): disables directory scanning and automatic `/usage` triggers when off, clears queued pending refreshes on disable, and syncs the activity baseline on re-enable to avoid false triggers.
  - `Refresh on Open` (`展开面板刷新`, default off, applies to both Gemini and Codex) with selectable `1` / `5` / `10` / `15` min intervals (default `10 min`), triggering only on the hidden-to-visible flyout transition when the last update age meets or exceeds the configured interval.
- Refactor Gemini orchestration and activity scheduling into dedicated modules (`src/gemini/activity.rs` and `src/app/gemini.rs`), deduplicate off-thread session teardown (`drop_session_off_thread`), separate `TUI_READY_FALLBACK_SECS` from `MANUAL_REFRESH_MIN_COOLDOWN_SECS`, remove unused `HostedAgy.started_at` / `GeminiHost::quota_path()`, and eliminate a redundant `observe_quota_updated_at` read in `TIMER_GEMINI_SYNC`.

## [0.6.29] - 2026-11-30

- Switch the flyout top-right update timestamp in both Gemini (`在线` / `离线`, `Online` / `Offline`) and Codex (`更新` / `Updated`) modes from absolute `HH:MM` to a unified relative age (`刚刚` / `{m}分钟前` / `{h}小时前` / `{d}天前` in Chinese; `just now` / `{m}m ago` / `{h}h ago` / `{d}d ago` in English) with safe clock-skew clamping, refreshed automatically every 30 seconds by `TIMER_CARD` without network requests, and slightly widened header status bounds across Direct2D and GDI to prevent clipping in compact mode.

## [0.6.28] - 2026-11-30

- Fix a `<30s` fast-restart edge case where the 30-second statusLine bridge write throttle skips writing an identical initial frame (`updated_at < host_started_unix`), leaving `ActivityRefreshScheduler::initial_frame_ready` stuck at `false` and blocking subsequent manual and activity-driven `/usage` refreshes: automatically unblock TUI readiness 30 seconds after the hosted `agy` process starts while keeping the strict initial-frame gate during the first 30 seconds.

## [0.6.27] - 2026-11-30

- Fix continuous Orca multi-agent activity starving automatic `/usage` refreshes in `ActivityRefreshScheduler`: anchor the random `15–45s` post-activity buffer on the first observed activity (`existing.max(earliest)`) instead of pushing `pending_due_at` out indefinitely on every subsequent event.
- Split the `/usage` defensive clear sequence in `src/gemini/host.rs` into two separate PTY writes (`\x1b`, randomized `60–120 ms` pause, then `\x15`) so terminals never coalesce `Esc` + `Ctrl+U` into `Alt+Ctrl+U`.
- Gate manual `/usage` keystroke dispatch behind TUI readiness (`agy-quota.json` `updated_at >= host_started_unix`), preventing premature keystrokes from entering the console input buffer while `agy` is still booting.
- Fix unresponsive state stickiness and card blanking: unconditionally clear the 3-strike unresponsive counter and warning whenever `agy-quota.json`'s `updated_at` advances (even after `pending_baseline` was consumed), and preserve the existing valid quota snapshot on the card while showing the red `离线` / `Offline` header presence.
- Eliminate the up-to-30s `--` boundary flicker when a live Gemini/Claude window crosses `resets_at` by rolling expired live windows immediately to `100% / 未使用` before flyout painting, tray updates, and Claude summary rendering.
- Prevent fallback fatal error `MessageBoxW` dialogs from being hidden after self-update restarts by removing `STARTF_USESHOWWINDOW + SW_HIDE` from `src/updater.rs` (keeping `CREATE_NO_WINDOW`, `bInheritHandles = false`, and safe `CreateProcessW` argument quoting for this GUI-subsystem binary) and adding `MB_SETFOREGROUND` to both `updater.rs` and `ui.rs` error dialogs.
- Clean up minor duplication and dead code: unify xorshift64 jitter RNG into `winutil::JitterRng`, remove unused `GeminiHost::restart` (eliminating the last `#[allow(dead_code)]`), drop redundant `CODEX_STATUS_BRIDGE_EXE` / `CODEX_STATUS_QUOTA_PATH` child environment variables, and update the `src/gemini/host.rs` module doc comment.

## [0.6.26] - 2026-11-30

- Restore and polish Gemini refresh button (`⟳`) rotation animation feedback: animate continuously while the built-in `agy` host is starting or awaiting a `/usage` quota update (stopping smoothly once `agy-quota.json` advances or the sync window expires), and give a brief 600 ms pulse animation when clicking refresh during the 30-second manual cooldown so clicks never feel unresponsive.
- Replace the Gemini flyout top-right timestamp header with color-coded host presence: green `在线 HH:MM` (`Online HH:MM`, or green `同步中` / `Syncing` before the first frame) when the hosted `agy` process is healthy, and red `离线 HH:MM` (`Offline HH:MM`, retaining the last known update time when available) when stopped, uninstalled, exited, or unresponsive—implemented consistently with per-segment text measurement across both Direct2D and GDI renderers across light, dark, and high-contrast themes (Codex mode keeps its existing `更新 HH:MM` header unchanged).
- Replace `std::process::Command` in `src/updater.rs` (`--apply-update` helper launch and post-update `--background` restart/recovery) with an explicit `CreateProcessW` hidden launcher (`STARTF_USESHOWWINDOW` + `SW_HIDE`, `CREATE_NO_WINDOW`, and `bInheritHandles = false`) to prevent transient console window flashes during self-update restarts.
- Upgrade `/usage` panel close timing in `src/gemini/host.rs` to an event-aware smart `Esc` wait: poll `agy-quota.json` metadata mtime every ~200 ms (zero lock contention) after pressing Enter, dwell a natural random `1–3 s` once the quota file advances before sending `Esc`, and fall back cleanly at a randomized `8–12 s` cap under slow networks while remaining immediately cancellable on shutdown.

## [0.6.25] - 2026-11-30

- Replace the ineffective 120-second `ResizePseudoConsole` keep-alive polling in the hidden ConPTY `agy.exe` host with an Orca conversation-activity-driven and manual built-in `/usage` refresh (`\x1b\x15` → randomized `50–150 ms` per-character `/usage` → `100–300 ms` delay → `\r` → `3–8 s` randomized dwell → `\x1b`, zero LLM tokens) that triggers `agy`'s native `doRefreshQuota` and updates `agy-quota.json` via `statusLine`, using a thread-safe mutex-guarded PTY stdin handle with in-flight coalescing and cancellation on shutdown.
- Add `ActivityRefreshScheduler` with zero unattended idle heartbeats, pure metadata-only observation of `%USERPROFILE%\.gemini\antigravity-cli\` conversation activity files (`conversation_summaries.db-wal`, `conversation_summaries.db`, `jetbox_summaries_proto.pb`), randomized `15–45s` post-activity buffer, randomized `8–14 min` cooldown, and `30s` minimum manual refresh cooldown (aligned with the bridge write throttle).
- Roll expired (`now >= resets_at`) Gemini and Claude 5-hour/weekly quota windows locally back to `100% / unused` (`resets_at = None`) while the hosted `agy` session is live—preserving active sibling windows untouched and issuing zero network or `/usage` requests on reset crossings or wake-from-sleep—while also removing the 15-minute staleness rejection and preserving live unused windows across multi-hour idle periods.
- Fix `ReplaceFileW` fallback classification in `src/settings.rs` to cover all three Win32 codes (`1175` / `1176` / `1177`) and unwrap `FACILITY_WIN32` HRESULT codes in `windows_error_to_io` so `io::ErrorKind` is preserved accurately.

## [0.6.24] - 2026-11-30

- Fix a brief black console window flash when launching the hidden ConPTY `agy.exe` host by setting `STARTF_USESHOWWINDOW` with `wShowWindow = SW_HIDE` alongside `STARTF_USESTDHANDLES` in `STARTUPINFOEXW` (without `CREATE_NO_WINDOW`).
- Eliminate the temporary `bridge.cmd` wrapper file by injecting `CODEX_STATUS_BRIDGE_EXE`, `CODEX_STATUS_QUOTA_PATH`, and the quoted `CODEX_STATUS_BRIDGE_CMD` through the UTF-16 child environment block and invoking `%CODEX_STATUS_BRIDGE_CMD%` directly from `statusLine.command` (avoiding `cmd /C` quote escaping and outer-quote stripping issues while supporting Unicode/space paths), and clean up any legacy `bridge.cmd` left over in existing workspaces.

## [0.6.23] - 2026-11-30

- Drive zero-network `statusLine` refreshes in the hidden ConPTY `agy` host via single alternating `ResizePseudoConsole` nudges (`120 <-> 121` cols) on a 120-second `TIMER_CARD` fallback, manual refresh, flyout open (>30s stale), and wake-from-sleep, with 3-strike unresponsive detection (no auto-restart storm) and separate `content_changed_at` vs `updated_at` timestamps in `agy-quota.json`.
- Restrict the built-in `agy` host to `Gemini` mode only (stopping it asynchronously when switching to `Codex` and auto-starting when switching back to `Gemini` if enabled), move host startup/shutdown off the UI thread with generation-guarded concurrency control, attempt graceful Ctrl+C exit (up to 800 ms) before `JobObject` teardown, and tighten proxy injection to static Windows proxy settings plus `NO_PROXY` (`localhost,127.0.0.1,::1`) without WPAD/PAC auto-discovery.
- Remove the `F:\` special-case default install path from `installer/CodexStatus.iss` (always defaulting to `{localappdata}\Programs\CodexStatus`), switch `statusLine.command` to an absolute pure-ASCII `bridge.cmd` (passing Unicode paths via UTF-16 environment variables, removing `chcp 65001`, atomic writes), harden `ReplaceFileW` 1176/1177 fallback with `MoveFileExW`, use `WaitForSingleObject` for `is_alive()`, bound quota reads with `take(MAX + 1)` and future-clock-skew checks, skip malformed single buckets, filter relative `PATH` entries, add an explicit runtime `Codex` guard in `spawn_refresh_worker`, and remove unused loopback self-signed TLS and `active_process_limit` dead code.

## [0.6.22] - 2026-11-30

- Replace headless `agy -p /usage` polling and legacy local `language_server` discovery with a hidden Windows ConPTY host (`agy.exe --settings <temp_settings.json>`) plus an official `statusLine` command bridge (`--statusline-bridge <output_path>`), leaving global `~/.gemini/antigravity-cli/settings.json` untouched.
- Hash `email` to `gemini:<sha256>` before atomic disk writes in `--statusline-bridge`, throttle unchanged writes to 30 seconds, attach a `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` `JobObject` for clean process-tree teardown on exit, and switch `gemini::fetch` to pure local read-only file reads with 15-minute staleness detection.
- Hide the Codex 1/5/15-minute refresh interval submenu items when viewing `Gemini` mode, add tray menu controls to start, stop, and restart the built-in `agy` host (persisted via `geminiHostEnabled`), and remove periodic remote Gemini polling/prefetching.

## [0.6.21] - 2026-11-27

- Fix unused weekly quota window classification across Codex and Claude/Gemini snapshots and decouple reset-details formatting from the wall clock for deterministic rendering and tests.
- Harden process, provider, renderer, and persistence reliability: enforce suspended `JobObject` child-tree containment, isolate per-provider state and low-quota reminders, recover cleanly from Direct2D device loss, and retry atomic settings writes on transient `ERROR_SHARING_VIOLATION` locks.
- Consolidate shared infrastructure into dedicated `winhttp`, `process`, and `winutil` modules, unify `ProviderSlot` across split `app` modules, centralize UI layout geometry into `ui::layout` with cached Direct2D brushes, and add wake-from-sleep refresh plus Gemini click guards.

## [0.6.20] - 2026-11-21

- Prefer the CLI daemon-managed Codex binary (`%CODEX_HOME%\packages\app-server-daemon\current\bin\codex.exe`) and npm native `codex.exe` over legacy Desktop plugin binaries and Node.js wrappers, and widen `OPTIONAL_USAGE_GRACE` to 900 ms to avoid unnecessary fallback token requests.
- Throttle periodic background prefetching of the non-active provider to at least 15 minutes (keeping startup, manual refresh, and stale-on-switch refreshes immediate), cutting redundant `agy.exe` / `codex.exe` cold starts.
- Cache resolved Windows proxy settings in `GeminiState` for 5 minutes (invalidated on request errors) and hook `agy` CLI rate-limit signals (`429` / `RESOURCE_EXHAUSTED`) into `GeminiState` backoff.

## [0.6.19] - 2026-11-21

- Remove the Google One `Credits` display and `agy -p /credits` subprocess
  calls completely so every Gemini refresh spawns only a single `agy -p /usage`
  process (never exceeding single-process transient memory).
- Redesign the Gemini bottom metrics card into symmetrical side-by-side
  `Claude 5H` and `Claude 周` (`Claude Wk`) 3-row panels (inset `120px` bars
  with label + percentage, progress bar, and reset countdown/date), and mirror
  the same stacked layout in compact mode across both Direct2D and GDI.

## [0.6.18] - 2026-11-21

- Prevent `agy.exe` from spawning detached `agy.exe --bg-updater` child
  processes during headless quota refreshes (which flashed Windows Terminal
  every ~15 minutes on Windows 11) by setting `AGY_DISABLE_AUTO_UPDATE=1` /
  `AGY_CLI_DISABLE_AUTO_UPDATE=1` and enforcing `JOB_OBJECT_LIMIT_ACTIVE_PROCESS`
  (`ActiveProcessLimit = 1`) on the `agy` JobObject.

## [0.6.17] - 2026-11-21

- Cache `agy -p /credits` results for 30 minutes so routine Gemini refreshes
  spawn only a single `agy -p /usage` process, cutting peak transient memory and
  CPU usage roughly in half while keeping idle overhead at zero.
- Attach a Windows `JobObject` (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`) to `agy`
  child processes so timeouts or app exit cleanly terminate the entire process
  tree without orphan processes.
- Preserve the Gemini `agy` account key on transient non-auth errors so valid
  cached quota stays visible instead of flashing unavailable on brief network
  hiccups.
- Add `https://cloudcode-pa.googleapis.com/` as a secondary PAC probe URL when
  `https://antigravity.google/` resolves to `DIRECT`, and give `/credits` an
  18s outer timeout margin over `--print-timeout 15s`.

## [0.6.16] - 2026-11-21

- Resolve Windows proxy settings via WinHTTP (`WinHttpGetIEProxyConfigForCurrentUser`
  + `WinHttpGetProxyForUrl`) so `agy` CLI works seamlessly under fixed system
  proxy, PAC script (`AutoConfigURL`), WPAD auto-detect, TUN, and explicit
  environment variables.
- Run `agy -p /usage` and `agy -p /credits` in parallel from the system temp
  directory, cutting Gemini refresh latency roughly in half and avoiding
  workspace scanning on startup.

## [0.6.15] - 2026-11-21

- Switch `Gemini` quota fetching to prefer the official Antigravity CLI (`agy`)
  via `agy -p /usage --output-format json` and `agy -p /credits --output-format json`
  (zero-token, non-interactive), resolving failures caused by newer Antigravity
  desktop builds no longer exposing `--csrf_token` on process command lines.
- Automatically detect Windows system proxy settings (`HKCU\...\Internet Settings`)
  and inject `HTTP_PROXY` / `HTTPS_PROXY` into the `agy.exe` child process when
  environment proxy variables are unset.
- Display remaining Google One credits (`积分`) instead of subscription plan in
  the `Gemini` mode bottom-left metrics slot (both full and compact layouts).

## [0.6.14] - 2026-11-19

- Align the compact single-quota Claude 4-row bars, labels, and percentages
  horizontally with the `96px` divider above (`x = 208..304`) for balanced
  margins in both Direct2D and GDI renderers.

## [0.6.13] - 2026-11-19

- Fix `theoretical_remaining_percent` so unused 5-hour windows with past reset
  timestamps continue reporting `0%` theoretical time remaining while still
  displaying `未使用` (`Unused`) / `使用后计时` (`Starts on use`), resolving the
  unit test regression from `v0.6.12`.

## [0.6.12] - 2026-11-19

- Keep an unused 5-hour quota window (`100%` remaining with no active future
  reset time) visible across both `Codex` and `Gemini` modes, displaying
  `未使用` (`Unused`) and `使用后计时` (`Starts on use`) instead of collapsing
  into single-quota layout.
- Re-layout the compact single-quota Claude panel into 4 stacked rows (label +
  percentage above a full-width progress bar per window) so `Claude 5H` never
  truncates.

## [0.6.11] - 2026-11-18

- Display the subscription plan (`Ultra`, `Pro`, `Plus`) bottom-aligned with
  `Google One` in the bottom-left metrics slot when viewing `Gemini` mode, while
  retaining the weekly Token usage and calendar view in `Codex` mode.
- Read `userTier` name/id and `planInfo.planName` from local Antigravity status
  responses so `Ultra` and `Pro` tiers resolve reliably.

## [0.6.10] - 2026-11-17

- Persist the latest verified dual-provider (`Codex` and `Gemini`) quota
  snapshots atomically to `snapshot.json` on each background or foreground
  refresh without changing startup or UI behavior.
- Trigger background prefetching of the non-selected provider on manual refresh
  actions (`Refresh now` and the flyout refresh button) in addition to startup
  and periodic timer ticks so both providers stay current regardless of which
  tab is selected.

## [0.6.9] - 2026-11-17

- Rename the application display title and header label to `AgentStatus` while
  keeping existing installation paths and release asset names compatible for
  seamless in-place self-updates.
- Decouple Codex and Gemini refresh workers so each provider tracks its own
  in-flight refresh state and background prefetching runs in parallel at startup
  and on timer ticks, making provider switching instantaneous.
- Reduce background startup refresh delay from 30 seconds to 1.5 seconds and
  stop the refresh spinner as soon as live primary quota arrives.

## [0.6.8] - 2026-11-17

- Add a unified provider switcher (`Codex` / `Gemini`) in the tray context menu
  and reorganize low-frequency settings into compact submenus (`Refresh & alerts`,
  `Appearance & system`).
- Support read-only Gemini & Claude (`5H` / `Weekly`) quota display in Gemini
  mode while preserving the existing dual/single quota ring layout and natural
  weekly Token history / calendar view.
- Isolate provider caches, low-quota alerts, and background refresh state so
  switching providers during an active refresh automatically queues and completes
  without cross-provider state leakage.

## [0.6.7] - 2026-09-30

- Retry atomic update replacement and rollback for up to five seconds when
  Windows briefly denies file access or retains an image/file lock after exit.
  Other errors fail immediately. Preserve the old-version backup throughout
  failed startup recovery; normal updates do not add delays or background work.
- Retain the read-only Credits paging introduced in 0.6.6. Verify recovery with a
  real Windows sharing lock and isolated cross-version update fixtures.

## [0.6.6] - 2026-09-30

- Add a read-only Credits balance view in the existing reset-credit area, with
  independent left/right paging and centered headings in compact and dual layouts.
- Reuse account/rateLimits/read; repair missing balance through the existing,
  account-bound read-only fallback without additional endpoints or resident work.
- Distinguish unavailable, zero, fractional, and unlimited balances. Credits do
  not offer a secondary page or an invented expiry; reset-credit actions and
  expiry formatting remain unchanged. Support Direct2D and GDI fallback.

## [0.6.5] - 2026-09-08

- Keep reset operations coherent when the flyout is hidden, and show a clear
  in-panel success acknowledgement when it is reopened. Subsequent quota
  refresh success or failure does not alter the reset result.
- Poll reset completion only while an operation is active so network failures
  reliably leave the processing state even if a window message is missed.
- Preserve usable fallback behavior if Direct2D becomes unavailable, using a
  single tray notification without leaving an invisible modal state.
- Keep the verified reset-credit RPC, account check, credit ID, and persistent
  idempotency behavior unchanged. Validation used only isolated fake credits;
  no real reset credit was consumed.

## [0.6.4] - 2026-09-04

- Repair missing quota, credit details, and daily Token buckets
  with bounded read-only HTTPS GETs after the primary app-server query. Keep valid
  primary quota visible while supplementary work finishes; retain successful
  Token reads when quota fails rather than querying them again.
- Bind fallback to the current account, disable redirects, cap response sizes,
  suppress authentication/rate-limit retries, and reuse a bounded same-account
  credit cache during cooldown. Reset-credit confirmation and consumption rules
  are unchanged. No real credit was consumed during validation.

## [0.6.3] - 2026-09-04

- Open reset credits from the main flyout, sorted by expiration, with in-panel
  confirmation, overflow scrolling, and an automatic quota refresh after success.
- Use the official reset-credit RPC only after explicit confirmation and a
  same-session account check. Serialize with refresh and persist the original
  idempotency key for uncertain results, including process restarts.
- Distinguish missing/partial details from zero credits; disable credits without
  IDs and avoid inventing expiration dates. GDI fallback remains read-only.
- Verify with network-free RPC fixtures and Direct2D renders. No real credit
  was consumed during release testing.

## [0.6.2] - 2026-08-20

- Refresh once when the existing 30-second card timer observes that either
  quota window crossed a new reset boundary, without concurrent or repeated
  requests and without changing the established failure backoff policy.
- Align the dual-quota current-week navigation arrow with the Token value's
  left edge so it no longer overlaps the heading.

## [0.6.1] - 2026-08-07

- Add one-page mouse-wheel navigation to the natural-week chart and monthly
  calendar, including high-resolution wheel accumulation, a 400 ms momentum
  guard, future-period limits, and immediate recovery from boundary gestures.
- Map Windows browser-back, mouse XBUTTON1, and browser-back app commands to the
  history page's existing Back action without changing main-card behavior.
- Harden Win32 reentrancy and message-loop teardown, account-scoped refresh
  failures, atomic settings writes, and self-update rollback with startup health
  confirmation.
- Make CI and release publication fail closed with pinned tools and Actions,
  exact bundle manifests, commit-bound tag checks, and immutable release reruns.

## [0.6.0] - 2026-08-07

- Add local Token activity history sourced exclusively from the official
  `account/usage/read` daily buckets, isolated by account digest and bounded on
  disk without storing credentials or estimating missing days.
- Show current- and previous-natural-week Token totals on the quota flyout;
  clicking the total opens a Monday-to-Sunday bar chart, with a secondary
  calendar heatmap for browsing daily activity by month.
- Keep compact and dual-quota layouts aligned while adding adaptive calendar
  tooltips, weekly totals, future-date navigation guards, and concise Chinese
  Token labels such as `3.4亿` and `7898万`.
- Wait for the optional usage response within the existing shared request
  deadline, reject unidentified-account history instead of mixing accounts,
  and bound malformed historical date spans.
- Stop reusing an unverified persisted quota snapshot at startup; refresh
  failures within the current process still retain the latest verified live
  quota in memory.

## [0.5.11] - 2026-08-03

- Restore the shared flyout outer radius to 8 DIP so the Direct2D border, GDI
  fallback, and Windows 10 clipping stay aligned with Windows 11 native corners.

## [0.5.10] - 2026-08-03

- Align the flyout's drawn outer border and Windows 10 clipping radius to the
  existing 10-DIP card radius in both compact and dual-quota layouts.
- Keep Windows 11 on its native DWM corner path while sharing one outer-radius
  constant across the Direct2D renderer and GDI fallback.

## [0.5.9] - 2026-08-03

- Prewarm the hidden Direct2D flyout once during startup so the first visible
  open uses the same cached renderer and HWND surface as later opens.
- Queue startup prewarming through the Win32 message loop and reuse the normal
  Direct2D failure policy, preserving responsive startup and the GDI fallback.

## [0.5.8] - 2026-08-02

- Keep the Direct2D renderer, text resources, and HWND surface cached while the
  flyout is hidden to reduce repeat-open latency without background drawing.
- Remove the delayed renderer teardown and explicit working-set trim; resources
  remain bounded and are still released on shutdown or graphics-device loss.

## [0.5.7] - 2026-07-31

- Keep the header refresh icon rotating for the full lifetime of a manual
  refresh, including tray-menu and queued refreshes, while suspending animation
  and releasing the drawing surface whenever the flyout is hidden.
- Open the refresh glyph's trailing edge with a shared 305-degree arc in both
  the Direct2D and GDI renderers.

## [0.5.6] - 2026-07-31

- Add a borderless header refresh control shared by compact and dual-quota
  layouts, with a 28-DIP hit target, one cached 600ms rotation, and the existing
  localized refresh and error status.
- Keep tray values from 0 through 99 on the established renderer and give 100 a
  dedicated 10-pixel-high three-digit layout at the base icon size, scaled for
  the supported DPI sizes.

## [0.5.5] - 2026-07-30

- Render the neutral time-paced quota arc with a full-width gray-blue gradient
  while preserving the existing gauge geometry, quota colors, and high-contrast
  fallback.

## [0.5.4] - 2026-07-30

- Strengthen the right edge of the lightweight card shadow while preserving its
  existing downward depth, opacity, layout, and cached-brush implementation.

## [0.5.3] - 2026-07-30

- Add subtle cached Direct2D shadows to quota and account cards without adding
  an offscreen surface or composition device tree.
- Render healthy, warning, and critical quota arcs with restrained light-to-dark
  gradients while preserving the existing green, yellow, and red thresholds.
- Align the visible bottoms of the plan, reset-credit count, and expiration
  timestamp in the dual-quota footer.
- Keep high-contrast rendering free of decorative shadows and retain the solid
  system-readable quota colors.

## [0.5.2] - 2026-07-30

- Match the Windows 10 fallback window shape and the rendered outer border to
  the Windows 11 8-DIP corner-radius baseline.
- Standardize every inner quota and account card on a 10-DIP radius without
  changing any established layout coordinates or dimensions.

## [0.5.1] - 2026-07-30

- Align the title, version, and refresh metadata with the header accent while
  preserving a shared visible text baseline.
- Keep draining app-server stderr after retaining the bounded diagnostic prefix,
  preventing a full diagnostic pipe from disrupting quota RPC.
- Bound app-server stdout lines, discard notifications while continuously
  draining the pipe, and forward at most one valid response for each expected
  RPC identifier.
- Isolate non-stable state by release channel and use process-unique atomic
  temporary files so parallel development, beta, portable, and stable instances
  cannot race while saving settings or snapshots.
- Remove validated stale update staging directories before each user-initiated
  update check, including the legacy pre-channel directory layout, without
  blocking updates when a file is locked. Hold non-reparse directory handles
  without delete sharing throughout cleanup so junction swaps cannot redirect it.
- Abort update replacement when the helper cannot verify that the previous
  process exited; only a confirmed nonexistent PID may bypass the wait.
- Deliver refresh and update results through bounded in-process channels so
  window messages never carry owned pointers.
- Exclusively create both update staging and final replacement files, clean
  failed atomic-save temporaries, report every settings persistence failure,
  bound each HTTP request, and retain a bounded diagnostic when an update
  helper must recover or cannot restart the app.

## [0.5.0] - 2026-07-30

- Replace the single primary quota panel with selectable five-hour and weekly
  cards that remain visible side by side.
- Show actual remaining quota on each outer gauge and time-paced remaining quota
  on a neutral inner gauge, while preserving the green, amber, and red thresholds.
- Move plan and reset-credit details into an equal two-column footer and remove
  the obsolete weekly depletion forecast.
- Render the flyout with a reusable Direct2D/DirectWrite HWND target for smooth
  gauges and consistent text on Windows 10, while retaining GDI as a fallback.
- Add a Windows 10 rounded window region and release all renderer resources plus
  trim the working set shortly after the flyout is hidden.
- Raise the three content cards by eight pixels to tighten the header gap and
  balance the bottom margin against the sixteen-pixel side margins.
- Adapt to accounts that expose only one valid quota window with a compact
  336-by-284 flyout: preserve the quota card geometry and stack plan and reset
  credits in the narrower right-hand card.
- Hide quota-switch controls when only one quota is available and restore them
  automatically when both quota windows return.
- Make single-window fallback symmetric: both the tray number and its two-pixel
  status rule follow whichever quota is available, while dual-window mode keeps
  the number on the selected quota and the rule on the other quota.
- Make low-quota alerts follow the selected window or the only available window,
  and trigger strictly below the configured threshold.
- Bound app-server reader cleanup after closing the complete Windows Job tree,
  atomically replace settings and snapshots, and validate startup entries against
  the current executable.
- Isolate startup registry values by release channel, support resource builds
  from Unicode repository paths, and reject release tags that disagree with the
  package version.

## [0.4.4] - 2026-07-29

- Make the primary quota card clickable so users can switch between the five-hour
  and weekly quota without opening the tray menu.
- Add pressed-state feedback and cancel the switch when the pointer is released
  outside the card.
- Move the primary reset countdown down by one pixel to equalize its visual
  spacing between the label and timestamp.

## [0.4.3] - 2026-07-29

- Rename the on-demand update menu command to **Check for updates** for clearer behavior.
- Move both lower-card reset timestamps down by one pixel for balanced vertical spacing.
- When the five-hour quota is unavailable, use the weekly quota for both the tray
  number and its two-pixel status rule regardless of the saved display preference.

## [0.4.2] - 2026-07-29

- Display the running package version beside the CodexStatus title.
- Measure the title with GDI before placing the version label, preventing overlap
  across DPI settings.
- Bottom-align the title, version, and refresh status on one shared baseline.
- Move the primary quota number and percent sign, secondary quota number and
  percent sign, reset-credit value, and plan value down by two pixels.

## [0.4.1] - 2026-07-29

- Add persistent tray-menu selection between the five-hour and weekly quota,
  defaulting to the five-hour window and falling back to weekly when unavailable.
- Swap the flyout's primary and secondary quota sections with the selected window,
  including percentage, reset timing, progress bar, and forecast.
- Keep the tray number on the displayed quota while its two-pixel status rule tracks
  the other quota window using the existing green, amber, and red thresholds.
- Refine reset countdowns for day, hour, minute, and sub-minute intervals.
- Align lower-card values and render the percentage sign at timestamp size and
  normal weight.

## [0.4.0] - 2026-07-29

- Keep one-digit tray labels at the established two-digit font size and center
  them horizontally, without changing the existing status bar or flyout.
- Add an on-demand **Update now** tray command backed by this repository's
  GitHub Releases, with release-channel isolation, strict download boundaries,
  SHA-256 digest verification, in-place replacement, and automatic restart.
- Keep update checks entirely user initiated; no update timer or background
  GitHub request is added.

## [0.3.6] - 2026-07-27

- Display the nearest available reset credit's expiration time without adding
  another refresh or network request.
- Align the lower metric-card divider with the hero divider, split the two
  left columns evenly, and align all three metric values on one row.

## [0.3.5] - 2026-07-27

- Keep the tray icon's two-pixel bottom bar at full width and use its
  green, yellow, or red color alone to communicate the remaining-quota state.

## [0.3.4] - 2026-07-27

- Align the percent sign with the bottom of the weekly remaining number.
- Turn the tray icon's bottom rule into a two-pixel remaining-quota bar whose
  length and green, yellow, or red color match the main panel.

## [0.3.3] - 2026-07-27

- Display the server-reported `pro` plan as `Pro` because the available account and
  Codex quota fields do not distinguish 5x Pro from 20x Pro.

## [0.3.2] - 2026-07-27

- Format Chinese reset timestamps as `8月2日 11:00` instead of `08/02 11:00`.
- Increase the reset timestamp and quota forecast typography for easier reading.

## [0.3.1] - 2026-07-27

- Restore the installation-directory page so the destination can be selected on every
  computer.
- Default new installations to `F:\CodexStatus` when the `F:` drive exists, otherwise
  use `%LOCALAPPDATA%\Programs\CodexStatus`.
- Reuse an existing installation directory during upgrades and continue to register
  start-with-Windows for every installation.

## [0.3.0] - 2026-07-27

- Remove the automatic updater, release-check timers, network transport, and update metadata from the installed application.
- Add a weekly quota depletion forecast with green ample-use and red estimated-depletion indicators.
- Use Microsoft YaHei UI throughout the panel and distinguish Free, Go, Plus, 5x Pro, and 20x Pro plans.
- Apply green, yellow, and red remaining-quota thresholds and show an explicit exhausted state.
- Center the forecast footer and remove the local/cache diagnostic line.
- Give development, beta, and stable builds independent persistent tray GUIDs; the stable
  identity is only packaged for the fixed installation path.
- Keep portable builds path-independent with a constant `uID` under the traditional
  `HWND + uID` identity instead of reusing the installed product GUID.
- Keep tray operations on one consistent `NIF_GUID` identity, enforce one instance per
  channel, recover after Explorer restarts, and degrade without terminating if tray
  registration fails.
- Discover Codex Desktop's local app-server executable when the packaged WindowsApps
  binary cannot be launched by an unpackaged tray process.
- Fix the installation directory at `F:\CodexStatus` and always register start-with-Windows.

## [0.2.3] - 2026-07-27

- Generate the Windows manifest and executable version metadata from the Cargo package version so File Explorer reports the installed release correctly.

## [0.2.2] - 2026-07-27

- Use one Segoe UI Variable request throughout the flyout so Latin letters and quota numerals no longer change families between strings; Windows font linking supplies localized glyphs.
- Remove the nested reset panel and three separate metric cards in favor of a calmer split quota surface and one aligned metrics band.
- Refine light and dark semantic colors, dividers, spacing, status accents, and privacy copy for clearer hierarchy and stronger contrast.
- Refresh the documented light and dark screenshots to match the released interface.

## [0.2.1] - 2026-07-27

- Return the process working set to its low idle footprint shortly after the daily WinHTTP update check completes.

## [0.2.0] - 2026-07-27

- Replace the solid block tray badge with transparent, theme-aware Segoe UI quota digits and a restrained one-pixel status rule.
- Fix the tray bitmap orientation that could make a weekly value ending in `2` look like `5`.
- Follow the Windows system theme independently from the app theme so the number stays legible on light and dark taskbars.
- Recompose the flyout around a focused weekly-quota card, a quiet reset panel, three consistent metric cards, and a roomier Fluent-style spacing system.
- Add silent daily updates from verified GitHub Release executables, with SHA-256 digest validation, atomic replacement, and automatic restart.
- Add system, light, and dark flyout theme choices while preserving Windows high-contrast behavior.
- Use Microsoft YaHei UI for Simplified Chinese and Segoe UI Variable for Latin text and quota numerals, with larger supporting type.

## [0.1.1] - 2026-07-27

- Keep the flyout lightweight on systems with third-party input methods by disabling unused text services before window creation.
- Preserve the redesigned readable tray digits and reliable single-click flyout behavior.

## [0.1.0] - 2026-07-26

- Initial public release.
- Weekly quota digits in the standard Windows notification area.
- Native light, dark, high-contrast, and per-monitor-DPI flyout.
- Official Codex app-server quota transport with safe process cleanup.
- Cache expiry, refresh backoff, low-quota alerts, startup control, and single-instance behavior.
- Portable ZIP and per-user Inno Setup installer.
