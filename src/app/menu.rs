use super::*;
use crate::model::ProviderKind;
use crate::winutil::wide0;
use windows::Win32::Foundation::{LPARAM, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::InvalidateRect;
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, DestroyMenu, GetCursorPos, HMENU, MF_CHECKED, MF_GRAYED,
    MF_SEPARATOR, MF_STRING, PostMessageW, SW_SHOWNORMAL, SetForegroundWindow, TPM_BOTTOMALIGN,
    TPM_LEFTALIGN, TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenu, WM_CLOSE, WM_NULL,
};
use windows::core::{PCWSTR, w};

const CMD_REFRESH: u32 = 100;
const CMD_USAGE: u32 = 101;
const CMD_PROVIDER_CODEX: u32 = 102;
const CMD_PROVIDER_GEMINI: u32 = 103;
const CMD_SETTINGS: u32 = 104;
const CMD_UPDATE: u32 = 150;
const CMD_EXIT: u32 = 199;

const USAGE_URL: &str = "https://chatgpt.com/codex/settings/usage";
const GEMINI_USAGE_URL: &str = "https://aistudio.google.com/usage";

struct MenuHandle(HMENU);

impl MenuHandle {
    fn into_raw(self) -> HMENU {
        let handle = self.0;
        std::mem::forget(self);
        handle
    }
}

impl Drop for MenuHandle {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyMenu(self.0);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MenuEntry {
    Item { command: u32, label: &'static str, checked: bool, enabled: bool },
    Separator,
}

fn flat_menu_entries(
    provider: ProviderKind,
    reset_panel_busy: bool,
    locale: ui::Locale,
) -> [MenuEntry; 9] {
    let allow_provider_switch = !reset_panel_busy;
    let usage_label = match provider {
        ProviderKind::Codex => locale.text("Open Codex usage", "打开 Codex 用量页"),
        ProviderKind::Gemini => locale.text("Open Gemini usage", "打开 Gemini 用量页"),
    };
    [
        MenuEntry::Item {
            command: CMD_PROVIDER_CODEX,
            label: "Codex",
            checked: provider == ProviderKind::Codex,
            enabled: allow_provider_switch,
        },
        MenuEntry::Item {
            command: CMD_PROVIDER_GEMINI,
            label: "Gemini",
            checked: provider == ProviderKind::Gemini,
            enabled: allow_provider_switch,
        },
        MenuEntry::Separator,
        MenuEntry::Item {
            command: CMD_REFRESH,
            label: locale.text("Refresh now", "立即刷新"),
            checked: false,
            enabled: true,
        },
        MenuEntry::Item { command: CMD_USAGE, label: usage_label, checked: false, enabled: true },
        MenuEntry::Separator,
        MenuEntry::Item {
            command: CMD_SETTINGS,
            label: locale.text("Settings…", "设置…"),
            checked: false,
            enabled: true,
        },
        MenuEntry::Item {
            command: CMD_UPDATE,
            label: locale.text("Check for updates", "检查更新"),
            checked: false,
            enabled: true,
        },
        MenuEntry::Item {
            command: CMD_EXIT,
            label: locale.text("Exit AgentStatus", "退出 AgentStatus"),
            checked: false,
            enabled: true,
        },
    ]
}

pub(super) unsafe fn show_context_menu(state_ptr: *mut AppState) {
    // TrackPopupMenu runs a nested message loop, so no AppState reference may live
    // across it. Build first, then reacquire the state only after the menu closes.
    let (menu, hwnd) = {
        let Some(_state_borrow) = StateBorrow::acquire(state_ptr) else {
            return;
        };
        let state = unsafe { &mut *state_ptr };
        let Ok(menu) = state.build_menu() else {
            return;
        };
        (menu, state.hwnd)
    };

    let mut point = POINT::default();
    let command = unsafe {
        let _ = GetCursorPos(&mut point);
        let _ = SetForegroundWindow(hwnd);
        let command = TrackPopupMenu(
            menu,
            TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_RIGHTBUTTON | TPM_RETURNCMD,
            point.x,
            point.y,
            None,
            hwnd,
            None,
        )
        .0 as u32;
        let _ = DestroyMenu(menu);
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        command
    };

    if let Some(_state_borrow) = StateBorrow::acquire(state_ptr) {
        unsafe { (&mut *state_ptr).handle_command(command) };
    }
}

impl AppState {
    fn build_menu(&self) -> windows::core::Result<HMENU> {
        let owned_menu = MenuHandle(unsafe { CreatePopupMenu()? });
        let menu = owned_menu.0;
        let entries = flat_menu_entries(self.settings.provider, self.reset_panel.busy, self.locale);
        unsafe {
            for entry in entries {
                match entry {
                    MenuEntry::Item { command, label, checked, enabled } => {
                        append_item(menu, command, label, checked, enabled)?;
                    }
                    MenuEntry::Separator => separator(menu)?,
                }
            }
        }
        Ok(owned_menu.into_raw())
    }

    pub(super) fn switch_provider(&mut self, next: ProviderKind) {
        if self.settings.provider == next || self.reset_panel.busy {
            return;
        }
        if self.active_slot().display.snapshot.is_some() {
            self.active_slot_mut().last_prefetched = Some(Instant::now());
        }
        self.settings.provider = next;
        self.persist_settings();
        self.reset_panel.close();
        self.history_navigation.page = ui::HistoryPage::Main;
        self.hovered_history_day = None;

        if !self.active_slot().refreshing || self.active_slot().display.snapshot.is_some() {
            self.stop_refresh_feedback();
        }
        self.refresh_history_view_cache();
        let _ = self.update_tray(false);
        self.sync_visible_flyout_layout();
        unsafe {
            let _ = InvalidateRect(Some(self.flyout), None, false);
        }
        if next == ProviderKind::Gemini {
            if self.settings.gemini_host_enabled {
                self.request_start_gemini_host(false);
            }
            self.refresh_gemini_local(false);
            self.sync_settings_window();
            return;
        }
        // Built-in agy only runs in Gemini mode: stop it immediately when switching back to Codex.
        self.stop_gemini_host_async();
        let stale = self.active_slot().display.snapshot.as_ref().is_none_or(|snapshot| {
            let max_age = i64::from(self.settings.refresh_minutes).saturating_mul(60);
            Utc::now().timestamp().saturating_sub(snapshot.fetched_at) >= max_age
        });
        if stale && !self.active_slot().refreshing {
            self.start_refresh(false);
        }
        self.sync_settings_window();
    }

    unsafe fn handle_command(&mut self, command: u32) {
        unsafe {
            match command {
                0 => {}
                CMD_PROVIDER_CODEX => self.switch_provider(ProviderKind::Codex),
                CMD_PROVIDER_GEMINI => self.switch_provider(ProviderKind::Gemini),
                CMD_REFRESH => {
                    self.start_refresh(true);
                    self.prefetch_other_provider(true);
                }
                CMD_USAGE => {
                    let url = match self.settings.provider {
                        ProviderKind::Codex => USAGE_URL,
                        ProviderKind::Gemini => GEMINI_USAGE_URL,
                    };
                    self.open_url(url);
                }
                CMD_SETTINGS => self.open_or_focus_settings_window(),
                CMD_UPDATE => self.start_update_check(),
                CMD_EXIT => {
                    let _ = PostMessageW(Some(self.hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
                }
                _ => {}
            }
        }
    }

    fn open_url(&self, url: &str) {
        let url = wide0(url);
        let result = unsafe {
            ShellExecuteW(
                Some(self.hwnd),
                w!("open"),
                PCWSTR(url.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                SW_SHOWNORMAL,
            )
        };
        if result.0 as isize <= 32 {
            self.show_balloon(
                self.locale.text("Could not open browser", "无法打开浏览器"),
                self.locale
                    .text("Copy the link from the project README.", "请从项目 README 复制链接。"),
            );
        }
    }
}

unsafe fn append_item(
    menu: HMENU,
    command: u32,
    label: &str,
    checked: bool,
    enabled: bool,
) -> windows::core::Result<()> {
    unsafe {
        let text = wide0(label);
        let mut flags = MF_STRING;
        if checked {
            flags |= MF_CHECKED;
        }
        if !enabled {
            flags |= MF_GRAYED;
        }
        AppendMenuW(menu, flags, command as usize, PCWSTR(text.as_ptr()))
    }
}

unsafe fn separator(menu: HMENU) -> windows::core::Result<()> {
    unsafe { AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tray_menu_is_flat_seven_items_with_dynamic_usage_label_and_busy_guard() {
        let codex = flat_menu_entries(ProviderKind::Codex, false, ui::Locale::Chinese);
        let item_count = codex.iter().filter(|e| matches!(e, MenuEntry::Item { .. })).count();
        assert_eq!(item_count, 7);
        assert_eq!(
            codex[0],
            MenuEntry::Item {
                command: CMD_PROVIDER_CODEX,
                label: "Codex",
                checked: true,
                enabled: true,
            }
        );
        assert_eq!(
            codex[1],
            MenuEntry::Item {
                command: CMD_PROVIDER_GEMINI,
                label: "Gemini",
                checked: false,
                enabled: true,
            }
        );
        assert_eq!(
            codex[4],
            MenuEntry::Item {
                command: CMD_USAGE,
                label: "打开 Codex 用量页",
                checked: false,
                enabled: true,
            }
        );
        assert_eq!(
            codex[6],
            MenuEntry::Item {
                command: CMD_SETTINGS,
                label: "设置…",
                checked: false,
                enabled: true,
            }
        );

        let gemini_busy = flat_menu_entries(ProviderKind::Gemini, true, ui::Locale::English);
        assert_eq!(
            gemini_busy[0],
            MenuEntry::Item {
                command: CMD_PROVIDER_CODEX,
                label: "Codex",
                checked: false,
                enabled: false,
            }
        );
        assert_eq!(
            gemini_busy[1],
            MenuEntry::Item {
                command: CMD_PROVIDER_GEMINI,
                label: "Gemini",
                checked: true,
                enabled: false,
            }
        );
        assert_eq!(
            gemini_busy[4],
            MenuEntry::Item {
                command: CMD_USAGE,
                label: "Open Gemini usage",
                checked: false,
                enabled: true,
            }
        );
    }
}
