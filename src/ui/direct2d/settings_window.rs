//! Standalone Direct2D/DirectWrite renderer (with GDI fallback) for the settings window.
//!
//! Keeps its own HWND render target, text formats, and brushes isolated from the main
//! flyout renderer so closing the settings window releases all GPU/D2D resources cleanly.

use super::super::format::{Locale, ui_font_face};
use super::super::layout::scale;
use super::super::settings_layout::{
    ALERT_THRESHOLD_OPTIONS, BUTTON_RADIUS, CARD_RADIUS, CODEX_INTERVAL_OPTIONS,
    ExpandRefreshOption, LayoutRect, LocaleOption, PROVIDER_OPTIONS, QUOTA_OPTIONS,
    SEGMENT_INNER_RADIUS, SEGMENT_RADIUS, SETTINGS_CORNER_RADIUS, SegmentedControl, SettingsHit,
    SettingsLayout, TOGGLE_KNOB_RADIUS, TOGGLE_KNOB_SIZE, TOGGLE_RADIUS, ThemeOption,
    settings_layout,
};
use super::super::theme::{
    Theme, interactive_text_color, panel_title_color, quota_card_colors, rgb, status_offline_color,
    status_online_color,
};
use super::{
    DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET, MAX_CONSECUTIVE_FAILURES, color,
    is_recoverable_device_loss, make_format, measure_text, rect, rounded_rect,
};
use crate::model::{ProviderKind, QuotaKind};
use crate::winutil::wide0;
use std::cell::{Cell, RefCell};
use windows::Win32::Foundation::{COLORREF, HWND, RECT};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D_RECT_F, D2D_SIZE_U, D2D1_ALPHA_MODE_IGNORE, D2D1_COLOR_F, D2D1_PIXEL_FORMAT,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1_ANTIALIAS_MODE_PER_PRIMITIVE, D2D1_CAP_STYLE_ROUND, D2D1_DASH_STYLE_SOLID,
    D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_FEATURE_LEVEL_DEFAULT,
    D2D1_HWND_RENDER_TARGET_PROPERTIES, D2D1_LINE_JOIN_ROUND, D2D1_PRESENT_OPTIONS_NONE,
    D2D1_RENDER_TARGET_PROPERTIES, D2D1_RENDER_TARGET_TYPE_DEFAULT, D2D1_RENDER_TARGET_USAGE_NONE,
    D2D1_ROUNDED_RECT, D2D1_STROKE_STYLE_PROPERTIES, D2D1_TEXT_ANTIALIAS_MODE_CLEARTYPE,
    D2D1CreateFactory, ID2D1Factory, ID2D1HwndRenderTarget, ID2D1SolidColorBrush, ID2D1StrokeStyle,
};
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_WEIGHT_SEMI_BOLD,
    DWRITE_MEASURING_MODE_NATURAL, DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_LEADING,
    DWriteCreateFactory, IDWriteFactory, IDWriteTextFormat,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_UNKNOWN;
use windows::Win32::Graphics::Gdi::{
    CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, CreateFontW, CreateRoundRectRgn, CreateSolidBrush,
    DEFAULT_CHARSET, DEFAULT_PITCH, DT_CENTER, DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX,
    DT_SINGLELINE, DT_VCENTER, DeleteObject, DrawTextW, FF_SWISS, FONT_QUALITY, FillRect, FillRgn,
    HDC, HFONT, HGDIOBJ, OUT_DEFAULT_PRECIS, SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
};
use windows::core::{PCWSTR, Result};
use windows_numerics::Vector2;

const FW_NORMAL_GDI: i32 = 400;
const FW_SEMIBOLD_GDI: i32 = 600;

thread_local! {
    static SETTINGS_RENDERER: RefCell<Option<SettingsRenderer>> = const { RefCell::new(None) };
    static SETTINGS_FALLBACK: Cell<bool> = const { Cell::new(false) };
    static SETTINGS_FAILURES: Cell<u8> = const { Cell::new(0) };
}

#[derive(Debug, Clone, Copy)]
pub struct SettingsWindowView<'a> {
    pub provider: ProviderKind,
    pub provider_switch_enabled: bool,
    pub gemini_auto_refresh_enabled: bool,
    pub codex_refresh_minutes: u32,
    pub expand_refresh: ExpandRefreshOption,
    pub gemini_host_running: bool,
    pub gemini_host_starting: bool,
    pub gemini_host_unresponsive: bool,
    pub theme_option: ThemeOption,
    pub locale_option: LocaleOption,
    pub alert_threshold: Option<u8>,
    pub display_quota: QuotaKind,
    pub quota_switching_available: bool,
    pub startup_enabled: bool,
    pub hovered: Option<SettingsHit>,
    pub pressed: Option<SettingsHit>,
    pub feedback: Option<&'a str>,
}

pub(crate) struct SettingsPaintInput<'a> {
    pub hwnd: HWND,
    pub pixel_size: (i32, i32),
    pub dpi: u32,
    pub locale: Locale,
    pub theme: Theme,
    pub view: &'a SettingsWindowView<'a>,
}

pub(crate) fn paint(input: &SettingsPaintInput<'_>) -> bool {
    if SETTINGS_FALLBACK.with(Cell::get) {
        return false;
    }
    SETTINGS_RENDERER.with(|slot| {
        let mut slot = slot.borrow_mut();
        let renderer = match ensure_renderer(&mut slot) {
            Ok(renderer) => renderer,
            Err(error) => {
                record_failure(error.code());
                return false;
            }
        };
        match renderer.paint(input) {
            Ok(()) => {
                SETTINGS_FAILURES.with(|count| count.set(0));
                true
            }
            Err(error) => {
                let code = error.code();
                renderer.surface = None;
                if matches!(code, DXGI_ERROR_DEVICE_REMOVED | DXGI_ERROR_DEVICE_RESET) {
                    *slot = None;
                }
                record_failure(code);
                false
            }
        }
    })
}

pub(crate) fn release() {
    SETTINGS_RENDERER.with(|slot| *slot.borrow_mut() = None);
    reset_fallback();
}

pub(crate) fn reset_fallback() {
    SETTINGS_FALLBACK.with(|flag| flag.set(false));
    SETTINGS_FAILURES.with(|count| count.set(0));
}

fn record_failure(code: windows::core::HRESULT) {
    let failures = SETTINGS_FAILURES.with(|count| {
        let next = count.get().saturating_add(1);
        count.set(next);
        next
    });
    if !is_recoverable_device_loss(code) || failures >= MAX_CONSECUTIVE_FAILURES {
        SETTINGS_FALLBACK.with(|flag| flag.set(true));
    }
}

fn ensure_renderer(slot: &mut Option<SettingsRenderer>) -> Result<&mut SettingsRenderer> {
    if slot.is_none() {
        *slot = Some(SettingsRenderer::new()?);
    }
    Ok(slot.as_mut().expect("settings renderer initialized"))
}

struct SettingsRenderer {
    factory: ID2D1Factory,
    dwrite: IDWriteFactory,
    round_stroke: ID2D1StrokeStyle,
    formats: Option<SettingsFormats>,
    surface: Option<SettingsSurface>,
}

struct SettingsFormats {
    locale: Locale,
    header_title: IDWriteTextFormat,
    section_title: IDWriteTextFormat,
    row_label: IDWriteTextFormat,
    row_desc: IDWriteTextFormat,
    control_center: IDWriteTextFormat,
    control_small_center: IDWriteTextFormat,
    version: IDWriteTextFormat,
}

impl SettingsFormats {
    fn new(factory: &IDWriteFactory, locale: Locale) -> Result<Self> {
        Ok(Self {
            locale,
            header_title: make_format(
                factory,
                locale,
                14.0,
                DWRITE_FONT_WEIGHT_SEMI_BOLD,
                DWRITE_TEXT_ALIGNMENT_LEADING,
                true,
            )?,
            section_title: make_format(
                factory,
                locale,
                12.0,
                DWRITE_FONT_WEIGHT_SEMI_BOLD,
                DWRITE_TEXT_ALIGNMENT_LEADING,
                true,
            )?,
            row_label: make_format(
                factory,
                locale,
                12.0,
                DWRITE_FONT_WEIGHT_NORMAL,
                DWRITE_TEXT_ALIGNMENT_LEADING,
                true,
            )?,
            row_desc: make_format(
                factory,
                locale,
                11.0,
                DWRITE_FONT_WEIGHT_NORMAL,
                DWRITE_TEXT_ALIGNMENT_LEADING,
                true,
            )?,
            control_center: make_format(
                factory,
                locale,
                12.0,
                DWRITE_FONT_WEIGHT_NORMAL,
                DWRITE_TEXT_ALIGNMENT_CENTER,
                true,
            )?,
            control_small_center: make_format(
                factory,
                locale,
                11.0,
                DWRITE_FONT_WEIGHT_NORMAL,
                DWRITE_TEXT_ALIGNMENT_CENTER,
                true,
            )?,
            version: make_format(
                factory,
                locale,
                11.0,
                DWRITE_FONT_WEIGHT_NORMAL,
                DWRITE_TEXT_ALIGNMENT_LEADING,
                true,
            )?,
        })
    }
}

struct SettingsSurface {
    hwnd: HWND,
    target: ID2D1HwndRenderTarget,
    pixel_size: D2D_SIZE_U,
    dpi: u32,
    palette: Option<SettingsPalette>,
    brushes: Option<SettingsBrushes>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct SettingsPalette {
    dark: bool,
    high_contrast: bool,
    background: COLORREF,
    surface: COLORREF,
    surface_alt: COLORREF,
    text: COLORREF,
    muted: COLORREF,
    disabled_text: COLORREF,
    line: COLORREF,
    accent: COLORREF,
    interactive: COLORREF,
    selected_bg: COLORREF,
    selected_border: COLORREF,
    selected_text: COLORREF,
    toggle_off: COLORREF,
    toggle_knob: COLORREF,
    toggle_knob_hc_on: COLORREF,
    danger: COLORREF,
    online: COLORREF,
}

impl SettingsPalette {
    fn from_theme(theme: Theme) -> Self {
        let (selected_bg, selected_border) = quota_card_colors(theme, true, false);
        let selected_text = panel_title_color(theme, true);
        let interactive = interactive_text_color(theme, true, false);
        let disabled_text = if theme.high_contrast {
            theme.muted
        } else if theme.dark {
            rgb(125, 125, 125)
        } else {
            rgb(150, 150, 150)
        };
        let accent = if theme.high_contrast { theme.text } else { rgb(16, 163, 127) };
        let toggle_off = if theme.high_contrast {
            theme.surface
        } else if theme.dark {
            rgb(74, 74, 74)
        } else {
            rgb(207, 209, 209)
        };
        Self {
            dark: theme.dark,
            high_contrast: theme.high_contrast,
            background: theme.background,
            surface: theme.surface,
            surface_alt: theme.surface_alt,
            text: theme.text,
            muted: theme.muted,
            disabled_text,
            line: theme.line,
            accent,
            interactive,
            selected_bg,
            selected_border,
            selected_text,
            toggle_off,
            toggle_knob: rgb(255, 255, 255),
            toggle_knob_hc_on: rgb(0, 0, 0),
            danger: status_offline_color(theme),
            online: status_online_color(theme),
        }
    }
}

struct SettingsBrushes {
    background: ID2D1SolidColorBrush,
    surface: ID2D1SolidColorBrush,
    surface_alt: ID2D1SolidColorBrush,
    text: ID2D1SolidColorBrush,
    muted: ID2D1SolidColorBrush,
    disabled_text: ID2D1SolidColorBrush,
    line: ID2D1SolidColorBrush,
    accent: ID2D1SolidColorBrush,
    interactive: ID2D1SolidColorBrush,
    selected_bg: ID2D1SolidColorBrush,
    selected_border: ID2D1SolidColorBrush,
    selected_text: ID2D1SolidColorBrush,
    toggle_off: ID2D1SolidColorBrush,
    toggle_knob: ID2D1SolidColorBrush,
    toggle_knob_hc_on: ID2D1SolidColorBrush,
    danger: ID2D1SolidColorBrush,
    danger_hover_bg: ID2D1SolidColorBrush,
    accent_hover_bg: ID2D1SolidColorBrush,
    online: ID2D1SolidColorBrush,
    shadow_far: ID2D1SolidColorBrush,
    shadow_near: ID2D1SolidColorBrush,
}

impl SettingsBrushes {
    fn new(target: &ID2D1HwndRenderTarget, p: SettingsPalette) -> Result<Self> {
        let solid = |c: COLORREF| unsafe { target.CreateSolidColorBrush(&color(c), None) };
        let alpha = |c: COLORREF, a: f32| {
            let mut f = color(c);
            f.a = a;
            unsafe { target.CreateSolidColorBrush(&f, None) }
        };
        let black_alpha = |a: f32| unsafe {
            target.CreateSolidColorBrush(&D2D1_COLOR_F { r: 0.0, g: 0.0, b: 0.0, a }, None)
        };
        Ok(Self {
            background: solid(p.background)?,
            surface: solid(p.surface)?,
            surface_alt: solid(p.surface_alt)?,
            text: solid(p.text)?,
            muted: solid(p.muted)?,
            disabled_text: solid(p.disabled_text)?,
            line: solid(p.line)?,
            accent: solid(p.accent)?,
            interactive: solid(p.interactive)?,
            selected_bg: solid(p.selected_bg)?,
            selected_border: solid(p.selected_border)?,
            selected_text: solid(p.selected_text)?,
            toggle_off: solid(p.toggle_off)?,
            toggle_knob: solid(p.toggle_knob)?,
            toggle_knob_hc_on: solid(p.toggle_knob_hc_on)?,
            danger: solid(p.danger)?,
            danger_hover_bg: alpha(p.danger, if p.dark { 0.18 } else { 0.12 })?,
            accent_hover_bg: alpha(p.accent, if p.dark { 0.20 } else { 0.12 })?,
            online: solid(p.online)?,
            shadow_far: black_alpha(if p.dark { 0.22 } else { 0.055 })?,
            shadow_near: black_alpha(if p.dark { 0.28 } else { 0.075 })?,
        })
    }
}

impl SettingsSurface {
    fn ensure_brushes(&mut self, palette: SettingsPalette) -> Result<()> {
        if self.palette != Some(palette) {
            self.brushes = Some(SettingsBrushes::new(&self.target, palette)?);
            self.palette = Some(palette);
        }
        Ok(())
    }
}

impl SettingsRenderer {
    fn new() -> Result<Self> {
        unsafe {
            let factory =
                D2D1CreateFactory::<ID2D1Factory>(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
            let dwrite = DWriteCreateFactory::<IDWriteFactory>(DWRITE_FACTORY_TYPE_SHARED)?;
            let round_stroke = factory.CreateStrokeStyle(
                &D2D1_STROKE_STYLE_PROPERTIES {
                    startCap: D2D1_CAP_STYLE_ROUND,
                    endCap: D2D1_CAP_STYLE_ROUND,
                    dashCap: D2D1_CAP_STYLE_ROUND,
                    lineJoin: D2D1_LINE_JOIN_ROUND,
                    miterLimit: 1.0,
                    dashStyle: D2D1_DASH_STYLE_SOLID,
                    dashOffset: 0.0,
                },
                None,
            )?;
            Ok(Self { factory, dwrite, round_stroke, formats: None, surface: None })
        }
    }

    fn ensure_formats(&mut self, locale: Locale) -> Result<()> {
        if self.formats.as_ref().is_none_or(|f| f.locale != locale) {
            self.formats = Some(SettingsFormats::new(&self.dwrite, locale)?);
        }
        Ok(())
    }

    fn ensure_surface(&mut self, hwnd: HWND, pixel_size: (i32, i32), dpi: u32) -> Result<()> {
        let pixel_size =
            D2D_SIZE_U { width: pixel_size.0.max(1) as u32, height: pixel_size.1.max(1) as u32 };
        if self.surface.as_ref().is_some_and(|s| s.hwnd != hwnd) {
            self.surface = None;
        }
        if let Some(surface) = &mut self.surface {
            if surface.pixel_size != pixel_size {
                unsafe { surface.target.Resize(&pixel_size)? };
                surface.pixel_size = pixel_size;
            }
            if surface.dpi != dpi {
                unsafe { surface.target.SetDpi(dpi as f32, dpi as f32) };
                surface.dpi = dpi;
            }
            return Ok(());
        }
        let render_properties = D2D1_RENDER_TARGET_PROPERTIES {
            r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_UNKNOWN,
                alphaMode: D2D1_ALPHA_MODE_IGNORE,
            },
            dpiX: dpi as f32,
            dpiY: dpi as f32,
            usage: D2D1_RENDER_TARGET_USAGE_NONE,
            minLevel: D2D1_FEATURE_LEVEL_DEFAULT,
        };
        let hwnd_properties = D2D1_HWND_RENDER_TARGET_PROPERTIES {
            hwnd,
            pixelSize: pixel_size,
            presentOptions: D2D1_PRESENT_OPTIONS_NONE,
        };
        let target =
            unsafe { self.factory.CreateHwndRenderTarget(&render_properties, &hwnd_properties)? };
        self.surface =
            Some(SettingsSurface { hwnd, target, pixel_size, dpi, palette: None, brushes: None });
        Ok(())
    }

    fn paint(&mut self, input: &SettingsPaintInput<'_>) -> Result<()> {
        self.ensure_surface(input.hwnd, input.pixel_size, input.dpi)?;
        self.ensure_formats(input.locale)?;
        let formats = self.formats.as_ref().expect("formats initialized");
        let surface = self.surface.as_mut().expect("surface initialized");
        let palette = SettingsPalette::from_theme(input.theme);
        surface.ensure_brushes(palette)?;
        let target = surface.target.clone();
        let brushes = surface.brushes.as_ref().expect("brushes initialized");

        unsafe {
            target.SetAntialiasMode(D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
            target.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_CLEARTYPE);
            target.BeginDraw();
            target.Clear(Some(&color(input.theme.background)));
        }
        let draw_result =
            draw_settings_frame(&target, &self.dwrite, &self.round_stroke, formats, brushes, input);
        let end_result = unsafe { target.EndDraw(None, None) };
        end_result?;
        draw_result
    }
}

fn draw_settings_frame(
    target: &ID2D1HwndRenderTarget,
    dwrite: &IDWriteFactory,
    round_stroke: &ID2D1StrokeStyle,
    f: &SettingsFormats,
    b: &SettingsBrushes,
    input: &SettingsPaintInput<'_>,
) -> Result<()> {
    let view = input.view;
    let locale = input.locale;
    let layout = settings_layout(view.provider);

    // Window background + 1px border
    unsafe {
        target.FillRectangle(&rect(0.0, 0.0, layout.width, layout.height), &b.background);
        target.DrawRoundedRectangle(
            &rounded_rect(
                0.5,
                0.5,
                layout.width - 0.5,
                layout.height - 0.5,
                SETTINGS_CORNER_RADIUS,
            ),
            &b.line,
            1.0,
            None::<&ID2D1StrokeStyle>,
        );
    }

    draw_header(target, dwrite, round_stroke, f, b, &layout, locale, view);
    draw_engine_card(target, f, b, &layout, input.theme, locale, view);
    draw_general_card(target, f, b, &layout, input.theme, locale, view);
    draw_footer(target, f, b, &layout, locale, view);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn draw_header(
    target: &ID2D1HwndRenderTarget,
    dwrite: &IDWriteFactory,
    round_stroke: &ID2D1StrokeStyle,
    f: &SettingsFormats,
    b: &SettingsBrushes,
    layout: &SettingsLayout,
    locale: Locale,
    view: &SettingsWindowView<'_>,
) {
    // Left 2x16 accent bar (r=1)
    let accent_r = to_rounded(layout.header_accent, 1.0);
    unsafe {
        target.FillRoundedRectangle(&accent_r, &b.accent);
    }

    let title = locale.text("AgentStatus Settings", "AgentStatus 设置");
    draw_text_rect(target, title, layout.header_title, &f.header_title, &b.text);

    let title_width = measure_text(dwrite, title, &f.header_title)
        .map(|m| m.widthIncludingTrailingWhitespace)
        .unwrap_or(132.0);
    let version = format!("v{}", env!("CARGO_PKG_VERSION"));
    let version_left =
        (layout.header_title.left + title_width + 6.0).min(layout.close_button.left - 48.0);
    if version_left < layout.close_button.left - 8.0 {
        let version_rect = LayoutRect::new(
            version_left,
            layout.header_title.top + 1.0,
            layout.close_button.left - 6.0,
            layout.header_title.bottom,
        );
        draw_text_rect(target, &version, version_rect, &f.version, &b.muted);
    }

    // Close button (24x24 r=6)
    let close_hovered = view.hovered == Some(SettingsHit::CloseButton);
    let close_pressed = view.pressed == Some(SettingsHit::CloseButton);
    if close_hovered || close_pressed {
        let bg = to_rounded(layout.close_button, BUTTON_RADIUS);
        unsafe {
            target.FillRoundedRectangle(&bg, &b.line);
        }
    }
    let (cx, cy) = layout.close_button.center();
    let half = 4.5;
    let icon_brush = if close_hovered { &b.text } else { &b.muted };
    unsafe {
        target.DrawLine(
            Vector2 { X: cx - half, Y: cy - half },
            Vector2 { X: cx + half, Y: cy + half },
            icon_brush,
            1.5,
            round_stroke,
        );
        target.DrawLine(
            Vector2 { X: cx + half, Y: cy - half },
            Vector2 { X: cx - half, Y: cy + half },
            icon_brush,
            1.5,
            round_stroke,
        );
    }
}

fn draw_engine_card(
    target: &ID2D1HwndRenderTarget,
    f: &SettingsFormats,
    b: &SettingsBrushes,
    layout: &SettingsLayout,
    theme: Theme,
    locale: Locale,
    view: &SettingsWindowView<'_>,
) {
    draw_card_container(
        target,
        layout.engine_card,
        layout.engine_card_title,
        layout.engine_card_header_divider_y,
        locale.text("Refresh & Engine", "刷新与引擎"),
        theme,
        f,
        b,
    );

    // Row 1: Provider
    draw_text_rect(
        target,
        locale.text("Provider", "当前引擎"),
        layout.provider_row.label,
        &f.row_label,
        &b.text,
    );
    draw_segmented_control(
        target,
        &layout.provider_segment,
        &["Codex", "Gemini"],
        PROVIDER_OPTIONS.iter().position(|&p| p == view.provider).unwrap_or(0),
        |i| SettingsHit::Provider(PROVIDER_OPTIONS[i]),
        view.provider_switch_enabled,
        view,
        theme,
        &f.control_center,
        b,
    );
    draw_row_divider(target, layout.engine_card, layout.provider_row.divider_y, b);

    // Row 2: Gemini Activity Auto-Refresh OR Codex Interval
    if let (Some(row), Some(toggle)) =
        (layout.gemini_auto_refresh_row, layout.gemini_auto_refresh_toggle)
    {
        draw_text_rect(
            target,
            locale.text("Activity Auto-Refresh", "活动自动刷新"),
            row.label,
            &f.row_label,
            &b.text,
        );
        if let Some(desc) = row.description {
            draw_text_rect(
                target,
                locale.text(
                    "Follows active session logs; zero idle refreshes",
                    "仅单会话产出内容时跟进，挂机零刷新",
                ),
                desc,
                &f.row_desc,
                &b.muted,
            );
        }
        draw_toggle(
            target,
            toggle,
            view.gemini_auto_refresh_enabled,
            view.hovered == Some(SettingsHit::GeminiAutoRefresh),
            theme,
            b,
        );
        draw_row_divider(target, layout.engine_card, row.divider_y, b);
    }

    if let (Some(row), Some(segment)) = (layout.codex_interval_row, layout.codex_interval_segment) {
        draw_text_rect(
            target,
            locale.text("Codex Auto-Refresh", "Codex 定时刷新"),
            row.label,
            &f.row_label,
            &b.text,
        );
        if let Some(desc) = row.description {
            draw_text_rect(
                target,
                locale.text("Background polling interval", "后台轮询间隔"),
                desc,
                &f.row_desc,
                &b.muted,
            );
        }
        let labels = match locale {
            Locale::Chinese => ["1分", "5分", "15分"],
            Locale::English => ["1m", "5m", "15m"],
        };
        let selected = CODEX_INTERVAL_OPTIONS
            .iter()
            .position(|&m| m == view.codex_refresh_minutes)
            .unwrap_or(1);
        draw_segmented_control(
            target,
            &segment,
            &labels,
            selected,
            |i| SettingsHit::CodexRefreshInterval(CODEX_INTERVAL_OPTIONS[i]),
            true,
            view,
            theme,
            &f.control_small_center,
            b,
        );
        draw_row_divider(target, layout.engine_card, row.divider_y, b);
    }

    // Row 3: Refresh on Open (5-option capsule)
    draw_text_rect(
        target,
        locale.text("Refresh on Open", "展开面板刷新"),
        layout.expand_refresh_row.label,
        &f.row_label,
        &b.text,
    );
    if let Some(desc) = layout.expand_refresh_row.description {
        draw_text_rect(
            target,
            locale.text("Triggers when reopened after interval", "隐藏→展开且超间隔时触发"),
            desc,
            &f.row_desc,
            &b.muted,
        );
    }
    let expand_labels = match locale {
        Locale::Chinese => ["关", "1分", "5分", "10分", "15分"],
        Locale::English => ["Off", "1m", "5m", "10m", "15m"],
    };
    let expand_selected =
        ExpandRefreshOption::ALL.iter().position(|&opt| opt == view.expand_refresh).unwrap_or(0);
    draw_segmented_control(
        target,
        &layout.expand_refresh_segment,
        &expand_labels,
        expand_selected,
        |i| SettingsHit::ExpandRefresh(ExpandRefreshOption::ALL[i]),
        true,
        view,
        theme,
        &f.control_small_center,
        b,
    );
    draw_row_divider(target, layout.engine_card, layout.expand_refresh_row.divider_y, b);

    // Row 4 (Gemini only): Built-in agy Service
    if let Some(agy) = layout.agy_service {
        draw_text_rect(
            target,
            locale.text("Built-in agy Service", "内置 agy 服务"),
            agy.row.label,
            &f.row_label,
            &b.text,
        );
        if let Some(desc) = agy.row.description {
            let (status_text, status_brush) = agy_status_label_and_brush(view, locale, b);
            draw_text_rect(target, status_text, desc, &f.row_desc, status_brush);
        }

        // Restart button
        let restart_enabled = view.gemini_host_running;
        let restart_hovered =
            restart_enabled && view.hovered == Some(SettingsHit::GeminiHostRestart);
        draw_action_button(
            target,
            agy.restart_button,
            locale.text("Restart", "重启"),
            ButtonTone::Neutral,
            restart_enabled,
            restart_hovered,
            &f.control_small_center,
            b,
        );

        // Start / Stop button
        let is_active = view.gemini_host_running || view.gemini_host_starting;
        let toggle_label =
            if is_active { locale.text("Stop", "停止") } else { locale.text("Start", "启动") };
        let toggle_tone = if is_active { ButtonTone::Danger } else { ButtonTone::Accent };
        let toggle_hovered = view.hovered == Some(SettingsHit::GeminiHostToggle);
        draw_action_button(
            target,
            agy.toggle_button,
            toggle_label,
            toggle_tone,
            true,
            toggle_hovered,
            &f.control_small_center,
            b,
        );
    }
}

fn draw_general_card(
    target: &ID2D1HwndRenderTarget,
    f: &SettingsFormats,
    b: &SettingsBrushes,
    layout: &SettingsLayout,
    theme: Theme,
    locale: Locale,
    view: &SettingsWindowView<'_>,
) {
    draw_card_container(
        target,
        layout.general_card,
        layout.general_card_title,
        layout.general_card_header_divider_y,
        locale.text("Appearance & General", "外观与常规"),
        theme,
        f,
        b,
    );

    // Row 1: Theme
    draw_text_rect(
        target,
        locale.text("Theme", "主题"),
        layout.theme_row.label,
        &f.row_label,
        &b.text,
    );
    let theme_labels = match locale {
        Locale::Chinese => ["跟随系统", "浅色", "深色"],
        Locale::English => ["System", "Light", "Dark"],
    };
    let theme_selected =
        ThemeOption::ALL.iter().position(|&opt| opt == view.theme_option).unwrap_or(0);
    draw_segmented_control(
        target,
        &layout.theme_segment,
        &theme_labels,
        theme_selected,
        |i| SettingsHit::Theme(ThemeOption::ALL[i]),
        true,
        view,
        theme,
        &f.control_small_center,
        b,
    );
    draw_row_divider(target, layout.general_card, layout.theme_row.divider_y, b);

    // Row 2: Language
    draw_text_rect(
        target,
        locale.text("Language", "界面语言"),
        layout.locale_row.label,
        &f.row_label,
        &b.text,
    );
    let locale_labels = match locale {
        Locale::Chinese => ["自动", "简体中文", "English"],
        Locale::English => ["Auto", "简体中文", "English"],
    };
    let locale_selected =
        LocaleOption::ALL.iter().position(|&opt| opt == view.locale_option).unwrap_or(0);
    draw_segmented_control(
        target,
        &layout.locale_segment,
        &locale_labels,
        locale_selected,
        |i| SettingsHit::Locale(LocaleOption::ALL[i]),
        true,
        view,
        theme,
        &f.control_small_center,
        b,
    );
    draw_row_divider(target, layout.general_card, layout.locale_row.divider_y, b);

    // Row 3: Low-Quota Alert
    draw_text_rect(
        target,
        locale.text("Low-Quota Alert", "低额度提醒"),
        layout.alert_row.label,
        &f.row_label,
        &b.text,
    );
    let alert_labels = match locale {
        Locale::Chinese => ["关", "10%", "20%", "30%"],
        Locale::English => ["Off", "10%", "20%", "30%"],
    };
    let alert_selected =
        ALERT_THRESHOLD_OPTIONS.iter().position(|&opt| opt == view.alert_threshold).unwrap_or(0);
    draw_segmented_control(
        target,
        &layout.alert_segment,
        &alert_labels,
        alert_selected,
        |i| SettingsHit::AlertThreshold(ALERT_THRESHOLD_OPTIONS[i]),
        true,
        view,
        theme,
        &f.control_small_center,
        b,
    );
    draw_row_divider(target, layout.general_card, layout.alert_row.divider_y, b);

    // Row 4: Tray Primary Quota (keeps row height fixed; shows hint when single quota only)
    let tray_label_rect = if view.quota_switching_available {
        LayoutRect::new(
            layout.tray_quota_row.label.left,
            layout.tray_quota_row.bounds.top + 8.0,
            layout.tray_quota_row.label.right,
            layout.tray_quota_row.bounds.bottom - 8.0,
        )
    } else {
        layout.tray_quota_row.label
    };
    draw_text_rect(
        target,
        locale.text("Tray Primary Quota", "托盘主显示"),
        tray_label_rect,
        &f.row_label,
        &b.text,
    );
    if !view.quota_switching_available
        && let Some(desc) = layout.tray_quota_row.description
    {
        draw_text_rect(
            target,
            locale.text("Single quota only", "仅单额度可用"),
            desc,
            &f.row_desc,
            &b.muted,
        );
    }
    let quota_labels = match locale {
        Locale::Chinese => ["5小时额度", "本周额度"],
        Locale::English => ["5-hour", "Weekly"],
    };
    let quota_selected =
        QUOTA_OPTIONS.iter().position(|&opt| opt == view.display_quota).unwrap_or(0);
    draw_segmented_control(
        target,
        &layout.tray_quota_segment,
        &quota_labels,
        quota_selected,
        |i| SettingsHit::DisplayQuota(QUOTA_OPTIONS[i]),
        view.quota_switching_available,
        view,
        theme,
        &f.control_small_center,
        b,
    );
    draw_row_divider(target, layout.general_card, layout.tray_quota_row.divider_y, b);

    // Row 5: Start with Windows
    draw_text_rect(
        target,
        locale.text("Start with Windows", "开机自动启动"),
        layout.startup_row.label,
        &f.row_label,
        &b.text,
    );
    draw_toggle(
        target,
        layout.startup_toggle,
        view.startup_enabled,
        view.hovered == Some(SettingsHit::StartupToggle),
        theme,
        b,
    );
}

fn draw_footer(
    target: &ID2D1HwndRenderTarget,
    f: &SettingsFormats,
    b: &SettingsBrushes,
    layout: &SettingsLayout,
    locale: Locale,
    view: &SettingsWindowView<'_>,
) {
    let status = view
        .feedback
        .unwrap_or_else(|| locale.text("Changes save automatically", "修改即时保存生效"));
    draw_text_rect(target, status, layout.footer_status, &f.row_desc, &b.muted);

    let hovered = view.hovered == Some(SettingsHit::CheckUpdates);
    if hovered {
        let bg = to_rounded(layout.check_updates_button, BUTTON_RADIUS);
        unsafe {
            target.FillRoundedRectangle(&bg, &b.line);
        }
    }
    draw_text_rect(
        target,
        locale.text("Check for updates", "检查更新"),
        layout.check_updates_button,
        &f.control_small_center,
        if hovered { &b.interactive } else { &b.muted },
    );
}

#[allow(clippy::too_many_arguments)]
fn draw_card_container(
    target: &ID2D1HwndRenderTarget,
    card_rect: LayoutRect,
    title_rect: LayoutRect,
    divider_y: f32,
    title: &str,
    theme: Theme,
    f: &SettingsFormats,
    b: &SettingsBrushes,
) {
    let card = rounded_rect(
        card_rect.left + 0.5,
        card_rect.top + 0.5,
        card_rect.right - 0.5,
        card_rect.bottom - 0.5,
        CARD_RADIUS,
    );
    if !theme.high_contrast {
        draw_settings_card_shadow(target, &card, b);
    }
    unsafe {
        target.FillRoundedRectangle(&card, &b.surface_alt);
        target.DrawRoundedRectangle(&card, &b.line, 1.0, None::<&ID2D1StrokeStyle>);
        target.DrawLine(
            Vector2 { X: card_rect.left + 1.0, Y: divider_y + 0.5 },
            Vector2 { X: card_rect.right - 1.0, Y: divider_y + 0.5 },
            &b.line,
            1.0,
            None::<&ID2D1StrokeStyle>,
        );
    }
    draw_text_rect(target, title, title_rect, &f.section_title, &b.muted);
}

fn draw_settings_card_shadow(
    target: &ID2D1HwndRenderTarget,
    card: &D2D1_ROUNDED_RECT,
    b: &SettingsBrushes,
) {
    unsafe {
        target.FillRoundedRectangle(
            &rounded_rect(
                card.rect.left - 0.75,
                card.rect.top + 1.5,
                card.rect.right + 2.5,
                card.rect.bottom + 3.5,
                card.radiusX + 1.0,
            ),
            &b.shadow_far,
        );
        target.FillRoundedRectangle(
            &rounded_rect(
                card.rect.left - 0.25,
                card.rect.top + 0.75,
                card.rect.right + 1.5,
                card.rect.bottom + 2.0,
                card.radiusX + 0.5,
            ),
            &b.shadow_near,
        );
    }
}

fn draw_row_divider(
    target: &ID2D1HwndRenderTarget,
    card: LayoutRect,
    divider_y: Option<f32>,
    b: &SettingsBrushes,
) {
    if let Some(y) = divider_y {
        unsafe {
            target.DrawLine(
                Vector2 { X: card.left + 14.0, Y: y + 0.5 },
                Vector2 { X: card.right - 14.0, Y: y + 0.5 },
                &b.line,
                1.0,
                None::<&ID2D1StrokeStyle>,
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_segmented_control<const N: usize>(
    target: &ID2D1HwndRenderTarget,
    control: &SegmentedControl<N>,
    labels: &[&str; N],
    selected_index: usize,
    hit_for_index: impl Fn(usize) -> SettingsHit,
    enabled: bool,
    view: &SettingsWindowView<'_>,
    theme: Theme,
    format: &IDWriteTextFormat,
    b: &SettingsBrushes,
) {
    let track = rounded_rect(
        control.track.left + 0.5,
        control.track.top + 0.5,
        control.track.right - 0.5,
        control.track.bottom - 0.5,
        SEGMENT_RADIUS,
    );
    unsafe {
        target.FillRoundedRectangle(&track, &b.background);
        target.DrawRoundedRectangle(&track, &b.line, 1.0, None::<&ID2D1StrokeStyle>);
    }

    for (index, (&cell, &label)) in control.items.iter().zip(labels.iter()).enumerate() {
        let is_selected = index == selected_index;
        let hit = hit_for_index(index);
        let is_hovered = enabled && view.hovered == Some(hit);

        if is_selected {
            let pill = rounded_rect(
                cell.left + 2.0,
                cell.top + 2.0,
                cell.right - 2.0,
                cell.bottom - 2.0,
                SEGMENT_INNER_RADIUS,
            );
            unsafe {
                if enabled {
                    target.FillRoundedRectangle(&pill, &b.selected_bg);
                    target.DrawRoundedRectangle(
                        &pill,
                        if theme.high_contrast { &b.text } else { &b.selected_border },
                        1.0,
                        None::<&ID2D1StrokeStyle>,
                    );
                } else {
                    target.FillRoundedRectangle(&pill, &b.surface_alt);
                    target.DrawRoundedRectangle(&pill, &b.line, 1.0, None::<&ID2D1StrokeStyle>);
                }
            }
        } else if is_hovered {
            let hover_pill = rounded_rect(
                cell.left + 2.0,
                cell.top + 2.0,
                cell.right - 2.0,
                cell.bottom - 2.0,
                SEGMENT_INNER_RADIUS,
            );
            unsafe {
                target.FillRoundedRectangle(&hover_pill, &b.surface);
            }
        }

        let text_brush = if !enabled {
            &b.disabled_text
        } else if is_selected {
            &b.selected_text
        } else if is_hovered {
            &b.interactive
        } else {
            &b.muted
        };
        draw_text_rect(target, label, cell, format, text_brush);
    }
}

fn draw_toggle(
    target: &ID2D1HwndRenderTarget,
    bounds: LayoutRect,
    checked: bool,
    hovered: bool,
    theme: Theme,
    b: &SettingsBrushes,
) {
    let track = to_rounded(bounds, TOGGLE_RADIUS);
    unsafe {
        target.FillRoundedRectangle(&track, if checked { &b.accent } else { &b.toggle_off });
        if theme.high_contrast || hovered {
            target.DrawRoundedRectangle(
                &rounded_rect(
                    bounds.left + 0.5,
                    bounds.top + 0.5,
                    bounds.right - 0.5,
                    bounds.bottom - 0.5,
                    TOGGLE_RADIUS,
                ),
                if theme.high_contrast { &b.text } else { &b.line },
                1.0,
                None::<&ID2D1StrokeStyle>,
            );
        }
        let pad = (bounds.height() - TOGGLE_KNOB_SIZE) * 0.5;
        let knob_left =
            if checked { bounds.right - pad - TOGGLE_KNOB_SIZE } else { bounds.left + pad };
        let knob = rounded_rect(
            knob_left,
            bounds.top + pad,
            knob_left + TOGGLE_KNOB_SIZE,
            bounds.top + pad + TOGGLE_KNOB_SIZE,
            TOGGLE_KNOB_RADIUS,
        );
        let knob_brush =
            if theme.high_contrast && checked { &b.toggle_knob_hc_on } else { &b.toggle_knob };
        target.FillRoundedRectangle(&knob, knob_brush);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ButtonTone {
    Neutral,
    Accent,
    Danger,
}

#[allow(clippy::too_many_arguments)]
fn draw_action_button(
    target: &ID2D1HwndRenderTarget,
    bounds: LayoutRect,
    label: &str,
    tone: ButtonTone,
    enabled: bool,
    hovered: bool,
    format: &IDWriteTextFormat,
    b: &SettingsBrushes,
) {
    let button = rounded_rect(
        bounds.left + 0.5,
        bounds.top + 0.5,
        bounds.right - 0.5,
        bounds.bottom - 0.5,
        BUTTON_RADIUS,
    );
    let (border_brush, text_brush, hover_fill) = if !enabled {
        (&b.line, &b.disabled_text, None)
    } else {
        match tone {
            ButtonTone::Neutral => (&b.line, &b.interactive, Some(&b.line)),
            ButtonTone::Accent => (&b.accent, &b.accent, Some(&b.accent_hover_bg)),
            ButtonTone::Danger => (&b.danger, &b.danger, Some(&b.danger_hover_bg)),
        }
    };
    unsafe {
        if hovered && let Some(fill) = hover_fill {
            target.FillRoundedRectangle(&button, fill);
        }
        target.DrawRoundedRectangle(&button, border_brush, 1.0, None::<&ID2D1StrokeStyle>);
    }
    draw_text_rect(target, label, bounds, format, text_brush);
}

fn agy_status_label_and_brush<'a>(
    view: &SettingsWindowView<'_>,
    locale: Locale,
    b: &'a SettingsBrushes,
) -> (&'static str, &'a ID2D1SolidColorBrush) {
    if view.gemini_host_starting {
        (locale.text("Starting…", "启动中…"), &b.muted)
    } else if view.gemini_host_running && view.gemini_host_unresponsive {
        (locale.text("Unresponsive · restart recommended", "无响应 · 建议重启"), &b.danger)
    } else if view.gemini_host_running {
        (locale.text("Running · local statusLine mode", "运行中 · 本地 statusLine 模式"), &b.online)
    } else {
        (locale.text("Stopped · last snapshot only", "已停止 · 仅保留上次快照"), &b.muted)
    }
}

fn to_rounded(r: LayoutRect, radius: f32) -> D2D1_ROUNDED_RECT {
    rounded_rect(r.left, r.top, r.right, r.bottom, radius)
}

fn draw_text_rect(
    target: &ID2D1HwndRenderTarget,
    value: &str,
    area: LayoutRect,
    format: &IDWriteTextFormat,
    brush: &ID2D1SolidColorBrush,
) {
    let text: Vec<u16> = value.encode_utf16().collect();
    let d2d_rect =
        D2D_RECT_F { left: area.left, top: area.top, right: area.right, bottom: area.bottom };
    unsafe {
        target.DrawText(
            &text,
            format,
            &d2d_rect,
            brush,
            windows::Win32::Graphics::Direct2D::D2D1_DRAW_TEXT_OPTIONS_CLIP,
            DWRITE_MEASURING_MODE_NATURAL,
        );
    }
}

// ============================================================================
// Lightweight GDI fallback renderer (used only when Direct2D is unavailable)
// ============================================================================

pub(crate) fn paint_gdi(hdc: HDC, input: &SettingsPaintInput<'_>) {
    let view = input.view;
    let locale = input.locale;
    let theme = input.theme;
    let dpi = input.dpi;
    let layout = settings_layout(view.provider);
    let p = SettingsPalette::from_theme(theme);

    unsafe {
        let _ = SetBkMode(hdc, TRANSPARENT);
        let full = gdi_rect(LayoutRect::new(0.0, 0.0, layout.width, layout.height), dpi);
        gdi_fill_rect(hdc, full, p.background);
        gdi_draw_rounded_box(
            hdc,
            full,
            scale(SETTINGS_CORNER_RADIUS as i32 * 2, dpi),
            p.background,
            p.line,
        );

        // Header
        gdi_fill_rect(hdc, gdi_rect(layout.header_accent, dpi), p.accent);
        let header_title = format!(
            "{}  v{}",
            locale.text("AgentStatus Settings", "AgentStatus 设置"),
            env!("CARGO_PKG_VERSION")
        );
        gdi_draw_text(
            hdc,
            locale,
            &header_title,
            gdi_rect(layout.header_title, dpi),
            scale(14, dpi),
            FW_SEMIBOLD_GDI,
            p.text,
            DT_LEFT,
        );
        let close_bg =
            if view.hovered == Some(SettingsHit::CloseButton) { p.line } else { p.background };
        gdi_draw_rounded_box(
            hdc,
            gdi_rect(layout.close_button, dpi),
            scale(BUTTON_RADIUS as i32 * 2, dpi),
            close_bg,
            close_bg,
        );
        gdi_draw_text(
            hdc,
            locale,
            "×",
            gdi_rect(layout.close_button, dpi),
            scale(14, dpi),
            FW_NORMAL_GDI,
            p.text,
            DT_CENTER,
        );

        // Card 1: Refresh & Engine
        gdi_draw_rounded_box(
            hdc,
            gdi_rect(layout.engine_card, dpi),
            scale(CARD_RADIUS as i32 * 2, dpi),
            p.surface_alt,
            p.line,
        );
        gdi_draw_text(
            hdc,
            locale,
            locale.text("Refresh & Engine", "刷新与引擎"),
            gdi_rect(layout.engine_card_title, dpi),
            scale(12, dpi),
            FW_SEMIBOLD_GDI,
            p.muted,
            DT_LEFT,
        );
        gdi_draw_text(
            hdc,
            locale,
            locale.text("Provider", "当前引擎"),
            gdi_rect(layout.provider_row.label, dpi),
            scale(12, dpi),
            FW_NORMAL_GDI,
            p.text,
            DT_LEFT,
        );
        gdi_draw_segmented(
            hdc,
            locale,
            dpi,
            &layout.provider_segment,
            &["Codex", "Gemini"],
            PROVIDER_OPTIONS.iter().position(|&v| v == view.provider).unwrap_or(0),
            view.provider_switch_enabled,
            p,
        );

        if let (Some(row), Some(toggle)) =
            (layout.gemini_auto_refresh_row, layout.gemini_auto_refresh_toggle)
        {
            gdi_draw_text(
                hdc,
                locale,
                locale.text("Activity Auto-Refresh", "活动自动刷新"),
                gdi_rect(row.label, dpi),
                scale(12, dpi),
                FW_NORMAL_GDI,
                p.text,
                DT_LEFT,
            );
            if let Some(desc) = row.description {
                gdi_draw_text(
                    hdc,
                    locale,
                    locale.text(
                        "Follows active session logs; zero idle refreshes",
                        "仅单会话产出内容时跟进，挂机零刷新",
                    ),
                    gdi_rect(desc, dpi),
                    scale(11, dpi),
                    FW_NORMAL_GDI,
                    p.muted,
                    DT_LEFT,
                );
            }
            gdi_draw_toggle(hdc, dpi, toggle, view.gemini_auto_refresh_enabled, p);
        }

        if let (Some(row), Some(seg)) = (layout.codex_interval_row, layout.codex_interval_segment) {
            gdi_draw_text(
                hdc,
                locale,
                locale.text("Codex Auto-Refresh", "Codex 定时刷新"),
                gdi_rect(row.label, dpi),
                scale(12, dpi),
                FW_NORMAL_GDI,
                p.text,
                DT_LEFT,
            );
            let labels = match locale {
                Locale::Chinese => ["1分", "5分", "15分"],
                Locale::English => ["1m", "5m", "15m"],
            };
            let selected = CODEX_INTERVAL_OPTIONS
                .iter()
                .position(|&m| m == view.codex_refresh_minutes)
                .unwrap_or(1);
            gdi_draw_segmented(hdc, locale, dpi, &seg, &labels, selected, true, p);
        }

        gdi_draw_text(
            hdc,
            locale,
            locale.text("Refresh on Open", "展开面板刷新"),
            gdi_rect(layout.expand_refresh_row.label, dpi),
            scale(12, dpi),
            FW_NORMAL_GDI,
            p.text,
            DT_LEFT,
        );
        let expand_labels = match locale {
            Locale::Chinese => ["关", "1分", "5分", "10分", "15分"],
            Locale::English => ["Off", "1m", "5m", "10m", "15m"],
        };
        let expand_selected =
            ExpandRefreshOption::ALL.iter().position(|&o| o == view.expand_refresh).unwrap_or(0);
        gdi_draw_segmented(
            hdc,
            locale,
            dpi,
            &layout.expand_refresh_segment,
            &expand_labels,
            expand_selected,
            true,
            p,
        );

        if let Some(agy) = layout.agy_service {
            gdi_draw_text(
                hdc,
                locale,
                locale.text("Built-in agy Service", "内置 agy 服务"),
                gdi_rect(agy.row.label, dpi),
                scale(12, dpi),
                FW_NORMAL_GDI,
                p.text,
                DT_LEFT,
            );
            gdi_draw_rounded_box(
                hdc,
                gdi_rect(agy.restart_button, dpi),
                scale(BUTTON_RADIUS as i32 * 2, dpi),
                p.surface_alt,
                p.line,
            );
            gdi_draw_text(
                hdc,
                locale,
                locale.text("Restart", "重启"),
                gdi_rect(agy.restart_button, dpi),
                scale(11, dpi),
                FW_NORMAL_GDI,
                if view.gemini_host_running { p.interactive } else { p.disabled_text },
                DT_CENTER,
            );
            let is_active = view.gemini_host_running || view.gemini_host_starting;
            let toggle_color = if is_active { p.danger } else { p.accent };
            gdi_draw_rounded_box(
                hdc,
                gdi_rect(agy.toggle_button, dpi),
                scale(BUTTON_RADIUS as i32 * 2, dpi),
                p.surface_alt,
                toggle_color,
            );
            gdi_draw_text(
                hdc,
                locale,
                if is_active {
                    locale.text("Stop", "停止")
                } else {
                    locale.text("Start", "启动")
                },
                gdi_rect(agy.toggle_button, dpi),
                scale(11, dpi),
                FW_NORMAL_GDI,
                toggle_color,
                DT_CENTER,
            );
        }

        // Card 2: Appearance & General
        gdi_draw_rounded_box(
            hdc,
            gdi_rect(layout.general_card, dpi),
            scale(CARD_RADIUS as i32 * 2, dpi),
            p.surface_alt,
            p.line,
        );
        gdi_draw_text(
            hdc,
            locale,
            locale.text("Appearance & General", "外观与常规"),
            gdi_rect(layout.general_card_title, dpi),
            scale(12, dpi),
            FW_SEMIBOLD_GDI,
            p.muted,
            DT_LEFT,
        );

        gdi_draw_text(
            hdc,
            locale,
            locale.text("Theme", "主题"),
            gdi_rect(layout.theme_row.label, dpi),
            scale(12, dpi),
            FW_NORMAL_GDI,
            p.text,
            DT_LEFT,
        );
        let theme_labels = match locale {
            Locale::Chinese => ["跟随系统", "浅色", "深色"],
            Locale::English => ["System", "Light", "Dark"],
        };
        gdi_draw_segmented(
            hdc,
            locale,
            dpi,
            &layout.theme_segment,
            &theme_labels,
            ThemeOption::ALL.iter().position(|&o| o == view.theme_option).unwrap_or(0),
            true,
            p,
        );

        gdi_draw_text(
            hdc,
            locale,
            locale.text("Language", "界面语言"),
            gdi_rect(layout.locale_row.label, dpi),
            scale(12, dpi),
            FW_NORMAL_GDI,
            p.text,
            DT_LEFT,
        );
        let locale_labels = match locale {
            Locale::Chinese => ["自动", "简体中文", "English"],
            Locale::English => ["Auto", "简体中文", "English"],
        };
        gdi_draw_segmented(
            hdc,
            locale,
            dpi,
            &layout.locale_segment,
            &locale_labels,
            LocaleOption::ALL.iter().position(|&o| o == view.locale_option).unwrap_or(0),
            true,
            p,
        );

        gdi_draw_text(
            hdc,
            locale,
            locale.text("Low-Quota Alert", "低额度提醒"),
            gdi_rect(layout.alert_row.label, dpi),
            scale(12, dpi),
            FW_NORMAL_GDI,
            p.text,
            DT_LEFT,
        );
        let alert_labels = match locale {
            Locale::Chinese => ["关", "10%", "20%", "30%"],
            Locale::English => ["Off", "10%", "20%", "30%"],
        };
        gdi_draw_segmented(
            hdc,
            locale,
            dpi,
            &layout.alert_segment,
            &alert_labels,
            ALERT_THRESHOLD_OPTIONS.iter().position(|&o| o == view.alert_threshold).unwrap_or(0),
            true,
            p,
        );

        gdi_draw_text(
            hdc,
            locale,
            locale.text("Tray Primary Quota", "托盘主显示"),
            gdi_rect(layout.tray_quota_row.label, dpi),
            scale(12, dpi),
            FW_NORMAL_GDI,
            p.text,
            DT_LEFT,
        );
        if !view.quota_switching_available
            && let Some(desc) = layout.tray_quota_row.description
        {
            gdi_draw_text(
                hdc,
                locale,
                locale.text("Single quota only", "仅单额度可用"),
                gdi_rect(desc, dpi),
                scale(11, dpi),
                FW_NORMAL_GDI,
                p.muted,
                DT_LEFT,
            );
        }
        let quota_labels = match locale {
            Locale::Chinese => ["5小时额度", "本周额度"],
            Locale::English => ["5-hour", "Weekly"],
        };
        gdi_draw_segmented(
            hdc,
            locale,
            dpi,
            &layout.tray_quota_segment,
            &quota_labels,
            QUOTA_OPTIONS.iter().position(|&o| o == view.display_quota).unwrap_or(0),
            view.quota_switching_available,
            p,
        );

        gdi_draw_text(
            hdc,
            locale,
            locale.text("Start with Windows", "开机自动启动"),
            gdi_rect(layout.startup_row.label, dpi),
            scale(12, dpi),
            FW_NORMAL_GDI,
            p.text,
            DT_LEFT,
        );
        gdi_draw_toggle(hdc, dpi, layout.startup_toggle, view.startup_enabled, p);

        // Footer
        let status = view
            .feedback
            .unwrap_or_else(|| locale.text("Changes save automatically", "修改即时保存生效"));
        gdi_draw_text(
            hdc,
            locale,
            status,
            gdi_rect(layout.footer_status, dpi),
            scale(11, dpi),
            FW_NORMAL_GDI,
            p.muted,
            DT_LEFT,
        );
        gdi_draw_text(
            hdc,
            locale,
            locale.text("Check for updates", "检查更新"),
            gdi_rect(layout.check_updates_button, dpi),
            scale(11, dpi),
            FW_NORMAL_GDI,
            if view.hovered == Some(SettingsHit::CheckUpdates) { p.interactive } else { p.muted },
            DT_CENTER,
        );
    }
}

fn gdi_rect(r: LayoutRect, dpi: u32) -> RECT {
    RECT {
        left: scale(r.left.round() as i32, dpi),
        top: scale(r.top.round() as i32, dpi),
        right: scale(r.right.round() as i32, dpi),
        bottom: scale(r.bottom.round() as i32, dpi),
    }
}

unsafe fn gdi_fill_rect(hdc: HDC, rect: RECT, fill_color: COLORREF) {
    unsafe {
        let brush = CreateSolidBrush(fill_color);
        let _ = FillRect(hdc, &rect, brush);
        let _ = DeleteObject(HGDIOBJ(brush.0));
    }
}

unsafe fn gdi_draw_rounded_box(
    hdc: HDC,
    rect: RECT,
    diameter: i32,
    fill_color: COLORREF,
    border_color: COLORREF,
) {
    unsafe {
        let d = diameter.max(2);
        let outer = CreateRoundRectRgn(rect.left, rect.top, rect.right + 1, rect.bottom + 1, d, d);
        let border_brush = CreateSolidBrush(border_color);
        let _ = FillRgn(hdc, outer, border_brush);
        let _ = DeleteObject(HGDIOBJ(border_brush.0));
        let _ = DeleteObject(HGDIOBJ(outer.0));

        let inner = CreateRoundRectRgn(
            rect.left + 1,
            rect.top + 1,
            rect.right,
            rect.bottom,
            (d - 2).max(2),
            (d - 2).max(2),
        );
        let fill_brush = CreateSolidBrush(fill_color);
        let _ = FillRgn(hdc, inner, fill_brush);
        let _ = DeleteObject(HGDIOBJ(fill_brush.0));
        let _ = DeleteObject(HGDIOBJ(inner.0));
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn gdi_draw_segmented<const N: usize>(
    hdc: HDC,
    locale: Locale,
    dpi: u32,
    control: &SegmentedControl<N>,
    labels: &[&str; N],
    selected: usize,
    enabled: bool,
    p: SettingsPalette,
) {
    unsafe {
        gdi_draw_rounded_box(
            hdc,
            gdi_rect(control.track, dpi),
            scale(SEGMENT_RADIUS as i32 * 2, dpi),
            p.background,
            p.line,
        );
        for (index, (&cell, &label)) in control.items.iter().zip(labels.iter()).enumerate() {
            let rect = gdi_rect(cell, dpi);
            if index == selected {
                let inset = RECT {
                    left: rect.left + scale(2, dpi).max(1),
                    top: rect.top + scale(2, dpi).max(1),
                    right: rect.right - scale(2, dpi).max(1),
                    bottom: rect.bottom - scale(2, dpi).max(1),
                };
                gdi_draw_rounded_box(
                    hdc,
                    inset,
                    scale(SEGMENT_INNER_RADIUS as i32 * 2, dpi),
                    if enabled { p.selected_bg } else { p.surface_alt },
                    if enabled { p.selected_border } else { p.line },
                );
            }
            let text_color = if !enabled {
                p.disabled_text
            } else if index == selected {
                p.selected_text
            } else {
                p.muted
            };
            gdi_draw_text(
                hdc,
                locale,
                label,
                rect,
                scale(11, dpi),
                FW_NORMAL_GDI,
                text_color,
                DT_CENTER,
            );
        }
    }
}

unsafe fn gdi_draw_toggle(
    hdc: HDC,
    dpi: u32,
    bounds: LayoutRect,
    checked: bool,
    p: SettingsPalette,
) {
    unsafe {
        let track_color = if checked { p.accent } else { p.toggle_off };
        gdi_draw_rounded_box(
            hdc,
            gdi_rect(bounds, dpi),
            scale(TOGGLE_RADIUS as i32 * 2, dpi),
            track_color,
            if p.high_contrast { p.text } else { track_color },
        );
        let pad = (bounds.height() - TOGGLE_KNOB_SIZE) * 0.5;
        let knob_left =
            if checked { bounds.right - pad - TOGGLE_KNOB_SIZE } else { bounds.left + pad };
        let knob = LayoutRect::new(
            knob_left,
            bounds.top + pad,
            knob_left + TOGGLE_KNOB_SIZE,
            bounds.top + pad + TOGGLE_KNOB_SIZE,
        );
        let knob_color =
            if p.high_contrast && checked { p.toggle_knob_hc_on } else { p.toggle_knob };
        gdi_draw_rounded_box(
            hdc,
            gdi_rect(knob, dpi),
            scale(TOGGLE_KNOB_RADIUS as i32 * 2, dpi),
            knob_color,
            knob_color,
        );
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn gdi_draw_text(
    hdc: HDC,
    locale: Locale,
    value: &str,
    mut rect: RECT,
    height: i32,
    weight: i32,
    text_color: COLORREF,
    alignment: windows::Win32::Graphics::Gdi::DRAW_TEXT_FORMAT,
) {
    unsafe {
        let font = gdi_create_font(locale, height, weight);
        let old = SelectObject(hdc, HGDIOBJ(font.0));
        let _ = SetTextColor(hdc, text_color);
        let mut text: Vec<u16> = value.encode_utf16().collect();
        let _ = DrawTextW(
            hdc,
            &mut text,
            &mut rect,
            alignment | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS,
        );
        let _ = SelectObject(hdc, old);
        let _ = DeleteObject(HGDIOBJ(font.0));
    }
}

unsafe fn gdi_create_font(locale: Locale, height: i32, weight: i32) -> HFONT {
    let face = wide0(ui_font_face(locale));
    unsafe {
        CreateFontW(
            -height.max(8),
            0,
            0,
            0,
            weight,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            FONT_QUALITY(CLEARTYPE_QUALITY.0),
            u32::from(DEFAULT_PITCH.0 | FF_SWISS.0),
            PCWSTR(face.as_ptr()),
        )
    }
}
