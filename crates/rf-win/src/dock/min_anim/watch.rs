//! Window event hooks and per-window DWM transition calming tracker.
//!
//! All hook callbacks are strictly non-blocking: they only `try_send` compact events
//! to the engine thread (`rf-min-anim`).

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::OnceLock;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crossbeam_channel::Sender;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Dwm::{DWMWA_TRANSITIONS_FORCEDISABLED, DwmSetWindowAttribute};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LWIN, VK_RWIN};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, EVENT_OBJECT_DESTROY, EVENT_SYSTEM_MINIMIZEEND,
    EVENT_SYSTEM_MINIMIZESTART, GetMessageW, KBDLLHOOKSTRUCT, MSG, MSLLHOOKSTRUCT,
    PostThreadMessageW, SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx, WH_KEYBOARD_LL,
    WH_MOUSE_LL, WINEVENT_OUTOFCONTEXT, WM_KEYDOWN, WM_LBUTTONDOWN, WM_QUIT,
};

/// Safety timeout after which a pre-armed window's DWM transition is restored if no minimize arrived.
pub const ARM_TIMEOUT: Duration = Duration::from_millis(600);

/// Events sent from hook callbacks to the engine thread (never blocking inside a hook).
#[derive(Clone, Copy, Debug)]
pub(crate) enum HookEvent {
    MouseDown { x: i32, y: i32 },
    WinDown,
    MinimizeStart(isize),
    MinimizeEnd(isize),
    Destroyed(isize),
}

static HOOK_TX: OnceLock<std::sync::Mutex<Option<Sender<HookEvent>>>> = OnceLock::new();

fn hook_tx() -> &'static std::sync::Mutex<Option<Sender<HookEvent>>> {
    HOOK_TX.get_or_init(|| std::sync::Mutex::new(None))
}

fn send_event(ev: HookEvent) {
    if let Ok(g) = hook_tx().try_lock()
        && let Some(ref tx) = *g
    {
        let _ = tx.try_send(ev);
    }
}

/// Tracks ONLY windows whose `DWMWA_TRANSITIONS_FORCEDISABLED` was turned on by us,
/// ensuring we never overwrite another program's DWM attribute and always clean up.
#[derive(Default)]
pub struct CalmSet {
    windows: HashMap<isize, Option<Instant>>,
}

impl CalmSet {
    pub fn new() -> Self {
        Self::default()
    }

    /// Marks `hwnd` as calmed. `deadline = Some(t)` sets an automatic expiry (used for pre-armed clicks).
    pub fn track(&mut self, hwnd: isize, deadline: Option<Instant>) -> bool {
        let was_tracked = self.windows.contains_key(&hwnd);
        self.windows.insert(hwnd, deadline);
        !was_tracked
    }

    /// Upgrades an armed entry to active flight (no timeout) or checks if already tracked.
    pub fn is_tracked(&self, hwnd: isize) -> bool {
        self.windows.contains_key(&hwnd)
    }

    pub fn untrack(&mut self, hwnd: isize) -> bool {
        self.windows.remove(&hwnd).is_some()
    }

    /// Removes and returns all windows whose pre-arm deadline has passed.
    pub fn take_expired(&mut self, now: Instant) -> Vec<isize> {
        let expired: Vec<isize> = self
            .windows
            .iter()
            .filter_map(|(&h, d)| d.is_some_and(|t| now >= t).then_some(h))
            .collect();
        for &h in &expired {
            self.windows.remove(&h);
        }
        expired
    }

    pub fn take_all(&mut self) -> Vec<isize> {
        self.windows.drain().map(|(h, _)| h).collect()
    }

    pub fn len(&self) -> usize {
        self.windows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.windows.is_empty()
    }
}

/// Sets `DWMWA_TRANSITIONS_FORCEDISABLED` on a single window.
pub(crate) fn set_dwm_transitions_disabled(hwnd: isize, disabled: bool) -> bool {
    let val = u32::from(disabled);
    unsafe {
        DwmSetWindowAttribute(
            HWND(hwnd as *mut c_void),
            DWMWA_TRANSITIONS_FORCEDISABLED,
            &val as *const u32 as *const c_void,
            size_of::<u32>() as u32,
        )
        .is_ok()
    }
}

/// Background thread hosting `SetWinEventHook`, `WH_MOUSE_LL`, and `WH_KEYBOARD_LL`.
pub(crate) struct HookThread {
    tid: u32,
    join: Option<JoinHandle<()>>,
}

impl HookThread {
    pub(crate) fn start(tx: Sender<HookEvent>) -> anyhow::Result<Self> {
        if let Ok(mut g) = hook_tx().lock() {
            *g = Some(tx);
        }
        let (tid_tx, tid_rx) = std::sync::mpsc::channel::<u32>();
        let join = std::thread::Builder::new()
            .name("rf-min-anim-hooks".into())
            .spawn(move || run_hooks(tid_tx))?;
        let tid = tid_rx
            .recv_timeout(Duration::from_secs(3))
            .map_err(|e| anyhow::anyhow!("min_anim hooks thread failed to start: {e}"))?;
        Ok(Self { tid, join: Some(join) })
    }

    pub(crate) fn stop(mut self) {
        if let Ok(mut g) = hook_tx().lock() {
            *g = None;
        }
        unsafe {
            let _ = PostThreadMessageW(self.tid, WM_QUIT, WPARAM(0), LPARAM(0));
        }
        if let Some(j) = self.join.take() {
            let deadline = Instant::now() + Duration::from_secs(2);
            while !j.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            if j.is_finished() {
                let _ = j.join();
            }
        }
    }
}

fn run_hooks(tid_tx: std::sync::mpsc::Sender<u32>) {
    unsafe {
        let tid = GetCurrentThreadId();
        let ev_min = SetWinEventHook(
            EVENT_SYSTEM_MINIMIZESTART,
            EVENT_SYSTEM_MINIMIZEEND,
            None,
            Some(win_event_proc),
            0,
            0,
            WINEVENT_OUTOFCONTEXT,
        );
        let ev_destroy = SetWinEventHook(
            EVENT_OBJECT_DESTROY,
            EVENT_OBJECT_DESTROY,
            None,
            Some(win_event_proc),
            0,
            0,
            WINEVENT_OUTOFCONTEXT,
        );
        let mouse = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), None, 0).ok();
        let kbd = SetWindowsHookExW(WH_KEYBOARD_LL, Some(kbd_proc), None, 0).ok();
        let _ = tid_tx.send(tid);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        if let Some(h) = kbd {
            let _ = UnhookWindowsHookEx(h);
        }
        if let Some(h) = mouse {
            let _ = UnhookWindowsHookEx(h);
        }
        if !ev_destroy.is_invalid() {
            let _ = UnhookWinEvent(ev_destroy);
        }
        if !ev_min.is_invalid() {
            let _ = UnhookWinEvent(ev_min);
        }
    }
}

unsafe extern "system" fn win_event_proc(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    id_object: i32,
    _id_child: i32,
    _tid: u32,
    _time: u32,
) {
    // Only top-level window objects (OBJID_WINDOW == 0).
    if id_object != 0 || hwnd.0.is_null() {
        return;
    }
    let h = hwnd.0 as isize;
    match event {
        EVENT_SYSTEM_MINIMIZESTART => send_event(HookEvent::MinimizeStart(h)),
        EVENT_SYSTEM_MINIMIZEEND => send_event(HookEvent::MinimizeEnd(h)),
        EVENT_OBJECT_DESTROY => send_event(HookEvent::Destroyed(h)),
        _ => {}
    }
}

unsafe extern "system" fn mouse_proc(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if code >= 0 && wp.0 as u32 == WM_LBUTTONDOWN && lp.0 != 0 {
        let info = unsafe { &*(lp.0 as *const MSLLHOOKSTRUCT) };
        send_event(HookEvent::MouseDown { x: info.pt.x, y: info.pt.y });
    }
    unsafe { CallNextHookEx(None, code, wp, lp) }
}

unsafe extern "system" fn kbd_proc(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if code >= 0 && wp.0 as u32 == WM_KEYDOWN && lp.0 != 0 {
        let info = unsafe { &*(lp.0 as *const KBDLLHOOKSTRUCT) };
        // VK_DOWN == 0x28
        if info.vkCode == 0x28 {
            let win_down = unsafe {
                GetAsyncKeyState(VK_LWIN.0 as i32) < 0 || GetAsyncKeyState(VK_RWIN.0 as i32) < 0
            };
            if win_down {
                send_event(HookEvent::WinDown);
            }
        }
    }
    unsafe { CallNextHookEx(None, code, wp, lp) }
}

/// Checks whether screen point `(x, y)` lies on a window's minimize button.
/// Accepts `HTMINBUTTON`, or `HTCLIENT` inside the top-right caption strip for custom-titlebar apps.
/// Explicitly rejects `HTCAPTION`, `HTMAXBUTTON`, and `HTCLOSE`.
pub(crate) fn minimize_button_window_at(x: i32, y: i32) -> Option<isize> {
    use windows::Win32::UI::HiDpi::GetDpiForWindow;
    use windows::Win32::UI::WindowsAndMessaging::{
        GA_ROOT, GetAncestor, HTCLIENT, HTMINBUTTON, SMTO_ABORTIFHUNG, SendMessageTimeoutW,
        WM_NCHITTEST, WindowFromPoint,
    };
    let pt = POINT { x, y };
    let child = unsafe { WindowFromPoint(pt) };
    if child.0.is_null() {
        return None;
    }
    let root = unsafe { GetAncestor(child, GA_ROOT) };
    if root.0.is_null() {
        return None;
    }
    let hwnd = root.0 as isize;
    let lparam = ((y as u16 as usize) << 16) | (x as u16 as usize);
    let mut hit: usize = 0;
    let res = unsafe {
        SendMessageTimeoutW(
            root,
            WM_NCHITTEST,
            WPARAM(0),
            LPARAM(lparam as isize),
            SMTO_ABORTIFHUNG,
            30,
            Some(&mut hit),
        )
    };
    if res.0 == 0 {
        return None;
    }
    let code = hit as i32;
    if code == HTMINBUTTON as i32 {
        return Some(hwnd);
    }
    if code == HTCLIENT as i32 {
        let rect = super::capture::extended_frame_rect(hwnd)?;
        let scale = unsafe { GetDpiForWindow(root) }.max(96) as f32 / 96.0;
        let strip_w = (180.0 * scale) as i32;
        let strip_h = (48.0 * scale) as i32;
        if x >= rect.right - strip_w && x <= rect.right && y >= rect.top && y <= rect.top + strip_h {
            return Some(hwnd);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calm_set_tracks_only_managed_windows_and_expires_armed_entries() {
        let mut set = CalmSet::new();
        let now = Instant::now();
        assert!(set.track(1, Some(now + Duration::from_millis(50))));
        assert!(set.track(2, None));
        assert!(set.is_tracked(1));
        assert!(set.is_tracked(2));
        assert!(!set.is_tracked(3));
        assert!(set.take_expired(now).is_empty());
        assert_eq!(set.take_expired(now + Duration::from_millis(60)), vec![1]);
        assert!(!set.is_tracked(1));
        assert!(set.is_tracked(2));
        assert_eq!(set.take_all(), vec![2]);
        assert!(set.is_empty());
    }
}
