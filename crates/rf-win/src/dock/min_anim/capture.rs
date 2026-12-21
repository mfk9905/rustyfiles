//! Window snapshot capture (`PrintWindow` with `BitBlt` fallback) and bounded LRU cache.

use std::collections::HashMap;
use std::ffi::c_void;
use std::time::Instant;

use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Dwm::{DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CreateCompatibleDC, CreateDIBSection,
    DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, ReleaseDC, SRCCOPY, SelectObject,
};
use windows::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::WindowsAndMessaging::{GetWindowRect, IsIconic, IsWindowVisible, IsZoomed};

use super::math::RectI;

/// `PW_RENDERFULLCONTENT` (winuser.h): captures DWM / DirectComposition / Chromium / GPUI surfaces.
const PW_RENDERFULLCONTENT: u32 = 2;

/// Maximum memory kept by the restore snapshot cache (64 MiB).
pub const MAX_CACHE_BYTES: usize = 64 * 1024 * 1024;
/// Snapshots wider or taller than this are downscaled 2x when stored in the cache.
const CACHE_DOWNSCALE_THRESHOLD: u32 = 1920;

/// Captured premultiplied BGRA snapshot of a window's visible frame.
#[derive(Clone, Debug)]
pub struct Snapshot {
    pub width: u32,
    pub height: u32,
    /// Visible screen coordinates (`DWMWA_EXTENDED_FRAME_BOUNDS`).
    pub rect: RectI,
    pub bgra: Vec<u8>,
}

impl Snapshot {
    pub fn byte_len(&self) -> usize {
        self.bgra.len()
    }
}

/// Returns a window's visible frame bounds (`DWMWA_EXTENDED_FRAME_BOUNDS`), falling back to `GetWindowRect`.
pub(crate) fn extended_frame_rect(hwnd: isize) -> Option<RectI> {
    let h = HWND(hwnd as *mut c_void);
    let mut r = RECT::default();
    let ok = unsafe {
        DwmGetWindowAttribute(
            h,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut r as *mut RECT as *mut c_void,
            size_of::<RECT>() as u32,
        )
        .is_ok()
    };
    if !ok {
        unsafe { GetWindowRect(h, &mut r).ok()? };
    }
    let ri = RectI::new(r.left, r.top, r.right, r.bottom);
    (!ri.is_empty()).then_some(ri)
}

/// Captures `hwnd`'s visible frame as premultiplied BGRA. Returns `None` if minimized or invalid.
pub(crate) fn capture_window(hwnd: isize) -> Option<Snapshot> {
    let h = HWND(hwnd as *mut c_void);
    unsafe {
        if !IsWindowVisible(h).as_bool() || IsIconic(h).as_bool() {
            return None;
        }
    }
    let ext = extended_frame_rect(hwnd)?;
    let mut full = RECT::default();
    unsafe { GetWindowRect(h, &mut full).ok()? };
    let full_w = (full.right - full.left).max(1);
    let full_h = (full.bottom - full.top).max(1);
    let ext_w = ext.width();
    let ext_h = ext.height();
    if ext_w <= 0 || ext_h <= 0 || ext_w > 8192 || ext_h > 8192 {
        return None;
    }

    let mut bgra = capture_print_window(h, full_w, full_h, ext.left - full.left, ext.top - full.top, ext_w, ext_h)
        .filter(|b| has_visible_content(b))
        .or_else(|| capture_screen_bitblt(ext))?;

    fix_alpha_and_round_corners(&mut bgra, ext_w as u32, ext_h as u32, h);
    Some(Snapshot {
        width: ext_w as u32,
        height: ext_h as u32,
        rect: ext,
        bgra,
    })
}

fn capture_print_window(
    h: HWND,
    full_w: i32,
    full_h: i32,
    crop_x: i32,
    crop_y: i32,
    crop_w: i32,
    crop_h: i32,
) -> Option<Vec<u8>> {
    unsafe {
        let screen_dc = GetDC(None);
        if screen_dc.is_invalid() {
            return None;
        }
        let mem_dc = CreateCompatibleDC(Some(screen_dc));
        if mem_dc.is_invalid() {
            let _ = ReleaseDC(None, screen_dc);
            return None;
        }
        let bi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: full_w,
                biHeight: -full_h, // top-down
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut c_void = std::ptr::null_mut();
        let Ok(bmp) = CreateDIBSection(Some(mem_dc), &bi, DIB_RGB_COLORS, &mut bits, None, 0) else {
            let _ = DeleteDC(mem_dc);
            let _ = ReleaseDC(None, screen_dc);
            return None;
        };
        if bits.is_null() {
            let _ = DeleteObject(bmp.into());
            let _ = DeleteDC(mem_dc);
            let _ = ReleaseDC(None, screen_dc);
            return None;
        }
        let old = SelectObject(mem_dc, bmp.into());
        let ok = PrintWindow(h, mem_dc, PRINT_WINDOW_FLAGS(PW_RENDERFULLCONTENT)).as_bool();
        let out = if ok {
            let src = std::slice::from_raw_parts(bits as *const u8, (full_w * full_h * 4) as usize);
            let mut cropped = vec![0u8; (crop_w * crop_h * 4) as usize];
            let sx0 = crop_x.clamp(0, full_w);
            let sy0 = crop_y.clamp(0, full_h);
            let copy_w = crop_w.min((full_w - sx0).max(0)) as usize;
            let copy_h = crop_h.min((full_h - sy0).max(0)) as usize;
            for y in 0..copy_h {
                let s_off = ((sy0 as usize + y) * full_w as usize + sx0 as usize) * 4;
                let d_off = y * crop_w as usize * 4;
                cropped[d_off..d_off + copy_w * 4].copy_from_slice(&src[s_off..s_off + copy_w * 4]);
            }
            Some(cropped)
        } else {
            None
        };
        SelectObject(mem_dc, old);
        let _ = DeleteObject(bmp.into());
        let _ = DeleteDC(mem_dc);
        let _ = ReleaseDC(None, screen_dc);
        out
    }
}

fn capture_screen_bitblt(r: RectI) -> Option<Vec<u8>> {
    let (w, h) = (r.width(), r.height());
    if w <= 0 || h <= 0 {
        return None;
    }
    unsafe {
        let screen_dc = GetDC(None);
        if screen_dc.is_invalid() {
            return None;
        }
        let mem_dc = CreateCompatibleDC(Some(screen_dc));
        if mem_dc.is_invalid() {
            let _ = ReleaseDC(None, screen_dc);
            return None;
        }
        let bi = BITMAPINFO {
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
        let mut bits: *mut c_void = std::ptr::null_mut();
        let Ok(bmp) = CreateDIBSection(Some(mem_dc), &bi, DIB_RGB_COLORS, &mut bits, None, 0) else {
            let _ = DeleteDC(mem_dc);
            let _ = ReleaseDC(None, screen_dc);
            return None;
        };
        if bits.is_null() {
            let _ = DeleteObject(bmp.into());
            let _ = DeleteDC(mem_dc);
            let _ = ReleaseDC(None, screen_dc);
            return None;
        }
        let old = SelectObject(mem_dc, bmp.into());
        let ok = BitBlt(mem_dc, 0, 0, w, h, Some(screen_dc), r.left, r.top, SRCCOPY).is_ok();
        let out = ok.then(|| {
            std::slice::from_raw_parts(bits as *const u8, (w * h * 4) as usize).to_vec()
        });
        SelectObject(mem_dc, old);
        let _ = DeleteObject(bmp.into());
        let _ = DeleteDC(mem_dc);
        let _ = ReleaseDC(None, screen_dc);
        out
    }
}

fn has_visible_content(bgra: &[u8]) -> bool {
    // Sample every 16th pixel to stay fast on large windows.
    bgra.chunks_exact(64).any(|px| px[0] != 0 || px[1] != 0 || px[2] != 0)
}

fn fix_alpha_and_round_corners(bgra: &mut [u8], w: u32, h: u32, hwnd: HWND) {
    let any_alpha = bgra.chunks_exact(4).step_by(16).any(|px| px[3] != 0);
    if !any_alpha {
        for px in bgra.chunks_exact_mut(4) {
            px[3] = 255;
        }
    } else {
        // Ensure premultiplied alpha invariants when GDI leaves opaque pixels at alpha < 255.
        for px in bgra.chunks_exact_mut(4) {
            let a = px[3];
            if a == 0 {
                px[0] = 0;
                px[1] = 0;
                px[2] = 0;
            } else if px[0] > a || px[1] > a || px[2] > a {
                px[3] = 255;
            }
        }
    }
    let maximized = unsafe { IsZoomed(hwnd).as_bool() };
    if !maximized && crate::osver::is_win11() {
        let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96) as f32;
        let radius = 8.0 * (dpi / 96.0);
        apply_rounded_corners(bgra, w, h, radius);
    }
}

/// Applies a soft anti-aliased rounded-corner alpha mask (premultiplied). Pure.
pub(crate) fn apply_rounded_corners(bgra: &mut [u8], w: u32, h: u32, radius: f32) {
    if radius <= 0.5 || w < 4 || h < 4 {
        return;
    }
    let r = radius.min(w as f32 * 0.5).min(h as f32 * 0.5);
    let ri = r.ceil() as u32;
    for y in 0..ri.min(h) {
        for x in 0..ri.min(w) {
            let dx = r - (x as f32 + 0.5);
            let dy = r - (y as f32 + 0.5);
            if dx <= 0.0 || dy <= 0.0 {
                continue;
            }
            let dist = (dx * dx + dy * dy).sqrt();
            let cov = (r + 0.5 - dist).clamp(0.0, 1.0);
            if cov >= 1.0 {
                continue;
            }
            let corners = [
                (x, y),
                (w - 1 - x, y),
                (x, h - 1 - y),
                (w - 1 - x, h - 1 - y),
            ];
            for (cx, cy) in corners {
                let idx = ((cy * w + cx) as usize) * 4;
                if idx + 3 < bgra.len() {
                    bgra[idx] = (bgra[idx] as f32 * cov) as u8;
                    bgra[idx + 1] = (bgra[idx + 1] as f32 * cov) as u8;
                    bgra[idx + 2] = (bgra[idx + 2] as f32 * cov) as u8;
                    bgra[idx + 3] = (bgra[idx + 3] as f32 * cov) as u8;
                }
            }
        }
    }
}

/// 2x box downscale so cached 4K snapshots stay compact in memory. Pure.
pub(crate) fn downscale_half(snap: &Snapshot) -> Snapshot {
    let nw = (snap.width / 2).max(1);
    let nh = (snap.height / 2).max(1);
    let mut out = vec![0u8; (nw * nh * 4) as usize];
    let sw = snap.width as usize;
    for y in 0..nh as usize {
        for x in 0..nw as usize {
            let mut sum = [0u32; 4];
            for dy in 0..2 {
                for dx in 0..2 {
                    let sx = (x * 2 + dx).min(sw - 1);
                    let sy = (y * 2 + dy).min(snap.height as usize - 1);
                    let i = (sy * sw + sx) * 4;
                    sum[0] += snap.bgra[i] as u32;
                    sum[1] += snap.bgra[i + 1] as u32;
                    sum[2] += snap.bgra[i + 2] as u32;
                    sum[3] += snap.bgra[i + 3] as u32;
                }
            }
            let d = (y * nw as usize + x) * 4;
            out[d] = (sum[0] / 4) as u8;
            out[d + 1] = (sum[1] / 4) as u8;
            out[d + 2] = (sum[2] / 4) as u8;
            out[d + 3] = (sum[3] / 4) as u8;
        }
    }
    Snapshot {
        width: nw,
        height: nh,
        rect: snap.rect,
        bgra: out,
    }
}

/// Bounded LRU snapshot cache keyed by `HWND`.
pub struct SnapshotCache {
    entries: HashMap<isize, (Snapshot, Instant)>,
    total_bytes: usize,
    max_bytes: usize,
}

impl SnapshotCache {
    pub fn new(max_bytes: usize) -> Self {
        Self {
            entries: HashMap::new(),
            total_bytes: 0,
            max_bytes,
        }
    }

    pub fn byte_len(&self) -> usize {
        self.total_bytes
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn insert(&mut self, hwnd: isize, mut snap: Snapshot) {
        if snap.width > CACHE_DOWNSCALE_THRESHOLD || snap.height > CACHE_DOWNSCALE_THRESHOLD {
            snap = downscale_half(&snap);
        }
        if snap.byte_len() > self.max_bytes {
            return;
        }
        self.remove(hwnd);
        while self.total_bytes + snap.byte_len() > self.max_bytes && !self.entries.is_empty() {
            let oldest = self
                .entries
                .iter()
                .min_by_key(|(_, (_, t))| *t)
                .map(|(&k, _)| k);
            if let Some(k) = oldest {
                self.remove(k);
            } else {
                break;
            }
        }
        self.total_bytes += snap.byte_len();
        self.entries.insert(hwnd, (snap, Instant::now()));
    }

    pub fn get(&mut self, hwnd: isize) -> Option<Snapshot> {
        let entry = self.entries.get_mut(&hwnd)?;
        entry.1 = Instant::now();
        Some(entry.0.clone())
    }

    pub fn remove(&mut self, hwnd: isize) {
        if let Some((old, _)) = self.entries.remove(&hwnd) {
            self.total_bytes = self.total_bytes.saturating_sub(old.byte_len());
        }
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.total_bytes = 0;
    }

    pub fn prune_with<F: Fn(isize) -> bool>(&mut self, alive: F) {
        let dead: Vec<isize> = self.entries.keys().copied().filter(|&h| !alive(h)).collect();
        for h in dead {
            self.remove(h);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_snap(w: u32, h: u32) -> Snapshot {
        Snapshot {
            width: w,
            height: h,
            rect: RectI::new(0, 0, w as i32, h as i32),
            bgra: vec![255u8; (w * h * 4) as usize],
        }
    }

    #[test]
    fn cache_evicts_oldest_within_budget() {
        let mut c = SnapshotCache::new(400);
        c.insert(1, fake_snap(5, 5)); // 100 bytes
        std::thread::sleep(std::time::Duration::from_millis(2));
        c.insert(2, fake_snap(5, 5)); // 100 bytes
        std::thread::sleep(std::time::Duration::from_millis(2));
        c.insert(3, fake_snap(5, 5)); // 100 bytes
        std::thread::sleep(std::time::Duration::from_millis(2));
        c.insert(4, fake_snap(5, 5)); // 100 bytes -> full
        assert_eq!(c.byte_len(), 400);
        // Touch 1 so 2 becomes oldest.
        assert!(c.get(1).is_some());
        std::thread::sleep(std::time::Duration::from_millis(2));
        c.insert(5, fake_snap(5, 5)); // evicts 2
        assert!(c.get(2).is_none());
        assert!(c.get(1).is_some());
        assert_eq!(c.byte_len(), 400);
    }

    #[test]
    fn cache_prune_removes_dead_windows() {
        let mut c = SnapshotCache::new(1024);
        c.insert(10, fake_snap(4, 4));
        c.insert(20, fake_snap(4, 4));
        c.prune_with(|h| h == 20);
        assert!(c.get(10).is_none());
        assert!(c.get(20).is_some());
    }

    #[test]
    fn downscale_half_shrinks_dimensions_and_averages() {
        let snap = fake_snap(10, 6);
        let small = downscale_half(&snap);
        assert_eq!((small.width, small.height), (5, 3));
        assert_eq!(small.bgra[0], 255);
    }

    #[test]
    fn rounded_corners_clear_outermost_corner_pixel() {
        let mut buf = vec![255u8; 32 * 32 * 4];
        apply_rounded_corners(&mut buf, 32, 32, 8.0);
        assert_eq!(buf[3], 0);
        let mid = ((16 * 32 + 16) * 4) + 3;
        assert_eq!(buf[mid], 255);
    }
}
