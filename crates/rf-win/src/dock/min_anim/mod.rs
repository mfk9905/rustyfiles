//! macOS-style Genie and Scale minimize/restore animations for the Dock.
//!
//! Architecture:
//! - `math`: pure Genie funnel & Scale easing geometry (all 4 Dock edges, unit tested).
//! - `gpu` + `shader.hlsl`: lazy D3D11 + DirectComposition topmost click-through overlay.
//! - `capture`: `PrintWindow(PW_RENDERFULLCONTENT)` (+ `BitBlt` fallback) and bounded LRU cache.
//! - `watch`: non-blocking `SetWinEventHook` + pre-arm hooks and tracked DWM transition calming.
//!
//! Everything runs on a single background thread (`rf-min-anim`). When `Style::Off`, no thread,
//! no hooks, and no GPU resources exist.

pub mod capture;
pub mod gpu;
pub mod math;
pub mod watch;

use std::collections::HashSet;
use std::ffi::c_void;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, bounded};
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow};
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, IsIconic, IsWindow, IsZoomed, SW_MINIMIZE, SW_RESTORE, ShowWindowAsync,
};

use crate::dock::layout::DockEdge;
pub use math::{Direction, RectI, Style};

use capture::{MAX_CACHE_BYTES, Snapshot, SnapshotCache};
use gpu::OverlayRenderer;
use watch::{ARM_TIMEOUT, CalmSet, HookEvent, HookThread};

/// Burst detection window for Win+D / Show Desktop bulk minimizes.
const BURST_WINDOW: Duration = Duration::from_millis(80);
const BURST_LIMIT: usize = 2;

static STYLE: AtomicU8 = AtomicU8::new(0);
static EDGE: AtomicU8 = AtomicU8::new(0);

fn encode_style(s: Style) -> u8 {
    match s {
        Style::Off => 0,
        Style::Genie => 1,
        Style::Scale => 2,
    }
}

fn decode_style(v: u8) -> Style {
    match v {
        1 => Style::Genie,
        2 => Style::Scale,
        _ => Style::Off,
    }
}

fn encode_edge(e: DockEdge) -> u8 {
    match e {
        DockEdge::Bottom => 0,
        DockEdge::Right => 1,
    }
}

fn decode_edge(v: u8) -> DockEdge {
    match v {
        1 => DockEdge::Right,
        _ => DockEdge::Bottom,
    }
}

fn current_style() -> Style {
    decode_style(STYLE.load(Ordering::Relaxed))
}

fn current_edge() -> DockEdge {
    decode_edge(EDGE.load(Ordering::Relaxed))
}

enum Cmd {
    Minimize { hwnd: isize, reply: Sender<bool> },
    Restore { hwnd: isize, reply: Sender<bool> },
    Hook(HookEvent),
    Shutdown,
}

struct Runtime {
    tx: Sender<Cmd>,
    join: Option<JoinHandle<()>>,
    hooks: Option<HookThread>,
}

static RUNTIME: OnceLock<Mutex<Option<Runtime>>> = OnceLock::new();
static OWNED: OnceLock<Mutex<HashSet<isize>>> = OnceLock::new();

fn runtime_slot() -> &'static Mutex<Option<Runtime>> {
    RUNTIME.get_or_init(|| Mutex::new(None))
}

fn owned_set() -> &'static Mutex<HashSet<isize>> {
    OWNED.get_or_init(|| Mutex::new(HashSet::new()))
}

fn set_owned(hwnd: isize, on: bool) {
    let mut set = owned_set().lock().unwrap_or_else(|p| p.into_inner());
    if on {
        set.insert(hwnd);
    } else {
        set.remove(&hwnd);
    }
}

fn clear_owned() {
    owned_set().lock().unwrap_or_else(|p| p.into_inner()).clear();
}

/// Returns `true` while the custom animation engine owns `hwnd`'s minimize/restore transition.
pub fn owns_window(hwnd: isize) -> bool {
    if current_style() == Style::Off {
        return false;
    }
    owned_set().lock().unwrap_or_else(|p| p.into_inner()).contains(&hwnd)
}

/// Configures the animation style and Dock edge. Starts the background engine when turning on,
/// and stops/cleans up everything when set to `Style::Off`.
pub fn configure(style: Style, edge: DockEdge) {
    STYLE.store(encode_style(style), Ordering::Relaxed);
    EDGE.store(encode_edge(edge), Ordering::Relaxed);

    let mut slot = runtime_slot().lock().unwrap_or_else(|p| p.into_inner());
    if style == Style::Off {
        if let Some(mut rt) = slot.take() {
            if let Some(h) = rt.hooks.take() {
                h.stop();
            }
            let _ = rt.tx.send(Cmd::Shutdown);
            if let Some(j) = rt.join.take() {
                let deadline = Instant::now() + Duration::from_secs(2);
                while !j.is_finished() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(10));
                }
                if j.is_finished() {
                    let _ = j.join();
                }
            }
        }
        clear_owned();
        return;
    }

    if slot.is_some() {
        return;
    }

    let (cmd_tx, cmd_rx) = bounded::<Cmd>(64);
    let (hook_tx, hook_rx) = bounded::<HookEvent>(64);
    let bridge_tx = cmd_tx.clone();
    let _bridge = std::thread::Builder::new()
        .name("rf-min-anim-bridge".into())
        .spawn(move || {
            for ev in hook_rx {
                if bridge_tx.try_send(Cmd::Hook(ev)).is_err() {
                    // Drop noisy events under extreme load or stop on disconnect.
                    if matches!(ev, HookEvent::MinimizeStart(_) | HookEvent::MinimizeEnd(_)) {
                        let _ = bridge_tx.send(Cmd::Hook(ev));
                    }
                }
            }
        });

    let join = match std::thread::Builder::new()
        .name("rf-min-anim".into())
        .spawn(move || engine_loop(cmd_rx))
    {
        Ok(j) => j,
        Err(e) => {
            log::warn!("min_anim: failed to start engine thread: {e}");
            return;
        }
    };
    let hooks = match HookThread::start(hook_tx) {
        Ok(h) => Some(h),
        Err(e) => {
            log::warn!("min_anim: hooks disabled ({e}); Dock clicks still animate");
            None
        }
    };
    *slot = Some(Runtime { tx: cmd_tx, join: Some(join), hooks });
}

/// Attempts to play the custom minimize animation for `hwnd` from a Dock click.
/// Returns `true` if handled, or `false` to fall back to standard `ShowWindowAsync(SW_MINIMIZE)`.
pub fn minimize_window(hwnd: isize) -> bool {
    if current_style() == Style::Off || hwnd == 0 {
        return false;
    }
    let tx = {
        let slot = runtime_slot().lock().unwrap_or_else(|p| p.into_inner());
        slot.as_ref().map(|rt| rt.tx.clone())
    };
    let Some(tx) = tx else { return false };
    let (reply_tx, reply_rx) = bounded(1);
    if tx.try_send(Cmd::Minimize { hwnd, reply: reply_tx }).is_err() {
        return false;
    }
    reply_rx.recv_timeout(Duration::from_millis(250)).unwrap_or(false)
}

/// Attempts to play the custom restore animation for `hwnd` from a Dock click.
/// Returns `true` if handled, or `false` to fall back to standard `launch::activate`.
pub fn restore_window(hwnd: isize) -> bool {
    if current_style() == Style::Off || hwnd == 0 {
        return false;
    }
    let tx = {
        let slot = runtime_slot().lock().unwrap_or_else(|p| p.into_inner());
        slot.as_ref().map(|rt| rt.tx.clone())
    };
    let Some(tx) = tx else { return false };
    let (reply_tx, reply_rx) = bounded(1);
    if tx.try_send(Cmd::Restore { hwnd, reply: reply_tx }).is_err() {
        return false;
    }
    reply_rx.recv_timeout(Duration::from_millis(250)).unwrap_or(false)
}

fn monitor_rect_of(hwnd: isize) -> Option<RectI> {
    let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
    let ok = unsafe {
        let mon = MonitorFromWindow(HWND(hwnd as *mut c_void), MONITOR_DEFAULTTONEAREST);
        GetMonitorInfoW(mon, &mut info).as_bool()
    };
    let r = info.rcMonitor;
    let ri = RectI::new(r.left, r.top, r.right, r.bottom);
    (ok && !ri.is_empty()).then_some(ri)
}

fn dock_target_for(hwnd: isize) -> Option<RectI> {
    let raw = crate::shellhost::shellhook::min_target_for(hwnd)?;
    if raw == [0; 4] {
        return None;
    }
    let r = RectI::from_array(raw);
    (!r.is_empty()).then_some(r)
}

struct ActiveFlight {
    hwnd: isize,
    style: Style,
    edge: DockEdge,
    dir: Direction,
    mon_rect: RectI,
    win_rect: RectI,
    icon_rect: RectI,
    started: Instant,
    duration_ms: f32,
    start_closed: f32,
    /// When `true`, we have already sent `ShowWindowAsync(SW_RESTORE)` / `bring_to_front`.
    restored_real: bool,
    /// True if this flight was triggered by `restore_window` / `minimize_window`.
    from_dock_click: bool,
}

impl ActiveFlight {
    fn progress_closed(&self, now: Instant) -> (f32, bool) {
        let elapsed_ms = now.duration_since(self.started).as_secs_f32() * 1000.0;
        let t = (elapsed_ms / self.duration_ms.max(1.0)).clamp(0.0, 1.0);
        let target_closed = match self.dir {
            Direction::Minimize => 1.0,
            Direction::Restore => 0.0,
        };
        let p = self.start_closed + (target_closed - self.start_closed) * t;
        (p, t >= 1.0)
    }
}

struct Engine {
    renderer: Option<OverlayRenderer>,
    gpu_failed: bool,
    cache: SnapshotCache,
    calm: CalmSet,
    armed: Option<(isize, Snapshot, Instant)>,
    flight: Option<ActiveFlight>,
    verts: Vec<math::Vertex>,
    recent_minimizes: Vec<Instant>,
}

impl Engine {
    fn new() -> Self {
        Self {
            renderer: None,
            gpu_failed: false,
            cache: SnapshotCache::new(MAX_CACHE_BYTES),
            calm: CalmSet::new(),
            armed: None,
            flight: None,
            verts: Vec::with_capacity((math::GENIE_ROWS + 1) * 6),
            recent_minimizes: Vec::new(),
        }
    }

    fn ensure_renderer(&mut self) -> Option<&mut OverlayRenderer> {
        if self.gpu_failed {
            return None;
        }
        if self.renderer.is_none() {
            match OverlayRenderer::new() {
                Ok(r) => self.renderer = Some(r),
                Err(e) => {
                    log::warn!("min_anim: GPU overlay unavailable ({e}); falling back to native animation");
                    self.gpu_failed = true;
                    return None;
                }
            }
        }
        self.renderer.as_mut()
    }

    fn is_overlay(&self, hwnd: isize) -> bool {
        self.renderer.as_ref().is_some_and(|r| r.overlay_hwnd() == hwnd)
    }

    fn calm_window(&mut self, hwnd: isize, deadline: Option<Instant>) {
        if self.calm.track(hwnd, deadline) {
            watch::set_dwm_transitions_disabled(hwnd, true);
        }
        set_owned(hwnd, true);
    }

    fn uncalm_window(&mut self, hwnd: isize) {
        if self.calm.untrack(hwnd) {
            watch::set_dwm_transitions_disabled(hwnd, false);
        }
        set_owned(hwnd, false);
    }

    fn uncalm_expired(&mut self, now: Instant) {
        for h in self.calm.take_expired(now) {
            watch::set_dwm_transitions_disabled(h, false);
            set_owned(h, false);
        }
        if let Some((ah, _, deadline)) = &self.armed
            && now >= *deadline
        {
            let h = *ah;
            self.armed = None;
            if self.flight.as_ref().is_none_or(|f| f.hwnd != h) {
                self.uncalm_window(h);
            }
        }
    }

    fn is_bulk_minimize(&mut self, now: Instant) -> bool {
        self.recent_minimizes.retain(|t| now.duration_since(*t) <= BURST_WINDOW);
        self.recent_minimizes.push(now);
        self.recent_minimizes.len() > BURST_LIMIT
    }

    fn finish_flight(&mut self, show_real_if_restore: bool) {
        if let Some(f) = self.flight.take() {
            if let Some(r) = self.renderer.as_mut() {
                r.hide();
            }
            if show_real_if_restore && f.dir == Direction::Restore && !f.restored_real {
                unsafe {
                    let _ = ShowWindowAsync(HWND(f.hwnd as *mut c_void), SW_RESTORE);
                }
                crate::window::bring_to_front(f.hwnd);
            }
            self.uncalm_window(f.hwnd);
        }
    }

    fn reverse_current_flight(&mut self, new_dir: Direction) -> bool {
        let Some(ref mut f) = self.flight else { return false };
        let (closed, _) = f.progress_closed(Instant::now());
        f.dir = new_dir;
        f.start_closed = closed;
        f.started = Instant::now();
        let remaining = match new_dir {
            Direction::Minimize => closed,
            Direction::Restore => 1.0 - closed,
        };
        f.duration_ms = (math::duration_ms(f.style, new_dir) * remaining.max(0.15)).max(60.0);
        f.restored_real = false;
        true
    }

    fn start_minimize(&mut self, hwnd: isize, from_dock_click: bool) -> bool {
        let style = current_style();
        if style == Style::Off {
            return false;
        }
        // Mid-flight reversal if currently restoring this same window.
        if self.flight.as_ref().is_some_and(|f| f.hwnd == hwnd && f.dir == Direction::Restore) {
            return self.reverse_current_flight(Direction::Minimize);
        }
        if self.is_overlay(hwnd) {
            return false;
        }
        let Some(icon_rect) = dock_target_for(hwnd) else { return false };
        let Some(mon_rect) = monitor_rect_of(hwnd) else { return false };
        let snap = if let Some((_, s, _)) = self.armed.take().filter(|(ah, _, _)| *ah == hwnd) {
            s
        } else {
            let Some(s) = capture::capture_window(hwnd) else { return false };
            s
        };
        if self.ensure_renderer().is_none() {
            return false;
        }
        // Cancel any previous flight cleanly.
        self.finish_flight(true);

        let edge = current_edge();
        let win_rect = snap.rect;
        self.cache.insert(hwnd, snap.clone());

        let r = self.renderer.as_mut().unwrap();
        if let Err(e) = r.prepare_monitor(mon_rect).and_then(|()| r.upload_texture(snap.width, snap.height, &snap.bgra)) {
            log::warn!("min_anim: prepare/upload failed: {e}");
            if gpu::is_device_lost(&e) {
                self.renderer = None;
            }
            return false;
        }
        let win_local = win_rect.offset_by(mon_rect);
        let icon_local = icon_rect.offset_by(mon_rect);
        math::build_mesh(
            style,
            edge,
            Direction::Minimize,
            win_local,
            icon_local,
            mon_rect.width() as f32,
            mon_rect.height() as f32,
            0.0,
            &mut self.verts,
        );
        if let Err(e) = r.draw_frame(&self.verts) {
            log::warn!("min_anim: initial draw failed: {e}");
            if gpu::is_device_lost(&e) {
                self.renderer = None;
            }
            return false;
        }
        self.calm_window(hwnd, None);
        self.renderer.as_mut().unwrap().show();

        if from_dock_click {
            unsafe {
                let _ = ShowWindowAsync(HWND(hwnd as *mut c_void), SW_MINIMIZE);
            }
        }
        self.flight = Some(ActiveFlight {
            hwnd,
            style,
            edge,
            dir: Direction::Minimize,
            mon_rect,
            win_rect,
            icon_rect,
            started: Instant::now(),
            duration_ms: math::duration_ms(style, Direction::Minimize),
            start_closed: 0.0,
            restored_real: false,
            from_dock_click,
        });
        true
    }

    fn start_restore(&mut self, hwnd: isize, from_dock_click: bool) -> bool {
        let style = current_style();
        if style == Style::Off {
            return false;
        }
        if self.flight.as_ref().is_some_and(|f| f.hwnd == hwnd && f.dir == Direction::Minimize) {
            return self.reverse_current_flight(Direction::Restore);
        }
        if self.is_overlay(hwnd) {
            return false;
        }
        let Some(icon_rect) = dock_target_for(hwnd) else { return false };
        let Some(mon_rect) = monitor_rect_of(hwnd) else { return false };
        let Some(snap) = self.cache.get(hwnd) else { return false };
        if self.ensure_renderer().is_none() {
            return false;
        }
        self.finish_flight(true);

        let edge = current_edge();
        let win_rect = snap.rect;
        let r = self.renderer.as_mut().unwrap();
        if let Err(e) = r.prepare_monitor(mon_rect).and_then(|()| r.upload_texture(snap.width, snap.height, &snap.bgra)) {
            log::warn!("min_anim: restore prepare/upload failed: {e}");
            if gpu::is_device_lost(&e) {
                self.renderer = None;
            }
            return false;
        }
        let win_local = win_rect.offset_by(mon_rect);
        let icon_local = icon_rect.offset_by(mon_rect);
        math::build_mesh(
            style,
            edge,
            Direction::Restore,
            win_local,
            icon_local,
            mon_rect.width() as f32,
            mon_rect.height() as f32,
            1.0,
            &mut self.verts,
        );
        if let Err(e) = r.draw_frame(&self.verts) {
            log::warn!("min_anim: restore draw failed: {e}");
            if gpu::is_device_lost(&e) {
                self.renderer = None;
            }
            return false;
        }
        self.calm_window(hwnd, None);
        self.renderer.as_mut().unwrap().show();

        self.flight = Some(ActiveFlight {
            hwnd,
            style,
            edge,
            dir: Direction::Restore,
            mon_rect,
            win_rect,
            icon_rect,
            started: Instant::now(),
            duration_ms: math::duration_ms(style, Direction::Restore),
            start_closed: 1.0,
            restored_real: !from_dock_click,
            from_dock_click,
        });
        true
    }

    fn arm_window(&mut self, hwnd: isize) {
        if current_style() == Style::Off || self.is_overlay(hwnd) || self.flight.is_some() {
            return;
        }
        // Only pre-arm windows that actually have a visible Dock icon target.
        if dock_target_for(hwnd).is_none() {
            return;
        }
        if unsafe { IsIconic(HWND(hwnd as *mut c_void)).as_bool() } {
            return;
        }
        if let Some(snap) = capture::capture_window(hwnd) {
            let deadline = Instant::now() + ARM_TIMEOUT;
            self.calm_window(hwnd, Some(deadline));
            self.armed = Some((hwnd, snap, deadline));
        }
    }

    fn handle_hook(&mut self, ev: HookEvent) {
        let now = Instant::now();
        match ev {
            HookEvent::MouseDown { x, y } => {
                if let Some(hwnd) = watch::minimize_button_window_at(x, y) {
                    self.arm_window(hwnd);
                }
            }
            HookEvent::WinDown => {
                let fg = unsafe { GetForegroundWindow() }.0 as isize;
                // Win+Down on a maximized window restores rather than minimizes.
                if fg != 0 && unsafe { !IsZoomed(HWND(fg as *mut c_void)).as_bool() } {
                    self.arm_window(fg);
                }
            }
            HookEvent::MinimizeStart(hwnd) => {
                if self.flight.as_ref().is_some_and(|f| f.hwnd == hwnd && f.from_dock_click) {
                    return;
                }
                if self.is_bulk_minimize(now) {
                    self.finish_flight(false);
                    if let Some((ah, _, _)) = self.armed.take() {
                        self.uncalm_window(ah);
                    }
                    return;
                }
                let _ = self.start_minimize(hwnd, false);
            }
            HookEvent::MinimizeEnd(hwnd) => {
                if self.flight.as_ref().is_some_and(|f| f.hwnd == hwnd && f.from_dock_click) {
                    return;
                }
                // External restore (e.g. Alt+Tab): animate only when we have a cached snapshot.
                let _ = self.start_restore(hwnd, false);
            }
            HookEvent::Destroyed(hwnd) => {
                self.cache.remove(hwnd);
                if self.flight.as_ref().is_some_and(|f| f.hwnd == hwnd) {
                    self.finish_flight(false);
                }
                self.calm.untrack(hwnd);
                set_owned(hwnd, false);
            }
        }
    }

    fn tick_flight(&mut self) {
        let Some(ref mut f) = self.flight else { return };
        let now = Instant::now();
        let (closed, done) = f.progress_closed(now);
        let hwnd = f.hwnd;
        let dir = f.dir;
        let style = f.style;
        let edge = f.edge;
        let mon_rect = f.mon_rect;
        let win_local = f.win_rect.offset_by(mon_rect);
        let icon_local = f.icon_rect.offset_by(mon_rect);
        let should_restore = dir == Direction::Restore && f.from_dock_click && !f.restored_real && closed <= 0.12;

        if should_restore {
            f.restored_real = true;
            if crate::desktop::cover::is_raised() {
                crate::desktop::cover::set_raised(false);
                crate::desktop::cover::reinsert_all();
            }
            unsafe {
                let h = HWND(hwnd as *mut c_void);
                let _ = ShowWindowAsync(h, SW_RESTORE);
            }
            crate::window::bring_to_front(hwnd);
        }

        math::build_mesh(
            style,
            edge,
            dir,
            win_local,
            icon_local,
            mon_rect.width() as f32,
            mon_rect.height() as f32,
            closed,
            &mut self.verts,
        );
        let draw_res = self.renderer.as_mut().map(|r| r.draw_frame(&self.verts));
        if let Some(Err(e)) = draw_res {
            log::warn!("min_anim: frame draw failed: {e}");
            if gpu::is_device_lost(&e) {
                self.renderer = None;
            }
            self.finish_flight(true);
            return;
        }
        if done {
            self.finish_flight(true);
            return;
        }
        if let Some(r) = self.renderer.as_mut() {
            r.pace();
        }
    }

    fn shutdown(&mut self) {
        self.finish_flight(true);
        if let Some((ah, _, _)) = self.armed.take() {
            self.uncalm_window(ah);
        }
        for h in self.calm.take_all() {
            watch::set_dwm_transitions_disabled(h, false);
            set_owned(h, false);
        }
        self.cache.clear();
        self.renderer = None;
    }
}

fn engine_loop(rx: Receiver<Cmd>) {
    let mut engine = Engine::new();
    let mut last_prune = Instant::now();
    loop {
        let now = Instant::now();
        engine.uncalm_expired(now);
        if now.duration_since(last_prune) > Duration::from_secs(10) {
            engine.cache.prune_with(|h| unsafe { IsWindow(Some(HWND(h as *mut c_void))).as_bool() });
            last_prune = now;
        }

        if engine.flight.is_some() {
            while let Ok(cmd) = rx.try_recv() {
                if !handle_cmd(&mut engine, cmd) {
                    engine.shutdown();
                    return;
                }
            }
            engine.tick_flight();
        } else {
            let wait = if engine.armed.is_some() {
                Duration::from_millis(50)
            } else {
                Duration::from_secs(5)
            };
            match rx.recv_timeout(wait) {
                Ok(cmd) => {
                    if !handle_cmd(&mut engine, cmd) {
                        engine.shutdown();
                        return;
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    engine.shutdown();
                    return;
                }
            }
        }
    }
}

fn handle_cmd(engine: &mut Engine, cmd: Cmd) -> bool {
    match cmd {
        Cmd::Minimize { hwnd, reply } => {
            let ok = engine.start_minimize(hwnd, true);
            let _ = reply.send(ok);
            true
        }
        Cmd::Restore { hwnd, reply } => {
            let ok = engine.start_restore(hwnd, true);
            let _ = reply.send(ok);
            true
        }
        Cmd::Hook(ev) => {
            engine.handle_hook(ev);
            true
        }
        Cmd::Shutdown => false,
    }
}
