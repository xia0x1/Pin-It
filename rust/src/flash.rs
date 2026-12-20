//! flash — coloured outlines drawn around other apps' windows.
//!
//! Supports both brief pin/unpin/hover feedback outlines and optional
//! persistent outlines that follow pinned windows as they move, resize,
//! minimize, or switch virtual desktops. Every outline is a click-through,
//! never-focused layered window.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::mem::size_of;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, ReleaseDC, SelectObject, AC_SRC_ALPHA,
    AC_SRC_OVER, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION, DIB_RGB_COLORS, HBITMAP, HDC, HGDIOBJ,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::w;

use crate::win::{self, Hwnd};

#[derive(Clone, Copy, PartialEq)]
pub enum Kind {
    Pinned,
    Unpinned,
    Hover,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Style {
    pub color: [u8; 3],
    pub width: i32, // logical px at 96 DPI (1..=12)
}

impl Default for Style {
    fn default() -> Self {
        Self { color: [0xc4, 0x94, 0x64], width: 4 }
    }
}

const HOLD: Duration = Duration::from_millis(300);
const FADE: Duration = Duration::from_millis(250);
const UNPIN_COLOR: [u8; 3] = [0x8a, 0x85, 0x7c];

#[derive(Clone, Copy, PartialEq)]
struct PaintKey {
    w: i32,
    h: i32,
    border_tenths: i32,
    radius_tenths: i32,
    color: [u8; 3],
}

struct Overlay {
    hwnd: HWND,
    dc: HDC,
    bitmap: HBITMAP,
    old: HGDIOBJ,
    pos: POINT,
    size: SIZE,
    paint: PaintKey,
    visible: bool,
    started: Instant,
    persistent: bool,
}

impl Drop for Overlay {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.hwnd);
            SelectObject(self.dc, self.old);
            let _ = DeleteObject(self.bitmap.into());
            let _ = DeleteDC(self.dc);
        }
    }
}

thread_local! {
    static TRANSIENT: RefCell<Option<Overlay>> = const { RefCell::new(None) };
    static TIMER: RefCell<Option<slint::Timer>> = const { RefCell::new(None) };
    static PERSISTENT: RefCell<HashMap<Hwnd, Overlay>> = RefCell::new(HashMap::new());
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        if msg == WM_NCHITTEST {
            return LRESULT(HTTRANSPARENT as isize);
        }
        DefWindowProcW(hwnd, msg, wp, lp)
    }
}

fn register_class() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| unsafe {
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: GetModuleHandleW(None).unwrap_or_default().into(),
            lpszClassName: w!("PinItOutline"),
            ..Default::default()
        };
        RegisterClassW(&wc);
    });
}

struct Geometry {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    border: f32,
    radius: f32,
}

fn compute_geometry(target: Hwnd, logical_width: f32) -> Option<Geometry> {
    if !win::is_valid_window(target)
        || !win::is_visible(target)
        || win::is_minimized(target)
        || win::is_cloaked(target)
    {
        return None;
    }
    let rect = win::frame_rect(target)?;
    let scale = unsafe { GetDpiForWindow(HWND(target as *mut _)) }.max(96) as f32 / 96.0;
    let maximized = win::is_maximized(target);
    let border = (logical_width.max(1.0) * scale).round().max(1.0);
    // Keep maximized outlines flush inside the monitor so they don't bleed off-screen.
    let radius = if !maximized && is_windows_11() { 8.0 * scale } else { 0.0 };
    let pad = if maximized { 0 } else { (border / 2.0) as i32 };
    let (x, y) = (rect.left - pad, rect.top - pad);
    let (w, h) = (rect.right - rect.left + 2 * pad, rect.bottom - rect.top + 2 * pad);
    if w <= 0 || h <= 0 || w > 16384 || h > 16384 {
        return None;
    }
    Some(Geometry { x, y, w, h, border, radius })
}

fn paint_key(g: &Geometry, color: [u8; 3]) -> PaintKey {
    PaintKey {
        w: g.w,
        h: g.h,
        border_tenths: (g.border * 10.0).round() as i32,
        radius_tenths: (g.radius * 10.0).round() as i32,
        color,
    }
}

unsafe fn create_dib(dc: HDC, w: i32, h: i32, border: f32, radius: f32, color: [u8; 3]) -> Option<HBITMAP> {
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
    let bitmap = unsafe { CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0) }.ok()?;
    let pixels = unsafe { std::slice::from_raw_parts_mut(bits as *mut u8, (w * h * 4) as usize) };
    paint_outline(pixels, w, h, border, radius, color);
    Some(bitmap)
}

fn create_overlay(g: &Geometry, color: [u8; 3], persistent: bool) -> Option<Overlay> {
    register_class();
    unsafe {
        let hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE,
            w!("PinItOutline"),
            w!(""),
            WS_POPUP,
            g.x,
            g.y,
            g.w,
            g.h,
            None,
            None,
            Some(GetModuleHandleW(None).unwrap_or_default().into()),
            None,
        )
        .ok()?;
        let screen = GetDC(None);
        let dc = CreateCompatibleDC(Some(screen));
        ReleaseDC(None, screen);
        if dc.is_invalid() {
            let _ = DestroyWindow(hwnd);
            return None;
        }
        let Some(bitmap) = create_dib(dc, g.w, g.h, g.border, g.radius, color) else {
            let _ = DeleteDC(dc);
            let _ = DestroyWindow(hwnd);
            return None;
        };
        let old = SelectObject(dc, bitmap.into());
        let overlay = Overlay {
            hwnd,
            dc,
            bitmap,
            old,
            pos: POINT { x: g.x, y: g.y },
            size: SIZE { cx: g.w, cy: g.h },
            paint: paint_key(g, color),
            visible: true,
            started: Instant::now(),
            persistent,
        };
        overlay.update(255);
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        Some(overlay)
    }
}

/// Show a transient outline around `target`. `Hover` stays until `hide()`;
/// the others fade out by themselves.
pub fn show(target: Hwnd, kind: Kind, style: Style) {
    hide();
    let has_persistent = kind == Kind::Hover && is_persistent(target);
    let logical_width = if has_persistent {
        (style.width.clamp(1, 12) + 2) as f32
    } else {
        style.width.clamp(1, 12) as f32
    };
    let Some(g) = compute_geometry(target, logical_width) else { return };
    let color = match kind {
        Kind::Pinned | Kind::Hover => style.color,
        Kind::Unpinned => UNPIN_COLOR,
    };
    let Some(overlay) = create_overlay(&g, color, kind == Kind::Hover) else { return };
    TRANSIENT.with(|c| *c.borrow_mut() = Some(overlay));

    if kind != Kind::Hover {
        let timer = slint::Timer::default();
        timer.start(slint::TimerMode::Repeated, Duration::from_millis(16), tick);
        TIMER.with(|t| *t.borrow_mut() = Some(timer));
    }
}

/// Hide only the transient flash/hover outline; persistent borders stay put.
pub fn hide() {
    TIMER.with(|t| t.borrow_mut().take());
    TRANSIENT.with(|c| c.borrow_mut().take());
}

/// Destroy both transient and persistent outlines (quit, shutdown, unpin all).
pub fn clear_all() {
    hide();
    PERSISTENT.with(|p| p.borrow_mut().clear());
}

pub fn is_persistent(hwnd: Hwnd) -> bool {
    PERSISTENT.with(|p| p.try_borrow().is_ok_and(|map| map.contains_key(&hwnd)))
}

/// Synchronize persistent outlines with the active set of pinned windows.
/// Safe to call frequently: unchanged frames do not repaint, and move-only
/// updates skip DIB reallocation entirely.
pub fn sync_persistent(targets: &[Hwnd], enabled: bool, style: Style) {
    if !enabled || targets.is_empty() {
        PERSISTENT.with(|p| {
            let mut map = p.borrow_mut();
            if !map.is_empty() {
                map.clear();
            }
        });
        return;
    }

    let wanted: HashSet<Hwnd> = targets.iter().copied().collect();
    let logical_width = style.width.clamp(1, 12) as f32;

    PERSISTENT.with(|p| {
        let Ok(mut map) = p.try_borrow_mut() else { return };
        map.retain(|hwnd, _| wanted.contains(hwnd));

        for &target in targets {
            let Some(g) = compute_geometry(target, logical_width) else {
                if let Some(o) = map.get_mut(&target)
                    && o.visible
                {
                    unsafe {
                        let _ = ShowWindow(o.hwnd, SW_HIDE);
                    }
                    o.visible = false;
                }
                continue;
            };

            if let Some(o) = map.get_mut(&target) {
                o.sync(&g, style.color);
                o.place_above(target);
            } else if let Some(o) = create_overlay(&g, style.color, true) {
                o.place_above(target);
                map.insert(target, o);
            }
        }
    });
}

fn tick() {
    let done = TRANSIENT.with(|c| {
        let c = c.borrow();
        let Some(o) = c.as_ref() else { return true };
        if o.persistent {
            return false;
        }
        let t = o.started.elapsed();
        if t < HOLD {
            return false;
        }
        if !win::animations_enabled() {
            return t >= HOLD + FADE;
        }
        let f = (t - HOLD).as_secs_f32() / FADE.as_secs_f32();
        if f >= 1.0 {
            return true;
        }
        let eased = 1.0 - (1.0 - f) * (1.0 - f);
        o.update(((1.0 - eased) * 255.0) as u8);
        false
    });
    if done {
        hide();
    }
}

impl Overlay {
    fn sync(&mut self, g: &Geometry, color: [u8; 3]) {
        let key = paint_key(g, color);
        if key != self.paint {
            unsafe {
                let Some(new_bmp) = create_dib(self.dc, g.w, g.h, g.border, g.radius, color) else { return };
                SelectObject(self.dc, self.old);
                let _ = DeleteObject(self.bitmap.into());
                self.old = SelectObject(self.dc, new_bmp.into());
                self.bitmap = new_bmp;
            }
            self.pos = POINT { x: g.x, y: g.y };
            self.size = SIZE { cx: g.w, cy: g.h };
            self.paint = key;
            self.update(255);
        } else if self.pos.x != g.x || self.pos.y != g.y {
            self.pos = POINT { x: g.x, y: g.y };
            unsafe {
                let _ = SetWindowPos(self.hwnd, None, g.x, g.y, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
            }
        }
        if !self.visible {
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
            }
            self.visible = true;
        }
    }

    /// Keep the outline immediately above `target` so another topmost window
    /// stacked above `target` isn't painted over by this outline.
    fn place_above(&self, target: Hwnd) {
        let above = win::window_above(target);
        if above == self.hwnd.0 as Hwnd {
            return;
        }
        let insert_after = if above != 0 && win::is_topmost(above) {
            HWND(above as *mut _)
        } else {
            HWND_TOPMOST
        };
        unsafe {
            let _ = SetWindowPos(self.hwnd, Some(insert_after), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
        }
    }

    fn update(&self, alpha: u8) {
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: alpha,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        let src = POINT { x: 0, y: 0 };
        unsafe {
            let _ = UpdateLayeredWindow(
                self.hwnd,
                None,
                Some(&self.pos),
                Some(&self.size),
                Some(self.dc),
                Some(&src),
                windows::Win32::Foundation::COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            );
        }
    }
}

/// Draw an anti-aliased rounded-rectangle outline into premultiplied BGRA.
/// Only the band along the edges is computed; the inside stays transparent.
fn paint_outline(px: &mut [u8], w: i32, h: i32, border: f32, radius: f32, rgb: [u8; 3]) {
    let half = border / 2.0;
    let (cx, cy) = (w as f32 / 2.0, h as f32 / 2.0);
    let (hx, hy) = ((cx - half).max(0.0), (cy - half).max(0.0)); // half extents of the stroke's centre line
    let r = radius.min(hx).min(hy).max(0.0);
    let band = (border + radius + 2.0).ceil() as i32;

    let mut shade = |x: i32, y: i32| {
        let (px_, py_) = (x as f32 + 0.5 - cx, y as f32 + 0.5 - cy);
        let qx = px_.abs() - (hx - r);
        let qy = py_.abs() - (hy - r);
        let outside = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt();
        let d = outside + qx.max(qy).min(0.0) - r; // signed distance to centre line
        let a = (half + 0.5 - d.abs()).clamp(0.0, 1.0);
        if a > 0.0 {
            let i = ((y * w + x) * 4) as usize;
            let a8 = (a * 255.0) as u32;
            px[i] = ((rgb[2] as u32 * a8) / 255) as u8;
            px[i + 1] = ((rgb[1] as u32 * a8) / 255) as u8;
            px[i + 2] = ((rgb[0] as u32 * a8) / 255) as u8;
            px[i + 3] = a8 as u8;
        }
    };

    for y in 0..h {
        if y < band || y >= h - band {
            for x in 0..w {
                shade(x, y);
            }
        } else {
            for x in (0..band.min(w)).chain((w - band).max(0)..w) {
                shade(x, y);
            }
        }
    }
}

fn is_windows_11() -> bool {
    // Windows 11 is build 22000 and later. RtlGetVersion isn't fooled by the
    // compatibility shims that make GetVersionEx lie.
    #[repr(C)]
    struct OsVersionInfo {
        size: u32,
        major: u32,
        minor: u32,
        build: u32,
        platform: u32,
        csd: [u16; 128],
    }
    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn RtlGetVersion(info: *mut OsVersionInfo) -> i32;
    }
    let mut info = OsVersionInfo { size: size_of::<OsVersionInfo>() as u32, major: 0, minor: 0, build: 0, platform: 0, csd: [0; 128] };
    unsafe { RtlGetVersion(&mut info) };
    info.build >= 22000
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paint_outline_draws_edges_and_keeps_center_clear() {
        let (w, h) = (40, 40);
        let mut px = vec![0u8; (w * h * 4) as usize];
        paint_outline(&mut px, w, h, 2.0, 0.0, [0x00, 0x78, 0xd4]);
        // Top-center pixel lies on the border stroke (opaque, premultiplied BGRA).
        let edge = ((0 * w + w / 2) * 4) as usize;
        assert!(px[edge + 3] > 200, "edge alpha was {}", px[edge + 3]);
        assert!(px[edge] >= px[edge + 2], "expected blue channel >= red");
        // Center pixel stays completely transparent.
        let center = (((h / 2) * w + w / 2) * 4) as usize;
        assert_eq!(&px[center..center + 4], &[0, 0, 0, 0]);
    }
}
