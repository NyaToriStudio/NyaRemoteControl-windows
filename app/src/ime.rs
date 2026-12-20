//! Local Windows IME direct pass-through (`本机输入法直传`).
//!
//! When enabled, the low-level keyboard hook lets normal keys reach the session
//! window so Windows TSF/IMM32 handles composition locally. This module:
//! - suppresses physical keyDown/keyUp for keys consumed by the IME
//!   (`NamedKey::Process` and keys while composing), preventing Backspace/Esc
//!   from leaking into the remote input box;
//! - forwards committed Unicode text (`Ime::Commit` and printable non-shortcut
//!   `KeyEvent::text`) as `InputMsg::Text(TextInput)`;
//! - positions the Windows IME candidate window via `Window::set_ime_cursor_area`
//!   using the host-reported `CaretState` (falling back to last mouse click,
//!   last pointer position, or window bottom-center);
//! - tracks the live `Ime::Preedit` text so `ui.rs` can render a crisp inline
//!   preview pill (winit intentionally hides the default OS composition box).

use std::collections::HashSet;

use nya_proto::pb::{self, input_msg::Ev};
use winit::dpi::{PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, Ime, KeyEvent};
use winit::keyboard::{Key, KeyCode, ModifiersState, NamedKey, PhysicalKey};
use winit::window::Window;

use crate::render::fit;
use crate::session::Session;

#[derive(Default)]
pub struct LocalIme {
    /// True while Windows IME composition is active.
    pub composing: bool,
    /// Active preedit text from `Ime::Preedit` (rendered by egui overlay).
    pub preedit: String,
    /// Optional byte cursor range inside `preedit`.
    pub cursor: Option<(usize, usize)>,
    /// Physical keys whose `Pressed` event was consumed by local IME / `TextInput`,
    /// so their matching `Released` event is suppressed instead of leaking keyUp.
    suppressed_keys: HashSet<PhysicalKey>,
    /// Last left-click position in client physical pixels (fallback anchor).
    pub last_click: Option<(f64, f64)>,
    /// Last pointer position in client physical pixels (secondary fallback anchor).
    pub last_cursor: Option<(f64, f64)>,
    /// Latest physical cursor area `(x, y, w, h)` applied to `set_ime_cursor_area`.
    pub anchor: Option<(f64, f64, f64, f64)>,
}

impl LocalIme {
    /// Clear transient composition and key-suppression state (on focus loss,
    /// mouse click, toggle off, or session switch).
    pub fn reset(&mut self) {
        self.composing = false;
        self.preedit.clear();
        self.cursor = None;
        self.suppressed_keys.clear();
    }

    /// Clear active preedit preview on pointer click without wiping `last_click`.
    pub fn on_click(&mut self) {
        self.last_click = self.last_cursor;
        if self.composing || !self.preedit.is_empty() {
            self.composing = false;
            self.preedit.clear();
            self.cursor = None;
        }
    }

    /// Update the OS IME candidate anchor via `Window::set_ime_cursor_area`.
    /// Priority: remote host `CaretState` -> last mouse click -> last pointer -> bottom-center.
    pub fn sync_cursor_area(
        &mut self,
        window: &Window,
        win_w: u32,
        win_h: u32,
        video_size: Option<(u32, u32)>,
        caret: Option<&pb::CaretState>,
    ) {
        if win_w < 32 || win_h < 32 {
            return;
        }
        let (raw_x, raw_y, raw_w, raw_h) = if let (Some(ct), Some((vw, vh))) = (caret.filter(|c| c.visible), video_size) {
            let r = fit(win_w, win_h, vw, vh);
            if r.w > 16.0 && r.h > 16.0 {
                let x = r.x + (ct.x.min(65535) as f64 / 65535.0) * r.w;
                let y = r.y + (ct.y.min(65535) as f64 / 65535.0) * r.h;
                let w = ((ct.width.min(65535) as f64 / 65535.0) * r.w).max(2.0).min(r.w);
                let h = ((ct.height.min(65535) as f64 / 65535.0) * r.h).clamp(16.0, 64.0);
                (x, y, w, h)
            } else {
                self.fallback_anchor(win_w, win_h)
            }
        } else {
            self.fallback_anchor(win_w, win_h)
        };

        let max_x = (win_w as f64 - 10.0).max(8.0);
        let max_y = (win_h as f64 - raw_h - 8.0).max(8.0);
        let x = raw_x.clamp(8.0, max_x);
        let y = raw_y.clamp(8.0, max_y);
        self.anchor = Some((x, y, raw_w, raw_h));

        window.set_ime_cursor_area(
            PhysicalPosition::new(x.round() as i32, y.round() as i32),
            PhysicalSize::new(raw_w.round().max(2.0) as u32, raw_h.round().max(16.0) as u32),
        );
    }

    fn fallback_anchor(&self, win_w: u32, win_h: u32) -> (f64, f64, f64, f64) {
        if let Some((px, py)) = self.last_click.or(self.last_cursor) {
            (px, (py - 12.0).max(8.0), 2.0, 22.0)
        } else {
            ((win_w as f64 * 0.5 - 60.0).max(8.0), (win_h as f64 - 104.0).max(8.0), 120.0, 24.0)
        }
    }

    /// Process a `WindowEvent::Ime`. Returns `true` when the overlay should repaint.
    pub fn handle_ime_event(
        &mut self,
        ime: &Ime,
        session: &Session,
        window: &Window,
        win_w: u32,
        win_h: u32,
        video_size: Option<(u32, u32)>,
        caret: Option<&pb::CaretState>,
    ) -> bool {
        match ime {
            Ime::Enabled => {
                self.composing = true;
                self.sync_cursor_area(window, win_w, win_h, video_size, caret);
                false
            }
            Ime::Preedit(text, cursor) => {
                let changed = self.preedit != *text || self.cursor != *cursor;
                self.composing = !text.is_empty();
                self.preedit.clone_from(text);
                self.cursor = *cursor;
                self.sync_cursor_area(window, win_w, win_h, video_size, caret);
                changed
            }
            Ime::Commit(text) => {
                let had_preedit = !self.preedit.is_empty();
                self.composing = false;
                self.preedit.clear();
                self.cursor = None;
                if !text.is_empty() {
                    session.send_input(Ev::Text(pb::TextInput { text: text.clone() }));
                }
                had_preedit
            }
            Ime::Disabled => {
                let had_preedit = !self.preedit.is_empty();
                self.composing = false;
                self.preedit.clear();
                self.cursor = None;
                had_preedit
            }
        }
    }

    /// Filter a `WindowEvent::KeyboardInput` while local IME pass-through is active.
    /// Returns `true` if the key was consumed by local IME / sent as `Ev::Text`
    /// (caller must NOT forward the physical scancode).
    pub fn handle_key(&mut self, event: &KeyEvent, mods: ModifiersState, session: &Session) -> bool {
        let is_process = matches!(event.logical_key, Key::Named(NamedKey::Process));
        match event.state {
            ElementState::Released => {
                if self.suppressed_keys.remove(&event.physical_key) {
                    return true;
                }
                if self.composing || is_process {
                    return true;
                }
                false
            }
            ElementState::Pressed => {
                if is_process || self.composing {
                    self.suppressed_keys.insert(event.physical_key);
                    return true;
                }
                let shortcut_mod = mods.control_key() || mods.alt_key() || mods.super_key();
                if !shortcut_mod {
                    if let Some(txt) = event.text.as_deref() {
                        // Uncomposed plain Space (" ") must travel as a physical Space scancode
                        // rather than Unicode text (VK_PACKET) so space-based shortcuts (video
                        // play/pause, hold-for-2x, pan/hand tool, page scroll) keep working.
                        let is_plain_space = txt == " "
                            && (matches!(event.logical_key, Key::Named(NamedKey::Space))
                                || matches!(event.physical_key, PhysicalKey::Code(KeyCode::Space)));
                        if !txt.is_empty() && !is_plain_space && !txt.chars().any(|c| c.is_control()) {
                            session.send_input(Ev::Text(pb::TextInput { text: txt.to_owned() }));
                            self.suppressed_keys.insert(event.physical_key);
                            return true;
                        }
                    }
                }
                // Key will be forwarded as a physical scancode: clear any stale suppression
                // (e.g. held Backspace transitioning out of IME) so keyUp is paired cleanly.
                self.suppressed_keys.remove(&event.physical_key);
                false
            }
        }
    }

    /// Active preedit snapshot for `ui.rs`: `(text, cursor, logical_x, logical_y)`.
    pub fn preedit_overlay(&self, scale_factor: f64) -> Option<(&str, Option<(usize, usize)>, f32, f32)> {
        if self.preedit.is_empty() {
            return None;
        }
        let scale = scale_factor.max(0.5);
        let (ax, ay) = self.anchor.map(|(x, y, _, _)| (x, y)).unwrap_or((16.0, 16.0));
        Some((&self.preedit, self.cursor, (ax / scale) as f32, (ay / scale) as f32))
    }
}
