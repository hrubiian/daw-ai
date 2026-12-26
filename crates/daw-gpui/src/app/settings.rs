//! Separate categorized Settings window (`Ctrl+,` or Settings button).
//!
//! Opens a single reusable GPUI window with left-sidebar categories:
//! Appearance · Audio · MCP Configuration · MIDI · Plugins · Assets.

use super::*;
use daw_core::audio::input::InputChannels;
use daw_core::audio::monitor::BUFFER_CHOICES;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsTab {
    Appearance,
    Audio,
    Mcp,
    Midi,
    Plugins,
    Assets,
}

impl SettingsTab {
    const ALL: [SettingsTab; 6] = [
        SettingsTab::Appearance,
        SettingsTab::Audio,
        SettingsTab::Mcp,
        SettingsTab::Midi,
        SettingsTab::Plugins,
        SettingsTab::Assets,
    ];

    fn label(self) -> &'static str {
        match self {
            SettingsTab::Appearance => "Appearance",
            SettingsTab::Audio => "Audio",
            SettingsTab::Mcp => "MCP Configuration",
            SettingsTab::Midi => "MIDI",
            SettingsTab::Plugins => "Plugins",
            SettingsTab::Assets => "Assets",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum McpClientPreset {
    Antigravity,
    ClaudeDesktop,
    ClaudeCode,
    ChatGpt,
}

impl McpClientPreset {
    const ALL: [McpClientPreset; 4] = [
        McpClientPreset::Antigravity,
        McpClientPreset::ClaudeDesktop,
        McpClientPreset::ClaudeCode,
        McpClientPreset::ChatGpt,
    ];

    fn label(self) -> &'static str {
        match self {
            McpClientPreset::Antigravity => "Antigravity",
            McpClientPreset::ClaudeDesktop => "Claude Desktop",
            McpClientPreset::ClaudeCode => "Claude Code / Codex",
            McpClientPreset::ChatGpt => "ChatGPT",
        }
    }

    fn config_hint(self) -> &'static str {
        match self {
            McpClientPreset::Antigravity => "Paste into ~/.gemini/config/mcp_config.json, then refresh MCP Servers.",
            McpClientPreset::ClaudeDesktop => "Paste into Claude Desktop's claude_desktop_config.json and restart Claude.",
            McpClientPreset::ClaudeCode => "Claude Code: save as .mcp.json in your project root (the daw-ai repo has one). Codex: add it to ~/.codex/config.toml.",
            McpClientPreset::ChatGpt => "Add as a local Stdio MCP server in ChatGPT Desktop MCP settings.",
        }
    }

    fn server_key(self) -> &'static str {
        match self {
            McpClientPreset::Antigravity => "daw-mcp",
            _ => "daw",
        }
    }
}

pub(super) struct SettingsWindow {
    owner: gpui::WeakEntity<DawView>,
    active_tab: SettingsTab,
    mcp_preset: McpClientPreset,
    _subscriptions: Vec<gpui::Subscription>,
}

impl SettingsWindow {
    fn new(
        owner: gpui::Entity<DawView>,
        initial_tab: SettingsTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let subscriptions = vec![
            cx.observe(&owner, |_, _, cx| cx.notify()),
            cx.observe_release_in(&owner, window, |_, _, w, _| w.remove_window()),
        ];
        Self {
            owner: owner.downgrade(),
            active_tab: initial_tab,
            mcp_preset: McpClientPreset::Antigravity,
            _subscriptions: subscriptions,
        }
    }

    pub(super) fn select_tab(&mut self, tab: SettingsTab) {
        self.active_tab = tab;
    }

    fn update_owner(
        &self,
        cx: &mut Context<Self>,
        f: impl FnOnce(&mut DawView, &mut Context<DawView>),
    ) {
        let _ = self.owner.update(cx, |owner, cx| {
            f(owner, cx);
            cx.notify();
        });
        cx.notify();
    }

    fn mcp_config_json(preset: McpClientPreset) -> Result<(String, String), String> {
        let binary = std::env::current_exe()
            .map_err(|e| e.to_string())?
            .with_file_name("daw-mcp");
        let binary_str = binary.display().to_string();
        let json = serde_json::to_string_pretty(&serde_json::json!({
            "mcpServers": {
                preset.server_key(): {
                    "command": binary_str,
                    "args": ["--live"]
                }
            }
        }))
        .map_err(|e| e.to_string())?;
        Ok((json, if binary.is_file() { binary_str } else { String::new() }))
    }

    fn render_appearance(
        &self,
        owner_entity: &gpui::Entity<DawView>,
        theme: Theme,
        accent: u32,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let (accent_idx, light_theme, track_h, auto_open, compact_log) = {
            let owner = owner_entity.read(cx);
            (
                owner.st.accent_idx,
                owner.config.light_theme,
                owner.st.default_track_h,
                owner.config.auto_open_live_log,
                owner.config.compact_live_log,
            )
        };
        let swatch_row = div()
            .flex()
            .gap_2()
            .children(theme.accents.iter().enumerate().map(|(i, &c)| {
                let selected = accent_idx == i;
                div()
                    .id(SharedString::from(format!("settings-acc-{i}")))
                    .w(px(24.))
                    .h(px(24.))
                    .rounded_md()
                    .bg(rgb(c))
                    .cursor_pointer()
                    .border_2()
                    .border_color(rgb(if selected { theme.text } else { theme.panel }))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.update_owner(cx, |owner, _| {
                            owner.st.accent_idx = i;
                            owner.config.accent_idx = i;
                            let _ = owner.config.save();
                        });
                    }))
            }));

        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(section_heading("Theme & Accent", theme))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .children(
                        [("settings-theme-dark", "Dark", false), ("settings-theme-light", "Light", true)]
                            .into_iter()
                            .map(|(id, label, light)| {
                                theme
                                    .cell_btn(id, label, light_theme == light, accent)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.update_owner(cx, |owner, _| {
                                            if owner.config.light_theme != light {
                                                owner.config.light_theme = light;
                                                let _ = owner.config.save();
                                            }
                                        });
                                    }))
                            }),
                    ),
            )
            .child(swatch_row)
            .child(section_heading("Arrangement & Live Log", theme))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().text_color(rgb(theme.text_dim)).child("Default track height:"))
                    .child(
                        theme
                            .cell_btn("settings-th-down", "−", false, theme.panel_alt)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.update_owner(cx, |owner, _| {
                                    let next = (owner.st.default_track_h - 12.).clamp(44., 200.);
                                    owner.st.default_track_h = next;
                                    owner.config.default_track_height = next;
                                    let _ = owner.config.save();
                                });
                            })),
                    )
                    .child(
                        div()
                            .min_w(px(56.))
                            .font_family("monospace")
                            .text_center()
                            .child(format!("{track_h:.0} px")),
                    )
                    .child(
                        theme
                            .cell_btn("settings-th-up", "+", false, theme.panel_alt)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.update_owner(cx, |owner, _| {
                                    let next = (owner.st.default_track_h + 12.).clamp(44., 200.);
                                    owner.st.default_track_h = next;
                                    owner.config.default_track_height = next;
                                    let _ = owner.config.save();
                                });
                            })),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        theme
                            .cell_btn(
                                "settings-auto-live-log",
                                if auto_open {
                                    "✓ Auto-open Live Log on MCP"
                                } else {
                                    "Auto-open Live Log on MCP"
                                },
                                auto_open,
                                accent,
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.update_owner(cx, |owner, _| {
                                    owner.config.auto_open_live_log = !owner.config.auto_open_live_log;
                                    owner.jam_hud.set_auto_open(owner.config.auto_open_live_log);
                                    let _ = owner.config.save();
                                });
                            })),
                    )
                    .child(
                        theme
                            .cell_btn(
                                "settings-compact-live-log",
                                if compact_log {
                                    "✓ Compact Live Log by default"
                                } else {
                                    "Compact Live Log by default"
                                },
                                compact_log,
                                accent,
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.update_owner(cx, |owner, _| {
                                    owner.config.compact_live_log = !owner.config.compact_live_log;
                                    owner.jam_hud.set_compact(owner.config.compact_live_log);
                                    let _ = owner.config.save();
                                });
                            })),
                    ),
            )
            .child(section_heading("About", theme))
            .child(
                div()
                    .font_family("monospace")
                    .text_color(rgb(theme.text_dim))
                    .child(concat!(
                        "daw-ai ",
                        env!("CARGO_PKG_VERSION"),
                        " · rev ",
                        env!("DAW_BUILD_REVISION")
                    )),
            )
    }

    fn render_audio(
        &self,
        owner_entity: &gpui::Entity<DawView>,
        theme: Theme,
        accent: u32,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let (sr, cur_buf, cur_dev, cur_ch, devices, count_in_bars, latency_trim_ms, metronome) = {
            let owner = owner_entity.read(cx);
            (
                owner.host.sample_rate.load(Ordering::Relaxed),
                owner.config.guitar.buffer_frames,
                owner.config.input_device.clone(),
                owner.config.input_channels,
                owner.input_devices.clone(),
                owner.config.count_in_bars,
                owner.config.latency_trim_ms,
                owner.st.project.project.metronome,
            )
        };
        let dev_channels = cur_dev
            .as_deref()
            .and_then(|name| devices.iter().find(|d| d.name == name))
            .or_else(|| devices.first())
            .map(|d| d.channels)
            .unwrap_or(2)
            .max(1);
        let mut ch_choices: Vec<(InputChannels, String)> = (0..dev_channels.min(8))
            .map(|c| (InputChannels::Mono(c), format!("Mono {}", c + 1)))
            .collect();
        if dev_channels >= 2 {
            ch_choices.push((InputChannels::Stereo(0, 1), "Stereo 1–2".into()));
        }
        if dev_channels >= 4 {
            ch_choices.push((InputChannels::Stereo(2, 3), "Stereo 3–4".into()));
        }

        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(section_heading("Audio Engine & Input", theme))
                    .child(
                        theme
                            .cell_btn("settings-refresh-audio", "Refresh devices", false, theme.panel_alt)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.update_owner(cx, |owner, _| owner.scan_input_devices());
                            })),
                    ),
            )
            .child(
                div()
                    .font_family("monospace")
                    .text_color(rgb(theme.text_dim))
                    .child(if sr > 0 {
                        format!("Output sample rate: {sr} Hz")
                    } else {
                        "Output sample rate: unavailable".into()
                    }),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().text_color(rgb(theme.text_dim)).child("Monitor buffer:"))
                    .children(BUFFER_CHOICES.into_iter().map(|frames| {
                        theme
                            .cell_btn(
                                SharedString::from(format!("settings-buf-{frames}")),
                                format!("{frames}"),
                                cur_buf == frames,
                                accent,
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.update_owner(cx, |owner, _| {
                                    owner.config.guitar.buffer_frames = frames;
                                    let _ = owner.config.save();
                                });
                            }))
                    })),
            )
            .child(section_heading("Input Device", theme))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_1()
                    .child(
                        theme
                            .cell_btn("settings-in-default", "System default", cur_dev.is_none(), accent)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.update_owner(cx, |owner, _| {
                                    owner.set_default_input(None, InputChannels::Mono(0));
                                });
                            })),
                    )
                    .children(
                        devices
                            .iter()
                            .filter(|d| d.name != "default")
                            .enumerate()
                            .map(|(i, d)| {
                                let name = d.name.clone();
                                let sel = cur_dev.as_deref() == Some(name.as_str());
                                theme
                                    .cell_btn(
                                        SharedString::from(format!("settings-in-dev-{i}")),
                                        format!("{} ({}ch)", trunc(&name, 34), d.channels),
                                        sel,
                                        accent,
                                    )
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let name = name.clone();
                                        this.update_owner(cx, |owner, _| {
                                            owner.set_default_input(Some(name), InputChannels::Mono(0));
                                        });
                                    }))
                            }),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .flex_wrap()
                    .gap_1()
                    .child(div().text_color(rgb(theme.text_dim)).mr_1().child("Default channel:"))
                    .children(ch_choices.into_iter().enumerate().map(|(i, (ch, label))| {
                        theme
                            .cell_btn(
                                SharedString::from(format!("settings-in-ch-{i}")),
                                label,
                                cur_ch == ch,
                                accent,
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.update_owner(cx, |owner, _| {
                                    let dev = owner.config.input_device.clone();
                                    owner.set_default_input(dev, ch);
                                });
                            }))
                    })),
            )
            .child(section_heading("Recording Defaults", theme))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().text_color(rgb(theme.text_dim)).child("Count-in bars:"))
                    .children([0u8, 1, 2, 4].into_iter().map(|bars| {
                        theme
                            .cell_btn(
                                SharedString::from(format!("settings-ci-{bars}")),
                                if bars == 0 { "Off".into() } else { format!("{bars}") },
                                count_in_bars == bars,
                                accent,
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.update_owner(cx, |owner, _| {
                                    owner.config.count_in_bars = bars;
                                    let _ = owner.config.save();
                                });
                            }))
                    })),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().text_color(rgb(theme.text_dim)).child("Latency trim:"))
                    .child(
                        theme
                            .cell_btn("settings-lat-down", "−2 ms", false, theme.panel_alt)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.update_owner(cx, |owner, _| {
                                    owner.config.latency_trim_ms =
                                        (owner.config.latency_trim_ms - 2.0).clamp(0.0, 200.0);
                                    owner.host.recording.set_latency_trim_ms(owner.config.latency_trim_ms);
                                    let _ = owner.config.save();
                                });
                            })),
                    )
                    .child(
                        div()
                            .min_w(px(64.))
                            .font_family("monospace")
                            .text_center()
                            .child(format!("{latency_trim_ms:.0} ms")),
                    )
                    .child(
                        theme
                            .cell_btn("settings-lat-up", "+2 ms", false, theme.panel_alt)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.update_owner(cx, |owner, _| {
                                    owner.config.latency_trim_ms =
                                        (owner.config.latency_trim_ms + 2.0).clamp(0.0, 200.0);
                                    owner.host.recording.set_latency_trim_ms(owner.config.latency_trim_ms);
                                    let _ = owner.config.save();
                                });
                            })),
                    )
                    .child(
                        theme
                            .cell_btn(
                                "settings-metronome",
                                if metronome {
                                    "✓ Metronome"
                                } else {
                                    "Metronome"
                                },
                                metronome,
                                accent,
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.update_owner(cx, |owner, _| {
                                    owner.st.project.project.metronome = !owner.st.project.project.metronome;
                                    let enabled = owner.st.project.project.metronome;
                                    let _ = owner.send_command(SequencerCommand::SetMetronome(enabled));
                                    owner.push_live();
                                });
                            })),
                    ),
            )
    }

    fn render_mcp(
        &self,
        owner_entity: &gpui::Entity<DawView>,
        theme: Theme,
        accent: u32,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let preset = self.mcp_preset;
        let (has_session, session_status, jam_mode) = {
            let owner = owner_entity.read(cx);
            (
                owner.host.session.is_some(),
                owner
                    .host
                    .session
                    .as_ref()
                    .map(|s| format!("LIVE · {}", s.socket.display()))
                    .unwrap_or_else(|| "Live session unavailable".into()),
                owner.st.jam_mode,
            )
        };
        let (snippet, bin_found) = match Self::mcp_config_json(preset) {
            Ok((j, found)) => (j, !found.is_empty()),
            Err(e) => (format!("Error resolving daw-mcp path: {e}"), false),
        };

        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(section_heading("Live MCP Bridge (Antigravity / Claude / ChatGPT)", theme))
            .child(
                div()
                    .p_2()
                    .rounded_md()
                    .bg(rgb(theme.panel))
                    .border_1()
                    .border_color(rgb(theme.border))
                    .font_family("monospace")
                    .text_size(px(11.))
                    .text_color(rgb(if has_session {
                        theme.text
                    } else {
                        theme.text_dim
                    }))
                    .child(session_status),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_1()
                    .children(McpClientPreset::ALL.into_iter().map(|p| {
                        theme
                            .cell_btn(
                                SharedString::from(format!("mcp-preset-{}", p.label())),
                                p.label(),
                                preset == p,
                                accent,
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.mcp_preset = p;
                                cx.notify();
                            }))
                    })),
            )
            .child(div().text_color(rgb(theme.text_dim)).child(preset.config_hint()))
            .child(
                div()
                    .p_3()
                    .rounded_md()
                    .bg(rgb(theme.panel))
                    .border_1()
                    .border_color(rgb(theme.border))
                    .font_family("monospace")
                    .text_size(px(11.))
                    .text_color(rgb(theme.text))
                    .child(SharedString::from(snippet.clone())),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        theme
                            .cell_btn("copy-agent-config", "Copy MCP Configuration", true, accent)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let json = snippet.clone();
                                cx.write_to_clipboard(gpui::ClipboardItem::new_string(json));
                                this.update_owner(cx, |owner, _| {
                                    owner.st.set_status("MCP configuration copied to clipboard");
                                });
                            })),
                    )
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(rgb(if bin_found { theme.text_dim } else { METER_WARN }))
                            .child(if bin_found {
                                "daw-mcp binary found beside daw-ai"
                            } else {
                                "⚠ daw-mcp is not beside daw-ai. Build it with `cargo build -p daw-mcp`"
                            }),
                    ),
            )
            .child(section_heading("File Sync (Optional)", theme))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        theme
                            .cell_btn(
                                "settings-watch-file",
                                if jam_mode {
                                    "✓ Watch external .daw.json edits on disk"
                                } else {
                                    "Watch external .daw.json edits on disk"
                                },
                                jam_mode,
                                accent,
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.update_owner(cx, |owner, _| owner.st.toggle_jam());
                            })),
                    )
                    .children(has_session.then(|| {
                        theme
                            .cell_btn("settings-sync-session", "Sync Session Now", false, theme.panel_alt)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.update_owner(cx, |owner, _| owner.reconcile_session());
                            }))
                    })),
            )
    }

    fn render_midi(
        &self,
        owner_entity: &gpui::Entity<DawView>,
        theme: Theme,
        accent: u32,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let (ports, cur, target) = {
            let owner = owner_entity.read(cx);
            let target = owner
                .st
                .project
                .tracks
                .iter()
                .find(|t| Some(t.id.as_str()) == owner.midi_track.as_deref())
                .map(|t| t.name.clone())
                .unwrap_or_else(|| "No instrument track".into());
            (owner.midi_ports.clone(), owner.host.midi_device.clone(), target)
        };

        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(section_heading("MIDI Input Devices", theme))
                    .child(
                        theme
                            .cell_btn("settings-refresh-midi", "Refresh MIDI ports", false, theme.panel_alt)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.update_owner(cx, |owner, _| owner.scan_input_devices());
                            })),
                    ),
            )
            .child(
                div()
                    .text_color(rgb(theme.text_dim))
                    .child(format!("Current device: {}  ·  Target track: {target}", cur.as_deref().unwrap_or("None"))),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .children(if ports.is_empty() {
                        vec![div()
                            .text_color(rgb(theme.text_dim))
                            .child("No MIDI input ports detected. Plug in a controller and click Refresh.")]
                    } else {
                        ports
                            .into_iter()
                            .enumerate()
                            .map(|(i, port)| {
                                let active = cur.as_deref() == Some(port.as_str());
                                theme
                                    .cell_btn(
                                        SharedString::from(format!("settings-midi-port-{i}")),
                                        port,
                                        active,
                                        accent,
                                    )
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.update_owner(cx, |owner, _| {
                                            if owner.host.set_midi_port(i) {
                                                owner.host.enable_keylab_controls();
                                            } else {
                                                owner.st.set_status("Could not open that MIDI port.");
                                            }
                                        });
                                    }))
                                    .into_any_element()
                            })
                            .map(|el| div().child(el))
                            .collect()
                    }),
            )
    }

    fn render_plugins(
        &self,
        owner_entity: &gpui::Entity<DawView>,
        theme: Theme,
        accent: u32,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let (count, custom_dirs) = {
            let owner = owner_entity.read(cx);
            (owner.st.clap_plugins.len(), owner.config.plugin_dirs.clone())
        };
        let default_dirs = [
            "/usr/lib/clap",
            "~/.clap",
            "~/.local/share/daw-ai/flow-plugins",
        ];

        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(section_heading("CLAP & Flow Music Plugins", theme))
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .child(
                                theme
                                    .cell_btn("settings-rescan-plugins", "Rescan Plugins", false, accent)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.update_owner(cx, |owner, _| {
                                            owner.start_clap_scan();
                                            owner.st.set_status("Rescanning CLAP & Flow plugins…");
                                        });
                                    })),
                            )
                            .child(
                                theme
                                    .cell_btn("settings-import-fmx", "Import .fmx…", false, theme.panel_alt)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.update_owner(cx, |owner, _| owner.import_plugin_dialog());
                                    })),
                            ),
                    ),
            )
            .child(
                div()
                    .text_color(rgb(theme.text_dim))
                    .child(format!("Discovered plugins: {count}")),
            )
            .child(section_heading("Default Scan Folders", theme))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .children(default_dirs.into_iter().map(|d| {
                        div()
                            .font_family("monospace")
                            .text_size(px(11.))
                            .text_color(rgb(theme.text_dim))
                            .child(d)
                    })),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(section_heading("Custom Plugin Folders", theme))
                    .child(
                        theme
                            .cell_btn("settings-add-plugin-dir", "+ Add Folder…", false, theme.panel_alt)
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(folder) = rfd::FileDialog::new()
                                    .set_title("Select CLAP / Flow plugin folder")
                                    .pick_folder()
                                {
                                    let path_str = folder.display().to_string();
                                    this.update_owner(cx, |owner, _| {
                                        if !owner.config.plugin_dirs.contains(&path_str) {
                                            owner.config.plugin_dirs.push(path_str);
                                            let _ = owner.config.save();
                                            owner.start_clap_scan();
                                        }
                                    });
                                }
                            })),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .children(if custom_dirs.is_empty() {
                        vec![div()
                            .text_color(rgb(theme.text_dim))
                            .child("No custom plugin folders configured.")]
                    } else {
                        custom_dirs
                            .into_iter()
                            .enumerate()
                            .map(|(i, dir_path)| {
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .px_2()
                                    .py_1()
                                    .rounded_sm()
                                    .bg(rgb(theme.panel))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .truncate()
                                            .font_family("monospace")
                                            .text_size(px(11.))
                                            .child(dir_path),
                                    )
                                    .child(
                                        theme
                                            .cell_btn(
                                                SharedString::from(format!("settings-rm-pdir-{i}")),
                                                "Remove",
                                                false,
                                                theme.panel_alt,
                                            )
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.update_owner(cx, |owner, _| {
                                                    if i < owner.config.plugin_dirs.len() {
                                                        owner.config.plugin_dirs.remove(i);
                                                        let _ = owner.config.save();
                                                    }
                                                });
                                            })),
                                    )
                            })
                            .collect()
                    }),
            )
    }

    fn render_assets(
        &self,
        owner_entity: &gpui::Entity<DawView>,
        theme: Theme,
        _accent: u32,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let (sf2_display, assets_display, exports_display) = {
            let owner = owner_entity.read(cx);
            (
                owner
                    .config
                    .soundfont_path
                    .clone()
                    .unwrap_or_else(|| "assets/GeneralUser.sf2 (bundled default)".into()),
                owner
                    .config
                    .assets_dir
                    .clone()
                    .unwrap_or_else(|| "assets/ (bundled default)".into()),
                owner
                    .config
                    .exports_dir
                    .clone()
                    .unwrap_or_else(|| "Project folder / renders/ (default)".into()),
            )
        };

        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(section_heading("Default SoundFont (.sf2)", theme))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .px_2()
                            .py_1()
                            .rounded_sm()
                            .bg(rgb(theme.panel))
                            .font_family("monospace")
                            .text_size(px(11.))
                            .child(sf2_display),
                    )
                    .child(
                        theme
                            .cell_btn("settings-pick-sf2", "Browse…", false, theme.panel_alt)
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(file) = rfd::FileDialog::new()
                                    .set_title("Choose default SoundFont (.sf2)")
                                    .add_filter("SoundFont", &["sf2", "SF2"])
                                    .pick_file()
                                {
                                    let path_str = file.display().to_string();
                                    this.update_owner(cx, |owner, _| {
                                        owner.config.soundfont_path = Some(path_str);
                                        let _ = owner.config.save();
                                        owner.st.set_status("Default SoundFont saved. Restart daw-ai to use it.");
                                    });
                                }
                            })),
                    )
                    .child(
                        theme
                            .cell_btn("settings-reset-sf2", "Reset", false, theme.panel_alt)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.update_owner(cx, |owner, _| {
                                    owner.config.soundfont_path = None;
                                    let _ = owner.config.save();
                                    owner.st.set_status("Default SoundFont reset. Restart daw-ai to use it.");
                                });
                            })),
                    ),
            )
            .child(section_heading("Samples / SFZ / IR Assets Folder", theme))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .px_2()
                            .py_1()
                            .rounded_sm()
                            .bg(rgb(theme.panel))
                            .font_family("monospace")
                            .text_size(px(11.))
                            .child(assets_display),
                    )
                    .child(
                        theme
                            .cell_btn("settings-pick-assets", "Browse…", false, theme.panel_alt)
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(dir) = rfd::FileDialog::new()
                                    .set_title("Choose Samples / SFZ / IR Assets Folder")
                                    .pick_folder()
                                {
                                    let path_str = dir.display().to_string();
                                    this.update_owner(cx, |owner, _| {
                                        owner.config.assets_dir = Some(path_str);
                                        let _ = owner.config.save();
                                    });
                                }
                            })),
                    )
                    .child(
                        theme
                            .cell_btn("settings-clear-assets", "Reset", false, theme.panel_alt)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.update_owner(cx, |owner, _| {
                                    owner.config.assets_dir = None;
                                    let _ = owner.config.save();
                                });
                            })),
                    ),
            )
            .child(section_heading("Default Exports Folder", theme))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .px_2()
                            .py_1()
                            .rounded_sm()
                            .bg(rgb(theme.panel))
                            .font_family("monospace")
                            .text_size(px(11.))
                            .child(exports_display),
                    )
                    .child(
                        theme
                            .cell_btn("settings-pick-exports", "Browse…", false, theme.panel_alt)
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(dir) = rfd::FileDialog::new()
                                    .set_title("Choose Default Exports Folder")
                                    .pick_folder()
                                {
                                    let path_str = dir.display().to_string();
                                    this.update_owner(cx, |owner, _| {
                                        owner.config.exports_dir = Some(path_str);
                                        let _ = owner.config.save();
                                    });
                                }
                            })),
                    )
                    .child(
                        theme
                            .cell_btn("settings-clear-exports", "Reset", false, theme.panel_alt)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.update_owner(cx, |owner, _| {
                                    owner.config.exports_dir = None;
                                    let _ = owner.config.save();
                                });
                            })),
                    ),
            )
    }
}

fn section_heading(title: &'static str, theme: Theme) -> gpui::Div {
    div()
        .text_size(px(12.))
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_color(rgb(theme.text))
        .child(title)
}

impl Render for SettingsWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(owner_entity) = self.owner.upgrade() else {
            return window_frame::frame(
                Theme::DARK,
                div().size_full().bg(rgb(Theme::DARK.bg)),
                window,
                cx.listener(|_, _, w, _| w.remove_window()),
            );
        };
        let (theme, accent) = {
            let owner = owner_entity.read(cx);
            (owner.theme(), owner.accent())
        };
        let active = self.active_tab;

        let body = match active {
            SettingsTab::Appearance => self.render_appearance(&owner_entity, theme, accent, cx),
            SettingsTab::Audio => self.render_audio(&owner_entity, theme, accent, cx),
            SettingsTab::Mcp => self.render_mcp(&owner_entity, theme, accent, cx),
            SettingsTab::Midi => self.render_midi(&owner_entity, theme, accent, cx),
            SettingsTab::Plugins => self.render_plugins(&owner_entity, theme, accent, cx),
            SettingsTab::Assets => self.render_assets(&owner_entity, theme, accent, cx),
        };

        let sidebar = div()
            .w(px(176.))
            .flex_shrink_0()
            .h_full()
            .p_2()
            .flex()
            .flex_col()
            .gap_1()
            .bg(rgb(theme.panel))
            .border_r_1()
            .border_color(rgb(theme.border))
            .child(
                div()
                    .px_2()
                    .py_1()
                    .text_size(px(11.))
                    .font_weight(gpui::FontWeight::BOLD)
                    .text_color(rgb(theme.text_dim))
                    .child("SETTINGS"),
            )
            .children(SettingsTab::ALL.into_iter().map(|tab| {
                let sel = tab == active;
                div()
                    .id(SharedString::from(format!("settings-tab-{}", tab.label())))
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .cursor_pointer()
                    .text_size(px(12.))
                    .bg(rgb(if sel { accent } else { theme.panel }))
                    .text_color(rgb(if sel {
                        theme::contrast_text(accent)
                    } else {
                        theme.text
                    }))
                    .hover(|s| if sel { s } else { s.bg(rgb(theme.panel_alt)) })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.active_tab = tab;
                        cx.notify();
                    }))
                    .child(tab.label())
            }));

        let content = div()
            .size_full()
            .flex()
            .bg(rgb(theme.bg))
            .text_size(px(12.))
            .text_color(rgb(theme.text))
            .child(sidebar)
            .child(
                div()
                    .id("settings-content-scroll")
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .p_4()
                    .overflow_y_scroll()
                    .child(body),
            );

        window_frame::frame(
            theme,
            content,
            window,
            cx.listener(|this, _, w, cx| {
                this.update_owner(cx, |owner, _| owner.settings_window = None);
                w.remove_window();
            }),
        )
    }
}

impl DawView {
    pub(super) fn open_settings_window(&mut self, tab: SettingsTab, cx: &mut Context<Self>) {
        self.st.open_menu = None;
        self.st.browser_open = false;
        self.scan_input_devices();
        let owner = cx.entity();
        cx.defer(move |cx| {
            let existing = owner.read(cx).settings_window;
            if let Some(handle) = existing {
                if handle
                    .update(cx, |win, w, cx| {
                        win.select_tab(tab);
                        w.activate_window();
                        cx.notify();
                    })
                    .is_ok()
                {
                    return;
                }
            }
            let bounds = Bounds::centered(None, size(px(780.), px(540.)), cx);
            let close_owner = owner.downgrade();
            let result = cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    titlebar: Some(gpui::TitlebarOptions {
                        title: Some("daw-ai · Settings".into()),
                        ..Default::default()
                    }),
                    window_decorations: Some(gpui::WindowDecorations::Client),
                    window_min_size: Some(size(px(640.), px(440.))),
                    app_id: Some("daw-ai".into()),
                    ..Default::default()
                },
                |w, cx| {
                    w.on_window_should_close(cx, move |_, cx| {
                        let _ = close_owner.update(cx, |owner, cx| {
                            owner.settings_window = None;
                            cx.notify();
                        });
                        true
                    });
                    cx.new(|cx| SettingsWindow::new(owner.clone(), tab, w, cx))
                },
            );
            owner.update(cx, |owner, cx| {
                match result {
                    Ok(handle) => owner.settings_window = Some(handle),
                    Err(e) => owner
                        .st
                        .set_status(format!("cannot open settings window: {e}")),
                }
                cx.notify();
            });
        });
    }
}
