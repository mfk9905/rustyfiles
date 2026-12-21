//! Pure math for macOS-style Genie and Scale minimize/restore animations.
//!
//! No Win32 calls live here so every curve, edge rotation, and boundary invariant
//! can be unit-tested directly.

use std::f32::consts::PI;

use crate::dock::layout::DockEdge;

/// Which custom minimize/restore animation plays.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Style {
    #[default]
    Off,
    Genie,
    Scale,
}

/// Direction of an animation flight.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    Minimize,
    Restore,
}

/// Integer pixel rectangle (`[left, top, right, bottom]`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RectI {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl RectI {
    pub const fn new(left: i32, top: i32, right: i32, bottom: i32) -> Self {
        Self { left, top, right, bottom }
    }

    pub const fn from_array(r: [i32; 4]) -> Self {
        Self { left: r[0], top: r[1], right: r[2], bottom: r[3] }
    }

    pub const fn width(self) -> i32 {
        self.right.saturating_sub(self.left)
    }

    pub const fn height(self) -> i32 {
        self.bottom.saturating_sub(self.top)
    }

    pub const fn is_empty(self) -> bool {
        self.right <= self.left || self.bottom <= self.top
    }

    /// Returns this rectangle relative to `origin` (for monitor-local coordinates).
    pub const fn offset_by(self, origin: Self) -> Self {
        Self {
            left: self.left.saturating_sub(origin.left),
            top: self.top.saturating_sub(origin.top),
            right: self.right.saturating_sub(origin.left),
            bottom: self.bottom.saturating_sub(origin.top),
        }
    }
}

/// One vertex sent to `shader.hlsl`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Vertex {
    /// Monitor-local NDC position (`x` in `[-1, 1]`, `y` in `[-1, 1]` up).
    pub pos: [f32; 2],
    /// Texture coordinates (`[0, 1]`).
    pub uv: [f32; 2],
    /// Per-vertex opacity multiplier (`[0, 1]`).
    pub alpha: f32,
}

pub const GENIE_MINIMIZE_MS: f32 = 420.0;
pub const GENIE_RESTORE_MS: f32 = 380.0;
pub const SCALE_MINIMIZE_MS: f32 = 320.0;
pub const SCALE_RESTORE_MS: f32 = 300.0;

/// Number of horizontal strips along the Genie funnel (48 strips = 96 triangles).
pub const GENIE_ROWS: usize = 48;

/// Duration in milliseconds for a given animation style and direction.
pub const fn duration_ms(style: Style, dir: Direction) -> f32 {
    match (style, dir) {
        (Style::Genie, Direction::Minimize) => GENIE_MINIMIZE_MS,
        (Style::Genie, Direction::Restore) => GENIE_RESTORE_MS,
        (Style::Scale, Direction::Minimize) => SCALE_MINIMIZE_MS,
        (Style::Scale, Direction::Restore) => SCALE_RESTORE_MS,
        (Style::Off, _) => 0.0,
    }
}

/// Converts animation time `t` (`0` = start, `1` = end) into canonical "closedness" `p`
/// (`0` = full window, `1` = tucked into the Dock icon).
pub fn progress_to_closed(t: f32, dir: Direction) -> f32 {
    let t = t.clamp(0.0, 1.0);
    match dir {
        Direction::Minimize => t,
        Direction::Restore => 1.0 - t,
    }
}

#[inline]
fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

#[inline]
fn ease_in_out_cubic(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    if t < 0.5 {
        4.0 * t * t * t
    } else {
        1.0 - (-2.0 * t + 2.0).powi(3) / 2.0
    }
}

#[inline]
fn ease_in_cubic(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    t * t * t
}

#[inline]
fn ease_out_cubic(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    1.0 - (1.0 - t).powi(3)
}

#[inline]
fn ease_in_out_sine(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    0.5 - 0.5 * (PI * t).cos()
}

/// Canonical rect where `u` runs along the dock axis and `v` increases toward the dock edge.
#[derive(Clone, Copy, Debug)]
struct CanonRect {
    u0: f32,
    v0: f32,
    u1: f32,
    v1: f32,
}

fn to_canon(r: RectI, _mon_w: f32, _mon_h: f32, edge: DockEdge) -> CanonRect {
    let (l, t, ri, b) = (r.left as f32, r.top as f32, r.right as f32, r.bottom as f32);
    match edge {
        DockEdge::Bottom => CanonRect { u0: l, v0: t, u1: ri, v1: b },
        DockEdge::Right => CanonRect { u0: t, v0: l, u1: b, v1: ri },
    }
}

fn from_canon_to_ndc(u: f32, v: f32, mon_w: f32, mon_h: f32, edge: DockEdge) -> [f32; 2] {
    let (x, y) = match edge {
        DockEdge::Bottom => (u, v),
        DockEdge::Right => (v, u),
    };
    let nx = (x / mon_w) * 2.0 - 1.0;
    let ny = 1.0 - (y / mon_h) * 2.0;
    [nx, ny]
}

fn uv_for(side: f32, slice: f32, edge: DockEdge) -> [f32; 2] {
    match edge {
        DockEdge::Bottom => [side, slice],
        DockEdge::Right => [slice, side],
    }
}

/// Evaluates the macOS-like Genie funnel edges at canonical `p` (`0` = full window, `1` = inside icon).
/// Returns `(u_left, u_right, v, alpha)` for slice fraction `s_frac` in `[0, 1]`.
pub(crate) fn genie_slice(
    win_u0: f32,
    win_v0: f32,
    win_u1: f32,
    win_v1: f32,
    icon_u0: f32,
    icon_v0: f32,
    icon_u1: f32,
    icon_v1: f32,
    p: f32,
    dir: Direction,
    s_frac: f32,
) -> (f32, f32, f32, f32) {
    let p = p.clamp(0.0, 1.0);
    // Phase 1: near edge pinches into the icon mouth along an S-curve.
    let squeeze = ease_in_out_cubic((p / 0.55).clamp(0.0, 1.0));
    // Phase 2: overlapping slide pulls the whole window down the funnel into the icon.
    let raw_slide = ((p - 0.22) / 0.78).clamp(0.0, 1.0);
    let slide = match dir {
        Direction::Minimize => ease_in_cubic(raw_slide),
        Direction::Restore => 1.0 - ease_out_cubic(1.0 - raw_slide),
    };
    let lead_slide = slide.powf(0.85);

    let cur_top = lerp(win_v0, icon_v0, slide);
    let cur_bottom = lerp(win_v1, icon_v1, lead_slide);
    let v = lerp(cur_top, cur_bottom, s_frac);

    let span = (icon_v1 - win_v0).abs().max(1.0);
    let f = if icon_v1 >= win_v0 {
        ((v - win_v0) / span).clamp(0.0, 1.0)
    } else {
        // Window extends past the dock edge: clamp safely without NaN/inversion.
        s_frac
    };
    let curve = ease_in_out_sine(f);
    let bend = squeeze * curve;

    let u_left = lerp(win_u0, icon_u0, bend);
    let u_right = lerp(win_u1, icon_u1, bend);

    // At p=1.0 the window is fully inside the icon mouth; fade smoothly over the last 14%.
    let alpha = if p > 0.86 {
        1.0 - ease_in_out_sine(((p - 0.86) / 0.14).clamp(0.0, 1.0))
    } else {
        1.0
    };
    // Ensure exact convergence at the endpoints even if the window is wider/narrower than the icon.
    if p >= 1.0 {
        return (icon_u0, icon_u1, lerp(icon_v0, icon_v1, s_frac), 0.0);
    }
    (u_left, u_right, v, alpha)
}

/// Generates a triangle list into `out` for either `Style::Genie` or `Style::Scale`.
///
/// `win_rect` and `icon_rect` are in **monitor-local pixel coordinates** (`0..mon_w`, `0..mon_h`).
/// `p` is the closedness in `[0.0, 1.0]` (`0.0` = full window, `1.0` = tucked inside icon).
pub fn build_mesh(
    style: Style,
    edge: DockEdge,
    dir: Direction,
    win_rect: RectI,
    icon_rect: RectI,
    mon_w: f32,
    mon_h: f32,
    p: f32,
    out: &mut Vec<Vertex>,
) {
    out.clear();
    if mon_w <= 1.0 || mon_h <= 1.0 || style == Style::Off {
        return;
    }
    let p = p.clamp(0.0, 1.0);
    let win = to_canon(win_rect, mon_w, mon_h, edge);
    let icon = to_canon(icon_rect, mon_w, mon_h, edge);

    match style {
        Style::Genie => {
            out.reserve(GENIE_ROWS * 6);
            let mut prev = None;
            for i in 0..=GENIE_ROWS {
                let s = i as f32 / GENIE_ROWS as f32;
                let (ul, ur, v, alpha) = genie_slice(
                    win.u0, win.v0, win.u1, win.v1,
                    icon.u0, icon.v0, icon.u1, icon.v1,
                    p, dir, s,
                );
                let l_vert = Vertex {
                    pos: from_canon_to_ndc(ul, v, mon_w, mon_h, edge),
                    uv: uv_for(0.0, s, edge),
                    alpha,
                };
                let r_vert = Vertex {
                    pos: from_canon_to_ndc(ur, v, mon_w, mon_h, edge),
                    uv: uv_for(1.0, s, edge),
                    alpha,
                };
                if let Some((pl, pr)) = prev {
                    out.push(pl);
                    out.push(pr);
                    out.push(l_vert);
                    out.push(pr);
                    out.push(r_vert);
                    out.push(l_vert);
                }
                prev = Some((l_vert, r_vert));
            }
        }
        Style::Scale => {
            let e = match dir {
                Direction::Minimize => ease_in_out_cubic(p),
                Direction::Restore => 1.0 - ease_out_cubic(1.0 - p),
            };
            let u0 = lerp(win.u0, icon.u0, e);
            let v0 = lerp(win.v0, icon.v0, e);
            let u1 = lerp(win.u1, icon.u1, e);
            let v1 = lerp(win.v1, icon.v1, e);
            let alpha = if p > 0.85 {
                1.0 - 0.85 * ((p - 0.85) / 0.15).clamp(0.0, 1.0)
            } else {
                1.0
            };
            let alpha = if p >= 1.0 { 0.0 } else { alpha };
            let tl = Vertex { pos: from_canon_to_ndc(u0, v0, mon_w, mon_h, edge), uv: uv_for(0.0, 0.0, edge), alpha };
            let tr = Vertex { pos: from_canon_to_ndc(u1, v0, mon_w, mon_h, edge), uv: uv_for(1.0, 0.0, edge), alpha };
            let bl = Vertex { pos: from_canon_to_ndc(u0, v1, mon_w, mon_h, edge), uv: uv_for(0.0, 1.0, edge), alpha };
            let br = Vertex { pos: from_canon_to_ndc(u1, v1, mon_w, mon_h, edge), uv: uv_for(1.0, 1.0, edge), alpha };
            out.reserve(6);
            out.extend_from_slice(&[tl, tr, bl, tr, br, bl]);
        }
        Style::Off => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f32, b: f32, eps: f32) -> bool {
        (a - b).abs() <= eps
    }

    #[test]
    fn genie_and_scale_match_window_at_start_and_icon_at_end() {
        let win = RectI::new(200, 100, 1200, 800);
        let icon = RectI::new(900, 1020, 954, 1074);
        let (mw, mh) = (1920.0, 1080.0);
        let mut verts = Vec::new();

        for style in [Style::Genie, Style::Scale] {
            for edge in [DockEdge::Bottom, DockEdge::Right] {
                build_mesh(style, edge, Direction::Minimize, win, icon, mw, mh, 0.0, &mut verts);
                assert!(!verts.is_empty());
                assert!(verts.iter().all(|v| v.pos[0].is_finite() && v.pos[1].is_finite() && close(v.alpha, 1.0, 1e-5)));
                let min_x = verts.iter().map(|v| v.pos[0]).fold(f32::INFINITY, f32::min);
                let max_x = verts.iter().map(|v| v.pos[0]).fold(f32::NEG_INFINITY, f32::max);
                let min_y = verts.iter().map(|v| v.pos[1]).fold(f32::INFINITY, f32::min);
                let max_y = verts.iter().map(|v| v.pos[1]).fold(f32::NEG_INFINITY, f32::max);
                assert!(close(min_x, (win.left as f32 / mw) * 2.0 - 1.0, 1e-4), "{style:?} {edge:?}");
                assert!(close(max_x, (win.right as f32 / mw) * 2.0 - 1.0, 1e-4), "{style:?} {edge:?}");
                assert!(close(max_y, 1.0 - (win.top as f32 / mh) * 2.0, 1e-4), "{style:?} {edge:?}");
                assert!(close(min_y, 1.0 - (win.bottom as f32 / mh) * 2.0, 1e-4), "{style:?} {edge:?}");

                build_mesh(style, edge, Direction::Minimize, win, icon, mw, mh, 1.0, &mut verts);
                assert!(verts.iter().all(|v| v.alpha == 0.0));
                let imin_x = verts.iter().map(|v| v.pos[0]).fold(f32::INFINITY, f32::min);
                let imax_x = verts.iter().map(|v| v.pos[0]).fold(f32::NEG_INFINITY, f32::max);
                let imin_y = verts.iter().map(|v| v.pos[1]).fold(f32::INFINITY, f32::min);
                let imax_y = verts.iter().map(|v| v.pos[1]).fold(f32::NEG_INFINITY, f32::max);
                assert!(close(imin_x, (icon.left as f32 / mw) * 2.0 - 1.0, 1e-4));
                assert!(close(imax_x, (icon.right as f32 / mw) * 2.0 - 1.0, 1e-4));
                assert!(close(imax_y, 1.0 - (icon.top as f32 / mh) * 2.0, 1e-4));
                assert!(close(imin_y, 1.0 - (icon.bottom as f32 / mh) * 2.0, 1e-4));
            }
        }
    }

    #[test]
    fn genie_funnel_narrows_toward_dock_and_is_monotonic() {
        let mut prev_v = -f32::INFINITY;
        let mut prev_width = f32::INFINITY;
        for i in 0..=GENIE_ROWS {
            let s = i as f32 / GENIE_ROWS as f32;
            let (ul, ur, v, a) = genie_slice(100.0, 100.0, 1100.0, 800.0, 900.0, 1020.0, 954.0, 1074.0, 0.5, Direction::Minimize, s);
            assert!(v >= prev_v, "v must increase monotonically toward dock");
            let w = ur - ul;
            assert!(w <= prev_width + 1e-3, "funnel must narrow monotonically toward dock");
            assert!(a > 0.99);
            prev_v = v;
            prev_width = w;
        }
        assert!(prev_width < 200.0, "near edge should have narrowed substantially into the icon");
    }

    #[test]
    fn negative_monitor_coords_translate_cleanly() {
        let mon = RectI::new(-1920, 0, 0, 1080);
        let win = RectI::new(-1600, 100, -400, 800).offset_by(mon);
        let icon = RectI::new(-980, 1020, -926, 1074).offset_by(mon);
        assert_eq!(win, RectI::new(320, 100, 1520, 800));
        assert_eq!(icon, RectI::new(940, 1020, 994, 1074));
        let mut verts = Vec::new();
        build_mesh(Style::Genie, DockEdge::Bottom, Direction::Minimize, win, icon, 1920.0, 1080.0, 0.5, &mut verts);
        assert!(verts.iter().all(|v| v.pos[0].is_finite() && v.pos[1].is_finite()));
    }

    #[test]
    fn degenerate_inputs_produce_no_nan() {
        let mut verts = Vec::new();
        build_mesh(Style::Genie, DockEdge::Bottom, Direction::Minimize, RectI::default(), RectI::default(), 0.0, 0.0, 0.5, &mut verts);
        assert!(verts.is_empty());
        build_mesh(Style::Genie, DockEdge::Right, Direction::Restore, RectI::new(500, 500, 500, 500), RectI::new(100, 100, 100, 100), 1920.0, 1080.0, 0.5, &mut verts);
        assert!(verts.iter().all(|v| v.pos[0].is_finite() && v.pos[1].is_finite() && v.alpha.is_finite()));
    }

    #[test]
    fn mid_flight_reversal_preserves_closedness() {
        let t_min = 0.37;
        let closed_before = progress_to_closed(t_min, Direction::Minimize);
        let t_res = 1.0 - closed_before;
        let closed_after = progress_to_closed(t_res, Direction::Restore);
        assert!(close(closed_before, closed_after, 1e-6));
    }
}
