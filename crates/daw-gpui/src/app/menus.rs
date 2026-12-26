use super::*;

impl DawView {
    pub(super) fn song_toolbar(&self, cx: &mut Context<Self>) -> gpui::Div {
        let theme = self.theme();
        let accent = self.accent();

        let history = header_group()
            .child(
                theme
                    .cell_btn_with_help(
                        "tb-undo",
                        "↶",
                        false,
                        theme.panel_alt,
                        self.undo
                            .undo_label()
                            .map(|l| format!("Undo {l} (Ctrl+Z)"))
                            .unwrap_or_else(|| "Undo (Ctrl+Z)".into())
                            .into(),
                    )
                    .when(!self.undo.can_undo(), |d| d.opacity(0.45))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.undo();
                        cx.notify();
                    })),
            )
            .child(
                theme
                    .cell_btn_with_help(
                        "tb-redo",
                        "↷",
                        false,
                        theme.panel_alt,
                        self.undo
                            .redo_label()
                            .map(|l| format!("Redo {l} (Ctrl+Y)"))
                            .unwrap_or_else(|| "Redo (Ctrl+Y)".into())
                            .into(),
                    )
                    .when(!self.undo.can_redo(), |d| d.opacity(0.45))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.redo();
                        cx.notify();
                    })),
            );

        let tracks = header_group()
            .child(
                theme
                    .cell_btn("add-mel", "+ MIDI", false, theme.panel_alt)
                    .on_click(cx.listener(|this, _e, _w, cx| {
                        this.add_track(daw_core::project::TrackType::Melodic);
                        cx.notify();
                    })),
            )
            .child(
                theme
                    .cell_btn("add-drum", "+ Drum", false, theme.panel_alt)
                    .on_click(cx.listener(|this, _e, _w, cx| {
                        this.add_track(daw_core::project::TrackType::Drum);
                        cx.notify();
                    })),
            )
            .child(
                theme
                    .cell_btn("add-aud", "+ Audio", false, theme.panel_alt)
                    .on_click(cx.listener(|this, _e, _w, cx| {
                        this.add_track(daw_core::project::TrackType::Audio);
                        cx.notify();
                    })),
            )
            .child(
                theme
                    .cell_btn("import-sample", "Import", false, theme.panel_alt)
                    .on_click(cx.listener(|this, _e, _w, cx| {
                        this.import_sample_dialog();
                        cx.notify();
                    })),
            );

        let snap_on = self.st.snap_grid != crate::state::SnapGrid::Off;
        let snap_btn = theme
            .cell_btn_with_help(
                "snap-grid",
                format!("⊞ {}", self.st.snap_grid.label()),
                snap_on,
                accent,
                "Cycle grid snap resolution (Off / 1/16 / 1/8 / 1/4 / Bar) · Hold Alt while dragging to bypass".into(),
            )
            .on_click(cx.listener(|this, _, _, cx| {
                this.st.snap_grid = this.st.snap_grid.next();
                this.st
                    .set_status(format!("Grid snap: {}", this.st.snap_grid.label()));
                cx.notify();
            }));

        let selected_clip_idx = self
            .st
            .selected_audio_clip
            .filter(|&i| i < self.st.project.audio_clips.len());
        let clip_actions = selected_clip_idx.map(|idx| {
            let clip = &self.st.project.audio_clips[idx];
            header_group()
                .child(theme.header_divider())
                .child(
                    theme
                        .cell_btn_with_help(
                            "tb-clip-split",
                            "Split",
                            false,
                            theme.panel_alt,
                            "Split selected audio clip at playhead (Ctrl+E)".into(),
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.split_selected_audio_clip_at_playhead();
                            cx.notify();
                        })),
                )
                .child(
                    theme
                        .cell_btn_with_help(
                            "tb-clip-rev",
                            "Rev",
                            clip.reversed,
                            accent,
                            "Reverse selected audio clip".into(),
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.toggle_reverse_audio_clip(idx);
                            cx.notify();
                        })),
                )
                .child(
                    theme
                        .cell_btn_with_help(
                            "tb-clip-edit",
                            "Clip View",
                            self.st.active_dock == DockTab::Clip && !self.st.arrange_full,
                            accent,
                            "Open Audio Clip editor dock".into(),
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.st.active_dock = DockTab::Clip;
                            this.st.arrange_full = false;
                            cx.notify();
                        })),
                )
        });

        let timeline = header_group()
            .child(
                theme
                    .cell_btn("arr-start", "⏮", false, theme.panel_alt)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.scroll_timeline_to(0., window);
                        cx.notify();
                    })),
            )
            .child(
                theme
                    .cell_btn("arr-left", "◀", false, theme.panel_alt)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.scroll_timeline_to(this.st.arrange_scroll_x - 4. * this.bar_w(), window);
                        cx.notify();
                    })),
            )
            .child(
                theme
                    .cell_btn("arr-right", "▶", false, theme.panel_alt)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.scroll_timeline_to(this.st.arrange_scroll_x + 4. * this.bar_w(), window);
                        cx.notify();
                    })),
            )
            .child(
                theme
                    .cell_btn("arr-end", "⏭", false, theme.panel_alt)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.scroll_timeline_to(this.arrangement_end_offset(window), window);
                        cx.notify();
                    })),
            )
            .child(
                theme
                    .cell_btn("arr-fit", "⤢", false, theme.panel_alt)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.st.arrange_zoom = 1.;
                        this.scroll_timeline_to(0., window);
                        cx.notify();
                    })),
            )
            .child(snap_btn)
            .child(
                theme
                    .cell_btn_with_help(
                        "volume-automation",
                        "Volume automation",
                        self.volume_automation_open,
                        accent,
                        "Click to add a point. Drag to move it. Right-click to remove it.".into(),
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.volume_automation_open = !this.volume_automation_open;
                        cx.notify();
                    })),
            );

        div()
            .flex()
            .items_center()
            .gap_1()
            .px_2()
            .h(px(TOOLS_H))
            .flex_shrink_0()
            .bg(rgb(theme.panel))
            .border_b_1()
            .border_color(rgb(theme.border))
            .text_size(px(11.))
            .line_height(px(16.))
            .text_color(rgb(theme.text_dim))
            .child(
                div()
                    .id("song-toolbar")
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .overflow_x_scroll()
                    .whitespace_nowrap()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(history)
                    .child(theme.header_divider())
                    .child(tracks)
                    .child(theme.header_divider())
                    .child(timeline)
                    .children(clip_actions),
            )
            .child(
                header_group()
                    .children(self.input_meter())
                    .child(self.setup_button(settings::SettingsTab::Audio, cx))
                    .child(self.setup_button(settings::SettingsTab::Midi, cx))
                    .child(self.amp_pill(cx))
                    .child(self.amp_setup_button(cx)),
            )
            .child(
                theme
                    .cell_btn("panic", "Panic", false, RECORD)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.panic_engine();
                        cx.notify();
                    })),
            )
    }

    fn setup_button(
        &self,
        tab: settings::SettingsTab,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let (id, label, icon) = match tab {
            settings::SettingsTab::Audio => {
                ("mic-setup", "Audio & Microphone settings", SetupIcon::Microphone)
            }
            settings::SettingsTab::Midi => ("midi-setup", "MIDI keyboard settings", SetupIcon::Keyboard),
            _ => unreachable!(),
        };
        let theme = self.theme();
        let accent = self.accent();
        theme
            .control(id.into(), false, accent, label.into())
            .child(icon.render(theme.text))
            .on_click(cx.listener(move |this, _, window, cx| {
                this.st.browser_open = false;
                this.st.open_menu = None;
                this.root_focus.focus(window);
                this.open_settings_window(tab, cx);
                cx.notify();
            }))
    }

    pub(super) fn key_controls(&self, cx: &mut Context<Self>) -> gpui::Div {
        let theme = self.theme();
        let key = format!(
            "{} {}",
            self.st.project.project.key, self.st.project.project.scale
        );
        header_group()
            .child(
                theme
                    .cell_btn("key-down", "−", false, theme.panel_alt)
                    .on_click(cx.listener(|this, _e, _w, cx| {
                        this.transpose(-1);
                        cx.notify();
                    })),
            )
            .child(div().min_w(px(68.)).text_center().text_color(rgb(theme.text)).child(key))
            .child(
                theme
                    .cell_btn("key-up", "+", false, theme.panel_alt)
                    .on_click(cx.listener(|this, _e, _w, cx| {
                        this.transpose(1);
                        cx.notify();
                    })),
            )
    }

    pub(super) fn cycle_controls(&self, cx: &mut Context<Self>) -> gpui::Div {
        let theme = self.theme();
        let accent = self.accent();
        let metro = self.st.project.project.metronome;
        header_group()
            .child(
                theme
                    .cell_btn("metro", "Metro", metro, accent)
                    .on_click(cx.listener(|this, _e, _w, cx| {
                        this.toggle_metronome();
                        cx.notify();
                    })),
            )
            .child(
                theme
                    .cell_btn("loop", "⟳ Loop", self.st.project.loop_region.enabled, accent)
                    .on_click(cx.listener(|this, _e, _w, cx| {
                        this.toggle_loop();
                        cx.notify();
                    })),
            )
            .child(
                theme
                    .cell_btn("punch-in", "⇥In", self.st.project.loop_region.punch_in, RECORD)
                    .on_click(cx.listener(|this, _e, _w, cx| {
                        this.toggle_punch_in();
                        cx.notify();
                    })),
            )
            .child(
                theme
                    .cell_btn("punch-out", "Out⇤", self.st.project.loop_region.punch_out, RECORD)
                    .on_click(cx.listener(|this, _e, _w, cx| {
                        this.toggle_punch_out();
                        cx.notify();
                    })),
            )
    }

    /// Clean top menu bar: `File ▾` flush-left (aligned directly over its dropdown),
    /// `Settings` (opens the categorized Settings window), center space for instrument search,
    /// and `Audio Effects` on the right.
    pub(super) fn menu_bar(&self, cx: &mut Context<Self>, _width: f32) -> gpui::Div {
        let theme = self.theme();
        const FILE_W: f32 = 64.;
        const SETTINGS_W: f32 = 82.;
        let file_open = self.st.open_menu == Some(TopMenu::File);
        let settings_open = self.settings_window.is_some();
        let fx_open = self.st.fx_window_open;
        let accent = self.accent();
        div()
            .flex()
            .items_center()
            .h(px(HEADER_H))
            .flex_shrink_0()
            .bg(rgb(theme.panel))
            .border_b_1()
            .border_color(rgb(theme.border))
            .text_size(px(12.))
            .text_color(rgb(theme.text))
            .child(
                div()
                    .id("menu-file")
                    .debug_selector(|| "menu-file".into())
                    .w(px(FILE_W))
                    .flex_shrink_0()
                    .h_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .bg(rgb(if file_open {
                        theme.panel_alt
                    } else {
                        theme.panel
                    }))
                    .text_color(rgb(theme.text))
                    .hover(|s| s.bg(rgb(theme.panel_alt)))
                    .child("File ▾")
                    .on_click(cx.listener(|this, _e, w, cx| {
                        this.st.browser_open = false;
                        this.root_focus.focus(w);
                        let m = TopMenu::File;
                        this.st.open_menu = if this.st.open_menu == Some(m) {
                            None
                        } else {
                            Some(m)
                        };
                        cx.notify();
                    })),
            )
            .child(
                div()
                    .id("menu-settings")
                    .debug_selector(|| "menu-settings".into())
                    .w(px(SETTINGS_W))
                    .flex_shrink_0()
                    .h_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .bg(rgb(if settings_open {
                        theme.panel_alt
                    } else {
                        theme.panel
                    }))
                    .text_color(rgb(if settings_open { accent } else { theme.text }))
                    .hover(|s| s.bg(rgb(theme.panel_alt)))
                    .child("Settings")
                    .on_click(cx.listener(|this, _e, w, cx| {
                        this.st.browser_open = false;
                        this.st.open_menu = None;
                        this.root_focus.focus(w);
                        this.open_settings_window(settings::SettingsTab::Appearance, cx);
                        cx.notify();
                    })),
            )
            .child(div().flex_1())
            .child(
                div()
                    .id("menu-audio-effects")
                    .debug_selector(|| "menu-audio-effects".into())
                    .w(px(108.))
                    .flex_shrink_0()
                    .h_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .bg(rgb(if fx_open {
                        theme.panel_alt
                    } else {
                        theme.panel
                    }))
                    .text_color(rgb(if fx_open { accent } else { theme.text }))
                    .hover(|s| s.bg(rgb(theme.panel_alt)))
                    .child("Audio Effects")
                    .on_click(cx.listener(|this, _e, w, cx| {
                        this.st.browser_open = false;
                        this.root_focus.focus(w);
                        this.st.fx_window_open = !this.st.fx_window_open;
                        this.fx_library.open = false;
                        this.st.open_menu = None;
                        cx.notify();
                    })),
            )
    }

    /// Overlay: full-window scrim (closes on outside-click) + the open dropdown panel.
    /// Returns `None` when no menu is open.
    pub(super) fn menu_overlay(&self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let open = self.st.open_menu?;
        let panel = match open {
            TopMenu::File => self.file_menu(cx).into_any_element(),
        };
        let overlay = div()
            .absolute()
            .inset_0()
            .child(
                overlay_surface()
                    .id("menu-scrim")
                    .absolute()
                    .top(px(HEADER_H))
                    .left_0()
                    .right_0()
                    .bottom_0()
                    .on_click(cx.listener(|this, _e, _w, cx| {
                        this.st.open_menu = None;
                        cx.stop_propagation();
                        cx.notify();
                    })),
            )
            .child(panel);
        Some(overlay.into_any_element())
    }

    /// Overlay panel for Audio Effects workspace.
    pub(super) fn audio_effects_overlay(&mut self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let theme = self.theme();
        if !self.st.fx_window_open {
            return None;
        }

        let header = div()
            .flex()
            .items_center()
            .gap_2()
            .h(px(36.))
            .px_3()
            .bg(rgb(theme.panel))
            .border_b_1()
            .border_color(rgb(theme.border))
            .child(
                div()
                    .flex_shrink_0()
                    .font_weight(gpui::FontWeight::BOLD)
                    .text_color(rgb(theme.text))
                    .child("Audio Effects"),
            )
            .child(self.fx_track_selector_bar(cx))
            .child(
                div()
                    .id("fx-close")
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .cursor_pointer()
                    .bg(rgb(theme.panel_alt))
                    .text_color(rgb(theme.text_dim))
                    .child("\u{2715}")
                    .on_click(cx.listener(|this, _e, _w, cx| {
                        this.st.fx_window_open = false;
                        this.fx_library.open = false;
                        cx.notify();
                    })),
            );

        let left_col = div()
            .w(gpui::relative(0.36))
            .min_w(px(264.))
            .max_w(px(360.))
            .flex_shrink_0()
            .bg(rgb(theme.panel))
            .border_r_1()
            .border_color(rgb(theme.border))
            .overflow_hidden()
            .child(self.effects_panel(cx, true));

        let tap = self.active_vis_tap_target();
        self.output_analyzer.poll(&self.host);
        self.track_analyzer.poll(&self.host, tap);
        let right_col = div()
            .id("fx-right-scroll")
            .flex_1()
            .min_w_0()
            .overflow_y_scroll()
            .p_2()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .child(self.fx_visual_rack(cx))
                    .child(self.output_analyzer.panel(
                        self.host.sample_rate.load(Ordering::Relaxed) > 0,
                        self.config.light_theme,
                    )),
            );

        let body = div()
            .flex()
            .flex_1()
            .min_h(px(0.))
            .child(left_col)
            .child(right_col);

        let panel = overlay_surface()
            .id("audio-effects-workspace")
            .absolute()
            .left(px(0.))
            .top(px(
                ARRANGE_HEADER_H + if self.sf2_missing { SOUNDFONT_BANNER_H } else { 0. },
            ))
            .right(px(0.))
            .bottom(px(0.))
            .bg(rgb(theme.bg))
            .flex()
            .flex_col()
            .child(header)
            .child(body);

        Some(panel.into_any_element())
    }

    /// File dropdown aligned flush under `File ▾` at `x = 0` with right-aligned shortcut hints.
    pub(super) fn file_menu(&self, cx: &mut Context<Self>) -> gpui::Div {
        let theme = self.theme();
        let row = |id: &'static str, label: String, shortcut: &'static str, enabled: bool| {
            let fg = if enabled { theme.text } else { theme.text_dim };
            div()
                .id(id)
                .px_3()
                .py_1()
                .flex()
                .items_center()
                .justify_between()
                .gap_4()
                .cursor_pointer()
                .bg(rgb(theme.panel_alt))
                .hover(|s| s.bg(rgb(theme.panel)))
                .whitespace_nowrap()
                .child(div().text_color(rgb(fg)).child(label))
                .children((!shortcut.is_empty()).then(|| {
                    div()
                        .text_size(px(11.))
                        .font_family("monospace")
                        .text_color(rgb(theme.text_dim))
                        .child(shortcut)
                }))
        };
        let sep = || {
            div()
                .h(px(1.))
                .my(px(2.))
                .bg(rgb(theme.border))
        };

        let undo_label = self
            .undo
            .undo_label()
            .map(|l| format!("Undo {l}"))
            .unwrap_or_else(|| "Undo".into());
        let redo_label = self
            .undo
            .redo_label()
            .map(|l| format!("Redo {l}"))
            .unwrap_or_else(|| "Redo".into());

        overlay_surface()
            .absolute()
            .left(px(0.))
            .top(px(HEADER_H))
            .min_w(px(220.))
            .flex()
            .flex_col()
            .bg(rgb(theme.panel_alt))
            .border_1()
            .border_color(rgb(theme.border))
            .rounded_md()
            .shadow_md()
            .overflow_hidden()
            .child(
                row("fm-new", "New".into(), "Ctrl+N", true).on_click(cx.listener(|this, _e, w, cx| {
                    this.st.open_menu = None;
                    this.request_replace(ConfirmThen::New, w);
                    cx.notify();
                })),
            )
            .child(
                row("fm-load", "Open…".into(), "Ctrl+O", true).on_click(cx.listener(
                    |this, _e, w, cx| {
                        this.st.open_menu = None;
                        this.request_replace(ConfirmThen::Open, w);
                        cx.notify();
                    },
                )),
            )
            .child(sep())
            .child(
                row("fm-undo", undo_label, "Ctrl+Z", self.undo.can_undo()).on_click(cx.listener(
                    |this, _e, _w, cx| {
                        this.undo();
                        this.st.open_menu = None;
                        cx.notify();
                    },
                )),
            )
            .child(
                row("fm-redo", redo_label, "Ctrl+Y", self.undo.can_redo()).on_click(cx.listener(
                    |this, _e, _w, cx| {
                        this.redo();
                        this.st.open_menu = None;
                        cx.notify();
                    },
                )),
            )
            .child(sep())
            .child(
                row("fm-save", "Save".into(), "Ctrl+S", true).on_click(cx.listener(
                    |this, _e, _w, cx| {
                        this.save_project();
                        this.st.open_menu = None;
                        cx.notify();
                    },
                )),
            )
            .child(
                row("fm-saveas", "Save As…".into(), "", true).on_click(cx.listener(
                    |this, _e, _w, cx| {
                        this.save_as_dialog();
                        this.st.open_menu = None;
                        cx.notify();
                    },
                )),
            )
            .child(
                row(
                    "fm-share",
                    if self.share_copy.is_some() { "Cancel the Copy" } else { "Save Copy with Sounds…" }.into(),
                    "",
                    true,
                )
                .debug_selector(|| "fm-share".into())
                .on_click(cx.listener(|this, _e, _w, cx| {
                    this.share_dialog();
                    this.st.open_menu = None;
                    cx.notify();
                })),
            )
            .child(sep())
            .child(
                row("fm-export", "Export WAV".into(), "", true)
                    .debug_selector(|| "fm-export".into())
                    .on_click(cx.listener(|this, _e, _w, cx| {
                        this.export_audio(daw_core::audio::ExportFormat::Wav);
                        this.st.open_menu = None;
                        cx.notify();
                    })),
            )
            .child(
                row("fm-export-mp3", "Export MP3".into(), "", true)
                    .debug_selector(|| "fm-export-mp3".into())
                    .on_click(cx.listener(|this, _e, _w, cx| {
                        this.export_audio(daw_core::audio::ExportFormat::Mp3);
                        this.st.open_menu = None;
                        cx.notify();
                    })),
            )
            .child(
                row("fm-import", "Import Sample…".into(), "", true).on_click(cx.listener(
                    |this, _e, _w, cx| {
                        this.import_sample_dialog();
                        this.st.open_menu = None;
                        cx.notify();
                    },
                )),
            )
            .child(sep())
            .child(
                row("fm-settings", "Settings…".into(), "Ctrl+,", true).on_click(cx.listener(
                    |this, _e, _w, cx| {
                        this.st.open_menu = None;
                        this.open_settings_window(settings::SettingsTab::Appearance, cx);
                        cx.notify();
                    },
                )),
            )
    }

    pub(super) fn close_overlay(&self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let theme = self.theme();
        if !self.close_confirmation { return None; }
        let (title, discard, save) = match self.confirm_then {
            ConfirmThen::Close => ("Save changes before closing?", "Discard & close", "Save & close"),
            ConfirmThen::New => ("Save changes before starting a new project?", "Discard & start new", "Save & start new"),
            ConfirmThen::Open => ("Save changes before opening another project?", "Discard & open", "Save & open"),
        };
        Some(overlay_surface().id("close-confirmation").absolute().inset_0()
            .flex().items_center().justify_center().bg(gpui::rgba(0x00000099))
            .child(overlay_surface().w(px(480.)).p_4().rounded_md().bg(rgb(theme.panel)).text_color(rgb(theme.text))
                .child(div().text_lg().child(title))
                .child(div().py_2().child(self.project_name()))
                .child(div().py_2().text_color(rgb(theme.text_dim)).child(self.st.status.clone()))
                .child(div().flex().gap_2()
                    .child(theme.cell_btn("close-cancel", "Cancel", false, theme.panel_alt).on_click(cx.listener(|this, _, _, cx| {
                        this.close_confirmation = false; this.close_after_save = false;
                        this.confirm_then = ConfirmThen::Close; cx.notify();
                    })))
                    .child(theme.cell_btn("close-discard", discard, false, RECORD).on_click(cx.listener(|this, _, w, cx| {
                        match this.confirm_then {
                            ConfirmThen::Close => w.remove_window(),
                            then => {
                                this.close_confirmation = false;
                                this.close_after_save = false;
                                this.confirm_then = ConfirmThen::Close;
                                this.replace_project(then);
                                cx.notify();
                            }
                        }
                    })))
                    .child(theme.cell_btn("close-save", save, true, self.accent()).on_click(cx.listener(|this, _, _, cx| {
                        this.close_after_save = true;
                        this.save_project();
                        cx.notify();
                    })))))
            .into_any_element())
    }
}
