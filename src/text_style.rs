//! Read focused insertion formatting and accessible caret on a dedicated MTA.
//! No foreign HFONT is dereferenced and no document text is read.

use crate::remote_wire::{CaretRect, TextStyle, validate_text_style};
use anyhow::{Context, Result, ensure};
use std::{
    mem::size_of,
    sync::{
        Arc,
        mpsc::{self, Receiver, SyncSender},
    },
    thread,
};
use windows::{
    Win32::{
        Foundation::{HWND, POINT, RECT},
        Graphics::Gdi::{ClientToScreen, GetDC, GetDeviceCaps, LOGPIXELSY, ReleaseDC},
        System::{
            Com::{
                CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
                CoUninitialize,
            },
            Variant::{VARIANT, VT_BOOL, VT_BSTR, VT_I4, VT_R8},
        },
        UI::{
            Accessibility::*,
            Controls::{STATE_SYSTEM_INVISIBLE, STATE_SYSTEM_OFFSCREEN},
            HiDpi::{
                DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForWindow,
                GetWindowDpiAwarenessContext, LogicalToPhysicalPointForPerMonitorDPI,
                SetThreadDpiAwarenessContext,
            },
            WindowsAndMessaging::*,
        },
    },
    core::{BOOL, Interface},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Focus {
    target: usize,
    pid: u32,
    hwnd: usize,
    caret_owner: usize,
    caret_rect: [i32; 4],
    client_bounds: [i32; 4],
    dpi: u32,
}

struct Query {
    focus: Focus,
    generation: u64,
}

struct Sample {
    focus: Focus,
    generation: u64,
    style: Option<TextStyle>,
    caret: Option<CaretRect>,
    detail: String,
}

pub struct TextStyleReader {
    target: usize,
    pid: u32,
    requests: SyncSender<Query>,
    results: Receiver<Sample>,
    current: Option<Focus>,
    generation: u64,
    in_flight: Option<(Focus, u64)>,
    dirty: bool,
    cached: Option<TextStyle>,
    cached_caret: Option<CaretRect>,
    detail: String,
}

impl TextStyleReader {
    #[allow(dead_code)] // Convenience for read-only probes without a UI event loop.
    pub fn new(target: HWND, pid: u32) -> Result<Self> {
        Self::new_with_notification(target, pid, None)
    }

    pub fn new_with_notification(
        target: HWND,
        pid: u32,
        notify: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Result<Self> {
        let (requests, request_rx) = mpsc::sync_channel::<Query>(1);
        let (result_tx, results) = mpsc::sync_channel::<Sample>(1);
        thread::Builder::new()
            .name("uia-text-style".into())
            .spawn(move || {
                let apartment = Apartment::new();
                let automation = match &apartment {
                    Ok(_) => create_automation(),
                    Err(error) => Err(anyhow::anyhow!("UIA apartment unavailable: {error:#}")),
                };
                while let Ok(query) = request_rx.recv() {
                    let focus = query.focus;
                    // MSAA exposes custom carets (including Chromium) even when
                    // GetGUIThreadInfo has no HWND caret. Keep it independent of
                    // optional font attributes and off the capture/input thread.
                    let caret = apartment.as_ref().ok().and_then(|_| read_caret(focus).ok());
                    let result = match &automation {
                        Ok(automation) => read_style(automation, focus),
                        Err(error) => Err(anyhow::anyhow!("UIA client unavailable: {error:#}")),
                    };
                    let sample = match result {
                        Ok(style) => Sample {
                            focus,
                            generation: query.generation,
                            style: Some(style),
                            caret,
                            detail: "UIA focused insertion range".into(),
                        },
                        Err(error) => Sample {
                            focus,
                            generation: query.generation,
                            style: None,
                            caret,
                            detail: format!("{error:#}"),
                        },
                    };
                    if result_tx.try_send(sample).is_ok()
                        && let Some(notify) = &notify
                    {
                        notify();
                    }
                }
                drop(automation);
                drop(apartment);
            })
            .context("start UI Automation text style reader")?;
        Ok(Self {
            target: target.0 as usize,
            pid,
            requests,
            results,
            current: None,
            generation: 0,
            in_flight: None,
            dirty: true,
            cached: None,
            cached_caret: None,
            detail: "not sampled".into(),
        })
    }

    /// Read completion without starting a periodic refresh. Existing callers
    /// still invalidate immediately when native focus/caret identity changes.
    #[allow(dead_code)]
    pub fn sample(&mut self, enabled: bool) -> Option<TextStyle> {
        self.sample_event(enabled, false)
    }

    /// Input/context/formatting events mark formatting dirty. Completion events
    /// only drain results; they must never recursively start another query. One
    /// in-flight request plus one latest dirty state bounds work without timers.
    pub fn sample_event(&mut self, enabled: bool, refresh: bool) -> Option<TextStyle> {
        let focus = enabled
            .then(|| native_focus(self.target, self.pid))
            .flatten();
        if focus != self.current || (refresh && focus.is_some()) {
            self.current = focus;
            self.generation = self.generation.wrapping_add(1);
            self.cached = None;
            self.cached_caret = None;
            self.dirty = focus.is_some();
            self.detail = "formatting changed or focused range unavailable; query pending".into();
        }
        while let Ok(sample) = self.results.try_recv() {
            if self.in_flight == Some((sample.focus, sample.generation)) {
                self.in_flight = None;
            }
            if Some(sample.focus) == focus && sample.generation == self.generation {
                self.cached = sample.style;
                self.cached_caret = sample.caret;
                self.detail = sample.detail;
            }
        }
        if let Some(focus) = focus
            && self.dirty
            && self.in_flight.is_none()
            && self
                .requests
                .try_send(Query {
                    focus,
                    generation: self.generation,
                })
                .is_ok()
        {
            self.in_flight = Some((focus, self.generation));
            self.dirty = false;
        }
        self.cached.clone()
    }

    pub fn status(&self) -> &str {
        &self.detail
    }

    pub fn caret(&self) -> Option<CaretRect> {
        self.cached_caret
    }
}

struct Apartment;
impl Apartment {
    fn new() -> Result<Self> {
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
            .ok()
            .context("initialize UIA MTA")?;
        unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        Ok(Self)
    }
}
impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

fn create_automation() -> Result<IUIAutomation2> {
    unsafe {
        let automation: IUIAutomation2 =
            CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER)?;
        automation.SetConnectionTimeout(100)?;
        automation.SetTransactionTimeout(100)?;
        Ok(automation)
    }
}

fn native_focus(target: usize, expected_pid: u32) -> Option<Focus> {
    unsafe {
        let target_hwnd = HWND(target as *mut _);
        if GetForegroundWindow() != target_hwnd {
            return None;
        }
        let mut pid = 0;
        let tid = GetWindowThreadProcessId(target_hwnd, Some(&mut pid));
        if pid != expected_pid || tid == 0 {
            return None;
        }
        let mut info = GUITHREADINFO {
            cbSize: size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        GetGUIThreadInfo(tid, &mut info).ok()?;
        if info.hwndFocus.0.is_null()
            || !(info.hwndFocus == target_hwnd || IsChild(target_hwnd, info.hwndFocus).as_bool())
        {
            return None;
        }
        GetWindowThreadProcessId(info.hwndFocus, Some(&mut pid));
        if pid != expected_pid {
            return None;
        }
        let mut client = RECT::default();
        GetClientRect(target_hwnd, &mut client).ok()?;
        let mut origin = POINT::default();
        if !ClientToScreen(target_hwnd, &mut origin).as_bool() {
            return None;
        }
        Some(Focus {
            target,
            pid,
            hwnd: info.hwndFocus.0 as usize,
            caret_owner: info.hwndCaret.0 as usize,
            caret_rect: [
                info.rcCaret.left,
                info.rcCaret.top,
                info.rcCaret.right,
                info.rcCaret.bottom,
            ],
            client_bounds: [
                origin.x,
                origin.y,
                origin.x.checked_add(client.right)?,
                origin.y.checked_add(client.bottom)?,
            ],
            dpi: GetDpiForWindow(target_hwnd),
        })
    }
}

fn accessible_rect_in_client(rect: [i32; 4], client: [i32; 4]) -> Option<CaretRect> {
    let [left, top, width, height] = rect;
    let x = left.checked_sub(client[0])?;
    let y = top.checked_sub(client[1])?;
    if width < 0
        || height <= 0
        || x < 0
        || y < 0
        || left.checked_add(width.max(1))? > client[2]
        || top.checked_add(height)? > client[3]
    {
        return None;
    }
    Some(CaretRect {
        x,
        y,
        width: width.max(1) as u32,
        height: height as u32,
    })
}

fn read_caret(focus: Focus) -> Result<CaretRect> {
    ensure!(
        native_focus(focus.target, focus.pid) == Some(focus),
        "focus changed before accessible caret query"
    );
    for owner in [focus.hwnd, focus.target] {
        let result = (|| -> Result<CaretRect> {
            unsafe {
                let mut raw = std::ptr::null_mut();
                AccessibleObjectFromWindow(
                    HWND(owner as *mut _),
                    OBJID_CARET.0 as u32,
                    &IAccessible::IID,
                    &mut raw,
                )?;
                ensure!(!raw.is_null(), "accessible caret object is null");
                let object = IAccessible::from_raw(raw);
                let child = VARIANT::from(0i32);
                let state = object.get_accState(&child)?;
                ensure!(
                    state.vt() == VT_I4
                        && (state.Anonymous.Anonymous.Anonymous.lVal as u32
                            & (STATE_SYSTEM_INVISIBLE.0 | STATE_SYSTEM_OFFSCREEN.0))
                            == 0,
                    "accessible caret is hidden"
                );
                let mut rect = [0i32; 4];
                object.accLocation(
                    &mut rect[0],
                    &mut rect[1],
                    &mut rect[2],
                    &mut rect[3],
                    &child,
                )?;
                // accLocation is already in physical screen pixels. Subtract
                // the physical client origin once; never multiply by DPI again.
                let caret = accessible_rect_in_client(rect, focus.client_bounds)
                    .context("accessible caret is outside selected APP")?;
                ensure!(
                    native_focus(focus.target, focus.pid) == Some(focus),
                    "focus or geometry changed during accessible caret query"
                );
                Ok(caret)
            }
        })();
        if result.is_ok() {
            return result;
        }
        if focus.hwnd == focus.target {
            break;
        }
    }
    anyhow::bail!("selected APP exposes no visible accessible caret")
}

fn read_style(automation: &IUIAutomation2, focus: Focus) -> Result<TextStyle> {
    ensure!(
        native_focus(focus.target, focus.pid) == Some(focus),
        "native focus changed before UIA query"
    );
    unsafe {
        let element = automation
            .GetFocusedElement()
            .context("read focused UIA element")?;
        ensure!(
            element.CurrentProcessId()? == focus.pid as i32
                && element.CurrentHasKeyboardFocus()?.as_bool(),
            "UIA focus is outside selected process"
        );
        ensure!(
            !element.CurrentIsPassword()?.as_bool(),
            "password control formatting is not sampled"
        );
        let mut ancestor = element.clone();
        let walker = automation.RawViewWalker()?;
        let mut owned_native = false;
        for _ in 0..8 {
            let hwnd = ancestor.CurrentNativeWindowHandle()?;
            if !hwnd.0.is_null() {
                let mut pid = 0;
                GetWindowThreadProcessId(hwnd, Some(&mut pid));
                let target = HWND(focus.target as *mut _);
                // Chromium's UIA tree is hosted by a child HWND while its GUI
                // thread can focus the top-level HWND. Both must belong to the
                // selected APP, but they need not be the identical HWND.
                owned_native =
                    pid == focus.pid && (hwnd == target || IsChild(target, hwnd).as_bool());
                break;
            }
            ancestor = walker.GetParentElement(&ancestor)?;
        }
        ensure!(
            owned_native,
            "focused UIA element has no matching native focus ancestor"
        );
        let range = insertion_range(&element)?;
        let name = range
            .GetAttributeValue(UIA_FontNameAttributeId)
            .context("read UIA font family")?;
        let size = range
            .GetAttributeValue(UIA_FontSizeAttributeId)
            .context("read UIA font point size")?;
        let weight = range
            .GetAttributeValue(UIA_FontWeightAttributeId)
            .context("read UIA font weight")?;
        let italic = range
            .GetAttributeValue(UIA_IsItalicAttributeId)
            .context("read UIA italic attribute")?;
        ensure!(
            name.vt() == VT_BSTR
                && size.vt() == VT_R8
                && weight.vt() == VT_I4
                && italic.vt() == VT_BOOL,
            "font attributes are unsupported or mixed"
        );
        let font_family = name.Anonymous.Anonymous.Anonymous.bstrVal.to_string();
        let points = size.Anonymous.Anonymous.Anonymous.dblVal;
        let weight = weight.Anonymous.Anonymous.Anonymous.lVal;
        ensure!(
            (1..=1000).contains(&weight),
            "UIA font weight is unspecified or invalid"
        );
        let italic = italic.Anonymous.Anonymous.Anonymous.boolVal.as_bool();
        let foreground_rgb = range
            .GetAttributeValue(UIA_ForegroundColorAttributeId)
            .ok()
            .and_then(|value| variant_color(&value));
        let background_rgb = range
            .GetAttributeValue(UIA_BackgroundColorAttributeId)
            .ok()
            .and_then(|value| variant_color(&value));
        let (mut dpi, scale) = physical_font_scale(HWND(focus.hwnd as *mut _))?;
        // The standard Win32 EDIT proxy derives points from the screen DC's
        // LOGPIXELSY, rounded to integral points. Its value already reflects a
        // PMv2 control's enlarged HFONT. Undo that conversion with the same DC
        // DPI; applying the monitor DPI again doubles the IME size at 200%.
        // Other UIA providers retain their documented point-size conversion.
        // Reference: dotnet/wpf WindowsEditBoxRange.GetFontSize.
        if element.CurrentFrameworkId()? == "Win32"
            && element
                .CurrentClassName()?
                .to_string()
                .eq_ignore_ascii_case("Edit")
        {
            let dc = GetDC(None);
            ensure!(!dc.0.is_null(), "EDIT font screen DC unavailable");
            let screen_dpi = GetDeviceCaps(Some(dc), LOGPIXELSY);
            ReleaseDC(None, dc);
            ensure!(screen_dpi > 0, "EDIT font screen DPI unavailable");
            dpi = screen_dpi as u32;
        }
        let em_height_px = points_to_physical_em(points, dpi, scale)
            .context("UIA font point size cannot map to physical pixels")?;
        ensure!(
            native_focus(focus.target, focus.pid) == Some(focus),
            "native focus changed while UIA formatting was read"
        );
        let style = TextStyle {
            font_family,
            em_height_px,
            weight: weight as u16,
            italic,
            foreground_rgb,
            background_rgb,
        };
        validate_text_style(&style)?;
        Ok(style)
    }
}

unsafe fn insertion_range(element: &IUIAutomationElement) -> Result<IUIAutomationTextRange> {
    unsafe {
        if let Ok(pattern) =
            element.GetCurrentPatternAs::<IUIAutomationTextPattern2>(UIA_TextPattern2Id)
        {
            let mut active = BOOL(0);
            if let Ok(range) = pattern.GetCaretRange(&mut active)
                && active.as_bool()
            {
                return Ok(range);
            }
        }
        let pattern = element
            .GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId)
            .context("focused control does not expose a UIA text range")?;
        let selection = pattern.GetSelection()?;
        ensure!(
            selection.Length()? == 1,
            "selection does not identify one insertion range"
        );
        let range = selection.GetElement(0)?;
        ensure!(
            range.CompareEndpoints(
                TextPatternRangeEndpoint_Start,
                &range,
                TextPatternRangeEndpoint_End
            )? == 0,
            "nonempty selection has no unambiguous insertion formatting"
        );
        Ok(range)
    }
}

fn variant_color(value: &VARIANT) -> Option<u32> {
    if value.vt() != VT_I4 {
        return None;
    }
    colorref_to_rgb(unsafe { value.Anonymous.Anonymous.Anonymous.lVal } as u32)
}

fn colorref_to_rgb(color: u32) -> Option<u32> {
    (color <= 0x00ff_ffff)
        .then_some(((color & 0xff) << 16) | (color & 0xff00) | ((color >> 16) & 0xff))
}

fn points_to_physical_em(points: f64, dpi: u32, scale: f64) -> Option<f32> {
    if !points.is_finite()
        || points <= 0.0
        || !(48..=768).contains(&dpi)
        || !scale.is_finite()
        || !(0.25..=8.0).contains(&scale)
    {
        return None;
    }
    let pixels = points * f64::from(dpi) / 72.0 * scale;
    (pixels.is_finite() && (1.0..=512.0).contains(&pixels)).then_some(pixels as f32)
}

fn physical_font_scale(hwnd: HWND) -> Result<(u32, f64)> {
    unsafe {
        let context = GetWindowDpiAwarenessContext(hwnd);
        ensure!(!context.0.is_null(), "font window DPI context unavailable");
        let previous = SetThreadDpiAwarenessContext(context);
        ensure!(
            !previous.0.is_null(),
            "cannot enter font window DPI context"
        );
        let result = (|| -> Result<(u32, f64)> {
            let dpi = GetDpiForWindow(hwnd);
            let mut rect = RECT::default();
            GetClientRect(hwnd, &mut rect)?;
            let logical_height = rect.bottom - rect.top;
            ensure!(
                logical_height > 0,
                "font window has no measurable client height"
            );
            let mut first = POINT {
                x: rect.left,
                y: rect.top,
            };
            let mut last = POINT {
                x: rect.left,
                y: rect.bottom,
            };
            ensure!(
                ClientToScreen(hwnd, &mut first).as_bool()
                    && ClientToScreen(hwnd, &mut last).as_bool(),
                "map logical font window bounds"
            );
            ensure!(
                LogicalToPhysicalPointForPerMonitorDPI(Some(hwnd), &mut first).as_bool()
                    && LogicalToPhysicalPointForPerMonitorDPI(Some(hwnd), &mut last).as_bool(),
                "map physical font window bounds"
            );
            let scale = f64::from(last.y - first.y) / f64::from(logical_height);
            Ok((dpi, scale))
        })();
        SetThreadDpiAwarenessContext(previous);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn accessible_caret_uses_physical_pixels_once_with_negative_screen_origins() {
        assert_eq!(
            accessible_rect_in_client([640, 244, 1, 58], [70, 28, 1670, 1028]),
            Some(CaretRect {
                x: 570,
                y: 216,
                width: 1,
                height: 58
            })
        );
        assert_eq!(
            accessible_rect_in_client([-630, -56, 0, 29], [-700, -164, 100, 336]),
            Some(CaretRect {
                x: 70,
                y: 108,
                width: 1,
                height: 29
            })
        );
        for rect in [
            [69, 244, 1, 58],
            [640, 27, 1, 58],
            [1670, 244, 1, 58],
            [640, 1020, 1, 58],
            [640, 244, 1, 0],
            [640, 244, -1, 58],
            [i32::MAX, 244, 1, 58],
        ] {
            assert!(accessible_rect_in_client(rect, [70, 28, 1670, 1028]).is_none());
        }
    }
    #[test]
    fn point_units_map_to_physical_em_without_using_caret_line_height() {
        assert_eq!(points_to_physical_em(14.25, 96, 1.0), Some(19.0));
        assert_eq!(points_to_physical_em(12.0, 144, 1.0), Some(24.0));
        assert_eq!(points_to_physical_em(12.0, 96, 1.5), Some(24.0));
        assert_eq!(points_to_physical_em(12.0, 120, 1.2), Some(24.0));
        for bad in [0.0, -1.0, f64::NAN, f64::INFINITY, 10000.0] {
            assert!(points_to_physical_em(bad, 96, 1.0).is_none());
        }
    }
    #[test]
    fn colorref_channels_are_converted_and_non_rgb_values_are_rejected() {
        assert_eq!(colorref_to_rgb(0x00332211), Some(0x00112233));
        assert_eq!(colorref_to_rgb(0), Some(0));
        assert_eq!(colorref_to_rgb(0x00ffffff), Some(0x00ffffff));
        assert_eq!(colorref_to_rgb(0xffffffff), None);
    }
}
