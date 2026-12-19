//! Several sessions at once (to different hosts), each in its own window or
//! optionally merged into tabs sharing one session window (`tabbed_sessions`).
//!
//! The session state of one connection lives in the `App` fields (the "current"
//! connection, which all session code works on); the others are parked in
//! `App::others` as `Conn`s. Before handling anything for a connection, the
//! app swaps it in (`activate`): window events by window id, session events
//! by the connection id they are tagged with (`Ui::for_conn`), global
//! keyboard and raw mouse input to the focused one.
//!
//! In tabbed mode (`tabbed == true`), the visible active tab holds the shared
//! `(window, renderer, gui, adapter_luid, focused, fullscreen)` while background
//! tabs keep their `Session`s warm on the same `D3dDevice` with `window: None`.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use winit::dpi::LogicalSize;
use winit::event_loop::ActiveEventLoop;
use winit::window::{Window, WindowId};

use super::{device_for_window, extra, hwnd, App};
use crate::config::Defaults;
use crate::input;
use crate::render::Renderer;
use crate::session::Session;
use crate::ui::TabItem;
use nya_ui::Gui;

/// The per-connection session state, as parked while another one is current.
#[derive(Default)]
pub(super) struct Conn {
    pub(super) id: u64,
    pub(super) tabbed: bool,
    pub(super) sd: Defaults,
    pub(super) session_host: String,
    pub(super) window: Option<Arc<Window>>,
    pub(super) renderer: Option<Renderer>,
    pub(super) gui: Option<Gui>,
    pub(super) adapter_luid: u64,
    pub(super) session: Option<Session>,
    pub(super) focused: bool,
    pub(super) fullscreen: bool,
    pub(super) toolbar_open: bool,
    pub(super) cursor_over_ui: bool,
    pub(super) remote_buttons: u8,
    pub(super) ime: crate::ime::LocalIme,
    pub(super) repaint_at: Option<Instant>,
    pub(super) hovering_file: bool,
    pub(super) dropped: Vec<PathBuf>,
    pub(super) vd_resize_at: Option<Instant>,
    pub(super) extras: std::collections::HashMap<WindowId, extra::ExtraWindow>,
    pub(super) open_requests: Vec<u32>,
    pub(super) auto_opened: extra::AutoOpened,
    pub(super) sync_extras: bool,
    pub(super) pending_virtual: Option<u32>,
}

impl Conn {
    fn owns(&self, id: WindowId) -> bool {
        self.window.as_ref().is_some_and(|w| w.id() == id) || self.extras.contains_key(&id)
    }

    fn idle(&self) -> bool {
        self.session.is_none()
    }
}

impl Drop for Conn {
    fn drop(&mut self) {
        if let Some(h) = self.window.as_ref().and_then(|w| hwnd(w)) {
            input::set_extra_window(h, false);
        }
    }
}

impl App {
    /// Exchange the current connection with `c`.
    fn swap_conn(&mut self, c: &mut Conn) {
        use std::mem::swap;
        swap(&mut self.conn_id, &mut c.id);
        swap(&mut self.tabbed, &mut c.tabbed);
        swap(&mut self.sd, &mut c.sd);
        swap(&mut self.session_host, &mut c.session_host);
        swap(&mut self.window, &mut c.window);
        swap(&mut self.renderer, &mut c.renderer);
        swap(&mut self.gui, &mut c.gui);
        swap(&mut self.adapter_luid, &mut c.adapter_luid);
        swap(&mut self.session, &mut c.session);
        swap(&mut self.focused, &mut c.focused);
        swap(&mut self.fullscreen, &mut c.fullscreen);
        swap(&mut self.toolbar_open, &mut c.toolbar_open);
        swap(&mut self.cursor_over_ui, &mut c.cursor_over_ui);
        swap(&mut self.remote_buttons, &mut c.remote_buttons);
        swap(&mut self.ime, &mut c.ime);
        swap(&mut self.repaint_at, &mut c.repaint_at);
        swap(&mut self.hovering_file, &mut c.hovering_file);
        swap(&mut self.dropped, &mut c.dropped);
        swap(&mut self.vd_resize_at, &mut c.vd_resize_at);
        swap(&mut self.extras, &mut c.extras);
        swap(&mut self.open_requests, &mut c.open_requests);
        swap(&mut self.auto_opened, &mut c.auto_opened);
        swap(&mut self.sync_extras, &mut c.sync_extras);
        swap(&mut self.pending_virtual, &mut c.pending_virtual);
    }

    /// Make connection `id` the current one; false if it is gone.
    pub(super) fn activate(&mut self, id: u64) -> bool {
        if self.conn_id == id {
            return true;
        }
        let Some(i) = self.others.iter().position(|c| c.id == id) else { return false };
        let mut c = std::mem::take(&mut self.others[i]);
        self.swap_conn(&mut c);
        self.others[i] = c;
        true
    }

    /// Ids of all connections, the current one first.
    pub(super) fn conn_ids(&self) -> Vec<u64> {
        std::iter::once(self.conn_id).chain(self.others.iter().map(|c| c.id)).collect()
    }

    /// The connection owning this window (session or extra window).
    pub(super) fn conn_of_window(&self, id: WindowId) -> Option<u64> {
        if self.window.as_ref().is_some_and(|w| w.id() == id) || self.extras.contains_key(&id) {
            return Some(self.conn_id);
        }
        self.others.iter().find(|c| c.owns(id)).map(|c| c.id)
    }

    /// Make the connection whose window has the keyboard focus current.
    pub(super) fn activate_focused(&mut self) {
        let focused = |a: &App| a.focused || a.extras.values().any(|w| w.focused());
        if focused(self) {
            return;
        }
        let id = self.others.iter().find(|c| c.focused || c.extras.values().any(|w| w.focused())).map(|c| c.id);
        if let Some(id) = id {
            self.activate(id);
        }
    }

    /// Is any connection in a session?
    pub(super) fn any_session(&self) -> bool {
        self.session.is_some() || self.others.iter().any(|c| c.session.is_some())
    }

    /// Number of active sessions that currently own their own primary OS window.
    pub(super) fn standalone_session_window_count(&self) -> usize {
        let cur = usize::from(self.session.is_some() && self.window.is_some());
        cur + self.others.iter().filter(|c| c.session.is_some() && c.window.is_some()).count()
    }

    /// Active sessions sorted in creation order: `(conn_id, label, session_host, path_short)`.
    pub(super) fn active_session_summaries(&self) -> Vec<(u64, String, String, String)> {
        let mut out = Vec::new();
        if let Some(s) = &self.session {
            out.push((self.conn_id, s.label.clone(), self.session_host.clone(), s.path_short.clone()));
        }
        for c in &self.others {
            if let Some(s) = &c.session {
                out.push((c.id, s.label.clone(), c.session_host.clone(), s.path_short.clone()));
            }
        }
        out.sort_by_key(|x| x.0);
        out
    }

    /// Tabs for the current session window (empty when not tabbed or < 2 tabs).
    pub(super) fn tab_items_for_current(&self) -> Vec<TabItem> {
        if !self.tabbed || self.session.is_none() {
            return Vec::new();
        }
        let mut items = Vec::new();
        if let Some(s) = &self.session {
            items.push(TabItem {
                id: self.conn_id,
                label: s.label.clone(),
                active: true,
            });
        }
        for c in &self.others {
            if c.tabbed {
                if let Some(s) = &c.session {
                    items.push(TabItem {
                        id: c.id,
                        label: s.label.clone(),
                        active: false,
                    });
                }
            }
        }
        items.sort_by_key(|t| t.id);
        items
    }

    /// Find an active connection by `conn_id` string, host address, or saved host lookup.
    pub(super) fn find_conn_by_host(&self, query: &str) -> Option<u64> {
        let q = query.trim();
        if q.is_empty() {
            return None;
        }
        if let Ok(cid) = q.strip_prefix("conn:").unwrap_or(q).parse::<u64>() {
            if (self.session.is_some() && self.conn_id == cid)
                || self.others.iter().any(|c| c.session.is_some() && c.id == cid)
            {
                return Some(cid);
            }
        }
        let canonical = self.cfg.find(q).map(|h| h.address.clone());
        let matches = |host: &str| {
            host.eq_ignore_ascii_case(q)
                || canonical.as_deref().is_some_and(|ca| host.eq_ignore_ascii_case(ca))
        };
        if self.session.is_some() && matches(&self.session_host) {
            return Some(self.conn_id);
        }
        self.others
            .iter()
            .find(|c| c.session.is_some() && matches(&c.session_host))
            .map(|c| c.id)
    }

    /// Ensure only `active_conn_id` pushes local clipboard updates to its remote host.
    pub(super) fn set_exclusive_clip_active(&self, active_conn_id: u64) {
        if let Some(s) = &self.session {
            s.set_clip_active(self.conn_id == active_conn_id);
        }
        for c in &self.others {
            if let Some(s) = &c.session {
                s.set_clip_active(c.id == active_conn_id);
            }
        }
    }

    /// The connection currently holding the shared tab-group window, if any.
    pub(super) fn tab_window_holder_id(&self) -> Option<u64> {
        if self.session.is_some() && self.tabbed && self.window.is_some() {
            return Some(self.conn_id);
        }
        self.others
            .iter()
            .find(|c| c.session.is_some() && c.tabbed && c.window.is_some())
            .map(|c| c.id)
    }

    /// Prepare `self` to host a newly connected session: either attaching as a new tab
    /// to the existing session window (`tabbed_sessions == true`) or activating an idle window.
    pub(super) fn prepare_new_session_slot(&mut self) -> bool {
        if self.cfg.tabbed_sessions {
            let existing_holder = self.tab_window_holder_id().or_else(|| {
                if self.session.is_some() && self.window.is_some() {
                    Some(self.conn_id)
                } else {
                    self.others
                        .iter()
                        .find(|c| c.session.is_some() && c.window.is_some())
                        .map(|c| c.id)
                }
            });
            if let Some(holder_id) = existing_holder {
                if self.activate(holder_id) {
                    self.tabbed = true;
                    if let Some(s) = &self.session {
                        s.release_all();
                        s.set_clip_active(false);
                        if let Some(g) = &s.gamepads {
                            g.set_active(false);
                        }
                    }
                    if self.session.as_ref().is_some_and(|s| s.relative) {
                        self.set_relative(false);
                    }
                    self.remote_buttons = 0;

                    let win = self.window.take();
                    let ren = self.renderer.take();
                    let gui = self.gui.take();
                    let luid = std::mem::replace(&mut self.adapter_luid, 0);
                    let foc = std::mem::replace(&mut self.focused, false);
                    let fs = std::mem::replace(&mut self.fullscreen, false);

                    self.next_conn += 1;
                    let mut fresh = Conn::default();
                    fresh.id = self.next_conn;
                    fresh.tabbed = true;
                    fresh.window = win;
                    fresh.renderer = ren;
                    fresh.gui = gui;
                    fresh.adapter_luid = luid;
                    fresh.focused = foc;
                    fresh.fullscreen = fs;
                    self.swap_conn(&mut fresh);
                    self.others.push(fresh);
                    return true;
                }
            }
        }
        if !self.activate_idle() {
            return false;
        }
        self.tabbed = self.cfg.tabbed_sessions;
        true
    }

    /// Switch the shared tab window to display tabbed session `target_id`.
    pub(super) fn select_tab(&mut self, target_id: u64) -> bool {
        if self.conn_id == target_id && self.window.is_some() {
            if let Some(w) = &self.window {
                w.set_minimized(false);
                w.set_visible(true);
                w.focus_window();
            }
            self.set_exclusive_clip_active(target_id);
            return true;
        }
        let is_valid_target = self
            .others
            .iter()
            .any(|c| c.id == target_id && c.session.is_some() && c.tabbed);
        if !is_valid_target {
            return false;
        }
        let Some(holder_id) = self.tab_window_holder_id() else { return false };
        if holder_id == target_id {
            self.activate(target_id);
            if let Some(w) = &self.window {
                w.set_minimized(false);
                w.set_visible(true);
                w.focus_window();
            }
            self.set_exclusive_clip_active(target_id);
            return true;
        }
        if !self.activate(holder_id) {
            return false;
        }
        if let Some(s) = &self.session {
            s.release_all();
            s.set_clip_active(false);
            if let Some(g) = &s.gamepads {
                g.set_active(false);
            }
        }
        if self.session.as_ref().is_some_and(|s| s.relative) {
            self.set_relative(false);
        }
        self.remote_buttons = 0;

        let win = self.window.take();
        let ren = self.renderer.take();
        let gui = self.gui.take();
        let luid = std::mem::replace(&mut self.adapter_luid, 0);
        let foc = std::mem::replace(&mut self.focused, false);
        let fs = std::mem::replace(&mut self.fullscreen, false);

        if !self.activate(target_id) {
            return false;
        }
        self.window = win;
        self.renderer = ren;
        self.gui = gui;
        self.adapter_luid = luid;
        self.focused = foc;
        self.fullscreen = fs;

        if let Some(dev) = self.renderer.as_ref().map(|r| r.dev.clone()) {
            if let Some(s) = &mut self.session {
                if s.device_luid() != dev.luid {
                    s.current = None;
                    s.set_device(&dev);
                }
            }
        }
        self.set_exclusive_clip_active(target_id);
        if let Some(s) = &self.session {
            if foc {
                input::set_session(Some(s.net_tx.clone()));
                input::set_local_ime(s.local_ime);
                if let Some(g) = &s.gamepads {
                    g.set_active(true);
                }
            }
            if let Some(w) = &self.window {
                w.set_ime_allowed(s.local_ime);
            }
        }
        self.show_remote_cursor();
        self.update_title();
        if self.session.as_ref().is_some_and(|s| s.vd_follow_window) {
            self.vd_resize_at = Some(Instant::now() + Duration::from_millis(250));
        }
        if let Some(w) = &self.window {
            w.set_minimized(false);
            w.set_visible(true);
            w.focus_window();
            w.request_redraw();
        }
        true
    }

    /// Cycle to the next tab in the shared tab window (`Ctrl+Alt+Shift+Tab`).
    pub(super) fn cycle_next_tab(&mut self) {
        let tabs = self.tab_items_for_current();
        if tabs.len() < 2 {
            return;
        }
        let idx = tabs.iter().position(|t| t.active).unwrap_or(0);
        let next_id = tabs[(idx + 1) % tabs.len()].id;
        self.select_tab(next_id);
    }

    /// Focus any active session (whether in a tab or in its own window).
    pub(super) fn focus_conn(&mut self, id: u64) {
        let is_bg_tab = self
            .others
            .iter()
            .any(|c| c.id == id && c.session.is_some() && c.tabbed && c.window.is_none());
        if is_bg_tab {
            self.select_tab(id);
            return;
        }
        if self.activate(id) {
            self.set_exclusive_clip_active(id);
            if let Some(w) = &self.window {
                w.set_minimized(false);
                w.set_visible(true);
                w.focus_window();
                w.request_redraw();
            }
        }
    }

    /// Merge all open independent session windows into a single tabbed window.
    pub(super) fn merge_all_to_tabs(&mut self) {
        let anchor_id = if self.session.is_some() && self.window.is_some() && self.focused {
            Some(self.conn_id)
        } else {
            self.others
                .iter()
                .find(|c| c.session.is_some() && c.window.is_some() && c.focused)
                .map(|c| c.id)
                .or_else(|| {
                    if self.session.is_some() && self.window.is_some() {
                        Some(self.conn_id)
                    } else {
                        self.others
                            .iter()
                            .find(|c| c.session.is_some() && c.window.is_some())
                            .map(|c| c.id)
                    }
                })
        };
        let Some(anchor_id) = anchor_id else { return };
        if !self.activate(anchor_id) {
            return;
        }
        self.tabbed = true;
        let Some(host_dev) = self.renderer.as_ref().map(|r| r.dev.clone()) else { return };

        let other_ids: Vec<u64> = self
            .others
            .iter()
            .filter(|c| c.session.is_some())
            .map(|c| c.id)
            .collect();
        for oid in other_ids {
            if !self.activate(oid) {
                continue;
            }
            if let Some(s) = &self.session {
                s.release_all();
                s.set_clip_active(false);
                if let Some(g) = &s.gamepads {
                    g.set_active(false);
                }
            }
            if self.session.as_ref().is_some_and(|s| s.relative) {
                self.set_relative(false);
            }
            self.remote_buttons = 0;
            if let Some(h) = self.window.as_ref().and_then(|w| hwnd(w)) {
                input::set_extra_window(h, false);
            }
            self.gui = None;
            self.renderer = None;
            self.window = None;
            self.adapter_luid = 0;
            self.focused = false;
            self.fullscreen = false;
            self.tabbed = true;
            if let Some(s) = &mut self.session {
                if s.device_luid() != host_dev.luid {
                    s.current = None;
                    s.set_device(&host_dev);
                }
            }
        }

        self.activate(anchor_id);
        self.set_exclusive_clip_active(anchor_id);
        self.update_title();
        if let Some(w) = &self.window {
            w.set_minimized(false);
            w.set_visible(true);
            w.focus_window();
            w.request_redraw();
        }
    }

    /// Queue every tabbed session to be separated into its own window on the next event-loop tick.
    pub(super) fn schedule_split_all_tabs(&mut self) {
        let mut tabbed_ids = Vec::new();
        if self.session.is_some() && self.tabbed {
            tabbed_ids.push((self.conn_id, self.window.is_some()));
        }
        for c in &self.others {
            if c.session.is_some() && c.tabbed {
                tabbed_ids.push((c.id, c.window.is_some()));
            }
        }
        if tabbed_ids.len() <= 1 {
            for (cid, _) in tabbed_ids {
                if self.activate(cid) {
                    self.tabbed = false;
                }
            }
            return;
        }
        for (cid, has_win) in tabbed_ids {
            if !has_win && !self.pending_unmerge.contains(&cid) {
                self.pending_unmerge.push(cid);
            } else if has_win {
                // Keep the existing window for this tab, just unmark `tabbed` once peers split out.
                if self.activate(cid) {
                    self.tabbed = false;
                }
            }
        }
    }

    /// Detach queued tabbed connections into independent OS windows (`about_to_wait`).
    pub(super) fn process_pending_unmerge(&mut self, el: &ActiveEventLoop) {
        let pending = std::mem::take(&mut self.pending_unmerge);
        for target_id in pending {
            let exists = (self.conn_id == target_id && self.session.is_some())
                || self.others.iter().any(|c| c.id == target_id && c.session.is_some());
            if !exists {
                continue;
            }
            let holds_win = (self.conn_id == target_id && self.window.is_some())
                || self.others.iter().any(|c| c.id == target_id && c.window.is_some());
            if holds_win {
                let bg_peer = if self.conn_id != target_id && self.session.is_some() && self.tabbed && self.window.is_none() {
                    Some(self.conn_id)
                } else {
                    self.others
                        .iter()
                        .find(|c| c.id != target_id && c.session.is_some() && c.tabbed && c.window.is_none())
                        .map(|c| c.id)
                };
                if let Some(bg_id) = bg_peer {
                    self.select_tab(bg_id);
                } else {
                    if self.activate(target_id) {
                        self.tabbed = false;
                        self.request_redraw();
                    }
                    continue;
                }
            }

            if !self.activate(target_id) {
                continue;
            }
            if let Err(e) = self.open_conn_window(el) {
                tracing::error!("detach tab window: {e:#}");
                continue;
            }
            self.tabbed = false;
            if let Some(dev) = self.renderer.as_ref().map(|r| r.dev.clone()) {
                if let Some(s) = &mut self.session {
                    if s.device_luid() != dev.luid {
                        s.current = None;
                        s.set_device(&dev);
                    }
                }
            }
            self.set_exclusive_clip_active(target_id);
            if let Some(w) = &self.window {
                w.set_visible(true);
                w.focus_window();
            }
            self.show_remote_cursor();
            self.update_title();
            self.request_redraw();

            // If only 1 tabbed session remains and global `tabbed_sessions` is off, unmark it too.
            if !self.cfg.tabbed_sessions {
                let remaining_tabs: Vec<u64> = self
                    .conn_ids()
                    .into_iter()
                    .filter(|&cid| {
                        (self.conn_id == cid && self.session.is_some() && self.tabbed)
                            || self.others.iter().any(|c| c.id == cid && c.session.is_some() && c.tabbed)
                    })
                    .collect();
                if remaining_tabs.len() == 1 {
                    if self.activate(remaining_tabs[0]) {
                        self.tabbed = false;
                        self.request_redraw();
                    }
                }
            }
        }
    }

    /// Make an idle connection current (for a session about to start).
    pub(super) fn activate_idle(&mut self) -> bool {
        if self.session.is_none() && self.window.is_some() {
            return true;
        }
        match self.others.iter().find(|c| c.idle() && c.window.is_some()).map(|c| c.id) {
            Some(id) => self.activate(id),
            None => false,
        }
    }

    /// Create a new idle connection (hidden session window) and make it current.
    pub(super) fn new_conn(&mut self, el: &ActiveEventLoop) -> anyhow::Result<()> {
        self.next_conn += 1;
        let mut fresh = Conn::default();
        fresh.id = self.next_conn;
        self.swap_conn(&mut fresh);
        let had_previous = fresh.window.is_some() || fresh.session.is_some();
        if had_previous {
            self.others.push(fresh);
        }
        let r = self.open_conn_window(el);
        if r.is_err() && had_previous {
            // Back to the previous connection; the broken one is dropped.
            let mut prev = self.others.pop().unwrap();
            self.swap_conn(&mut prev);
        }
        r
    }

    pub(super) fn open_conn_window(&mut self, el: &ActiveEventLoop) -> anyhow::Result<()> {
        use winit::platform::windows::WindowAttributesExtWindows;
        let attrs = Window::default_attributes()
            .with_class_name(input::SESSION_CLASS)
            .with_window_icon(super::app_icon())
            .with_title("NyaRemoteControl")
            .with_inner_size(LogicalSize::new(1280.0, 800.0))
            .with_min_inner_size(LogicalSize::new(640.0, 480.0))
            .with_visible(false);
        let window = Arc::new(el.create_window(attrs).map_err(|e| anyhow::anyhow!("无法创建窗口：{e}"))?);
        self.window = Some(window.clone());
        let dev = device_for_window(&window).map_err(|e| anyhow::anyhow!("无法创建 D3D11 设备：{e:#}"))?;
        self.create_renderer(dev).map_err(|e| anyhow::anyhow!("无法初始化渲染：{e:#}"))?;
        tracing::info!("session window {} on adapter luid {:#x}", self.conn_id, self.adapter_luid);
        if let Some(h) = hwnd(&window) {
            // The keyboard hook takes keys for any of our session windows.
            if self.hook_installed {
                input::set_extra_window(h, true);
            } else {
                input::install(h, self.ui_tx.clone());
                self.hook_installed = true;
            }
        }
        Ok(())
    }

    /// Keep exactly one idle connection ready (create one, drop surplus or windowless dead slots).
    pub(super) fn keep_one_idle(&mut self, el: &ActiveEventLoop) {
        let current_idle = self.session.is_none() && self.window.is_some();
        let mut idle = usize::from(current_idle);
        self.others.retain(|c| {
            if c.idle() {
                if c.window.is_none() {
                    return false;
                }
                idle += 1;
                idle == 1
            } else {
                true
            }
        });
        if idle == 0 {
            if let Err(e) = self.new_conn(el) {
                tracing::error!("{e:#}");
            }
        }
    }
}
