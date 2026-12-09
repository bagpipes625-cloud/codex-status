use super::*;

pub(super) struct GeminiFetchOutcome {
    pub(super) result:
        Result<crate::gemini::HeadlessFetchSuccess, crate::gemini::HeadlessFetchError>,
}

pub(super) fn resolve_gemini_presence(
    in_flight: bool,
    has_snapshot: bool,
    sign_in_hold: bool,
    has_error: bool,
) -> GeminiHostPresence {
    if !has_snapshot && in_flight {
        return GeminiHostPresence::Starting;
    }
    if sign_in_hold || has_error {
        return GeminiHostPresence::Offline;
    }
    if has_snapshot { GeminiHostPresence::Online } else { GeminiHostPresence::Offline }
}

pub(super) fn gemini_refresh_animation_active(
    in_flight: bool,
    pulse_until: Option<Instant>,
    now: Instant,
) -> bool {
    in_flight || pulse_until.is_some_and(|until| now < until)
}

pub(super) fn should_immediately_hold_auto_refresh(
    error: &crate::gemini::HeadlessFetchError,
) -> bool {
    error.is_sign_in_required()
}

pub(super) fn apply_gemini_auto_refresh_toggle(
    enabled: bool,
    scheduler: &mut crate::gemini::ActivityRefreshScheduler,
    current_samples: Option<&[crate::gemini::ProcessSample]>,
) {
    if enabled {
        scheduler.sync_activity_baseline(current_samples);
    } else {
        scheduler.clear_pending_activity();
    }
}

impl AppState {
    pub(super) fn gemini_header_status(&self) -> Option<GeminiHeaderStatus> {
        if self.settings.provider != ProviderKind::Gemini {
            return None;
        }
        let slot = self.slot(ProviderKind::Gemini);
        let has_snapshot = slot.display.snapshot.is_some();
        let presence = resolve_gemini_presence(
            self.gemini_scheduler.is_in_flight(),
            has_snapshot,
            self.gemini_scheduler.is_sign_in_hold(),
            self.gemini_last_error.is_some(),
        );
        let last_updated_at = slot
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

    /// Loads the local `%LOCALAPPDATA%\CodexStatus\agy-quota.json` cache (if present) so the
    /// UI displays immediately across restarts and locally rolls any expired windows to 100%.
    /// Returns `true` if a valid cached snapshot was loaded.
    pub(super) fn load_gemini_cached_snapshot(&mut self) -> bool {
        let quota_path = self.gemini_quota_path();
        match crate::gemini::load_cached_snapshot(&quota_path) {
            Ok(snapshot) => {
                self.gemini_last_updated_at = Some(snapshot.quota.fetched_at);
                self.finish_refresh(RefreshOutcome::from_fetch(ProviderKind::Gemini, Ok(snapshot)));
                true
            }
            Err(_) => false,
        }
    }

    /// Dispatches a short-lived headless `agy -p /usage --output-format json` fetch on a
    /// background thread. Coalesces concurrent requests via `gemini_scheduler.is_in_flight()`.
    pub(super) fn trigger_gemini_headless_fetch(&mut self) -> bool {
        if self.settings.provider != ProviderKind::Gemini {
            return false;
        }
        if self.gemini_scheduler.is_in_flight() {
            return false;
        }
        let now = Instant::now();
        self.gemini_scheduler.record_fetch_started(now);
        self.slot_mut(ProviderKind::Gemini).last_refresh_attempt = Some(now);
        self.gemini_cooldown_pulse_until = None;
        self.sync_gemini_refresh_animation();

        let quota_path = self.gemini_quota_path();
        let hwnd_value = self.hwnd.0 as isize;
        let tx = self.gemini_fetch_results_tx.clone();
        let spawn_result = thread::Builder::new()
            .name("codex-status-agy-fetch".to_owned())
            .stack_size(256 * 1024)
            .spawn(move || {
                let result = crate::gemini::fetch_headless_and_save(&quota_path);
                let outcome = GeminiFetchOutcome { result };
                if tx.send(outcome).is_ok() {
                    let hwnd = HWND(hwnd_value as *mut std::ffi::c_void);
                    unsafe {
                        let _ = PostMessageW(
                            Some(hwnd),
                            WM_GEMINI_FETCH_COMPLETE,
                            WPARAM(0),
                            LPARAM(0),
                        );
                    }
                }
            });
        if let Err(err) = spawn_result {
            let fetch_err = crate::gemini::HeadlessFetchError::Execution(err.to_string());
            self.gemini_last_error = Some(fetch_err.clone());
            self.gemini_scheduler.record_fetch_failed(Instant::now(), false);
            self.sync_gemini_refresh_animation();
            if self.slot(ProviderKind::Gemini).display.snapshot.is_none() {
                self.finish_refresh(RefreshOutcome::unscoped_error(
                    ProviderKind::Gemini,
                    fetch_err.to_string(),
                ));
            }
            return false;
        }
        unsafe {
            let _ = InvalidateRect(Some(self.flyout), None, false);
        }
        true
    }

    pub(super) fn finish_gemini_fetch(&mut self, outcome: GeminiFetchOutcome) {
        match outcome.result {
            Ok(success) => {
                self.gemini_last_error = None;
                self.gemini_last_updated_at = Some(success.snapshot.fetched_at);
                self.gemini_scheduler.record_fetch_succeeded(
                    crate::gemini::sample_external_agy_processes().as_deref(),
                );
                let app_snapshot = AppServerSnapshot {
                    quota: success.snapshot,
                    token_usage: None,
                    account_key: success.account_key,
                    supplement_allowed: false,
                };
                self.finish_refresh(RefreshOutcome::from_fetch(
                    ProviderKind::Gemini,
                    Ok(app_snapshot),
                ));
            }
            Err(error) => {
                let pause_auto_refresh = should_immediately_hold_auto_refresh(&error);
                self.gemini_last_error = Some(error.clone());
                self.gemini_scheduler.record_fetch_failed(Instant::now(), pause_auto_refresh);
                self.gemini_scheduler.sync_activity_baseline(
                    crate::gemini::sample_external_agy_processes().as_deref(),
                );
                if self.slot(ProviderKind::Gemini).display.snapshot.is_none() {
                    self.finish_refresh(RefreshOutcome::unscoped_error(
                        ProviderKind::Gemini,
                        error.to_string(),
                    ));
                } else {
                    // Preserve existing valid snapshot on screen; header turns red Offline.
                    self.sync_gemini_refresh_animation();
                    let _ = self.update_tray(false);
                    unsafe {
                        let _ = InvalidateRect(Some(self.flyout), None, false);
                    }
                }
            }
        }
        self.sync_gemini_refresh_animation();
    }

    pub(super) fn poll_gemini_activity_refresh(&mut self) {
        if !self.settings.gemini_auto_refresh_enabled
            || self.settings.provider != ProviderKind::Gemini
        {
            return;
        }
        let now = Instant::now();
        let samples = crate::gemini::sample_external_agy_processes();
        self.gemini_scheduler.observe_processes(now, samples.as_deref());
        if self.gemini_scheduler.should_trigger_activity_refresh(now) {
            self.trigger_gemini_headless_fetch();
        }
    }

    pub(super) fn toggle_gemini_auto_refresh(&mut self) {
        let next = !self.settings.gemini_auto_refresh_enabled;
        self.settings.gemini_auto_refresh_enabled = next;
        self.persist_settings();
        let current_samples =
            if next { crate::gemini::sample_external_agy_processes() } else { None };
        apply_gemini_auto_refresh_toggle(
            next,
            &mut self.gemini_scheduler,
            current_samples.as_deref(),
        );
    }

    pub(super) fn trigger_gemini_expand_refresh_if_ready(&mut self) {
        if self.settings.provider != ProviderKind::Gemini {
            return;
        }
        let now = Instant::now();
        if self.gemini_scheduler.can_trigger_expand_refresh(now) {
            self.trigger_gemini_headless_fetch();
        }
    }

    pub(super) fn refresh_gemini(&mut self, force: bool) {
        let has_cache = self.load_gemini_cached_snapshot();
        if self.settings.provider != ProviderKind::Gemini {
            return;
        }
        if force {
            let now = Instant::now();
            if self.gemini_scheduler.can_trigger_manual_refresh(now) {
                self.trigger_gemini_headless_fetch();
            } else if !self.gemini_scheduler.is_in_flight() {
                self.gemini_cooldown_pulse_until = Some(now + GEMINI_COOLDOWN_PULSE_DURATION);
                self.sync_gemini_refresh_animation();
            }
        } else if !has_cache
            && !self.gemini_scheduler.is_in_flight()
            && !self.gemini_scheduler.is_sign_in_hold()
        {
            self.trigger_gemini_headless_fetch();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gemini_presence_maps_online_starting_and_offline_states() {
        assert_eq!(resolve_gemini_presence(false, true, false, false), GeminiHostPresence::Online);
        assert_eq!(resolve_gemini_presence(true, true, false, false), GeminiHostPresence::Online);
        assert_eq!(
            resolve_gemini_presence(true, false, false, false),
            GeminiHostPresence::Starting
        );
        assert_eq!(resolve_gemini_presence(false, true, true, false), GeminiHostPresence::Offline);
        assert_eq!(resolve_gemini_presence(false, true, false, true), GeminiHostPresence::Offline);
        assert_eq!(
            resolve_gemini_presence(false, false, false, false),
            GeminiHostPresence::Offline
        );
    }

    #[test]
    fn gemini_refresh_animation_tracks_in_flight_and_cooldown_pulse() {
        let now = Instant::now();
        assert!(!gemini_refresh_animation_active(false, None, now));
        assert!(gemini_refresh_animation_active(true, None, now));

        let pulse_until = Some(now + GEMINI_COOLDOWN_PULSE_DURATION);
        assert!(gemini_refresh_animation_active(false, pulse_until, now));
        assert!(gemini_refresh_animation_active(
            false,
            pulse_until,
            now + Duration::from_millis(599),
        ));
        assert!(!gemini_refresh_animation_active(
            false,
            pulse_until,
            now + GEMINI_COOLDOWN_PULSE_DURATION,
        ));
    }

    #[test]
    fn toggle_gemini_auto_refresh_clears_pending_and_syncs_baseline_without_false_trigger() {
        let start = Instant::now();
        let sample = |cpu_ms: u64, write_bytes: u64| crate::gemini::ProcessSample {
            pid: 9001,
            creation_time_100ns: 100,
            cpu_time_100ns: cpu_ms * 10_000,
            write_bytes,
        };
        let s0 = sample(1_000, 10_000_000);
        let s1 = sample(1_500, 15_000_000);
        let s2 = sample(3_000, 30_000_000);
        let s3 = sample(3_600, 36_000_000);

        let mut sched = crate::gemini::ActivityRefreshScheduler::with_seed(91);
        sched.on_initialized(Some(&[s0]));
        sched.record_fetch_started(start);
        sched.record_fetch_succeeded(Some(&[s0]));
        assert!(sched.observe_processes(start + Duration::from_secs(10), Some(&[s1])));

        // Disabling clears pending activity so it will not fire after cooldown.
        apply_gemini_auto_refresh_toggle(false, &mut sched, None);
        let after_cd = start + Duration::from_secs(1_000);
        assert!(!sched.should_trigger_activity_refresh(after_cd));

        // Re-enabling advances baseline to s2 without false triggering on prior counters.
        apply_gemini_auto_refresh_toggle(true, &mut sched, Some(&[s2]));
        assert!(!sched.observe_processes(after_cd + Duration::from_secs(1), Some(&[s2])));

        // Genuine new activity after re-enabling schedules normally.
        assert!(sched.observe_processes(after_cd + Duration::from_secs(3), Some(&[s3])));
        assert!(sched.should_trigger_activity_refresh(after_cd + Duration::from_secs(60)));
    }

    #[test]
    fn timeout_counts_toward_three_failures_while_sign_in_required_holds_immediately() {
        use crate::gemini::{
            ActivityRefreshScheduler, HeadlessFetchError, MAX_CONSECUTIVE_FAILURES_BEFORE_HOLD,
        };

        assert!(should_immediately_hold_auto_refresh(&HeadlessFetchError::SignInRequired));
        assert!(!should_immediately_hold_auto_refresh(&HeadlessFetchError::TimedOut));
        assert!(!should_immediately_hold_auto_refresh(&HeadlessFetchError::Execution(
            "transient".to_owned(),
        )));

        let start = Instant::now();
        let mut sched = ActivityRefreshScheduler::with_seed(303);
        sched.on_initialized(Some(&[]));

        // 1st and 2nd TimedOut errors must NOT engage permanent hold.
        for i in 0_u64..2 {
            let t = start + Duration::from_secs(i * 400);
            sched.record_fetch_started(t);
            sched.record_fetch_failed(
                t + Duration::from_secs(28),
                should_immediately_hold_auto_refresh(&HeadlessFetchError::TimedOut),
            );
            assert!(!sched.is_sign_in_hold());
            assert_eq!(sched.consecutive_failures(), (i + 1) as u8);
        }

        // 3rd consecutive TimedOut engages hold.
        let third = start + Duration::from_secs(800);
        sched.record_fetch_started(third);
        sched.record_fetch_failed(
            third + Duration::from_secs(28),
            should_immediately_hold_auto_refresh(&HeadlessFetchError::TimedOut),
        );
        assert_eq!(sched.consecutive_failures(), MAX_CONSECUTIVE_FAILURES_BEFORE_HOLD);
        assert!(sched.is_sign_in_hold());

        // Manual refresh success clears hold and failure count.
        let recovery = third + Duration::from_secs(60);
        assert!(sched.can_trigger_manual_refresh(recovery));
        sched.record_fetch_started(recovery);
        sched.record_fetch_succeeded(Some(&[]));
        assert!(!sched.is_sign_in_hold());
        assert_eq!(sched.consecutive_failures(), 0);

        // Single SignInRequired immediately engages hold on first failure.
        let auth_fail = recovery + Duration::from_secs(60);
        sched.record_fetch_started(auth_fail);
        sched.record_fetch_failed(
            auth_fail + Duration::from_secs(2),
            should_immediately_hold_auto_refresh(&HeadlessFetchError::SignInRequired),
        );
        assert!(sched.is_sign_in_hold());
        assert_eq!(sched.consecutive_failures(), 1);
    }
}
