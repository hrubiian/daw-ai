//! Host-side native window management for CLAP plugin GUIs.
//!
//! On Linux (including GNOME/Wayland via XWayland), most CLAP plugins only
//! support embedded X11 (`is_floating = false`). This module creates a parent
//! X11 window via `x11rb`, synchronizes creation with the X server before
//! `PluginGui::set_parent`, pumps X11/resize/close events, and tears down the
//! plugin GUI before destroying the host window.

use daw_core::audio::clap::ClapHandle;
use std::collections::HashMap;

#[cfg(target_os = "linux")]
mod imp {
    use super::*;
    use std::collections::HashSet;
    use x11rb::connection::Connection;
    use x11rb::properties::WmSizeHints;
    use x11rb::protocol::xproto::{
        AtomEnum, ConfigureWindowAux, ConnectionExt as _, CreateWindowAux, EventMask, PropMode,
        StackMode, WindowClass,
    };
    use x11rb::protocol::Event;
    use x11rb::rust_connection::RustConnection;

    struct Atoms {
        wm_protocols: u32,
        wm_delete_window: u32,
        net_wm_name: u32,
        utf8_string: u32,
    }

    struct X11Context {
        conn: RustConnection,
        root: u32,
        black_pixel: u32,
        atoms: Atoms,
    }

    impl X11Context {
        fn connect() -> Result<Self, String> {
            let (conn, screen_num) = RustConnection::connect(None).map_err(|_| {
                "no X11/XWayland display available (DISPLAY is not set)".to_string()
            })?;
            let screen = &conn.setup().roots[screen_num];
            let root = screen.root;
            let black_pixel = screen.black_pixel;
            let intern = |name: &[u8]| -> Result<u32, String> {
                conn.intern_atom(false, name)
                    .map_err(|e| e.to_string())?
                    .reply()
                    .map(|r| r.atom)
                    .map_err(|e| e.to_string())
            };
            let atoms = Atoms {
                wm_protocols: intern(b"WM_PROTOCOLS")?,
                wm_delete_window: intern(b"WM_DELETE_WINDOW")?,
                net_wm_name: intern(b"_NET_WM_NAME")?,
                utf8_string: intern(b"UTF8_STRING")?,
            };
            Ok(Self {
                conn,
                root,
                black_pixel,
                atoms,
            })
        }
    }

    struct EmbeddedWindow {
        win: u32,
        width: u32,
        height: u32,
        can_resize: bool,
    }

    #[derive(Default)]
    pub struct ClapEditorHost {
        x11: Option<X11Context>,
        windows: HashMap<String, EmbeddedWindow>,
        floating: HashSet<String>,
    }

    impl ClapEditorHost {
        pub fn has_open_editors(&self) -> bool {
            !self.windows.is_empty() || !self.floating.is_empty()
        }

        pub fn is_open(&self, uid: &str) -> bool {
            self.windows.contains_key(uid) || self.floating.contains(uid)
        }

        pub fn open(&mut self, uid: &str, handle: &mut ClapHandle) -> Result<(), String> {
            if let Some(entry) = self.windows.get(uid) {
                if let Some(ctx) = &self.x11 {
                    let _ = ctx.conn.map_window(entry.win);
                    let _ = ctx.conn.configure_window(
                        entry.win,
                        &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
                    );
                    let _ = ctx.conn.flush();
                }
                return Ok(());
            }
            if self.floating.contains(uid) {
                return handle.show_editor();
            }

            if handle.supports_embedded_editor() {
                if self.x11.is_none() {
                    self.x11 = Some(X11Context::connect()?);
                }
                let (width, height, can_resize) = handle.create_embedded_editor()?;
                let win = {
                    let ctx = self.x11.as_ref().expect("just connected");
                    let win = ctx.conn.generate_id().map_err(|e| e.to_string())?;
                    let w16 = u16::try_from(width.clamp(1, u32::from(u16::MAX))).unwrap_or(800);
                    let h16 = u16::try_from(height.clamp(1, u32::from(u16::MAX))).unwrap_or(600);
                    let aux = CreateWindowAux::new()
                        .background_pixel(ctx.black_pixel)
                        .event_mask(EventMask::STRUCTURE_NOTIFY);
                    ctx.conn
                        .create_window(
                            x11rb::COPY_FROM_PARENT as u8,
                            win,
                            ctx.root,
                            0,
                            0,
                            w16,
                            h16,
                            0,
                            WindowClass::INPUT_OUTPUT,
                            x11rb::COPY_FROM_PARENT,
                            &aux,
                        )
                        .map_err(|e| e.to_string())?;

                    let title = format!("daw-ai · {}", handle.name);
                    let _ = ctx.conn.change_property(
                        PropMode::REPLACE,
                        win,
                        AtomEnum::WM_NAME,
                        AtomEnum::STRING,
                        8,
                        title.len() as u32,
                        title.as_bytes(),
                    );
                    let _ = ctx.conn.change_property(
                        PropMode::REPLACE,
                        win,
                        ctx.atoms.net_wm_name,
                        ctx.atoms.utf8_string,
                        8,
                        title.len() as u32,
                        title.as_bytes(),
                    );
                    let proto_bytes = ctx.atoms.wm_delete_window.to_ne_bytes();
                    let _ = ctx.conn.change_property(
                        PropMode::REPLACE,
                        win,
                        ctx.atoms.wm_protocols,
                        AtomEnum::ATOM,
                        32,
                        1,
                        &proto_bytes,
                    );
                    apply_size_hints(&ctx.conn, win, width, height, can_resize);

                    // Flush + synchronous X11 round-trip so the server creates `win`
                    // before the plugin's own Xlib/XCB connection reparents into it.
                    ctx.conn.flush().map_err(|e| e.to_string())?;
                    ctx.conn
                        .get_input_focus()
                        .map_err(|e| e.to_string())?
                        .reply()
                        .map_err(|e| e.to_string())?;
                    win
                };

                if let Err(err) = handle.set_editor_parent_x11(u64::from(win)) {
                    if let Some(ctx) = &self.x11 {
                        let _ = ctx.conn.destroy_window(win);
                        let _ = ctx.conn.flush();
                    }
                    return Err(err);
                }

                if let Some(ctx) = &self.x11 {
                    let _ = ctx.conn.map_window(win);
                    let _ = ctx.conn.flush();
                }
                self.windows.insert(
                    uid.to_string(),
                    EmbeddedWindow {
                        win,
                        width,
                        height,
                        can_resize,
                    },
                );
                Ok(())
            } else if handle.supports_floating_editor() {
                handle.show_editor()?;
                self.floating.insert(uid.to_string());
                Ok(())
            } else {
                Err("plugin has no supported native editor on this desktop".into())
            }
        }

        pub fn close(&mut self, uid: &str, handle: &mut ClapHandle) {
            if let Some(entry) = self.windows.remove(uid) {
                // Always destroy the plugin GUI before destroying its parent window.
                handle.close_editor();
                if let Some(ctx) = &self.x11 {
                    let _ = ctx.conn.destroy_window(entry.win);
                    let _ = ctx.conn.flush();
                }
            } else if self.floating.remove(uid) {
                handle.close_editor();
            }
        }

        pub fn close_all(&mut self, handles: &mut HashMap<String, ClapHandle>) {
            let uids: Vec<String> = self
                .windows
                .keys()
                .chain(self.floating.iter())
                .cloned()
                .collect();
            for uid in uids {
                if let Some(handle) = handles.get_mut(&uid) {
                    self.close(&uid, handle);
                } else if let Some(entry) = self.windows.remove(&uid) {
                    if let Some(ctx) = &self.x11 {
                        let _ = ctx.conn.destroy_window(entry.win);
                        let _ = ctx.conn.flush();
                    }
                } else {
                    self.floating.remove(&uid);
                }
            }
        }

        /// Service X11 window events and plugin-initiated resize requests.
        /// Returns slot UIDs closed during this tick.
        pub fn poll(&mut self, handles: &mut HashMap<String, ClapHandle>) -> Vec<String> {
            let mut closed = Vec::new();
            let mut pending_events = Vec::new();

            if let Some(ctx) = &self.x11 {
                while let Ok(Some(ev)) = ctx.conn.poll_for_event() {
                    pending_events.push(ev);
                }
                let wm_protocols = ctx.atoms.wm_protocols;
                let wm_delete = ctx.atoms.wm_delete_window;

                for ev in pending_events {
                    match ev {
                        Event::ClientMessage(cm)
                            if cm.type_ == wm_protocols
                                && cm.format == 32
                                && cm.data.as_data32()[0] == wm_delete =>
                        {
                            if let Some(uid) = self.uid_for_window(cm.window) {
                                if let Some(handle) = handles.get_mut(&uid) {
                                    self.close(&uid, handle);
                                } else if let Some(entry) = self.windows.remove(&uid) {
                                    if let Some(ctx) = &self.x11 {
                                        let _ = ctx.conn.destroy_window(entry.win);
                                        let _ = ctx.conn.flush();
                                    }
                                }
                                closed.push(uid);
                            }
                        }
                        Event::ConfigureNotify(cn) => {
                            if let Some(uid) = self.uid_for_window(cn.window) {
                                let w = u32::from(cn.width);
                                let h = u32::from(cn.height);
                                let should_resize = self.windows.get(&uid).is_some_and(|e| {
                                    e.can_resize && w > 0 && h > 0 && (w, h) != (e.width, e.height)
                                });
                                if should_resize {
                                    if let Some(handle) = handles.get_mut(&uid) {
                                        let accepted = handle.resize_editor(w, h).unwrap_or((w, h));
                                        if let Some(entry) = self.windows.get_mut(&uid) {
                                            entry.width = accepted.0;
                                            entry.height = accepted.1;
                                        }
                                    }
                                }
                            }
                        }
                        Event::DestroyNotify(dn) => {
                            if let Some(uid) = self.uid_for_window(dn.window) {
                                self.windows.remove(&uid);
                                if let Some(handle) = handles.get_mut(&uid) {
                                    handle.close_editor();
                                }
                                closed.push(uid);
                            }
                        }
                        _ => {}
                    }
                }
            }

            if let Some(ctx) = &self.x11 {
                let mut flushed = false;
                for (uid, entry) in &mut self.windows {
                    if let Some(handle) = handles.get(uid) {
                        if let Some((w, h)) = handle.take_pending_resize() {
                            if w > 0 && h > 0 && (w, h) != (entry.width, entry.height) {
                                entry.width = w;
                                entry.height = h;
                                let _ = ctx.conn.configure_window(
                                    entry.win,
                                    &ConfigureWindowAux::new().width(w).height(h),
                                );
                                apply_size_hints(&ctx.conn, entry.win, w, h, entry.can_resize);
                                flushed = true;
                            }
                        }
                    }
                }
                if flushed {
                    let _ = ctx.conn.flush();
                }
            }

            let closed_floating: Vec<String> = self
                .floating
                .iter()
                .filter(|uid| handles.get(*uid).is_some_and(|h| !h.is_editor_open()))
                .cloned()
                .collect();
            for uid in closed_floating {
                self.floating.remove(&uid);
                closed.push(uid);
            }

            closed
        }

        fn uid_for_window(&self, win: u32) -> Option<String> {
            self.windows
                .iter()
                .find(|(_, entry)| entry.win == win)
                .map(|(uid, _)| uid.clone())
        }
    }

    fn apply_size_hints(
        conn: &RustConnection,
        win: u32,
        width: u32,
        height: u32,
        can_resize: bool,
    ) {
        let w = i32::try_from(width).unwrap_or(800);
        let h = i32::try_from(height).unwrap_or(600);
        let mut hints = WmSizeHints::new();
        if can_resize {
            hints.min_size = Some((200, 120));
        } else {
            hints.min_size = Some((w, h));
            hints.max_size = Some((w, h));
        }
        let _ = hints.set_normal_hints(conn, win);
    }
}

#[cfg(not(target_os = "linux"))]
mod imp {
    use super::*;
    use std::collections::HashSet;

    #[derive(Default)]
    pub struct ClapEditorHost {
        floating: HashSet<String>,
    }

    impl ClapEditorHost {
        pub fn has_open_editors(&self) -> bool {
            !self.floating.is_empty()
        }

        pub fn is_open(&self, uid: &str) -> bool {
            self.floating.contains(uid)
        }

        pub fn open(&mut self, uid: &str, handle: &mut ClapHandle) -> Result<(), String> {
            handle.show_editor()?;
            self.floating.insert(uid.to_string());
            Ok(())
        }

        pub fn close(&mut self, uid: &str, handle: &mut ClapHandle) {
            if self.floating.remove(uid) {
                handle.close_editor();
            }
        }

        pub fn close_all(&mut self, handles: &mut HashMap<String, ClapHandle>) {
            let uids: Vec<String> = self.floating.drain().collect();
            for uid in uids {
                if let Some(handle) = handles.get_mut(&uid) {
                    handle.close_editor();
                }
            }
        }

        pub fn poll(&mut self, handles: &mut HashMap<String, ClapHandle>) -> Vec<String> {
            let closed: Vec<String> = self
                .floating
                .iter()
                .filter(|uid| handles.get(*uid).is_some_and(|h| !h.is_editor_open()))
                .cloned()
                .collect();
            for uid in &closed {
                self.floating.remove(uid);
            }
            closed
        }
    }
}

pub use imp::ClapEditorHost;

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use daw_core::audio::clap::{ClapInstance, ClapSlotSpec};

    #[test]
    #[ignore = "requires an active X11/XWayland DISPLAY and installed Graillon 3 / Surge XT CLAP plugins"]
    fn real_plugins_open_pump_and_close_embedded_x11_editors() {
        let home = std::env::var("HOME").expect("HOME set");
        let candidate_paths = [
            format!("{home}/.clap/Auburn Sounds Graillon 3.clap"),
            "/usr/lib/clap/Surge XT.clap".to_string(),
        ];

        let mut editor_host = ClapEditorHost::default();
        for path in candidate_paths {
            let p = std::path::PathBuf::from(&path);
            if !p.is_file() {
                continue;
            }
            let descs = daw_core::audio::clap::discover_in(&[p]);
            let desc = descs.first().expect("plugin descriptor found");
            eprintln!("Testing X11 editor for {} ({})", desc.name, desc.id);
            let spec = ClapSlotSpec {
                uid: format!("test-{}", desc.id),
                path: desc.path.clone(),
                id: desc.id.clone(),
                state: None,
                params: Vec::new(),
            };
            let mut inst = ClapInstance::from_live_spec(&spec, 48_000).expect("load live spec");
            assert!(inst.handle.has_editor(), "{} should report an editor", desc.id);
            editor_host
                .open(&spec.uid, &mut inst.handle)
                .expect("open embedded X11 editor");
            assert!(editor_host.has_open_editors());
            assert!(editor_host.is_open(&spec.uid));

            let mut proc_ = inst.processor.take().expect("processor");
            let stop_audio = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let stop_flag = std::sync::Arc::clone(&stop_audio);
            let first_param = inst
                .handle
                .param_infos
                .iter()
                .find(|p| !p.readonly)
                .map(|p| (p.id, p.min, p.max));
            let (param_tx, param_rx) = crossbeam_channel::unbounded::<(u32, f64)>();
            let audio_thread = std::thread::spawn(move || {
                let mut l = vec![0.0f32; 256];
                let mut r = vec![0.0f32; 256];
                let mut phase = 0usize;
                while !stop_flag.load(std::sync::atomic::Ordering::Acquire) {
                    while let Ok((id, val)) = param_rx.try_recv() {
                        proc_.queue_param(id, val);
                    }
                    for i in 0..256 {
                        let s = 0.25 * ((phase + i) as f32 * 0.03).sin();
                        l[i] = s;
                        r[i] = s;
                    }
                    phase = phase.wrapping_add(256);
                    proc_.process(&mut l, &mut r);
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                proc_
            });

            let mut handles = HashMap::new();
            handles.insert(spec.uid.clone(), inst.handle);
            for step in 0..25 {
                if let Some((pid, lo, hi)) = first_param {
                    let frac = (step % 10) as f64 / 9.0;
                    let _ = param_tx.send((pid, lo + (hi - lo) * frac));
                }
                let _ = editor_host.poll(&mut handles);
                if let Some(h) = handles.get_mut(&spec.uid) {
                    let _ = h.pump();
                    if step % 5 == 0 {
                        let _ = h.collect_state();
                        let _ = h.snapshot_params();
                    }
                }
                std::thread::sleep(std::time::Duration::from_millis(16));
            }

            stop_audio.store(true, std::sync::atomic::Ordering::Release);
            let proc_ = audio_thread.join().expect("audio thread clean");
            let mut handle = handles.remove(&spec.uid).unwrap();
            editor_host.close(&spec.uid, &mut handle);
            assert!(!editor_host.has_open_editors());
            assert!(!editor_host.is_open(&spec.uid));
            handle.deactivate(proc_);
        }
    }
}
