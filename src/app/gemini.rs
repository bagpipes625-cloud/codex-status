use super::*;

pub(super) struct GeminiHostStartOutcome {
    pub(super) generation: u64,
    pub(super) notify_on_error: bool,
    pub(super) result: Result<crate::gemini::host::HostedAgy, crate::gemini::HostError>,
}

pub(super) fn should_run_gemini_host(provider: ProviderKind, gemini_host_enabled: bool) -> bool {
    provider == ProviderKind::Gemini && gemini_host_enabled
}

fn resolve_gemini_host_presence(
    host_running: bool,
    host_starting: bool,
    unresponsive: bool,
) -> GeminiHostPresence {
    if host_running && !unresponsive {
        GeminiHostPresence::Online
    } else if host_starting {
        GeminiHostPresence::Starting
    } else {
        GeminiHostPresence::Offline
    }
}

/// Preserves an existing valid Gemini snapshot when the host is flagged unresponsive so the
/// card never blanks out; only the top-right header indicates the red Offline/unresponsive state.
fn resolve_gemini_local_fetch_result(
    fetched: Result<AppServerSnapshot, AppServerFailure>,
    host_starting: bool,
    host_unresponsive: bool,
) -> Result<AppServerSnapshot, AppServerFailure> {
    if fetched.is_err() && host_starting {
        return Err(AppServerFailure {
            error: crate::app_server::AppServerError::Rpc {
                method: "gemini/local",
                message: "Waiting for built-in agy initial sync".to_owned(),
            },
            account_key: None,
            token_usage: None,
        });
    }
    if fetched.is_err() && host_unresponsive {
        return Err(AppServerFailure {
            error: crate::app_server::AppServerError::Rpc {
                method: "gemini/local",
                message:
                    "Built-in agy statusLine is unresponsive; restart built-in agy from Settings…"
                        .to_owned(),
            },
            account_key: None,
            token_usage: None,
        });
    }
    fetched
}

pub(super) fn gemini_refresh_animation_active(
    host_starting: bool,
    pending_sync: bool,
    pulse_until: Option<Instant>,
    now: Instant,
) -> bool {
    host_starting || pending_sync || pulse_until.is_some_and(|until| now < until)
}

pub(super) fn apply_gemini_auto_refresh_toggle(
    enabled: bool,
    scheduler: &mut crate::gemini::ActivityRefreshScheduler,
    current_activity: Option<std::time::SystemTime>,
) {
    if enabled {
        scheduler.sync_activity_baseline(current_activity);
    } else {
        scheduler.clear_pending_activity();
    }
}

fn drop_session_off_thread(session: crate::gemini::host::HostedAgy) {
    let _ = thread::Builder::new()
        .name("codex-status-agy-stop".to_owned())
        .stack_size(128 * 1024)
        .spawn(move || drop(session));
}

impl AppState {
    pub(super) fn gemini_host_running(&mut self) -> bool {
        self.gemini_host.as_mut().is_some_and(crate::gemini::GeminiHost::is_running)
    }

    pub(super) fn gemini_host_starting(&self) -> bool {
        self.gemini_host_starting
    }

    pub(super) fn gemini_header_status(&mut self) -> Option<GeminiHeaderStatus> {
        if self.settings.provider != ProviderKind::Gemini {
            return None;
        }
        let running = self.gemini_host_running();
        let presence = resolve_gemini_host_presence(
            running,
            self.gemini_host_starting,
            self.gemini_scheduler.is_unresponsive(),
        );
        let last_updated_at = self
            .slot(ProviderKind::Gemini)
            .display
            .snapshot
            .as_ref()
            .map(|snapshot| snapshot.fetched_at)
            .or(self.gemini_last_updated_at);
        Some(GeminiHeaderStatus { presence, last_updated_at })
    }

    pub(super) fn sync_gemini_refresh_animation(&mut self) {
        if self.settings.provider != ProviderKind::Gemini {
            return;
        }
        if self.is_active_refresh_animating(Instant::now()) {
            if self.refresh_animation_started.is_none()
                && unsafe { IsWindowVisible(self.flyout) }.as_bool()
            {
                self.start_refresh_animation();
            }
        } else if self.refresh_animation_started.is_some() {
            self.stop_refresh_feedback();
            unsafe {
                let _ = InvalidateRect(Some(self.flyout), None, false);
            }
        }
    }

    fn gemini_quota_path(&self) -> PathBuf {
        self.store.gemini_quota_path()
    }

    pub(super) fn request_start_gemini_host(&mut self, notify_on_error: bool) {
        if !should_run_gemini_host(self.settings.provider, self.settings.gemini_host_enabled) {
            return;
        }
        if self.gemini_host_running() || self.gemini_host_starting {
            return;
        }
        let Some(config) = self.gemini_host.as_ref().map(|h| h.config().clone()) else {
            return;
        };
        self.gemini_host_starting = true;
        self.gemini_host_start_gen = self.gemini_host_start_gen.wrapping_add(1);
        let generation = self.gemini_host_start_gen;
        let hwnd_value = self.hwnd.0 as isize;
        let tx = self.gemini_host_results_tx.clone();
        let spawn_result = thread::Builder::new()
            .name("codex-status-agy-start".to_owned())
            .stack_size(256 * 1024)
            .spawn(move || {
                let result = crate::gemini::host::spawn_hosted_agy_from_config(&config);
                let outcome = GeminiHostStartOutcome { generation, notify_on_error, result };
                if tx.send(outcome).is_ok() {
                    let hwnd = HWND(hwnd_value as *mut std::ffi::c_void);
                    unsafe {
                        let _ =
                            PostMessageW(Some(hwnd), WM_GEMINI_HOST_STARTED, WPARAM(0), LPARAM(0));
                    }
                }
            });
        if let Err(error) = spawn_result {
            self.gemini_host_starting = false;
            self.set_settings_feedback(
                self.locale.text("Built-in agy failed to start", "内置 agy 启动失败"),
            );
            if notify_on_error {
                self.show_balloon(
                    self.locale.text("Built-in agy failed to start", "内置 agy 启动失败"),
                    &friendly_error(&error.to_string(), self.locale),
                );
            }
        }
        self.sync_gemini_refresh_animation();
        unsafe {
            let _ = InvalidateRect(Some(self.flyout), None, false);
        }
        self.sync_settings_window();
    }

    pub(super) fn stop_gemini_host_async(&mut self) {
        self.gemini_host_starting = false;
        self.gemini_host_start_gen = self.gemini_host_start_gen.wrapping_add(1);
        self.gemini_cooldown_pulse_until = None;
        self.stop_gemini_fast_sync();
        self.gemini_scheduler.reset();
        self.slot_mut(ProviderKind::Gemini).last_refresh_attempt = None;
        self.sync_gemini_refresh_animation();
        if let Some(session) = self.gemini_host.as_mut().and_then(|h| h.take_session()) {
            drop_session_off_thread(session);
        }
        self.sync_settings_window();
    }

    pub(super) fn finish_gemini_host_start(&mut self, outcome: GeminiHostStartOutcome) {
        if outcome.generation != self.gemini_host_start_gen {
            if let Ok(session) = outcome.result {
                drop_session_off_thread(session);
            }
            return;
        }
        self.gemini_host_starting = false;
        match outcome.result {
            Ok(session) => {
                if !should_run_gemini_host(
                    self.settings.provider,
                    self.settings.gemini_host_enabled,
                ) {
                    drop_session_off_thread(session);
                    return;
                }
                if let Some(ref mut host) = self.gemini_host {
                    if let Some(old) = host.install_session(session) {
                        drop_session_off_thread(old);
                    }
                    let started_unix =
                        host.started_unix().unwrap_or_else(|| Utc::now().timestamp());
                    self.gemini_scheduler.on_host_started(
                        Instant::now(),
                        started_unix,
                        crate::gemini::detect_agy_activity_mtime(),
                    );
                    self.start_gemini_fast_sync();
                }
                self.set_settings_feedback(
                    self.locale.text("Built-in agy started", "内置 agy 已启动"),
                );
            }
            Err(error) => {
                self.set_settings_feedback(
                    self.locale.text("Built-in agy failed to start", "内置 agy 启动失败"),
                );
                if outcome.notify_on_error {
                    self.show_balloon(
                        self.locale.text("Built-in agy failed to start", "内置 agy 启动失败"),
                        &friendly_error(&error.to_string(), self.locale),
                    );
                }
            }
        }
        if self.settings.provider == ProviderKind::Gemini {
            self.refresh_gemini_local(false);
        }
        self.sync_settings_window();
    }

    fn start_gemini_fast_sync(&mut self) {
        self.gemini_fast_sync_until = Some(Instant::now() + GEMINI_FAST_SYNC_WINDOW);
        unsafe {
            let _ = KillTimer(Some(self.hwnd), TIMER_GEMINI_SYNC);
            let _ =
                SetTimer(Some(self.hwnd), TIMER_GEMINI_SYNC, GEMINI_FAST_SYNC_INTERVAL_MS, None);
        }
    }

    fn stop_gemini_fast_sync(&mut self) {
        self.gemini_fast_sync_until = None;
        unsafe {
            let _ = KillTimer(Some(self.hwnd), TIMER_GEMINI_SYNC);
        }
    }

    fn current_gemini_file_stamp(&self) -> Option<(Option<std::time::SystemTime>, u64)> {
        let meta = std::fs::metadata(self.gemini_quota_path()).ok()?;
        Some((meta.modified().ok(), meta.len()))
    }

    fn current_gemini_updated_at(&self) -> Option<i64> {
        let path = self.gemini_quota_path();
        if let Some(ts) = crate::gemini::read_quota_updated_at(&path) {
            return Some(ts);
        }
        let modified = std::fs::metadata(&path).ok()?.modified().ok()?;
        modified
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .and_then(|d| i64::try_from(d.as_secs()).ok())
    }

    fn trigger_gemini_usage_refresh(&mut self) {
        if self.settings.provider != ProviderKind::Gemini || !self.gemini_host_running() {
            return;
        }
        let now = Instant::now();
        let baseline = self.current_gemini_updated_at();
        self.gemini_scheduler.observe_quota_updated_at(baseline);
        if !self.gemini_scheduler.is_tui_ready(now) {
            return;
        }
        let dispatched = self
            .gemini_host
            .as_mut()
            .and_then(|host| host.trigger_usage_refresh().ok())
            .unwrap_or(false);
        if dispatched {
            self.slot_mut(ProviderKind::Gemini).last_refresh_attempt = Some(now);
            let newly_unresponsive = self.gemini_scheduler.record_refresh_triggered(now, baseline);
            self.gemini_cooldown_pulse_until = None;
            self.start_gemini_fast_sync();
            self.sync_gemini_refresh_animation();
            if newly_unresponsive {
                self.notify_gemini_statusline_unresponsive();
            }
        }
    }

    pub(super) fn poll_gemini_activity_refresh(&mut self) {
        if !self.settings.gemini_auto_refresh_enabled
            || self.settings.provider != ProviderKind::Gemini
            || !self.gemini_host_running()
        {
            return;
        }
        let now = Instant::now();
        let updated_at = self.current_gemini_updated_at();
        self.gemini_scheduler.observe_quota_updated_at(updated_at);
        let activity_mtime = crate::gemini::detect_agy_activity_mtime();
        self.gemini_scheduler.observe_activity(now, activity_mtime);
        if self.gemini_scheduler.should_trigger_activity_refresh(now) {
            self.trigger_gemini_usage_refresh();
        }
    }

    pub(super) fn toggle_gemini_auto_refresh(&mut self) {
        let next = !self.settings.gemini_auto_refresh_enabled;
        self.settings.gemini_auto_refresh_enabled = next;
        self.persist_settings();
        let current_activity = if next { crate::gemini::detect_agy_activity_mtime() } else { None };
        apply_gemini_auto_refresh_toggle(next, &mut self.gemini_scheduler, current_activity);
    }

    pub(super) fn trigger_gemini_expand_refresh_if_ready(&mut self) {
        if self.settings.provider != ProviderKind::Gemini
            || !self.gemini_host_running()
            || self.gemini_scheduler.has_pending_sync()
            || self.gemini_scheduler.is_unresponsive()
        {
            return;
        }
        let now = Instant::now();
        let updated_at = self.current_gemini_updated_at();
        self.gemini_scheduler.observe_quota_updated_at(updated_at);
        if !self.gemini_scheduler.is_unresponsive()
            && self.gemini_scheduler.can_trigger_manual_refresh(now)
        {
            self.trigger_gemini_usage_refresh();
        }
    }

    pub(super) fn observe_gemini_quota_for_expand(&mut self) {
        let updated_at = self.current_gemini_updated_at();
        self.gemini_scheduler.observe_quota_updated_at(updated_at);
    }

    fn notify_gemini_statusline_unresponsive(&self) {
        self.show_balloon(
            self.locale.text("Built-in agy statusLine unresponsive", "内置 agy statusLine 无响应"),
            self.locale.text(
                "Built-in agy did not refresh quota after 3 attempts. Restart it from Settings… if needed.",
                "内置 agy 连续 3 次未更新额度，如需恢复请在「设置…」中手动重启。",
            ),
        );
    }

    pub(super) fn poll_gemini_fast_sync(&mut self) {
        let expired = self.gemini_fast_sync_until.is_none_or(|until| Instant::now() >= until);
        self.poll_gemini_local_file(true);
        let updated_after = self.current_gemini_updated_at();
        self.gemini_scheduler.observe_quota_updated_at(updated_after);
        let ready = self.slot(ProviderKind::Gemini).display.refresh_state == RefreshState::Live
            && !self.gemini_scheduler.has_pending_sync();
        if ready || expired {
            if expired && !ready {
                let newly_unresponsive =
                    self.gemini_scheduler.record_sync_window_expired(updated_after);
                if newly_unresponsive {
                    self.notify_gemini_statusline_unresponsive();
                    self.sync_settings_window();
                }
            }
            self.gemini_scheduler
                .sync_activity_baseline(crate::gemini::detect_agy_activity_mtime());
            self.stop_gemini_fast_sync();
        }
        self.sync_gemini_refresh_animation();
    }

    pub(super) fn poll_gemini_local_file(&mut self, force_read: bool) {
        let stamp = self.current_gemini_file_stamp();
        let file_changed = stamp != self.gemini_last_file_stamp;
        let needs_check = force_read
            || file_changed
            || self.slot(ProviderKind::Gemini).display.refresh_state != RefreshState::Live;
        if needs_check {
            self.refresh_gemini_local(false);
        }
    }

    pub(super) fn refresh_gemini_local(&mut self, force: bool) {
        if force && self.settings.provider == ProviderKind::Gemini {
            let now = Instant::now();
            if self.gemini_host_running() {
                let updated_at = self.current_gemini_updated_at();
                self.gemini_scheduler.observe_quota_updated_at(updated_at);
                if self.gemini_scheduler.can_trigger_manual_refresh(now) {
                    self.trigger_gemini_usage_refresh();
                }
                if !self.gemini_scheduler.has_pending_sync() {
                    self.gemini_cooldown_pulse_until = Some(now + GEMINI_COOLDOWN_PULSE_DURATION);
                }
            } else if self.settings.gemini_host_enabled {
                self.request_start_gemini_host(false);
            } else {
                self.gemini_cooldown_pulse_until = Some(now + GEMINI_COOLDOWN_PULSE_DURATION);
            }
            self.sync_gemini_refresh_animation();
        }
        let status = match self.gemini_host.as_mut() {
            Some(host) => host.status(),
            None => crate::gemini::GeminiHostStatus::Stopped,
        };
        self.gemini_last_file_stamp = self.current_gemini_file_stamp();
        let updated_at = self.current_gemini_updated_at();
        if let Some(ts) = updated_at {
            self.gemini_last_updated_at = Some(ts);
        }
        self.gemini_scheduler.observe_quota_updated_at(updated_at);
        let quota_path = self.gemini_quota_path();
        let fetched = crate::gemini::fetch(&quota_path, status);
        let result = resolve_gemini_local_fetch_result(
            fetched,
            self.gemini_host_starting,
            self.gemini_scheduler.is_unresponsive() && self.gemini_host_running(),
        );
        self.finish_refresh(RefreshOutcome::from_fetch(ProviderKind::Gemini, result));
    }

    pub(super) fn toggle_gemini_host(&mut self) {
        if self.gemini_host_running() || self.gemini_host_starting {
            self.settings.gemini_host_enabled = false;
            self.persist_settings();
            self.stop_gemini_host_async();
        } else {
            self.settings.gemini_host_enabled = true;
            self.persist_settings();
            self.request_start_gemini_host(true);
        }
        self.refresh_gemini_local(false);
    }

    pub(super) fn restart_gemini_host(&mut self) {
        self.settings.gemini_host_enabled = true;
        self.persist_settings();
        self.stop_gemini_host_async();
        self.request_start_gemini_host(true);
        self.refresh_gemini_local(false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{AccountSummary, QuotaSnapshot, QuotaWindow, SESSION_MINUTES, WEEK_MINUTES};

    fn display_with_quotas(weekly: Option<u8>, five_hour: Option<u8>) -> DisplayState {
        let window = |percent: u8, window_minutes| QuotaWindow {
            used_percent: f64::from(100 - percent),
            remaining_percent: f64::from(percent),
            window_minutes,
            resets_at: Some(i64::MAX),
        };
        DisplayState::live(QuotaSnapshot {
            weekly: weekly.map(|percent| window(percent, WEEK_MINUTES)),
            session: five_hour.map(|percent| window(percent, SESSION_MINUTES)),
            account: AccountSummary::default(),
            fetched_at: 0,
        })
    }

    #[test]
    fn gemini_host_only_runs_in_gemini_mode_when_enabled() {
        assert!(!should_run_gemini_host(ProviderKind::Codex, true));
        assert!(!should_run_gemini_host(ProviderKind::Codex, false));
        assert!(!should_run_gemini_host(ProviderKind::Gemini, false));
        assert!(should_run_gemini_host(ProviderKind::Gemini, true));
    }

    #[test]
    fn friendly_error_maps_unresponsive_statusline() {
        assert_eq!(
            friendly_error(
                "Built-in agy statusLine is unresponsive; restart built-in agy from Settings…",
                ui::Locale::Chinese
            ),
            "内置 agy statusLine 无响应，请在「设置…」中重启"
        );
    }

    #[test]
    fn gemini_presence_maps_running_starting_unresponsive_and_stopped() {
        assert_eq!(resolve_gemini_host_presence(true, false, false), GeminiHostPresence::Online);
        assert_eq!(resolve_gemini_host_presence(true, false, true), GeminiHostPresence::Offline);
        assert_eq!(resolve_gemini_host_presence(false, true, false), GeminiHostPresence::Starting);
        assert_eq!(resolve_gemini_host_presence(false, false, false), GeminiHostPresence::Offline);
    }

    #[test]
    fn gemini_refresh_animation_tracks_starting_pending_sync_and_cooldown_pulse() {
        let now = Instant::now();
        assert!(!gemini_refresh_animation_active(false, false, None, now));
        assert!(gemini_refresh_animation_active(true, false, None, now));
        assert!(gemini_refresh_animation_active(false, true, None, now));

        let pulse_until = Some(now + GEMINI_COOLDOWN_PULSE_DURATION);
        assert!(gemini_refresh_animation_active(false, false, pulse_until, now));
        assert!(gemini_refresh_animation_active(
            false,
            false,
            pulse_until,
            now + Duration::from_millis(599),
        ));
        assert!(!gemini_refresh_animation_active(
            false,
            false,
            pulse_until,
            now + GEMINI_COOLDOWN_PULSE_DURATION,
        ));
    }

    #[test]
    fn gemini_unresponsive_preserves_valid_snapshot_while_header_shows_offline() {
        let snapshot = AppServerSnapshot {
            quota: display_with_quotas(Some(93), Some(97)).snapshot.unwrap(),
            token_usage: None,
            account_key: Some("gemini:abc".to_owned()),
            supplement_allowed: false,
        };
        let resolved = resolve_gemini_local_fetch_result(Ok(snapshot.clone()), false, true)
            .expect("valid snapshot must be preserved when unresponsive");
        assert_eq!(resolved.quota, snapshot.quota);
        assert_eq!(resolved.account_key, snapshot.account_key);
        assert_eq!(resolve_gemini_host_presence(true, false, true), GeminiHostPresence::Offline);
    }

    #[test]
    fn toggle_gemini_auto_refresh_clears_pending_and_syncs_baseline_without_regression() {
        let start = Instant::now();
        let t0 = std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let t1 = t0 + Duration::from_secs(60);
        let t2 = t0 + Duration::from_secs(600);
        let t3 = t0 + Duration::from_secs(900);

        let mut sched = crate::gemini::ActivityRefreshScheduler::with_seed(91);
        sched.on_host_started(start, 1_000, Some(t0));
        sched.observe_quota_updated_at(Some(1_000));
        assert!(sched.observe_activity(start + Duration::from_secs(10), Some(t1)));

        // Disabling clears pending activity so it will not fire after cooldown.
        apply_gemini_auto_refresh_toggle(false, &mut sched, None);
        let after_cd = start + Duration::from_secs(1_000);
        assert!(!sched.should_trigger_activity_refresh(after_cd));

        // Re-enabling advances baseline to t2 without regressing if a later observation is older.
        apply_gemini_auto_refresh_toggle(true, &mut sched, Some(t2));
        assert!(!sched.observe_activity(after_cd + Duration::from_secs(1), Some(t2)));
        apply_gemini_auto_refresh_toggle(true, &mut sched, Some(t1));
        assert!(!sched.observe_activity(after_cd + Duration::from_secs(2), Some(t2)));

        // Newer activity after re-enabling schedules normally.
        assert!(sched.observe_activity(after_cd + Duration::from_secs(3), Some(t3)));
        assert!(sched.should_trigger_activity_refresh(after_cd + Duration::from_secs(60)));
    }
}
