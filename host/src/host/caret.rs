//! Remote text-input caret tracking for clients using local IME pass-through.
//!
//! Runs on its own MTA thread so cross-process UI Automation calls never stall
//! video capture or input injection. Queries Win32 `GetGUIThreadInfo` first
//! (fast path for classic Edit/RichEdit controls) and falls back to Windows
//! UI Automation (`TextPattern2::GetCaretRange`, `TextPattern::GetSelection`,
//! and compact single-line `Edit` bounding boxes for Chromium/Electron/VS Code/
//! Office/UWP). Reports normalised `0..65535` coordinates per active slot.

use std::collections::HashMap;
use std::ffi::c_void;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, RecvTimeoutError};
use nya_proto::pb::{self, cursor_msg::Msg};
use nya_win::desktop::DesktopTracker;
use nya_win::input::DisplayRect;
use windows::Win32::Foundation::{BOOL, POINT};
use windows::Win32::Graphics::Gdi::ClientToScreen;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, SAFEARRAY,
};
use windows::Win32::System::Ole::{
    SafeArrayAccessData, SafeArrayDestroy, SafeArrayGetLBound, SafeArrayGetUBound, SafeArrayUnaccessData,
};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, IUIAutomationTextPattern, IUIAutomationTextPattern2, IUIAutomationTextRange,
    TextUnit_Character, UIA_EditControlTypeId, UIA_TextPattern2Id, UIA_TextPatternId,
};
use windows::Win32::UI::WindowsAndMessaging::{GetGUIThreadInfo, GUITHREADINFO};

use crate::ipc_pb::host_event::Ev;

pub enum CaretCmd {
    SetRect(u32, DisplayRect),
    ClearSlot(u32),
    ClearAll,
    /// Input happened (click/key/text): re-poll soon to catch focus/caret moves.
    Poke,
    Shutdown,
}

const POLL_INTERVAL: Duration = Duration::from_millis(120);
const POKE_DELAY: Duration = Duration::from_millis(35);

pub fn thread(rx: Receiver<CaretCmd>, sink: super::Sink) {
    // UI Automation recommends MTA for client threads to avoid COM deadlocks.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    let uia: Option<IUIAutomation> = unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER).ok() };
    if uia.is_none() {
        tracing::debug!("caret: UI Automation unavailable; using Win32 GetGUIThreadInfo only");
    }

    let mut desktop = DesktopTracker::new();
    let mut last_desktop_sync = Instant::now() - Duration::from_secs(1);
    let mut rects: HashMap<u32, DisplayRect> = HashMap::new();
    let mut last_sent: HashMap<u32, pb::CaretState> = HashMap::new();
    let mut next_poll: Option<Instant> = None;

    loop {
        let first = if rects.is_empty() {
            match rx.recv() {
                Ok(c) => Some(c),
                Err(_) => return,
            }
        } else {
            let now = Instant::now();
            let target = next_poll.unwrap_or(now + POLL_INTERVAL);
            let wait = target.saturating_duration_since(now).min(POLL_INTERVAL);
            match rx.recv_timeout(wait) {
                Ok(c) => Some(c),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => return,
            }
        };

        let mut poked = false;
        for cmd in first.into_iter().chain(rx.try_iter()) {
            match cmd {
                CaretCmd::SetRect(slot, r) => {
                    rects.insert(slot, r);
                    last_sent.remove(&slot);
                    poked = true;
                }
                CaretCmd::ClearSlot(slot) => {
                    rects.remove(&slot);
                    last_sent.remove(&slot);
                }
                CaretCmd::ClearAll => {
                    rects.clear();
                    last_sent.clear();
                    next_poll = None;
                }
                CaretCmd::Poke => {
                    poked = true;
                }
                CaretCmd::Shutdown => return,
            }
        }

        if rects.is_empty() {
            continue;
        }

        let now = Instant::now();
        if poked {
            let soon = now + POKE_DELAY;
            next_poll = Some(next_poll.map_or(soon, |t| t.min(soon)));
            // Wait until the poke deadline unless we are already due to poll.
            if next_poll.is_some_and(|t| t > now) {
                continue;
            }
        }

        if let Some(target) = next_poll {
            if now < target {
                continue;
            }
        }

        if last_desktop_sync.elapsed() > Duration::from_millis(250) {
            let _ = desktop.sync();
            last_desktop_sync = now;
        }

        let caret = query_caret_rect(uia.as_ref());
        for (&slot, &dr) in &rects {
            let state = build_caret_state(slot, dr, caret);
            if last_sent.get(&slot) != Some(&state) {
                last_sent.insert(slot, state);
                sink.send(Ev::Cursor(pb::CursorMsg { msg: Some(Msg::Caret(state)) }));
            }
        }
        next_poll = Some(Instant::now() + POLL_INTERVAL);
    }
}

fn norm(v: f64) -> u32 {
    (v.clamp(0.0, 1.0) * 65535.0).round() as u32
}

fn build_caret_state(slot: u32, dr: DisplayRect, caret: Option<(f64, f64, f64, f64)>) -> pb::CaretState {
    if let Some((x, y, w, h)) = caret {
        if dr.width > 0 && dr.height > 0 {
            let cx = x;
            let cy = y + h * 0.5;
            let left = dr.left as f64;
            let top = dr.top as f64;
            let dw = dr.width as f64;
            let dh = dr.height as f64;
            if cx >= left && cx < left + dw && cy >= top && cy < top + dh {
                return pb::CaretState {
                    visible: true,
                    x: norm((x - left) / dw),
                    y: norm((y - top) / dh),
                    width: norm(w / dw),
                    height: norm(h / dh),
                    slot,
                };
            }
        }
    }
    pb::CaretState { visible: false, x: 0, y: 0, width: 0, height: 0, slot }
}

fn is_sane_caret(x: f64, y: f64, w: f64, h: f64) -> bool {
    if !(x.is_finite() && y.is_finite() && w.is_finite() && h.is_finite()) {
        return false;
    }
    if x == 0.0 && y == 0.0 && w == 0.0 && h == 0.0 {
        return false;
    }
    (4.0..=240.0).contains(&h) && (0.0..=1200.0).contains(&w)
}

fn query_caret_rect(uia: Option<&IUIAutomation>) -> Option<(f64, f64, f64, f64)> {
    // 1. Fast path: classic Win32 caret (Notepad, Edit, RichEdit, Explorer, etc.).
    if let Some(r) = query_win32_caret() {
        return Some(r);
    }
    // 2. Modern apps: Chromium, Edge, VS Code, Electron, Office, UWP, WPF, WinUI.
    if let Some(u) = uia {
        if let Some(r) = query_uia_caret(u) {
            return Some(r);
        }
    }
    None
}

fn query_win32_caret() -> Option<(f64, f64, f64, f64)> {
    unsafe {
        let mut gui = GUITHREADINFO { cbSize: std::mem::size_of::<GUITHREADINFO>() as u32, ..Default::default() };
        GetGUIThreadInfo(0, &mut gui).ok()?;
        if gui.hwndCaret.is_invalid() || gui.rcCaret.bottom <= gui.rcCaret.top {
            return None;
        }
        let mut tl = POINT { x: gui.rcCaret.left, y: gui.rcCaret.top };
        let mut br = POINT { x: gui.rcCaret.right, y: gui.rcCaret.bottom };
        if !ClientToScreen(gui.hwndCaret, &mut tl).as_bool() || !ClientToScreen(gui.hwndCaret, &mut br).as_bool() {
            return None;
        }
        let x = tl.x as f64;
        let y = tl.y as f64;
        let w = (br.x - tl.x).max(0) as f64;
        let h = (br.y - tl.y) as f64;
        is_sane_caret(x, y, w, h).then_some((x, y, w, h))
    }
}

struct SafeArrayGuard(*mut SAFEARRAY);
impl Drop for SafeArrayGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                let _ = SafeArrayDestroy(self.0);
            }
        }
    }
}

fn range_bounding_rect(range: &IUIAutomationTextRange) -> Option<(f64, f64, f64, f64)> {
    unsafe {
        let psa = range.GetBoundingRectangles().ok()?;
        if psa.is_null() {
            return None;
        }
        let _guard = SafeArrayGuard(psa);
        let lbound = SafeArrayGetLBound(psa, 1).ok()?;
        let ubound = SafeArrayGetUBound(psa, 1).ok()?;
        let count = ubound - lbound + 1;
        if count < 4 {
            return None;
        }
        let mut ptr: *mut c_void = std::ptr::null_mut();
        SafeArrayAccessData(psa, &mut ptr).ok()?;
        let slice = std::slice::from_raw_parts(ptr as *const f64, count as usize);
        // Take the last valid quad (for multi-line selections, the caret sits at the end).
        let mut chosen = None;
        for chunk in slice.chunks_exact(4) {
            let (x, y, w, h) = (chunk[0], chunk[1], chunk[2], chunk[3]);
            if is_sane_caret(x, y, w, h) {
                chosen = Some((x, y, w, h));
            }
        }
        let _ = SafeArrayUnaccessData(psa);
        chosen
    }
}

fn caret_from_range(range: &IUIAutomationTextRange, prefer_end_edge: bool) -> Option<(f64, f64, f64, f64)> {
    if let Some((x, y, w, h)) = range_bounding_rect(range) {
        if prefer_end_edge && w > 4.0 {
            return Some((x + w, y, 2.0, h));
        }
        return Some((x, y, w, h));
    }
    // Many Chromium/Electron/WinUI controls return an empty rect for a 0-length
    // range. Expand to the enclosing character, or step back one character.
    unsafe {
        if range.ExpandToEnclosingUnit(TextUnit_Character).is_ok() {
            if let Some((x, y, _w, h)) = range_bounding_rect(range) {
                return Some((x, y, 2.0, h));
            }
        }
        if range.Move(TextUnit_Character, -1).unwrap_or(0) != 0 {
            let _ = range.ExpandToEnclosingUnit(TextUnit_Character);
            if let Some((x, y, w, h)) = range_bounding_rect(range) {
                return Some((x + w, y, 2.0, h));
            }
        }
    }
    None
}

fn query_uia_caret(uia: &IUIAutomation) -> Option<(f64, f64, f64, f64)> {
    unsafe {
        let focused = uia.GetFocusedElement().ok()?;

        // Primary UIA path: TextPattern2::GetCaretRange.
        if let Ok(tp2) = focused.GetCurrentPatternAs::<IUIAutomationTextPattern2>(UIA_TextPattern2Id) {
            let mut active = BOOL(0);
            if let Ok(range) = tp2.GetCaretRange(&mut active) {
                if active.as_bool() {
                    if let Some(r) = caret_from_range(&range, false) {
                        return Some(r);
                    }
                }
            }
        }

        // Secondary UIA path: TextPattern::GetSelection.
        if let Ok(tp) = focused.GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId) {
            if let Ok(sel) = tp.GetSelection() {
                if sel.Length().unwrap_or(0) > 0 {
                    if let Ok(range) = sel.GetElement(0) {
                        if let Some(r) = caret_from_range(&range, true) {
                            return Some(r);
                        }
                    }
                }
            }
        }

        // Fallback only for compact single-line Edit controls (never whole web pages).
        if focused.CurrentControlType().ok() == Some(UIA_EditControlTypeId) {
            if let Ok(r) = focused.CurrentBoundingRectangle() {
                let w = (r.right - r.left) as f64;
                let h = (r.bottom - r.top) as f64;
                if (12.0..=72.0).contains(&h) && w >= 16.0 {
                    let line_h = h.min(24.0);
                    let pad_y = ((h - line_h) * 0.5).max(2.0);
                    return Some((r.left as f64 + 8.0, r.top as f64 + pad_y, 2.0, (h - pad_y * 2.0).max(10.0)));
                }
            }
        }
    }
    None
}
