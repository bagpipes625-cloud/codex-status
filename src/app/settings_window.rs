//! Standalone Direct2D settings window lifecycle, DPI handling, and interaction dispatch.

use super::tray::quota_switching_available;
use super::*;
use crate::model::{ProviderKind, QuotaKind};
use crate::ui::settings_layout::{
    ExpandRefreshOption, LocaleOption, SettingsHit, SettingsHitContext, ThemeOption, hit_test,
    settings_layout,
};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, HBRUSH, InvalidateRect, MONITOR_DEFAULTTONEAREST, MONITORINFO,
    MonitorFromPoint, MonitorFromRect, MonitorFromWindow,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, GetDpiForWindow, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    ReleaseCapture, SetCapture, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent, VK_ESCAPE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CS_DROPSHADOW, CS_HREDRAW, CS_VREDRAW, CreateWindowExW, DefWindowProcW, DestroyWindow,
    GetCursorPos, GetWindowRect, HCURSOR, HTCAPTION, IsWindow, KillTimer, PostMessageW,
    RegisterClassExW, SW_RESTORE, SW_SHOWNORMAL, SWP_NOACTIVATE, SWP_NOZORDER, SendMessageW,
    SetForegroundWindow, SetTimer, SetWindowPos, ShowWindow, WA_INACTIVE, WINDOW_EX_STYLE,
    WM_ACTIVATE, WM_CAPTURECHANGED, WM_CLOSE, WM_DESTROY, WM_DPICHANGED, WM_ERASEBKGND, WM_KEYDOWN,
    WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_NCLBUTTONDOWN, WM_PAINT, WM_SYSCHAR,
    WM_SYSCOMMAND, WM_SYSKEYDOWN, WM_TIMER, WNDCLASSEXW, WS_POPUP, WS_SYSMENU,
};
use windows::core::{PCWSTR, w};

const TIMER_SETTINGS_FEEDBACK: usize = 1;
const SETTINGS_FEEDBACK_DURATION_MS: u32 = 3_500;

#[cfg(codex_status_channel = "stable")]
const SETTINGS_CLASS: PCWSTR = w!("CodexStatus.SettingsWindow.v1");
#[cfg(codex_status_channel = "beta")]
const SETTINGS_CLASS: PCWSTR = w!("CodexStatus.Beta.SettingsWindow.v1");
#[cfg(codex_status_channel = "development")]
const SETTINGS_CLASS: PCWSTR = w!("CodexStatus.Development.SettingsWindow.v1");
#[cfg(codex_status_channel = "portable")]
const SETTINGS_CLASS: PCWSTR = w!("CodexStatus.Portable.SettingsWindow.v1");

#[derive(Default)]
pub(super) struct SettingsWindowState {
    hwnd: Option<HWND>,
    hovered: Option<SettingsHit>,
    pressed: Option<SettingsHit>,
    tracking_mouse: bool,
    startup_enabled: bool,
    feedback: Option<String>,
}

impl SettingsWindowState {
    fn clear_handle(&mut self) {
        self.hwnd = None;
        self.hovered = None;
        self.pressed = None;
        self.tracking_mouse = false;
        self.feedback = None;
    }
}

fn to_dip(x: i32, y: i32, dpi: u32) -> (f32, f32) {
    let scale = dpi.max(96) as f32;
    (x as f32 * 96.0 / scale, y as f32 * 96.0 / scale)
}

fn clamp_rect_to_work_area(rect: RECT, work: RECT) -> RECT {
    let width = (rect.right - rect.left).max(0);
    let height = (rect.bottom - rect.top).max(0);
    let left = rect.left.clamp(work.left, (work.right - width).max(work.left));
    let top = rect.top.clamp(work.top, (work.bottom - height).max(work.top));
    RECT { left, top, right: left + width, bottom: top + height }
}

pub(super) fn register_class(instance: HINSTANCE, cursor: HCURSOR) -> windows::core::Result<()> {
    unsafe {
        let class = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW | CS_DROPSHADOW,
            hInstance: instance,
            lpszClassName: SETTINGS_CLASS,
            lpfnWndProc: Some(settings_window_proc),
            hCursor: cursor,
            hbrBackground: HBRUSH::default(),
            ..Default::default()
        };
        if RegisterClassExW(&class) == 0 {
            return Err(windows::core::Error::from_thread());
        }
    }
    Ok(())
}

impl AppState {
    pub(super) fn set_settings_feedback(&mut self, message: impl Into<String>) {
        let Some(hwnd) = self.settings_window.hwnd else {
            return;
        };
        if !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
            self.settings_window.clear_handle();
            return;
        }
        self.settings_window.feedback = Some(message.into());
        unsafe {
            let _ = KillTimer(Some(hwnd), TIMER_SETTINGS_FEEDBACK);
            let _ =
                SetTimer(Some(hwnd), TIMER_SETTINGS_FEEDBACK, SETTINGS_FEEDBACK_DURATION_MS, None);
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
    }

    pub(super) fn open_or_focus_settings_window(&mut self) {
        if let Some(hwnd) = self.settings_window.hwnd {
            if unsafe { IsWindow(Some(hwnd)) }.as_bool() {
                self.settings_window.startup_enabled = startup::is_enabled();
                self.sync_settings_window();
                unsafe {
                    let _ = ShowWindow(hwnd, SW_RESTORE);
                    let _ = SetForegroundWindow(hwnd);
                }
                return;
            }
            self.settings_window.clear_handle();
        }

        let mut cursor = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut cursor);
        }
        let monitor = unsafe { MonitorFromPoint(cursor, MONITOR_DEFAULTTONEAREST) };
        let mut info =
            MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        unsafe {
            let _ = GetMonitorInfoW(monitor, &mut info);
        }
        let mut dpi_x = 96;
        let mut dpi_y = 96;
        let dpi = unsafe {
            if GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y).is_ok() {
                dpi_x.max(96)
            } else {
                GetDpiForWindow(self.flyout).max(96)
            }
        };

        let layout = settings_layout(self.settings.provider);
        let width = ui::scale(layout.width.round() as i32, dpi);
        let height = ui::scale(layout.height.round() as i32, dpi);
        let work = info.rcWork;
        let x = (work.left + (work.right - work.left - width) / 2)
            .clamp(work.left, (work.right - width).max(work.left));
        let y = (work.top + (work.bottom - work.top - height) / 2)
            .clamp(work.top, (work.bottom - height).max(work.top));

        let Ok(module) = (unsafe { GetModuleHandleW(None) }) else {
            return;
        };
        let instance = HINSTANCE(module.0);
        let Ok(hwnd) = (unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                SETTINGS_CLASS,
                w!("AgentStatus"),
                WS_POPUP | WS_SYSMENU,
                x,
                y,
                width,
                height,
                Some(self.hwnd),
                None,
                Some(instance),
                None,
            )
        }) else {
            return;
        };

        self.settings_window.clear_handle();
        self.settings_window.hwnd = Some(hwnd);
        self.settings_window.startup_enabled = startup::is_enabled();
        ui::configure_flyout(hwnd, self.theme);
        ui::apply_flyout_shape(hwnd, dpi);
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOWNORMAL);
            let _ = SetForegroundWindow(hwnd);
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
    }

    pub(super) fn sync_settings_window(&mut self) {
        let Some(hwnd) = self.settings_window.hwnd else {
            return;
        };
        if !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
            self.settings_window.clear_handle();
            return;
        }
        ui::configure_flyout(hwnd, self.theme);
        let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
        let layout = settings_layout(self.settings.provider);
        let desired_w = ui::scale(layout.width.round() as i32, dpi);
        let desired_h = ui::scale(layout.height.round() as i32, dpi);
        let mut rect = RECT::default();
        unsafe {
            let _ = GetWindowRect(hwnd, &mut rect);
        }
        if rect.right - rect.left != desired_w || rect.bottom - rect.top != desired_h {
            let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
            let mut info =
                MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
            unsafe {
                let _ = GetMonitorInfoW(monitor, &mut info);
            }
            let target = clamp_rect_to_work_area(
                RECT {
                    left: rect.left,
                    top: rect.top,
                    right: rect.left + desired_w,
                    bottom: rect.top + desired_h,
                },
                info.rcWork,
            );
            unsafe {
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    target.left,
                    target.top,
                    desired_w,
                    desired_h,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            ui::apply_flyout_shape(hwnd, dpi);
        }
        unsafe {
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
    }

    pub(super) fn close_settings_window(&mut self) {
        let hwnd = self.settings_window.hwnd.take();
        self.settings_window.clear_handle();
        ui::release_settings_renderer();
        if let Some(hwnd) = hwnd
            && unsafe { IsWindow(Some(hwnd)) }.as_bool()
        {
            unsafe {
                let _ = KillTimer(Some(hwnd), TIMER_SETTINGS_FEEDBACK);
                let _ = DestroyWindow(hwnd);
            }
        }
    }

    fn settings_hit_context(&mut self) -> SettingsHitContext {
        let gemini_host_running = self.gemini_host_running();
        let quota_switch = quota_switching_available(&self.active_slot().display);
        SettingsHitContext {
            provider_switch_enabled: !self.reset_panel.busy,
            gemini_host_restart_enabled: gemini_host_running,
            quota_switching_available: quota_switch,
        }
    }

    fn hit_test_settings_window(&mut self, hwnd: HWND, lparam: LPARAM) -> Option<SettingsHit> {
        let (x, y) = pointer_coordinates(lparam);
        let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
        let (x_dip, y_dip) = to_dip(x, y, dpi);
        let layout = settings_layout(self.settings.provider);
        let ctx = self.settings_hit_context();
        hit_test(&layout, x_dip, y_dip, ctx)
    }

    fn handle_settings_hit(&mut self, hwnd: HWND, hit: SettingsHit) {
        match hit {
            SettingsHit::TitleBarDrag => {}
            SettingsHit::CloseButton => unsafe {
                let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
            },
            SettingsHit::Provider(provider) => {
                if self.settings.provider != provider && !self.reset_panel.busy {
                    self.switch_provider(provider);
                    let label = match provider {
                        ProviderKind::Codex => {
                            self.locale.text("Switched to Codex", "已切换至 Codex")
                        }
                        ProviderKind::Gemini => {
                            self.locale.text("Switched to Gemini", "已切换至 Gemini")
                        }
                    };
                    self.set_settings_feedback(label);
                    self.sync_settings_window();
                }
            }
            SettingsHit::GeminiAutoRefresh => {
                self.toggle_gemini_auto_refresh();
                let label = if self.settings.gemini_auto_refresh_enabled {
                    self.locale.text("Activity auto-refresh enabled", "已开启活动自动刷新")
                } else {
                    self.locale.text("Activity auto-refresh paused", "已关闭活动自动刷新")
                };
                self.set_settings_feedback(label);
                self.sync_settings_window();
            }
            SettingsHit::CodexRefreshInterval(minutes) => {
                self.set_codex_refresh_minutes(minutes);
                let feedback = match self.locale {
                    ui::Locale::Chinese => format!("Codex 刷新间隔已设为 {minutes} 分钟"),
                    ui::Locale::English => format!("Codex refresh set to {minutes}m"),
                };
                self.set_settings_feedback(feedback);
                self.sync_settings_window();
            }
            SettingsHit::ExpandRefresh(option) => {
                option.apply_to_settings(
                    &mut self.settings.refresh_on_expand_enabled,
                    &mut self.settings.refresh_on_expand_interval_mins,
                );
                self.persist_settings();
                let feedback = if self.settings.refresh_on_expand_enabled {
                    let mins = self.settings.refresh_on_expand_interval_mins;
                    match self.locale {
                        ui::Locale::Chinese => format!("展开面板刷新：{mins} 分钟"),
                        ui::Locale::English => format!("Refresh on open: {mins}m"),
                    }
                } else {
                    self.locale.text("Refresh on open disabled", "已关闭展开面板刷新").to_owned()
                };
                self.set_settings_feedback(feedback);
                self.sync_settings_window();
            }
            SettingsHit::GeminiHostRestart => {
                if self.gemini_host_running() {
                    self.restart_gemini_host();
                    let label = self.locale.text("Restarting built-in agy…", "正在重启内置 agy…");
                    self.set_settings_feedback(label);
                    self.sync_settings_window();
                }
            }
            SettingsHit::GeminiHostToggle => {
                let was_active = self.gemini_host_running() || self.gemini_host_starting();
                self.toggle_gemini_host();
                let label = if was_active {
                    self.locale.text("Built-in agy stopped", "已停止内置 agy")
                } else {
                    self.locale.text("Starting built-in agy…", "正在启动内置 agy…")
                };
                self.set_settings_feedback(label);
                self.sync_settings_window();
            }
            SettingsHit::Theme(option) => {
                self.set_theme_preference(option.as_str());
                let label = self.locale.text("Theme updated", "已切换主题");
                self.set_settings_feedback(label);
                self.sync_settings_window();
            }
            SettingsHit::Locale(option) => {
                self.set_locale_preference(option.as_str());
                let label = self.locale.text("Language updated", "已切换界面语言");
                self.set_settings_feedback(label);
                self.sync_settings_window();
            }
            SettingsHit::AlertThreshold(threshold) => {
                self.set_alert_threshold(threshold);
                let feedback = match threshold {
                    Some(pct) => match self.locale {
                        ui::Locale::Chinese => format!("低额度提醒：低于 {pct}%"),
                        ui::Locale::English => format!("Low-quota alert: below {pct}%"),
                    },
                    None => self.locale.text("Low-quota alerts off", "已关闭低额度提醒").to_owned(),
                };
                self.set_settings_feedback(feedback);
                self.sync_settings_window();
            }
            SettingsHit::DisplayQuota(kind) => {
                if quota_switching_available(&self.active_slot().display) {
                    self.select_display_quota(kind);
                    let label = match kind {
                        QuotaKind::FiveHour => {
                            self.locale.text("Tray shows 5-hour quota", "托盘已切换显示 5 小时额度")
                        }
                        QuotaKind::Weekly => {
                            self.locale.text("Tray shows weekly quota", "托盘已切换显示本周额度")
                        }
                    };
                    self.set_settings_feedback(label);
                    self.sync_settings_window();
                }
            }
            SettingsHit::StartupToggle => {
                let enable_next = !startup::is_enabled();
                let result = if enable_next {
                    std::env::current_exe().and_then(|path| startup::enable(&path))
                } else {
                    startup::disable()
                };
                self.settings_window.startup_enabled = startup::is_enabled();
                match result {
                    Ok(()) => {
                        let label = if enable_next {
                            self.locale.text("Start with Windows enabled", "已开启开机自动启动")
                        } else {
                            self.locale.text("Start with Windows disabled", "已关闭开机自动启动")
                        };
                        self.set_settings_feedback(label);
                    }
                    Err(error) => {
                        let label = self.locale.text("Startup setting failed", "开机启动设置失败");
                        self.set_settings_feedback(label);
                        self.show_balloon(
                            self.locale.text("Startup setting failed", "开机启动设置失败"),
                            &error.to_string(),
                        );
                    }
                }
                self.sync_settings_window();
            }
            SettingsHit::CheckUpdates => {
                self.start_update_check();
                let label = self.locale.text("Checking for updates…", "正在检查更新…");
                self.set_settings_feedback(label);
                self.sync_settings_window();
            }
        }
    }

    pub(super) fn set_codex_refresh_minutes(&mut self, minutes: u32) {
        self.settings.refresh_minutes = match minutes {
            1 => 1,
            15 => 15,
            _ => 5,
        };
        self.persist_settings();
        self.reset_refresh_timer(self.settings.refresh_minutes.saturating_mul(60_000));
    }

    pub(super) fn set_alert_threshold(&mut self, threshold: Option<u8>) {
        self.settings.alert_threshold = match threshold {
            Some(10) => Some(10),
            Some(20) => Some(20),
            Some(30) => Some(30),
            _ => None,
        };
        self.settings.last_alert_reset = None;
        self.settings.last_alert_reset_gemini = None;
        self.persist_settings();
        self.maybe_alert();
    }

    pub(super) fn set_theme_preference(&mut self, preference: &str) {
        self.settings.theme = ThemeOption::from_setting(preference).as_str().to_owned();
        self.persist_settings();
        self.theme = ui::detect_theme(&self.settings.theme);
        ui::configure_flyout(self.flyout, self.theme);
        let _ = self.update_tray(false);
        unsafe {
            let _ = InvalidateRect(Some(self.flyout), None, true);
        }
    }

    pub(super) fn set_locale_preference(&mut self, preference: &str) {
        self.settings.locale = LocaleOption::from_setting(preference).as_str().to_owned();
        self.persist_settings();
        self.locale = ui::Locale::detect(&self.settings.locale);
        let _ = self.update_tray(false);
        unsafe {
            let _ = InvalidateRect(Some(self.flyout), None, true);
        }
    }
}

unsafe extern "system" fn settings_window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        match message {
            WM_ERASEBKGND => return LRESULT(1),
            WM_CLOSE => {
                let _ = DestroyWindow(hwnd);
                return LRESULT(0);
            }
            WM_KEYDOWN if wparam.0 as u16 == VK_ESCAPE.0 => {
                let _ = DestroyWindow(hwnd);
                return LRESULT(0);
            }
            WM_DESTROY => {
                let _ = KillTimer(Some(hwnd), TIMER_SETTINGS_FEEDBACK);
                ui::release_settings_renderer();
                let state_ptr = STATE.with(Cell::get);
                if !state_ptr.is_null()
                    && let Some(_borrow) = StateBorrow::acquire(state_ptr)
                {
                    let state = &mut *state_ptr;
                    if state.settings_window.hwnd == Some(hwnd) {
                        state.settings_window.clear_handle();
                    }
                }
                return LRESULT(0);
            }
            WM_DPICHANGED => {
                let new_dpi = ((wparam.0 & 0xffff) as u32).max(96);
                let suggested_ptr = lparam.0 as *const RECT;
                if !suggested_ptr.is_null() {
                    let suggested = *suggested_ptr;
                    let monitor = MonitorFromRect(&suggested, MONITOR_DEFAULTTONEAREST);
                    let mut info = MONITORINFO {
                        cbSize: size_of::<MONITORINFO>() as u32,
                        ..Default::default()
                    };
                    let target = if GetMonitorInfoW(monitor, &mut info).as_bool() {
                        clamp_rect_to_work_area(suggested, info.rcWork)
                    } else {
                        suggested
                    };
                    let _ = SetWindowPos(
                        hwnd,
                        None,
                        target.left,
                        target.top,
                        target.right - target.left,
                        target.bottom - target.top,
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                }
                ui::apply_flyout_shape(hwnd, new_dpi);
                let _ = InvalidateRect(Some(hwnd), None, true);
                return LRESULT(0);
            }
            WM_NCLBUTTONDOWN | WM_SYSCOMMAND | WM_SYSKEYDOWN | WM_SYSCHAR => {
                return DefWindowProcW(hwnd, message, wparam, lparam);
            }
            _ => {}
        }

        let state_ptr = STATE.with(Cell::get);
        if state_ptr.is_null() {
            return DefWindowProcW(hwnd, message, wparam, lparam);
        }

        // Title-bar drag enters a modal move loop via WM_NCLBUTTONDOWN(HTCAPTION).
        // Release StateBorrow before sending it so WM_PAINT/WM_DPICHANGED can run safely.
        if message == WM_LBUTTONDOWN {
            let should_drag = {
                let Some(_borrow) = StateBorrow::acquire(state_ptr) else {
                    return DefWindowProcW(hwnd, message, wparam, lparam);
                };
                let state = &mut *state_ptr;
                let hit = state.hit_test_settings_window(hwnd, lparam);
                if hit == Some(SettingsHit::TitleBarDrag) {
                    true
                } else {
                    state.settings_window.pressed = hit;
                    if hit.is_some() {
                        let _ = SetCapture(hwnd);
                        let _ = InvalidateRect(Some(hwnd), None, false);
                    }
                    false
                }
            };
            if should_drag {
                let _ = ReleaseCapture();
                let _ = SendMessageW(
                    hwnd,
                    WM_NCLBUTTONDOWN,
                    Some(WPARAM(HTCAPTION as usize)),
                    Some(lparam),
                );
            }
            return LRESULT(0);
        }

        let handled = {
            let Some(_borrow) = StateBorrow::acquire(state_ptr) else {
                return DefWindowProcW(hwnd, message, wparam, lparam);
            };
            let state = &mut *state_ptr;

            match message {
                WM_PAINT => {
                    let gemini_host_running = state.gemini_host_running();
                    let gemini_host_starting = state.gemini_host_starting();
                    let gemini_host_unresponsive = state.gemini_scheduler.is_unresponsive();
                    let quota_switch = quota_switching_available(&state.active_slot().display);
                    let startup_enabled = state.settings_window.startup_enabled;
                    let view = ui::SettingsWindowView {
                        provider: state.settings.provider,
                        provider_switch_enabled: !state.reset_panel.busy,
                        gemini_auto_refresh_enabled: state.settings.gemini_auto_refresh_enabled,
                        codex_refresh_minutes: state.settings.refresh_minutes,
                        expand_refresh: ExpandRefreshOption::from_settings(
                            state.settings.refresh_on_expand_enabled,
                            state.settings.refresh_on_expand_interval_mins,
                        ),
                        gemini_host_running,
                        gemini_host_starting,
                        gemini_host_unresponsive,
                        theme_option: ThemeOption::from_setting(&state.settings.theme),
                        locale_option: LocaleOption::from_setting(&state.settings.locale),
                        alert_threshold: state.settings.alert_threshold,
                        display_quota: state.settings.display_quota,
                        quota_switching_available: quota_switch,
                        startup_enabled,
                        hovered: state.settings_window.hovered,
                        pressed: state.settings_window.pressed,
                        feedback: state.settings_window.feedback.as_deref(),
                    };
                    let _ = ui::paint_settings_window(hwnd, state.locale, state.theme, &view);
                    Some(LRESULT(0))
                }
                WM_MOUSEMOVE => {
                    if !state.settings_window.tracking_mouse {
                        let mut tme = TRACKMOUSEEVENT {
                            cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                            dwFlags: TME_LEAVE,
                            hwndTrack: hwnd,
                            dwHoverTime: 0,
                        };
                        if TrackMouseEvent(&mut tme).is_ok() {
                            state.settings_window.tracking_mouse = true;
                        }
                    }
                    let next_hover = state.hit_test_settings_window(hwnd, lparam);
                    if next_hover != state.settings_window.hovered {
                        state.settings_window.hovered = next_hover;
                        let _ = InvalidateRect(Some(hwnd), None, false);
                    }
                    Some(LRESULT(0))
                }
                WM_MOUSELEAVE => {
                    state.settings_window.tracking_mouse = false;
                    if state.settings_window.hovered.take().is_some() {
                        let _ = InvalidateRect(Some(hwnd), None, false);
                    }
                    Some(LRESULT(0))
                }
                WM_LBUTTONUP => {
                    if let Some(pressed) = state.settings_window.pressed.take() {
                        let _ = ReleaseCapture();
                        let current = state.hit_test_settings_window(hwnd, lparam);
                        if current == Some(pressed) {
                            state.handle_settings_hit(hwnd, pressed);
                        } else {
                            let _ = InvalidateRect(Some(hwnd), None, false);
                        }
                    }
                    Some(LRESULT(0))
                }
                WM_CAPTURECHANGED => {
                    if state.settings_window.pressed.take().is_some() {
                        let _ = InvalidateRect(Some(hwnd), None, false);
                    }
                    Some(LRESULT(0))
                }
                WM_TIMER if wparam.0 == TIMER_SETTINGS_FEEDBACK => {
                    let _ = KillTimer(Some(hwnd), TIMER_SETTINGS_FEEDBACK);
                    if state.settings_window.feedback.take().is_some() {
                        let _ = InvalidateRect(Some(hwnd), None, false);
                    }
                    Some(LRESULT(0))
                }
                WM_ACTIVATE if (wparam.0 & 0xffff) as u32 != WA_INACTIVE => {
                    let enabled = startup::is_enabled();
                    if state.settings_window.startup_enabled != enabled {
                        state.settings_window.startup_enabled = enabled;
                        let _ = InvalidateRect(Some(hwnd), None, false);
                    }
                    None
                }
                _ => None,
            }
        };

        match handled {
            Some(result) => result,
            None => DefWindowProcW(hwnd, message, wparam, lparam),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn to_dip_scales_physical_pixels_and_clamps_low_dpi() {
        assert_eq!(to_dip(144, 288, 144), (96.0, 192.0));
        assert_eq!(to_dip(-192, 96, 192), (-96.0, 48.0));
        assert_eq!(to_dip(120, 60, 0), (120.0, 60.0));
    }

    #[test]
    fn clamp_rect_to_work_area_handles_overflow_negative_coords_and_oversized_window() {
        let work = RECT { left: -1920, top: 0, right: 0, bottom: 1040 };

        // Out of bounds on right and bottom -> pulled back inside work area.
        let clamped =
            clamp_rect_to_work_area(RECT { left: -200, top: 800, right: 220, bottom: 1400 }, work);
        assert_eq!(clamped, RECT { left: -420, top: 440, right: 0, bottom: 1040 });

        // Out of bounds on left and top -> anchored to top-left of work area.
        let clamped_tl = clamp_rect_to_work_area(
            RECT { left: -2100, top: -50, right: -1680, bottom: 550 },
            work,
        );
        assert_eq!(clamped_tl, RECT { left: -1920, top: 0, right: -1500, bottom: 600 });

        // Window taller than small laptop work area -> anchored to top without panicking.
        let small_work = RECT { left: 0, top: 0, right: 1366, bottom: 720 };
        let oversized = clamp_rect_to_work_area(
            RECT { left: 100, top: 50, right: 625, bottom: 850 },
            small_work,
        );
        assert_eq!(oversized, RECT { left: 100, top: 0, right: 625, bottom: 800 });
    }
}
