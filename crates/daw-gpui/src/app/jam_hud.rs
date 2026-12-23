//! Non-focus-stealing Live MCP Mode status and expandable Live Log bar.
//!
//! Reads live MCP/chat activity and armed guitar clock lock directly from
//! `daw_io::session::LiveSession` with zero extra sockets and zero keyboard focus.

use super::theme::{self, Theme};
use super::{trunc, DawView, METER_WARN, ON_CLIP, RECORD};
use daw_core::audio::input::RecordPhase;
use daw_core::session::LiveClockSnapshot;
use daw_io::session::{LiveActivityEntry, LiveSession};
use gpui::{
    div, prelude::*, px, rgb, Context, ParentElement, SharedString, StatefulInteractiveElement,
    Styled,
};
use std::path::Path;

const LIVE_OK: u32 = 0x6cc18e;
const CHAT_ACCENT: u32 = 0x5a9bd4;
const HORIZON_ACCENT: u32 = 0xa97fd0;

pub(super) const JAM_HUD_COMPACT_H: f32 = 26.;
pub(super) const JAM_HUD_EXPANDED_H: f32 = 152.;

/// Host-side live status passed from `DawView` so the Live Log bar displays
/// all live DAW settings, armed input, and MCP connection state in one place.
pub(super) struct JamHudHostInfo<'a> {
    pub live_session_active: bool,
    pub session_socket: Option<&'a Path>,
    pub jam_hot_reload: bool,
    pub playing: bool,
    pub current_bar: u32,
    pub bpm: f64,
    pub key: &'a str,
    pub scale: &'a str,
    pub time_signature: [u8; 2],
    pub loop_label: Option<String>,
    pub revision: Option<u64>,
    pub input_phase: RecordPhase,
    pub armed_track_name: Option<&'a str>,
    pub armed_input_label: Option<String>,
}

/// Live MCP Log bar state mirrored directly from `LiveSession`.
pub struct JamHudState {
    /// `None` = auto (opens once an MCP client interacts if `auto_open` is true),
    /// `Some(true)` = pinned open, `Some(false)` = hidden by user until toggled back on.
    user_visibility: Option<bool>,
    auto_open: bool,
    compact: bool,
    mcp_active: bool,
    seen_version: u64,
    live_clock: Option<LiveClockSnapshot>,
    entries: Vec<LiveActivityEntry>,
}

impl Default for JamHudState {
    fn default() -> Self {
        Self {
            user_visibility: None,
            auto_open: true,
            compact: false,
            mcp_active: false,
            seen_version: 0,
            live_clock: None,
            entries: Vec::new(),
        }
    }
}

impl JamHudState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_auto_open(&mut self, enabled: bool) {
        self.auto_open = enabled;
    }

    pub fn set_compact(&mut self, compact: bool) {
        self.compact = compact;
    }

    pub fn is_active(&self) -> bool {
        self.mcp_active || !self.entries.is_empty()
    }

    pub fn is_visible(&self) -> bool {
        match self.user_visibility {
            Some(v) => v,
            None => self.auto_open && self.is_active(),
        }
    }

    pub fn panel_height(&self) -> f32 {
        if !self.is_visible() {
            0.
        } else if self.compact {
            JAM_HUD_COMPACT_H
        } else {
            JAM_HUD_EXPANDED_H
        }
    }

    pub fn toggle_panel(&mut self) {
        let next = !self.is_visible();
        self.user_visibility = Some(next);
        if next {
            self.compact = false;
        }
    }

    pub fn set_hidden(&mut self) {
        self.user_visibility = Some(false);
    }

    pub fn toggle_compact(&mut self) {
        self.compact = !self.compact;
    }

    pub fn latest_chat(&self) -> Option<&str> {
        self.entries
            .iter()
            .find(|e| e.kind.eq_ignore_ascii_case("CHAT"))
            .map(|e| e.text.as_str())
    }

    pub fn latest_error(&self) -> Option<&str> {
        self.entries.first().and_then(|e| {
            e.kind
                .eq_ignore_ascii_case("ERR")
                .then_some(e.text.as_str())
        })
    }

    /// Poll `LiveSession` for new MCP/chat activity and live guitar clock lock.
    /// Returns `true` only when visible state changed so idle frames do zero work.
    pub fn poll_session(&mut self, session: Option<&LiveSession>) -> bool {
        let Some(session) = session else {
            let had = self.mcp_active || !self.entries.is_empty() || self.live_clock.is_some();
            self.mcp_active = false;
            self.entries.clear();
            self.live_clock = None;
            return had;
        };

        let mut changed = false;
        let mcp_now = session.last_mcp_activity_ms() > 0;
        if mcp_now != self.mcp_active {
            self.mcp_active = mcp_now;
            changed = true;
        }

        let ver = session.live_activity_version();
        if ver != self.seen_version {
            self.seen_version = ver;
            self.entries = session.live_activity();
            changed = true;
        }

        let next_clock = session.live_clock();
        if clock_display_changed(self.live_clock.as_ref(), next_clock.as_ref()) {
            self.live_clock = next_clock;
            changed = true;
        }
        changed
    }

    /// Passive Live MCP Log panel: registers zero keyboard focus or key handlers so
    /// Space/Esc/transport shortcuts stay on `DawView::root_focus`.
    pub(super) fn render_panel(
        &self,
        theme: Theme,
        accent: u32,
        host: &JamHudHostInfo<'_>,
        cx: &mut Context<DawView>,
    ) -> Option<gpui::Div> {
        if !self.is_visible() {
            return None;
        }

        let (live_label, live_bg, live_fg) = if host.live_session_active {
            ("LIVE · ON", LIVE_OK, theme::contrast_text(LIVE_OK))
        } else {
            ("LIVE · OFF", theme.panel_alt, theme.text_dim)
        };

        let (mcp_label, mcp_bg, mcp_fg) = if !host.live_session_active {
            ("MCP · OFF", theme.panel_alt, theme.text_dim)
        } else if self.mcp_active {
            ("MCP · ACTIVE", accent, theme::contrast_text(accent))
        } else {
            ("MCP · READY", theme.panel_alt, theme.text)
        };

        let (input_label, input_bg, input_fg) = match host.input_phase {
            RecordPhase::Recording | RecordPhase::AwaitingRoll => (
                match host.armed_track_name {
                    Some(t) => format!("IN · REC ({})", trunc(t, 14)),
                    None => "IN · REC".into(),
                },
                RECORD,
                ON_CLIP,
            ),
            RecordPhase::Armed => (
                match host.armed_track_name {
                    Some(t) => format!("IN · ARMED ({})", trunc(t, 14)),
                    None => "IN · ARMED".into(),
                },
                METER_WARN,
                theme::contrast_text(METER_WARN),
            ),
            RecordPhase::Idle => ("IN · IDLE".into(), theme.panel_alt, theme.text_dim),
        };

        let (clock_label, clock_fg) = match &self.live_clock {
            Some(c) if c.locked => {
                let bpm = c.bpm.unwrap_or(host.bpm);
                let pct = (c.confidence * 100.0).round() as u32;
                (format!("CLOCK · LOCK {bpm:.0} BPM ({pct}%)"), theme.playhead)
            }
            Some(_) => ("CLOCK · LISTENING".into(), theme.text),
            None => ("CLOCK · —".into(), theme.text_dim),
        };

        let bar_rev = match host.revision {
            Some(r) => format!("Bar {} · {:.0} BPM · r{r}", host.current_bar, host.bpm),
            None => format!("Bar {} · {:.0} BPM", host.current_bar, host.bpm),
        };

        let header = div()
            .h(px(JAM_HUD_COMPACT_H))
            .px_2()
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap_2()
            .bg(rgb(theme.panel))
            .text_size(px(11.))
            .line_height(px(16.))
            .text_color(rgb(theme.text_dim))
            .child(pill(live_label, live_bg, live_fg))
            .child(pill(mcp_label, mcp_bg, mcp_fg))
            .child(pill(input_label, input_bg, input_fg))
            .child(pill(clock_label, theme.panel_alt, clock_fg))
            .child(
                div()
                    .flex_shrink_0()
                    .font_family("monospace")
                    .text_color(rgb(theme.text))
                    .whitespace_nowrap()
                    .child(SharedString::from(bar_rev)),
            )
            .children(self.latest_chat().map(|chat| {
                div()
                    .min_w_0()
                    .flex_1()
                    .truncate()
                    .text_color(rgb(theme.text))
                    .child(SharedString::from(format!("Chat: “{}”", trunc(chat, 96))))
            }))
            .children(self.latest_chat().is_none().then(|| div().flex_1()))
            .children(self.latest_error().map(|err| {
                pill(format!("⚠ {}", trunc(err, 42)), RECORD, ON_CLIP)
            }))
            .child(
                div()
                    .id("jam-hud-clear")
                    .px_1()
                    .rounded_sm()
                    .flex_shrink_0()
                    .cursor_pointer()
                    .bg(rgb(theme.panel_alt))
                    .text_color(rgb(theme.text_dim))
                    .hover(|s| s.text_color(rgb(theme.text)))
                    .on_click(cx.listener(|this, _, _, cx| {
                        if let Some(session) = &this.host.session {
                            session.clear_live_activity();
                            this.jam_hud.poll_session(Some(session));
                        }
                        cx.notify();
                    }))
                    .child("Clear"),
            )
            .child(
                div()
                    .id("jam-hud-size")
                    .px_1()
                    .rounded_sm()
                    .flex_shrink_0()
                    .cursor_pointer()
                    .bg(rgb(theme.panel_alt))
                    .text_color(rgb(theme.text_dim))
                    .hover(|s| s.text_color(rgb(theme.text)))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.jam_hud.toggle_compact();
                        cx.notify();
                    }))
                    .child(if self.compact { "Expand" } else { "Compact" }),
            )
            .child(
                div()
                    .id("jam-hud-hide")
                    .px_1()
                    .rounded_sm()
                    .flex_shrink_0()
                    .cursor_pointer()
                    .bg(rgb(theme.panel_alt))
                    .text_color(rgb(theme.text_dim))
                    .hover(|s| s.text_color(rgb(theme.text)))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.jam_hud.set_hidden();
                        cx.notify();
                    }))
                    .child("×"),
            );

        if self.compact {
            return Some(
                div()
                    .h(px(JAM_HUD_COMPACT_H))
                    .flex_shrink_0()
                    .flex()
                    .flex_col()
                    .bg(rgb(theme.panel))
                    .border_t_1()
                    .border_color(rgb(theme.border))
                    .child(header),
            );
        }

        let settings_items = self.settings_chips(host);
        let settings_row = div()
            .id("jam-hud-settings")
            .h(px(24.))
            .px_2()
            .flex_shrink_0()
            .overflow_x_scroll()
            .flex()
            .items_center()
            .gap_2()
            .bg(rgb(theme.bg))
            .border_t_1()
            .border_color(rgb(theme.border))
            .text_size(px(11.))
            .line_height(px(16.))
            .children(settings_items.into_iter().map(|(label, value, highlight)| {
                div()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap_1()
                    .whitespace_nowrap()
                    .child(
                        div()
                            .text_color(rgb(theme.text_dim))
                            .child(SharedString::from(format!("{label}:"))),
                    )
                    .child(
                        div()
                            .font_family("monospace")
                            .text_color(rgb(if highlight { theme.text } else { theme.text_dim }))
                            .child(SharedString::from(value)),
                    )
            }));

        let log_body = div()
            .id("jam-hud-log")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .px_2()
            .py_1()
            .flex()
            .flex_col()
            .gap(px(2.))
            .bg(rgb(theme.bg))
            .border_t_1()
            .border_color(rgb(theme.border))
            .text_size(px(11.))
            .line_height(px(16.))
            .children(if self.entries.is_empty() {
                vec![div()
                    .text_color(rgb(theme.text_dim))
                    .child(SharedString::from(self.empty_log_hint(host)))]
            } else {
                self.entries
                    .iter()
                    .map(|entry| render_log_entry(entry, theme, accent))
                    .collect()
            });

        Some(
            div()
                .h(px(JAM_HUD_EXPANDED_H))
                .flex_shrink_0()
                .flex()
                .flex_col()
                .bg(rgb(theme.panel))
                .border_t_1()
                .border_color(rgb(theme.border))
                .child(header)
                .child(settings_row)
                .child(log_body),
        )
    }

    fn settings_chips(&self, host: &JamHudHostInfo<'_>) -> Vec<(&'static str, String, bool)> {
        let mut chips = Vec::new();
        chips.push((
            "Transport",
            if host.playing { "Rolling" } else { "Stopped" }.into(),
            host.playing,
        ));
        chips.push((
            "Key",
            format!(
                "{} {} · {}/{}",
                host.key, host.scale, host.time_signature[0], host.time_signature[1]
            ),
            true,
        ));
        chips.push((
            "Loop",
            host.loop_label.clone().unwrap_or_else(|| "Off".into()),
            host.loop_label.is_some(),
        ));
        if let Some(ref c) = self.live_clock {
            chips.push((
                "Feel",
                format!("{} / {} ({} kHz)", c.feel, c.density, c.sample_rate / 1000),
                c.locked,
            ));
        }
        if let Some(ref input_label) = host.armed_input_label {
            chips.push(("Input", trunc(input_label, 34), true));
        } else {
            chips.push((
                "Input",
                "Unarmed (click ⏺ Rec on Audio track)".into(),
                false,
            ));
        }
        chips.push((
            "Hot-Reload",
            if host.jam_hot_reload { "ON" } else { "OFF" }.into(),
            host.jam_hot_reload,
        ));
        chips.push(("Bridge", "daw-mcp --live".into(), self.mcp_active));
        if let Some(sock) = host.session_socket {
            let short = sock
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| sock.display().to_string());
            chips.push(("Socket", short, true));
        }
        chips
    }

    fn empty_log_hint(&self, host: &JamHudHostInfo<'_>) -> String {
        if !host.live_session_active {
            "Live session socket is inactive.".into()
        } else if self.mcp_active {
            "MCP chat connected — tell Antigravity, Claude, or ChatGPT what to change and live edits will stream here.".into()
        } else {
            "Live MCP socket ready — connect Antigravity, Claude, or ChatGPT via `daw-mcp --live` and talk to the chat to jam live.".into()
        }
    }
}

fn clock_display_changed(
    prev: Option<&LiveClockSnapshot>,
    next: Option<&LiveClockSnapshot>,
) -> bool {
    match (prev, next) {
        (None, None) => false,
        (Some(_), None) | (None, Some(_)) => true,
        (Some(a), Some(b)) => {
            a.locked != b.locked
                || a.feel != b.feel
                || a.density != b.density
                || ((a.confidence - b.confidence).abs() >= 0.05)
                || match (a.bpm, b.bpm) {
                    (Some(x), Some(y)) => (x - y).abs() >= 0.5,
                    (None, None) => false,
                    _ => true,
                }
        }
    }
}

fn pill(label: impl Into<SharedString>, bg: u32, fg: u32) -> gpui::Div {
    div()
        .px_1()
        .rounded_sm()
        .flex_shrink_0()
        .bg(rgb(bg))
        .text_color(rgb(fg))
        .whitespace_nowrap()
        .child(label.into())
}

fn render_log_entry(entry: &LiveActivityEntry, theme: Theme, accent: u32) -> gpui::Div {
    let (badge_bg, badge_fg, text_color) = match entry.kind.as_str() {
        "CHAT" => (CHAT_ACCENT, theme::contrast_text(CHAT_ACCENT), theme.text),
        "HORIZON" => (HORIZON_ACCENT, theme::contrast_text(HORIZON_ACCENT), theme.text),
        "EDIT" => (LIVE_OK, theme::contrast_text(LIVE_OK), theme.text),
        "REC" => (RECORD, ON_CLIP, theme.text),
        "SAVE" => (accent, theme::contrast_text(accent), theme.text),
        "ERR" => (RECORD, ON_CLIP, RECORD),
        _ => (theme.panel_alt, theme.text, theme.text_dim),
    };

    div()
        .w_full()
        .flex()
        .items_center()
        .gap_2()
        .child(
            div()
                .w(px(28.))
                .flex_shrink_0()
                .font_family("monospace")
                .text_color(rgb(theme.text_dim))
                .child(SharedString::from(format!("#{}", entry.seq))),
        )
        .child(pill(entry.kind.clone(), badge_bg, badge_fg))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_color(rgb(text_color))
                .child(SharedString::from(trunc(&entry.text, 180))),
        )
        .children(entry.detail.as_deref().map(|detail| {
            div()
                .flex_shrink_0()
                .font_family("monospace")
                .text_color(rgb(theme.text_dim))
                .whitespace_nowrap()
                .child(SharedString::from(trunc(detail, 48)))
        }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{DawView, Host};
    use daw_core::project::Project;
    use daw_core::session::{Command, Edit, Request, PROTOCOL_VERSION};

    #[cfg(unix)]
    #[test]
    fn jam_hud_mirrors_live_session_activity_and_toggles() {
        let dir = std::env::temp_dir().join(format!(
            "daw-gpui-live-hud-{}-{}",
            std::process::id(),
            daw_io::session::operation_id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("hud-live.sock");
        let (live, _rx) =
            LiveSession::start_headless(Project::default_project(), None, sock.clone()).unwrap();

        let mut hud = JamHudState::new();
        assert!(!hud.is_active());
        assert!(!hud.is_visible());
        assert_eq!(hud.panel_height(), 0.);
        assert!(!hud.poll_session(Some(&live)));

        let _ = daw_io::session::call(
            &sock,
            &Request {
                version: PROTOCOL_VERSION,
                operation_id: "chat-1".into(),
                expected_revision: None,
                expected_document_generation: None,
                command: Command::LogLiveActivity {
                    kind: "CHAT".into(),
                    text: "make the drums half-time".into(),
                    detail: Some("jam_horizon_edit".into()),
                },
            },
        )
        .unwrap();
        let _ = daw_io::session::call(
            &sock,
            &Request {
                version: PROTOCOL_VERSION,
                operation_id: "edit-1".into(),
                expected_revision: Some(0),
                expected_document_generation: Some(1),
                command: Command::Batch {
                    label: "Half-time drums".into(),
                    edits: vec![Edit::Tempo { bpm: 108.0 }],
                },
            },
        )
        .unwrap();

        assert!(hud.poll_session(Some(&live)));
        assert!(hud.is_active());
        assert!(hud.is_visible());
        assert_eq!(hud.panel_height(), JAM_HUD_EXPANDED_H);
        assert_eq!(hud.latest_chat(), Some("make the drums half-time"));

        hud.toggle_compact();
        assert_eq!(hud.panel_height(), JAM_HUD_COMPACT_H);
        hud.set_hidden();
        assert!(!hud.is_visible());
        assert_eq!(hud.panel_height(), 0.);
        hud.toggle_panel();
        assert!(hud.is_visible());
        assert_eq!(hud.panel_height(), JAM_HUD_EXPANDED_H);

        live.clear_live_activity();
        assert!(hud.poll_session(Some(&live)));
        assert_eq!(hud.latest_chat(), None);
        drop(live);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui::test]
    fn jam_hud_strip_never_steals_transport_focus(cx: &mut gpui::TestAppContext) {
        let (host, _commands, _audio) = Host::headless();
        let (view, cx) = cx.add_window_view(|window, cx| {
            let mut v = DawView::new(host, Project::default_project(), None, String::new(), cx);
            v.sf2_missing = false;
            v.root_focus.focus(window);
            v
        });
        cx.run_until_parked();
        view.read_with(cx, |v, _| assert!(!v.jam_hud.is_visible()));

        view.update(cx, |v, cx| {
            v.jam_hud.toggle_panel();
            assert!(v.jam_hud.is_visible());
            cx.notify();
        });
        cx.run_until_parked();

        // Space must still toggle transport playback with the expanded Live Log open.
        cx.simulate_keystrokes("space");
        view.read_with(cx, |v, _| assert!(v.playing));
        cx.simulate_keystrokes("space");
        view.read_with(cx, |v, _| assert!(!v.playing));
    }
}
