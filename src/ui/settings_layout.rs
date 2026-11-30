//! Pure-function layout geometry and hit-testing for the standalone settings window.
//!
//! All coordinates are defined in 96-DPI device-independent pixels (DIP) and have
//! no Win32 or IO dependencies so every control rect and hit region can be unit-tested.

use crate::model::{ProviderKind, QuotaKind};

pub const SETTINGS_WINDOW_WIDTH: f32 = 420.0;
pub const SETTINGS_CORNER_RADIUS: f32 = 8.0;
pub const HEADER_HEIGHT: f32 = 40.0;
pub const OUTER_MARGIN: f32 = 16.0;
pub const CARD_RADIUS: f32 = 10.0;
pub const CARD_PADDING_X: f32 = 14.0;
pub const CARD_HEADER_HEIGHT: f32 = 30.0;
pub const CARD_BOTTOM_PAD: f32 = 4.0;
pub const CARD_GAP: f32 = 10.0;

pub const SEGMENT_RADIUS: f32 = 7.0;
pub const SEGMENT_INNER_RADIUS: f32 = 5.0;
pub const SEGMENT_HEIGHT: f32 = 26.0;
pub const BUTTON_RADIUS: f32 = 6.0;
pub const BUTTON_HEIGHT: f32 = 26.0;
pub const TOGGLE_WIDTH: f32 = 34.0;
pub const TOGGLE_HEIGHT: f32 = 18.0;
pub const TOGGLE_RADIUS: f32 = 9.0;
pub const TOGGLE_KNOB_SIZE: f32 = 14.0;
pub const TOGGLE_KNOB_RADIUS: f32 = 7.0;

const ROW_PROVIDER_HEIGHT: f32 = 44.0;
const ROW_ACTIVITY_OR_INTERVAL_HEIGHT: f32 = 50.0;
const ROW_EXPAND_REFRESH_HEIGHT: f32 = 76.0;
const ROW_AGY_SERVICE_HEIGHT: f32 = 52.0;

const ROW_THEME_HEIGHT: f32 = 42.0;
const ROW_LOCALE_HEIGHT: f32 = 42.0;
const ROW_ALERT_HEIGHT: f32 = 42.0;
const ROW_TRAY_QUOTA_HEIGHT: f32 = 48.0;
const ROW_STARTUP_HEIGHT: f32 = 42.0;

const FOOTER_TOP_GAP: f32 = 6.0;
const FOOTER_HEIGHT: f32 = 24.0;
const FOOTER_BOTTOM_MARGIN: f32 = 10.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LayoutRect {
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
}

impl LayoutRect {
    pub const fn new(left: f32, top: f32, right: f32, bottom: f32) -> Self {
        Self { left, top, right, bottom }
    }

    pub fn width(self) -> f32 {
        self.right - self.left
    }

    pub fn height(self) -> f32 {
        self.bottom - self.top
    }

    pub fn center(self) -> (f32, f32) {
        ((self.left + self.right) * 0.5, (self.top + self.bottom) * 0.5)
    }

    pub fn contains(self, x: f32, y: f32) -> bool {
        x >= self.left && x < self.right && y >= self.top && y < self.bottom
    }

    pub fn is_inside(self, outer: Self) -> bool {
        self.left >= outer.left
            && self.top >= outer.top
            && self.right <= outer.right
            && self.bottom <= outer.bottom
    }

    pub fn overlaps(self, other: Self) -> bool {
        self.left < other.right
            && other.left < self.right
            && self.top < other.bottom
            && other.top < self.bottom
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExpandRefreshOption {
    Off,
    Mins1,
    Mins5,
    Mins10,
    Mins15,
}

impl ExpandRefreshOption {
    pub const ALL: [Self; 5] = [Self::Off, Self::Mins1, Self::Mins5, Self::Mins10, Self::Mins15];

    pub const fn from_settings(enabled: bool, interval_mins: u32) -> Self {
        if !enabled {
            return Self::Off;
        }
        match interval_mins {
            1 => Self::Mins1,
            5 => Self::Mins5,
            15 => Self::Mins15,
            _ => Self::Mins10,
        }
    }

    pub fn apply_to_settings(self, enabled: &mut bool, interval_mins: &mut u32) {
        match self {
            Self::Off => {
                *enabled = false;
            }
            Self::Mins1 => {
                *enabled = true;
                *interval_mins = 1;
            }
            Self::Mins5 => {
                *enabled = true;
                *interval_mins = 5;
            }
            Self::Mins10 => {
                *enabled = true;
                *interval_mins = 10;
            }
            Self::Mins15 => {
                *enabled = true;
                *interval_mins = 15;
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThemeOption {
    System,
    Light,
    Dark,
}

impl ThemeOption {
    pub const ALL: [Self; 3] = [Self::System, Self::Light, Self::Dark];

    pub fn from_setting(value: &str) -> Self {
        match value {
            "light" => Self::Light,
            "dark" => Self::Dark,
            _ => Self::System,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocaleOption {
    Auto,
    ZhCn,
    En,
}

impl LocaleOption {
    pub const ALL: [Self; 3] = [Self::Auto, Self::ZhCn, Self::En];

    pub fn from_setting(value: &str) -> Self {
        match value {
            "zh-CN" => Self::ZhCn,
            "en" => Self::En,
            _ => Self::Auto,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::ZhCn => "zh-CN",
            Self::En => "en",
        }
    }
}

pub const CODEX_INTERVAL_OPTIONS: [u32; 3] = [1, 5, 15];
pub const ALERT_THRESHOLD_OPTIONS: [Option<u8>; 4] = [None, Some(10), Some(20), Some(30)];
pub const PROVIDER_OPTIONS: [ProviderKind; 2] = [ProviderKind::Codex, ProviderKind::Gemini];
pub const QUOTA_OPTIONS: [QuotaKind; 2] = [QuotaKind::FiveHour, QuotaKind::Weekly];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsHit {
    TitleBarDrag,
    CloseButton,
    Provider(ProviderKind),
    GeminiAutoRefresh,
    CodexRefreshInterval(u32),
    ExpandRefresh(ExpandRefreshOption),
    GeminiHostRestart,
    GeminiHostToggle,
    Theme(ThemeOption),
    Locale(LocaleOption),
    AlertThreshold(Option<u8>),
    DisplayQuota(QuotaKind),
    StartupToggle,
    CheckUpdates,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SettingsHitContext {
    pub provider_switch_enabled: bool,
    pub gemini_host_restart_enabled: bool,
    pub quota_switching_available: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SegmentedControl<const N: usize> {
    pub track: LayoutRect,
    pub items: [LayoutRect; N],
}

impl<const N: usize> SegmentedControl<N> {
    fn from_track(track: LayoutRect) -> Self {
        let cell_width = track.width() / N as f32;
        let items = std::array::from_fn(|index| {
            let left = track.left + cell_width * index as f32;
            let right = if index + 1 == N { track.right } else { left + cell_width };
            LayoutRect::new(left, track.top, right, track.bottom)
        });
        Self { track, items }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RowGeometry {
    pub bounds: LayoutRect,
    pub label: LayoutRect,
    pub description: Option<LayoutRect>,
    pub divider_y: Option<f32>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AgyServiceLayout {
    pub row: RowGeometry,
    pub restart_button: LayoutRect,
    pub toggle_button: LayoutRect,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SettingsLayout {
    pub provider: ProviderKind,
    pub width: f32,
    pub height: f32,

    // Header
    pub header_bounds: LayoutRect,
    pub header_accent: LayoutRect,
    pub header_title: LayoutRect,
    pub close_button: LayoutRect,

    // Card 1: Refresh & Engine
    pub engine_card: LayoutRect,
    pub engine_card_title: LayoutRect,
    pub engine_card_header_divider_y: f32,
    pub provider_row: RowGeometry,
    pub provider_segment: SegmentedControl<2>,
    pub gemini_auto_refresh_row: Option<RowGeometry>,
    pub gemini_auto_refresh_toggle: Option<LayoutRect>,
    pub codex_interval_row: Option<RowGeometry>,
    pub codex_interval_segment: Option<SegmentedControl<3>>,
    pub expand_refresh_row: RowGeometry,
    pub expand_refresh_segment: SegmentedControl<5>,
    pub agy_service: Option<AgyServiceLayout>,

    // Card 2: Appearance & General
    pub general_card: LayoutRect,
    pub general_card_title: LayoutRect,
    pub general_card_header_divider_y: f32,
    pub theme_row: RowGeometry,
    pub theme_segment: SegmentedControl<3>,
    pub locale_row: RowGeometry,
    pub locale_segment: SegmentedControl<3>,
    pub alert_row: RowGeometry,
    pub alert_segment: SegmentedControl<4>,
    pub tray_quota_row: RowGeometry,
    pub tray_quota_segment: SegmentedControl<2>,
    pub startup_row: RowGeometry,
    pub startup_toggle: LayoutRect,

    // Footer
    pub footer_status: LayoutRect,
    pub check_updates_button: LayoutRect,
}

pub fn settings_layout(provider: ProviderKind) -> SettingsLayout {
    let width = SETTINGS_WINDOW_WIDTH;
    let card_left = OUTER_MARGIN;
    let card_right = width - OUTER_MARGIN;
    let content_left = card_left + CARD_PADDING_X;
    let content_right = card_right - CARD_PADDING_X;

    // Header (40 DIP)
    let header_bounds = LayoutRect::new(0.0, 0.0, width, HEADER_HEIGHT);
    let header_accent = LayoutRect::new(16.0, 12.0, 18.0, 28.0);
    let close_button = LayoutRect::new(width - 16.0 - 24.0, 8.0, width - 16.0, 32.0);
    let header_title = LayoutRect::new(26.0, 6.0, close_button.left - 8.0, 34.0);

    // Card 1: Refresh & Engine
    let engine_top = HEADER_HEIGHT;
    let engine_card_title =
        LayoutRect::new(content_left, engine_top, content_right, engine_top + CARD_HEADER_HEIGHT);
    let engine_card_header_divider_y = engine_top + CARD_HEADER_HEIGHT;
    let mut y = engine_card_header_divider_y;

    // Row 1: Provider
    let provider_bounds = LayoutRect::new(card_left, y, card_right, y + ROW_PROVIDER_HEIGHT);
    let provider_seg_track =
        centered_right_rect(content_right, 168.0, SEGMENT_HEIGHT, y, ROW_PROVIDER_HEIGHT);
    let provider_segment = SegmentedControl::<2>::from_track(provider_seg_track);
    let provider_row = RowGeometry {
        bounds: provider_bounds,
        label: LayoutRect::new(
            content_left,
            y + 8.0,
            provider_seg_track.left - 10.0,
            y + ROW_PROVIDER_HEIGHT - 8.0,
        ),
        description: None,
        divider_y: Some(y + ROW_PROVIDER_HEIGHT),
    };
    y += ROW_PROVIDER_HEIGHT;

    // Row 2: Gemini Auto-Refresh OR Codex Interval
    let (
        gemini_auto_refresh_row,
        gemini_auto_refresh_toggle,
        codex_interval_row,
        codex_interval_segment,
    ) = match provider {
        ProviderKind::Gemini => {
            let row_bounds =
                LayoutRect::new(card_left, y, card_right, y + ROW_ACTIVITY_OR_INTERVAL_HEIGHT);
            let toggle = centered_right_rect(
                content_right,
                TOGGLE_WIDTH,
                TOGGLE_HEIGHT,
                y,
                ROW_ACTIVITY_OR_INTERVAL_HEIGHT,
            );
            let row = RowGeometry {
                bounds: row_bounds,
                label: LayoutRect::new(content_left, y + 7.0, toggle.left - 12.0, y + 25.0),
                description: Some(LayoutRect::new(
                    content_left,
                    y + 25.0,
                    toggle.left - 12.0,
                    y + 43.0,
                )),
                divider_y: Some(y + ROW_ACTIVITY_OR_INTERVAL_HEIGHT),
            };
            (Some(row), Some(toggle), None, None)
        }
        ProviderKind::Codex => {
            let row_bounds =
                LayoutRect::new(card_left, y, card_right, y + ROW_ACTIVITY_OR_INTERVAL_HEIGHT);
            let track = centered_right_rect(
                content_right,
                168.0,
                SEGMENT_HEIGHT,
                y,
                ROW_ACTIVITY_OR_INTERVAL_HEIGHT,
            );
            let row = RowGeometry {
                bounds: row_bounds,
                label: LayoutRect::new(content_left, y + 7.0, track.left - 10.0, y + 25.0),
                description: Some(LayoutRect::new(
                    content_left,
                    y + 25.0,
                    track.left - 10.0,
                    y + 43.0,
                )),
                divider_y: Some(y + ROW_ACTIVITY_OR_INTERVAL_HEIGHT),
            };
            (None, None, Some(row), Some(SegmentedControl::<3>::from_track(track)))
        }
    };
    y += ROW_ACTIVITY_OR_INTERVAL_HEIGHT;

    // Row 3: Refresh on Open (full-width 5-option capsule below title + description)
    let expand_has_next = provider == ProviderKind::Gemini;
    let expand_bounds = LayoutRect::new(card_left, y, card_right, y + ROW_EXPAND_REFRESH_HEIGHT);
    let expand_refresh_segment = SegmentedControl::<5>::from_track(LayoutRect::new(
        content_left,
        y + 42.0,
        content_right,
        y + 42.0 + SEGMENT_HEIGHT,
    ));
    let expand_refresh_row = RowGeometry {
        bounds: expand_bounds,
        label: LayoutRect::new(content_left, y + 7.0, content_right, y + 23.0),
        description: Some(LayoutRect::new(content_left, y + 23.0, content_right, y + 39.0)),
        divider_y: expand_has_next.then_some(y + ROW_EXPAND_REFRESH_HEIGHT),
    };
    y += ROW_EXPAND_REFRESH_HEIGHT;

    // Row 4 (Gemini only): Built-in agy Service
    let agy_service = if provider == ProviderKind::Gemini {
        let row_bounds = LayoutRect::new(card_left, y, card_right, y + ROW_AGY_SERVICE_HEIGHT);
        let btn_top = y + (ROW_AGY_SERVICE_HEIGHT - BUTTON_HEIGHT) * 0.5;
        let btn_w = 58.0;
        let btn_gap = 8.0;
        let toggle_button =
            LayoutRect::new(content_right - btn_w, btn_top, content_right, btn_top + BUTTON_HEIGHT);
        let restart_button = LayoutRect::new(
            toggle_button.left - btn_gap - btn_w,
            btn_top,
            toggle_button.left - btn_gap,
            btn_top + BUTTON_HEIGHT,
        );
        let row = RowGeometry {
            bounds: row_bounds,
            label: LayoutRect::new(content_left, y + 7.0, restart_button.left - 10.0, y + 25.0),
            description: Some(LayoutRect::new(
                content_left,
                y + 25.0,
                restart_button.left - 10.0,
                y + 45.0,
            )),
            divider_y: None,
        };
        y += ROW_AGY_SERVICE_HEIGHT;
        Some(AgyServiceLayout { row, restart_button, toggle_button })
    } else {
        None
    };

    let engine_bottom = y + CARD_BOTTOM_PAD;
    let engine_card = LayoutRect::new(card_left, engine_top, card_right, engine_bottom);

    // Card 2: Appearance & General
    let general_top = engine_bottom + CARD_GAP;
    let general_card_title =
        LayoutRect::new(content_left, general_top, content_right, general_top + CARD_HEADER_HEIGHT);
    let general_card_header_divider_y = general_top + CARD_HEADER_HEIGHT;
    let mut gy = general_card_header_divider_y;

    // Row 1: Theme
    let theme_track =
        centered_right_rect(content_right, 204.0, SEGMENT_HEIGHT, gy, ROW_THEME_HEIGHT);
    let theme_segment = SegmentedControl::<3>::from_track(theme_track);
    let theme_row = RowGeometry {
        bounds: LayoutRect::new(card_left, gy, card_right, gy + ROW_THEME_HEIGHT),
        label: LayoutRect::new(
            content_left,
            gy + 8.0,
            theme_track.left - 10.0,
            gy + ROW_THEME_HEIGHT - 8.0,
        ),
        description: None,
        divider_y: Some(gy + ROW_THEME_HEIGHT),
    };
    gy += ROW_THEME_HEIGHT;

    // Row 2: Language
    let locale_track =
        centered_right_rect(content_right, 204.0, SEGMENT_HEIGHT, gy, ROW_LOCALE_HEIGHT);
    let locale_segment = SegmentedControl::<3>::from_track(locale_track);
    let locale_row = RowGeometry {
        bounds: LayoutRect::new(card_left, gy, card_right, gy + ROW_LOCALE_HEIGHT),
        label: LayoutRect::new(
            content_left,
            gy + 8.0,
            locale_track.left - 10.0,
            gy + ROW_LOCALE_HEIGHT - 8.0,
        ),
        description: None,
        divider_y: Some(gy + ROW_LOCALE_HEIGHT),
    };
    gy += ROW_LOCALE_HEIGHT;

    // Row 3: Low-Quota Alert
    let alert_track =
        centered_right_rect(content_right, 204.0, SEGMENT_HEIGHT, gy, ROW_ALERT_HEIGHT);
    let alert_segment = SegmentedControl::<4>::from_track(alert_track);
    let alert_row = RowGeometry {
        bounds: LayoutRect::new(card_left, gy, card_right, gy + ROW_ALERT_HEIGHT),
        label: LayoutRect::new(
            content_left,
            gy + 8.0,
            alert_track.left - 10.0,
            gy + ROW_ALERT_HEIGHT - 8.0,
        ),
        description: None,
        divider_y: Some(gy + ROW_ALERT_HEIGHT),
    };
    gy += ROW_ALERT_HEIGHT;

    // Row 4: Tray Primary Quota (fixed height even when single-quota hint is shown)
    let tray_quota_track =
        centered_right_rect(content_right, 180.0, SEGMENT_HEIGHT, gy, ROW_TRAY_QUOTA_HEIGHT);
    let tray_quota_segment = SegmentedControl::<2>::from_track(tray_quota_track);
    let tray_quota_row = RowGeometry {
        bounds: LayoutRect::new(card_left, gy, card_right, gy + ROW_TRAY_QUOTA_HEIGHT),
        label: LayoutRect::new(content_left, gy + 7.0, tray_quota_track.left - 10.0, gy + 25.0),
        description: Some(LayoutRect::new(
            content_left,
            gy + 25.0,
            tray_quota_track.left - 10.0,
            gy + 42.0,
        )),
        divider_y: Some(gy + ROW_TRAY_QUOTA_HEIGHT),
    };
    gy += ROW_TRAY_QUOTA_HEIGHT;

    // Row 5: Start with Windows
    let startup_toggle =
        centered_right_rect(content_right, TOGGLE_WIDTH, TOGGLE_HEIGHT, gy, ROW_STARTUP_HEIGHT);
    let startup_row = RowGeometry {
        bounds: LayoutRect::new(card_left, gy, card_right, gy + ROW_STARTUP_HEIGHT),
        label: LayoutRect::new(
            content_left,
            gy + 8.0,
            startup_toggle.left - 12.0,
            gy + ROW_STARTUP_HEIGHT - 8.0,
        ),
        description: None,
        divider_y: None,
    };
    gy += ROW_STARTUP_HEIGHT;

    let general_bottom = gy + CARD_BOTTOM_PAD;
    let general_card = LayoutRect::new(card_left, general_top, card_right, general_bottom);

    // Footer
    let footer_top = general_bottom + FOOTER_TOP_GAP;
    let footer_bottom = footer_top + FOOTER_HEIGHT;
    let check_updates_button =
        LayoutRect::new(card_right - 102.0, footer_top, card_right, footer_bottom);
    let footer_status = LayoutRect::new(
        card_left + 2.0,
        footer_top,
        check_updates_button.left - 8.0,
        footer_bottom,
    );

    let height = footer_bottom + FOOTER_BOTTOM_MARGIN;

    SettingsLayout {
        provider,
        width,
        height,
        header_bounds,
        header_accent,
        header_title,
        close_button,
        engine_card,
        engine_card_title,
        engine_card_header_divider_y,
        provider_row,
        provider_segment,
        gemini_auto_refresh_row,
        gemini_auto_refresh_toggle,
        codex_interval_row,
        codex_interval_segment,
        expand_refresh_row,
        expand_refresh_segment,
        agy_service,
        general_card,
        general_card_title,
        general_card_header_divider_y,
        theme_row,
        theme_segment,
        locale_row,
        locale_segment,
        alert_row,
        alert_segment,
        tray_quota_row,
        tray_quota_segment,
        startup_row,
        startup_toggle,
        footer_status,
        check_updates_button,
    }
}

pub fn hit_test(
    layout: &SettingsLayout,
    x_dip: f32,
    y_dip: f32,
    ctx: SettingsHitContext,
) -> Option<SettingsHit> {
    if layout.close_button.contains(x_dip, y_dip) {
        return Some(SettingsHit::CloseButton);
    }
    if layout.header_bounds.contains(x_dip, y_dip) {
        return Some(SettingsHit::TitleBarDrag);
    }

    if ctx.provider_switch_enabled {
        for (rect, option) in layout.provider_segment.items.iter().zip(PROVIDER_OPTIONS) {
            if rect.contains(x_dip, y_dip) {
                return Some(SettingsHit::Provider(option));
            }
        }
    }

    if let Some(toggle) = layout.gemini_auto_refresh_toggle
        && toggle.contains(x_dip, y_dip)
    {
        return Some(SettingsHit::GeminiAutoRefresh);
    }

    if let Some(segment) = layout.codex_interval_segment {
        for (rect, mins) in segment.items.iter().zip(CODEX_INTERVAL_OPTIONS) {
            if rect.contains(x_dip, y_dip) {
                return Some(SettingsHit::CodexRefreshInterval(mins));
            }
        }
    }

    for (rect, option) in layout.expand_refresh_segment.items.iter().zip(ExpandRefreshOption::ALL) {
        if rect.contains(x_dip, y_dip) {
            return Some(SettingsHit::ExpandRefresh(option));
        }
    }

    if let Some(agy) = layout.agy_service {
        if ctx.gemini_host_restart_enabled && agy.restart_button.contains(x_dip, y_dip) {
            return Some(SettingsHit::GeminiHostRestart);
        }
        if agy.toggle_button.contains(x_dip, y_dip) {
            return Some(SettingsHit::GeminiHostToggle);
        }
    }

    for (rect, option) in layout.theme_segment.items.iter().zip(ThemeOption::ALL) {
        if rect.contains(x_dip, y_dip) {
            return Some(SettingsHit::Theme(option));
        }
    }

    for (rect, option) in layout.locale_segment.items.iter().zip(LocaleOption::ALL) {
        if rect.contains(x_dip, y_dip) {
            return Some(SettingsHit::Locale(option));
        }
    }

    for (rect, option) in layout.alert_segment.items.iter().zip(ALERT_THRESHOLD_OPTIONS) {
        if rect.contains(x_dip, y_dip) {
            return Some(SettingsHit::AlertThreshold(option));
        }
    }

    if ctx.quota_switching_available {
        for (rect, option) in layout.tray_quota_segment.items.iter().zip(QUOTA_OPTIONS) {
            if rect.contains(x_dip, y_dip) {
                return Some(SettingsHit::DisplayQuota(option));
            }
        }
    }

    if layout.startup_toggle.contains(x_dip, y_dip) {
        return Some(SettingsHit::StartupToggle);
    }

    if layout.check_updates_button.contains(x_dip, y_dip) {
        return Some(SettingsHit::CheckUpdates);
    }

    None
}

fn centered_right_rect(
    right: f32,
    width: f32,
    height: f32,
    row_top: f32,
    row_height: f32,
) -> LayoutRect {
    let top = row_top + (row_height - height) * 0.5;
    LayoutRect::new(right - width, top, right, top + height)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::Settings;
    use crate::ui::Locale;

    fn all_enabled_ctx() -> SettingsHitContext {
        SettingsHitContext {
            provider_switch_enabled: true,
            gemini_host_restart_enabled: true,
            quota_switching_available: true,
        }
    }

    fn collect_control_rects(layout: &SettingsLayout) -> Vec<(&'static str, LayoutRect)> {
        let mut rects = vec![
            ("header_accent", layout.header_accent),
            ("header_title", layout.header_title),
            ("close_button", layout.close_button),
            ("engine_card_title", layout.engine_card_title),
            ("provider_label", layout.provider_row.label),
            ("provider_segment", layout.provider_segment.track),
            ("expand_label", layout.expand_refresh_row.label),
            ("expand_segment", layout.expand_refresh_segment.track),
            ("general_card_title", layout.general_card_title),
            ("theme_label", layout.theme_row.label),
            ("theme_segment", layout.theme_segment.track),
            ("locale_label", layout.locale_row.label),
            ("locale_segment", layout.locale_segment.track),
            ("alert_label", layout.alert_row.label),
            ("alert_segment", layout.alert_segment.track),
            ("tray_quota_label", layout.tray_quota_row.label),
            ("tray_quota_segment", layout.tray_quota_segment.track),
            ("startup_label", layout.startup_row.label),
            ("startup_toggle", layout.startup_toggle),
            ("footer_status", layout.footer_status),
            ("check_updates_button", layout.check_updates_button),
        ];
        if let Some(desc) = layout.expand_refresh_row.description {
            rects.push(("expand_desc", desc));
        }
        if let Some(desc) = layout.tray_quota_row.description {
            rects.push(("tray_quota_desc", desc));
        }
        if let Some(row) = layout.gemini_auto_refresh_row {
            rects.push(("gemini_auto_label", row.label));
            if let Some(desc) = row.description {
                rects.push(("gemini_auto_desc", desc));
            }
        }
        if let Some(toggle) = layout.gemini_auto_refresh_toggle {
            rects.push(("gemini_auto_toggle", toggle));
        }
        if let Some(row) = layout.codex_interval_row {
            rects.push(("codex_interval_label", row.label));
            if let Some(desc) = row.description {
                rects.push(("codex_interval_desc", desc));
            }
        }
        if let Some(seg) = layout.codex_interval_segment {
            rects.push(("codex_interval_segment", seg.track));
        }
        if let Some(agy) = layout.agy_service {
            rects.push(("agy_label", agy.row.label));
            if let Some(desc) = agy.row.description {
                rects.push(("agy_desc", desc));
            }
            rects.push(("agy_restart", agy.restart_button));
            rects.push(("agy_toggle", agy.toggle_button));
        }
        rects
    }

    #[test]
    fn all_controls_stay_within_window_and_cards_with_zero_overlap() {
        for provider in [ProviderKind::Codex, ProviderKind::Gemini] {
            let layout = settings_layout(provider);
            let window = LayoutRect::new(0.0, 0.0, layout.width, layout.height);

            assert_eq!(layout.width, SETTINGS_WINDOW_WIDTH);
            assert!(layout.engine_card.is_inside(window));
            assert!(layout.general_card.is_inside(window));
            assert!(!layout.engine_card.overlaps(layout.general_card));

            // Card 1 children stay inside engine_card
            assert!(layout.provider_segment.track.is_inside(layout.engine_card));
            assert!(layout.expand_refresh_segment.track.is_inside(layout.engine_card));
            if let Some(toggle) = layout.gemini_auto_refresh_toggle {
                assert!(toggle.is_inside(layout.engine_card));
            }
            if let Some(seg) = layout.codex_interval_segment {
                assert!(seg.track.is_inside(layout.engine_card));
            }
            if let Some(agy) = layout.agy_service {
                assert!(agy.restart_button.is_inside(layout.engine_card));
                assert!(agy.toggle_button.is_inside(layout.engine_card));
            }

            // Card 2 children stay inside general_card
            assert!(layout.theme_segment.track.is_inside(layout.general_card));
            assert!(layout.locale_segment.track.is_inside(layout.general_card));
            assert!(layout.alert_segment.track.is_inside(layout.general_card));
            assert!(layout.tray_quota_segment.track.is_inside(layout.general_card));
            assert!(layout.startup_toggle.is_inside(layout.general_card));

            let rects = collect_control_rects(&layout);
            for (name, rect) in &rects {
                assert!(rect.width() > 0.0, "{provider:?} {name} width must be > 0");
                assert!(rect.height() > 0.0, "{provider:?} {name} height must be > 0");
                assert!(rect.is_inside(window), "{provider:?} {name} escaped window bounds");
            }
            for i in 0..rects.len() {
                for j in (i + 1)..rects.len() {
                    let (a_name, a_rect) = rects[i];
                    let (b_name, b_rect) = rects[j];
                    assert!(
                        !a_rect.overlaps(b_rect),
                        "{provider:?} overlap between {a_name} ({a_rect:?}) and {b_name} ({b_rect:?})"
                    );
                }
            }
        }
    }

    #[test]
    fn gemini_height_adapts_for_agy_service_row_while_general_card_stays_stable() {
        let codex = settings_layout(ProviderKind::Codex);
        let gemini = settings_layout(ProviderKind::Gemini);

        assert!(codex.agy_service.is_none());
        assert!(codex.codex_interval_segment.is_some());
        assert!(codex.gemini_auto_refresh_toggle.is_none());

        assert!(gemini.agy_service.is_some());
        assert!(gemini.codex_interval_segment.is_none());
        assert!(gemini.gemini_auto_refresh_toggle.is_some());

        assert_eq!(gemini.height - codex.height, ROW_AGY_SERVICE_HEIGHT);
        assert_eq!(codex.general_card.height(), gemini.general_card.height());
    }

    #[test]
    fn hit_test_covers_every_control_in_codex_and_gemini_modes() {
        let ctx = all_enabled_ctx();

        for provider in [ProviderKind::Codex, ProviderKind::Gemini] {
            let layout = settings_layout(provider);

            let (cx, cy) = layout.close_button.center();
            assert_eq!(hit_test(&layout, cx, cy, ctx), Some(SettingsHit::CloseButton));

            let (tx, ty) = layout.header_title.center();
            assert_eq!(hit_test(&layout, tx, ty, ctx), Some(SettingsHit::TitleBarDrag));

            for (rect, option) in layout.provider_segment.items.iter().zip(PROVIDER_OPTIONS) {
                let (x, y) = rect.center();
                assert_eq!(hit_test(&layout, x, y, ctx), Some(SettingsHit::Provider(option)));
            }

            if let Some(toggle) = layout.gemini_auto_refresh_toggle {
                let (x, y) = toggle.center();
                assert_eq!(hit_test(&layout, x, y, ctx), Some(SettingsHit::GeminiAutoRefresh));
            }
            if let Some(seg) = layout.codex_interval_segment {
                for (rect, mins) in seg.items.iter().zip(CODEX_INTERVAL_OPTIONS) {
                    let (x, y) = rect.center();
                    assert_eq!(
                        hit_test(&layout, x, y, ctx),
                        Some(SettingsHit::CodexRefreshInterval(mins))
                    );
                }
            }

            for (rect, option) in
                layout.expand_refresh_segment.items.iter().zip(ExpandRefreshOption::ALL)
            {
                let (x, y) = rect.center();
                assert_eq!(hit_test(&layout, x, y, ctx), Some(SettingsHit::ExpandRefresh(option)));
            }

            if let Some(agy) = layout.agy_service {
                let (rx, ry) = agy.restart_button.center();
                assert_eq!(hit_test(&layout, rx, ry, ctx), Some(SettingsHit::GeminiHostRestart));
                let (gx, gy) = agy.toggle_button.center();
                assert_eq!(hit_test(&layout, gx, gy, ctx), Some(SettingsHit::GeminiHostToggle));
            }

            for (rect, option) in layout.theme_segment.items.iter().zip(ThemeOption::ALL) {
                let (x, y) = rect.center();
                assert_eq!(hit_test(&layout, x, y, ctx), Some(SettingsHit::Theme(option)));
            }

            for (rect, option) in layout.locale_segment.items.iter().zip(LocaleOption::ALL) {
                let (x, y) = rect.center();
                assert_eq!(hit_test(&layout, x, y, ctx), Some(SettingsHit::Locale(option)));
            }

            for (rect, option) in layout.alert_segment.items.iter().zip(ALERT_THRESHOLD_OPTIONS) {
                let (x, y) = rect.center();
                assert_eq!(hit_test(&layout, x, y, ctx), Some(SettingsHit::AlertThreshold(option)));
            }

            for (rect, option) in layout.tray_quota_segment.items.iter().zip(QUOTA_OPTIONS) {
                let (x, y) = rect.center();
                assert_eq!(hit_test(&layout, x, y, ctx), Some(SettingsHit::DisplayQuota(option)));
            }

            let (sx, sy) = layout.startup_toggle.center();
            assert_eq!(hit_test(&layout, sx, sy, ctx), Some(SettingsHit::StartupToggle));

            let (ux, uy) = layout.check_updates_button.center();
            assert_eq!(hit_test(&layout, ux, uy, ctx), Some(SettingsHit::CheckUpdates));
        }
    }

    #[test]
    fn disabled_controls_are_non_interactive_without_shifting_layout_height() {
        let layout = settings_layout(ProviderKind::Gemini);
        let disabled_ctx = SettingsHitContext {
            provider_switch_enabled: false,
            gemini_host_restart_enabled: false,
            quota_switching_available: false,
        };

        // Provider switching disabled while reset panel is busy
        for rect in layout.provider_segment.items {
            let (x, y) = rect.center();
            assert_eq!(hit_test(&layout, x, y, disabled_ctx), None);
        }

        // agy restart disabled when host is stopped, while toggle remains active
        let agy = layout.agy_service.expect("gemini agy service row");
        let (rx, ry) = agy.restart_button.center();
        assert_eq!(hit_test(&layout, rx, ry, disabled_ctx), None);
        let (gx, gy) = agy.toggle_button.center();
        assert_eq!(hit_test(&layout, gx, gy, disabled_ctx), Some(SettingsHit::GeminiHostToggle));

        // Single-quota accounts keep the tray quota row in place but disable clicks
        assert_eq!(layout.tray_quota_row.bounds.height(), ROW_TRAY_QUOTA_HEIGHT);
        for rect in layout.tray_quota_segment.items {
            let (x, y) = rect.center();
            assert_eq!(hit_test(&layout, x, y, disabled_ctx), None);
        }
    }

    #[test]
    fn expand_refresh_five_way_capsule_maps_bidirectionally_and_preserves_interval_when_off() {
        let mut enabled = false;
        let mut interval_mins = 10;

        assert_eq!(
            ExpandRefreshOption::from_settings(enabled, interval_mins),
            ExpandRefreshOption::Off
        );

        for (option, expected_mins) in [
            (ExpandRefreshOption::Mins1, 1),
            (ExpandRefreshOption::Mins5, 5),
            (ExpandRefreshOption::Mins10, 10),
            (ExpandRefreshOption::Mins15, 15),
        ] {
            option.apply_to_settings(&mut enabled, &mut interval_mins);
            assert!(enabled);
            assert_eq!(interval_mins, expected_mins);
            assert_eq!(ExpandRefreshOption::from_settings(enabled, interval_mins), option);
        }

        // Switching Off keeps the previous interval_mins intact
        ExpandRefreshOption::Mins5.apply_to_settings(&mut enabled, &mut interval_mins);
        ExpandRefreshOption::Off.apply_to_settings(&mut enabled, &mut interval_mins);
        assert!(!enabled);
        assert_eq!(interval_mins, 5);
        assert_eq!(
            ExpandRefreshOption::from_settings(enabled, interval_mins),
            ExpandRefreshOption::Off
        );
    }

    #[test]
    fn locale_options_serialize_normalize_and_resolve_consistently() {
        for option in LocaleOption::ALL {
            let mut settings =
                Settings { locale: option.as_str().to_owned(), ..Settings::default() };
            settings.normalize();
            assert_eq!(settings.locale, option.as_str());
            assert_eq!(LocaleOption::from_setting(&settings.locale), option);

            let serialized = serde_json::to_value(&settings).expect("serialize settings");
            assert_eq!(serialized.get("locale"), Some(&serde_json::json!(option.as_str())));
            let decoded: Settings = serde_json::from_value(serialized).expect("deserialize");
            assert_eq!(decoded.locale, option.as_str());
        }

        assert_eq!(Locale::detect(LocaleOption::ZhCn.as_str()), Locale::Chinese);
        assert_eq!(Locale::detect(LocaleOption::En.as_str()), Locale::English);
    }
}
