use super::*;
use super::fx_widgets::*;
use super::output_analyzer::{
    AnalyzerColors, FREQ_TICKS, fill_plot, frequency_offset, grid, level_db,
};
use daw_core::audio::mixer::{
    compressor_output_db, drive_transfer, eq_filter_magnitude_db,
};
use daw_core::dsp::output::{SPECTRUM_BARS, SPECTRUM_MAX_HZ, SPECTRUM_MIN_HZ};
use daw_core::project::{
    EffectChain, EffectParam, Instrument, LfoShape, ModDest, Modulator, ReturnParam, Track,
};

fn db_to_y(db: f32) -> f32 {
    // +12 dB -> 0.0 (top), 0 dB -> 0.5, -12 dB -> 1.0 (bottom)
    ((12.0 - db) / 24.0).clamp(0.02, 0.98)
}

fn bar_center_hz(idx: usize) -> f32 {
    let frac = (idx as f32 + 0.5) / SPECTRUM_BARS as f32;
    SPECTRUM_MIN_HZ * (SPECTRUM_MAX_HZ / SPECTRUM_MIN_HZ).powf(frac)
}

fn comp_db_to_x(db: f32) -> f32 {
    ((db + 60.0) / 60.0).clamp(0.0, 1.0)
}

fn comp_db_to_y(db: f32) -> f32 {
    (1.0 - (db + 60.0) / 60.0).clamp(0.0, 1.0)
}

impl DawView {
    pub(super) fn track_knob(
        &self,
        track_id: &str,
        effects: &EffectChain,
        param: EffectParam,
        color: u32,
        size: f32,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let val = param.value(effects);
        let mut spec = KnobSpec::new(
            format!("fxk-{track_id}-{}", param.label()),
            param.label(),
            format_effect_value(param, val),
            effect_param_to_norm(param, val),
            effect_param_default_norm(param),
            color,
        );
        spec.bipolar = effect_param_bipolar(param);
        spec.size = size;
        let tid = track_id.to_owned();
        rotary_knob(
            self.theme(),
            spec,
            move |this, norm| {
                let target = effect_param_from_norm(param, norm);
                this.set_effect_value(&tid, param, target);
            },
            cx,
        )
    }

    pub(super) fn return_knob(
        &self,
        ri: usize,
        param: ReturnParam,
        color: u32,
        size: f32,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let val = if param == ReturnParam::DlyTimeMs {
            self.st
                .project
                .returns
                .delay
                .effective_time_ms(self.st.project.project.bpm) as f32
        } else {
            param.value(&self.st.project.returns)
        };
        let mut spec = KnobSpec::new(
            format!("rtk-{ri}-{}", param.label()),
            param.label(),
            format_return_value(param, val),
            return_param_to_norm(param, val),
            return_param_default_norm(param),
            color,
        );
        spec.size = size;
        rotary_knob(
            self.theme(),
            spec,
            move |this, norm| {
                let target = return_param_from_norm(param, norm);
                this.set_return_value(param, target);
            },
            cx,
        )
    }

    /// Top bar inside the Audio Effects workspace: selectable track & return chips with live signal indicators.
    pub(super) fn fx_track_selector_bar(&self, cx: &mut Context<Self>) -> gpui::Stateful<gpui::Div> {
        let theme = self.theme();
        let accent = self.accent();
        let meters = self.host.strip_meters.try_lock().ok();
        let chips = self.st.project.tracks.iter().enumerate().map(|(i, track)| {
            let selected = self.st.selected_return.is_none()
                && self.st.selected_track.as_deref() == Some(track.id.as_str());
            let (peak, clipped) = meters
                .as_ref()
                .and_then(|list| list.get(i))
                .map(|m| m.read())
                .unwrap_or((0.0, false));
            let color = track_color(i);
            let dot_color = if clipped {
                RECORD
            } else if peak > 0.015 {
                theme.playhead
            } else {
                theme.panel_alt
            };
            let tid = track.id.clone();
            let sel_id = format!("fx-pick-track-{tid}");
            div()
                .id(SharedString::from(sel_id.clone()))
                .debug_selector(move || sel_id.clone())
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap_1()
                .px_2()
                .py_1()
                .rounded_md()
                .cursor_pointer()
                .border_l_4()
                .border_color(rgb(color))
                .bg(rgb(if selected { accent } else { theme.panel_alt }))
                .text_color(rgb(if selected {
                    theme::contrast_text(accent)
                } else if track.muted {
                    theme.text_dim
                } else {
                    theme.text
                }))
                .child(div().w(px(6.)).h(px(6.)).rounded_full().bg(rgb(dot_color)))
                .child(
                    div()
                        .text_size(px(11.))
                        .whitespace_nowrap()
                        .child(trunc(&track.name, 18)),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.st.select_track(&tid);
                    this.st.selected_return = None;
                    this.fx_library.open = false;
                    cx.notify();
                }))
        });

        let return_chips = [(0usize, "Reverb"), (1usize, "Echo")].into_iter().map(|(ri, label)| {
            let selected = self.st.selected_return == Some(ri);
            let rid = format!("fx-pick-return-{ri}");
            theme
                .cell_btn(rid, label, selected, accent)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.st.selected_return = Some(ri);
                    this.fx_library.open = false;
                    cx.notify();
                }))
        });

        div()
            .id("fx-track-selector")
            .flex_1()
            .min_w_0()
            .overflow_x_scroll()
            .flex()
            .items_center()
            .gap_1()
            .children(chips)
            .child(theme.header_divider())
            .children(return_chips)
    }

    pub(super) fn fx_visual_rack(&self, cx: &mut Context<Self>) -> gpui::Div {
        if let Some(ri) = self.st.selected_return {
            return div().child(self.fx_return_visual(ri, cx));
        }
        let theme = self.theme();
        let Some((track_idx, track)) = self
            .st
            .selected_track
            .as_ref()
            .and_then(|tid| {
                self.st
                    .project
                    .tracks
                    .iter()
                    .enumerate()
                    .find(|(_, t)| &t.id == tid)
            })
        else {
            return div().child(theme.dock_hint("Select a track to inspect its spectrum and effects."));
        };

        let meters = self.host.strip_meters.try_lock().ok();
        let meter = meters.as_ref().and_then(|list| list.get(track_idx));
        let (peak, _clipped) = meter.map(|m| m.read()).unwrap_or((0.0, false));
        let (comp_in_db, comp_gr_db) = meter.map(|m| m.read_comp()).unwrap_or((-96.0, 0.0));
        let pressed_keys = meter.map(|m| m.pressed_keys()).unwrap_or([0; 2]);
        let color = track_color(track_idx);

        div()
            .debug_selector(|| "fx-visual-rack".into())
            .flex()
            .flex_col()
            .gap_2()
            .child(self.fx_spectrum_eq_card(track, color, peak, cx))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_2()
                    .child(self.fx_compressor_card(track, color, comp_in_db, comp_gr_db, cx))
                    .child(self.fx_color_space_card(track, color, cx)),
            )
            .child(self.fx_modulation_card(track, color, pressed_keys, cx))
    }

    fn fx_spectrum_eq_card(
        &self,
        track: &Track,
        track_accent: u32,
        track_peak: f32,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let theme = self.theme();
        let colors = if self.config.light_theme {
            AnalyzerColors::LIGHT
        } else {
            AnalyzerColors::DARK
        };
        let show_master = self.fx_show_master_spectrum;
        let master_an = self.output_analyzer.analysis();
        let track_an = self.track_analyzer.analysis();
        let active_an = if show_master { master_an } else { track_an };
        let ghost_spectrum = (!show_master).then_some(master_an.spectrum);
        let rate = self.host.sample_rate.load(Ordering::Relaxed).max(44_100) as f32;
        let fx = track.effects.clone();
        let tid = track.id.clone();
        let tid_mute = tid.clone();
        let tid_solo = tid.clone();
        let tid_flat = tid.clone();
        let soloed = self.st.soloed.contains(&track.id);

        let freq_text = active_an.dominant_hz.map_or_else(
            || "—".into(),
            format_hz,
        );
        let rms_text = level_db(active_an.rms);
        let pk_text = level_db(track_peak.max(active_an.peak[0].max(active_an.peak[1])));

        let header = div()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap_2()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().w(px(8.)).h(px(8.)).rounded_full().bg(rgb(track_accent)))
                    .child(
                        div()
                            .text_size(px(14.))
                            .font_weight(gpui::FontWeight::BOLD)
                            .text_color(rgb(colors.signal))
                            .child(track.name.clone()),
                    )
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(rgb(colors.readout))
                            .child(instrument_label(track)),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_1()
                    .child(
                        div()
                            .text_size(px(11.))
                            .font_family("monospace")
                            .text_color(rgb(colors.readout))
                            .child(format!("Pk {pk_text} · RMS {rms_text} · {freq_text}")),
                    )
                    .child(
                        theme
                            .cell_btn("fx-spec-source", if show_master { "Source: Master" } else { "Source: Track" }, show_master, track_accent)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.fx_show_master_spectrum = !this.fx_show_master_spectrum;
                                cx.notify();
                            })),
                    )
                    .child(
                        theme
                            .cell_btn("fx-eq-flat", "Flat EQ", false, theme.panel_alt)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.undo.record("flat eq", &this.st.project);
                                this.st.project.set_effect(&tid_flat, EffectParam::EqLowGain, 0.0);
                                this.st.project.set_effect(&tid_flat, EffectParam::EqMidGain, 0.0);
                                this.st.project.set_effect(&tid_flat, EffectParam::EqHighGain, 0.0);
                                this.st.project.set_effect(&tid_flat, EffectParam::Cutoff, 1.0);
                                this.push_effects(&tid_flat);
                                cx.notify();
                            })),
                    )
                    .child(
                        theme
                            .cell_btn("fx-track-mute", "M", track.muted, RECORD)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.toggle_mute(&tid_mute);
                                cx.notify();
                            })),
                    )
                    .child(
                        theme
                            .cell_btn("fx-track-solo", "S", soloed, self.accent())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.toggle_solo(&tid_solo);
                                cx.notify();
                            })),
                    ),
            );

        let bars = active_an.spectrum;
        let canvas_fx = fx.clone();
        let canvas = gpui::canvas(
            |_, _, _| (),
            move |bounds, _, window, _| {
                grid(
                    colors,
                    window,
                    bounds,
                    FREQ_TICKS.into_iter().map(|(hz, _)| frequency_offset(hz)),
                );
                // 0 dB center line
                fill_plot(window, bounds, 0.0, 0.5, 1.0, 1.0 / f32::from(bounds.size.height).max(1.0), colors.grid);

                let column = 1.0 / bars.len() as f32;
                // Optional subtle Master spectrum ghost behind Track spectrum
                if let Some(ghost) = ghost_spectrum {
                    for (i, &h) in ghost.iter().enumerate() {
                        if h <= 0.01 {
                            continue;
                        }
                        fill_plot(
                            window,
                            bounds,
                            i as f32 * column,
                            1.0 - h,
                            column * 0.72,
                            h,
                            colors.scanline,
                        );
                    }
                }
                // Live spectrum bars
                for (i, &h) in bars.iter().enumerate() {
                    if h <= 0.0 {
                        continue;
                    }
                    let x = i as f32 * column;
                    fill_plot(window, bounds, x, 1.0 - h, column * 0.76, h, colors.fill);
                    let cap = h.min(0.025);
                    fill_plot(window, bounds, x, 1.0 - h, column * 0.76, cap, colors.signal);
                }

                // Exact composite EQ + low-pass cutoff curve
                let mut curve = gpui::PathBuilder::stroke(px(2.2));
                for i in 0..SPECTRUM_BARS {
                    let hz = bar_center_hz(i);
                    let db = eq_filter_magnitude_db(&canvas_fx, hz, rate);
                    let x = (i as f32 + 0.5) * column;
                    let y = db_to_y(db);
                    let pt = bounds.origin + gpui::point(bounds.size.width * x, bounds.size.height * y);
                    if i == 0 {
                        curve.move_to(pt);
                    } else {
                        curve.line_to(pt);
                    }
                }
                if let Ok(built) = curve.build() {
                    window.paint_path(built, rgb(colors.right));
                }

                // Highlight band control markers (Low 200Hz, Mid freq, High 6kHz, LP Cutoff)
                let lp_alpha = canvas_fx.cutoff.clamp(0.0, 1.0).powi(2);
                let cutoff_hz = (lp_alpha * rate * 0.22).clamp(SPECTRUM_MIN_HZ, SPECTRUM_MAX_HZ);
                for marker_hz in [
                    200.0,
                    canvas_fx.eq_mid_freq.clamp(200.0, 8000.0),
                    6000.0,
                    cutoff_hz,
                ] {
                    let mx = frequency_offset(marker_hz).clamp(0.01, 0.99);
                    let my = db_to_y(eq_filter_magnitude_db(&canvas_fx, marker_hz, rate));
                    let pt = bounds.origin + gpui::point(bounds.size.width * mx - px(3.5), bounds.size.height * my - px(3.5));
                    window.paint_quad(gpui::fill(Bounds::new(pt, size(px(7.), px(7.))), rgb(track_accent)));
                }
            },
        )
        .w_full()
        .h(px(164.))
        .flex_shrink_0();

        let freq_axis = div()
            .relative()
            .h(px(15.))
            .text_color(rgb(colors.readout))
            .text_size(px(10.))
            .children(FREQ_TICKS.into_iter().map(|(hz, label)| {
                let tick = div().absolute().child(label);
                if hz == SPECTRUM_MAX_HZ {
                    tick.right_0()
                } else {
                    tick.left(gpui::relative(frequency_offset(hz)))
                }
            }));

        let knobs = div()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_around()
            .gap_2()
            .pt_1()
            .children(
                [
                    EffectParam::EqLowGain,
                    EffectParam::EqMidGain,
                    EffectParam::EqMidFreq,
                    EffectParam::EqHighGain,
                    EffectParam::Cutoff,
                ]
                .into_iter()
                .map(|p| self.track_knob(&track.id, &track.effects, p, track_accent, 38.0, cx)),
            );

        div()
            .id("fx-spectrum-eq")
            .debug_selector(|| "fx-spectrum-eq".into())
            .flex()
            .flex_col()
            .gap_2()
            .p_3()
            .rounded_lg()
            .bg(rgb(colors.screen))
            .border_1()
            .border_color(rgb(colors.grid))
            .child(header)
            .child(canvas)
            .child(freq_axis)
            .child(knobs)
    }

    fn fx_compressor_card(
        &self,
        track: &Track,
        track_accent: u32,
        comp_in_db: f32,
        comp_gr_db: f32,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let theme = self.theme();
        let colors = if self.config.light_theme {
            AnalyzerColors::LIGHT
        } else {
            AnalyzerColors::DARK
        };
        let fx = &track.effects;
        let active = fx.comp_ratio > 1.0 && fx.comp_threshold < 0.0;
        let thr = fx.comp_threshold;
        let ratio = fx.comp_ratio;
        let comp_out_db = if active {
            compressor_output_db(comp_in_db, thr, ratio)
        } else {
            comp_in_db
        };
        let tid = track.id.clone();

        let status = if active {
            format!("Active · {ratio:.1}:1 · Knee 6 dB")
        } else {
            "Bypassed (Ratio ≤ 1 or Thr ≥ 0)".into()
        };

        let header = div()
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .child(div().text_size(px(13.)).text_color(rgb(colors.signal)).child("Soft-Knee Compressor"))
                    .child(div().text_size(px(10.)).text_color(rgb(colors.readout)).child(status)),
            )
            .child(
                theme
                    .cell_btn("fx-comp-toggle", if active { "On" } else { "Bypass" }, active, track_accent)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.undo.record("compressor toggle", &this.st.project);
                        if active {
                            this.st.project.set_effect(&tid, EffectParam::CompRatio, 1.0);
                        } else {
                            let cur_thr = this
                                .st
                                .project
                                .tracks
                                .iter()
                                .find(|t| t.id == tid)
                                .map(|t| t.effects.comp_threshold)
                                .unwrap_or(0.0);
                            if cur_thr >= -0.5 {
                                this.st.project.set_effect(&tid, EffectParam::CompThreshold, -18.0);
                            }
                            this.st.project.set_effect(&tid, EffectParam::CompRatio, 3.0);
                        }
                        this.push_effects(&tid);
                        cx.notify();
                    })),
            );

        let transfer_canvas = gpui::canvas(
            |_, _, _| (),
            move |bounds, _, window, _| {
                grid(colors, window, bounds, (1..4).map(|i| i as f32 / 4.0));

                // Threshold guide lines
                let tx = comp_db_to_x(thr);
                let ty = comp_db_to_y(thr);
                let px_x = 1.0 / f32::from(bounds.size.width).max(1.0);
                let px_y = 1.0 / f32::from(bounds.size.height).max(1.0);
                fill_plot(window, bounds, tx, 0.0, px_x, 1.0, colors.grid);
                fill_plot(window, bounds, 0.0, ty, 1.0, px_y, colors.grid);

                // 1:1 unity reference line
                let mut unity = gpui::PathBuilder::stroke(px(1.0));
                unity.move_to(bounds.origin + gpui::point(px(0.), bounds.size.height));
                unity.line_to(bounds.origin + gpui::point(bounds.size.width, px(0.)));
                if let Ok(built) = unity.build() {
                    window.paint_path(built, rgb(colors.readout));
                }

                // Exact soft-knee transfer curve
                let mut curve = gpui::PathBuilder::stroke(px(2.2));
                for step in 0..=60 {
                    let in_db = -60.0 + step as f32;
                    let out_db = compressor_output_db(in_db, thr, ratio);
                    let pt = bounds.origin
                        + gpui::point(
                            bounds.size.width * comp_db_to_x(in_db),
                            bounds.size.height * comp_db_to_y(out_db),
                        );
                    if step == 0 {
                        curve.move_to(pt);
                    } else {
                        curve.line_to(pt);
                    }
                }
                if let Ok(built) = curve.build() {
                    window.paint_path(built, rgb(if active { colors.right } else { colors.fill }));
                }

                // Live operating point & GR vertical drop from unity
                if comp_in_db > -60.0 {
                    let lx = comp_db_to_x(comp_in_db);
                    let ly_unity = comp_db_to_y(comp_in_db);
                    let ly_out = comp_db_to_y(comp_out_db);
                    if active && comp_gr_db > 0.1 {
                        fill_plot(
                            window,
                            bounds,
                            (lx - 0.01).clamp(0.0, 0.98),
                            ly_unity,
                            0.02,
                            (ly_out - ly_unity).max(0.01),
                            RECORD,
                        );
                    }
                    let dot_pt = bounds.origin
                        + gpui::point(
                            bounds.size.width * lx - px(3.5),
                            bounds.size.height * ly_out - px(3.5),
                        );
                    window.paint_quad(gpui::fill(Bounds::new(dot_pt, size(px(7.), px(7.))), rgb(colors.signal)));
                }
            },
        )
        .w(px(138.))
        .h(px(138.))
        .flex_shrink_0();

        let level_bar = |label: &'static str, frac: f32, top_down: bool, bar_color: u32, readout: String| {
            let frac = frac.clamp(0.0, 1.0);
            div()
                .flex()
                .flex_col()
                .items_center()
                .gap(px(2.))
                .child(div().text_size(px(9.)).text_color(rgb(colors.readout)).child(label))
                .child(
                    div()
                        .w(px(14.))
                        .h(px(110.))
                        .rounded_sm()
                        .bg(rgb(colors.scanline))
                        .border_1()
                        .border_color(rgb(colors.grid))
                        .flex()
                        .flex_col()
                        .when(!top_down, |d| d.justify_end())
                        .overflow_hidden()
                        .child(div().w_full().h(px(110. * frac)).bg(rgb(bar_color))),
                )
                .child(
                    div()
                        .font_family("monospace")
                        .text_size(px(9.))
                        .text_color(rgb(colors.text_label(bar_color)))
                        .child(readout),
                )
        };

        let in_frac = ((comp_in_db + 60.0) / 60.0).clamp(0.0, 1.0);
        let gr_frac = (comp_gr_db / 24.0).clamp(0.0, 1.0);
        let out_frac = ((comp_out_db + 60.0) / 60.0).clamp(0.0, 1.0);

        let body = div()
            .flex()
            .items_center()
            .justify_between()
            .gap_3()
            .child(transfer_canvas)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(level_bar(
                        "IN",
                        in_frac,
                        false,
                        colors.signal,
                        if comp_in_db <= -60.0 { "-∞".into() } else { format!("{comp_in_db:.0}") },
                    ))
                    .child(level_bar(
                        "GR",
                        gr_frac,
                        true,
                        if comp_gr_db > 0.1 { RECORD } else { colors.fill },
                        if comp_gr_db > 0.05 { format!("-{comp_gr_db:.1}") } else { "0.0".into() },
                    ))
                    .child(level_bar(
                        "OUT",
                        out_frac,
                        false,
                        colors.right,
                        if comp_out_db <= -60.0 { "-∞".into() } else { format!("{comp_out_db:.0}") },
                    )),
            );

        let knobs = div()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_around()
            .gap_1()
            .children(
                [
                    EffectParam::CompThreshold,
                    EffectParam::CompRatio,
                    EffectParam::CompAttackMs,
                    EffectParam::CompReleaseMs,
                ]
                .into_iter()
                .map(|p| self.track_knob(&track.id, fx, p, colors.right, 36.0, cx)),
            );

        div()
            .id("fx-compressor-card")
            .debug_selector(|| "fx-compressor-card".into())
            .flex_1()
            .min_w(px(270.))
            .flex()
            .flex_col()
            .gap_2()
            .p_3()
            .rounded_lg()
            .bg(rgb(colors.screen))
            .border_1()
            .border_color(rgb(colors.grid))
            .child(header)
            .child(body)
            .child(knobs)
    }

    fn fx_color_space_card(
        &self,
        track: &Track,
        track_accent: u32,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let colors = if self.config.light_theme {
            AnalyzerColors::LIGHT
        } else {
            AnalyzerColors::DARK
        };
        let fx = &track.effects;
        let drive = fx.drive;
        let dly_ms = fx.delay_time_ms;
        let dly_fb = fx.delay_feedback;
        let dly_mix = fx.delay_mix;
        let rev_send = fx.reverb;
        let echo_send = fx.send_delay;

        let drive_canvas = gpui::canvas(
            |_, _, _| (),
            move |bounds, _, window, _| {
                grid(colors, window, bounds, [0.5].into_iter());
                let mut curve = gpui::PathBuilder::stroke(px(2.0));
                for i in 0..=48 {
                    let x_norm = i as f32 / 48.0;
                    let x_in = x_norm * 2.0 - 1.0;
                    let y_out = drive_transfer(x_in, drive);
                    let y_norm = (0.5 - 0.44 * y_out).clamp(0.02, 0.98);
                    let pt = bounds.origin + gpui::point(bounds.size.width * x_norm, bounds.size.height * y_norm);
                    if i == 0 {
                        curve.move_to(pt);
                    } else {
                        curve.line_to(pt);
                    }
                }
                if let Ok(built) = curve.build() {
                    window.paint_path(built, rgb(if drive > 0.01 { colors.right } else { colors.fill }));
                }
            },
        )
        .w(px(110.))
        .h(px(64.))
        .flex_shrink_0();

        let delay_canvas = gpui::canvas(
            |_, _, _| (),
            move |bounds, _, window, _| {
                grid(colors, window, bounds, (1..4).map(|i| i as f32 / 4.0));
                // Visual delay impulse taps + reverb/echo send levels
                let step = (dly_ms.max(40) as f32 / 2000.0).clamp(0.04, 0.25);
                let mut amp = if dly_ms > 0 && dly_mix > 0.0 { dly_mix.max(0.15) } else { 0.0 };
                let mut x = 0.08f32;
                for _ in 0..8 {
                    if x >= 0.95 || amp < 0.03 {
                        break;
                    }
                    fill_plot(window, bounds, x, 1.0 - amp, 0.03, amp, colors.signal);
                    x += step;
                    amp *= dly_fb.max(0.05);
                }
                // Reverb & Echo send indicator bars on the right side
                if rev_send > 0.01 {
                    fill_plot(window, bounds, 0.78, 1.0 - rev_send, 0.08, rev_send, track_accent);
                }
                if echo_send > 0.01 {
                    fill_plot(window, bounds, 0.89, 1.0 - echo_send, 0.08, echo_send, colors.right);
                }
            },
        )
        .w_full()
        .h(px(64.))
        .flex_shrink_0();

        let drive_row = div()
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(div().text_size(px(12.)).text_color(rgb(colors.signal)).child("Drive & Saturation"))
                    .child(drive_canvas),
            )
            .child(self.track_knob(&track.id, fx, EffectParam::Drive, colors.right, 38.0, cx));

        let space_knobs = div()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_around()
            .gap_1()
            .children(
                [
                    EffectParam::DelayTimeMs,
                    EffectParam::DelayFeedback,
                    EffectParam::DelayMix,
                    EffectParam::Reverb,
                    EffectParam::SendDelay,
                ]
                .into_iter()
                .map(|p| self.track_knob(&track.id, fx, p, track_accent, 34.0, cx)),
            );

        div()
            .id("fx-color-space-card")
            .debug_selector(|| "fx-color-space-card".into())
            .flex_1()
            .min_w(px(270.))
            .flex()
            .flex_col()
            .gap_2()
            .p_3()
            .rounded_lg()
            .bg(rgb(colors.screen))
            .border_1()
            .border_color(rgb(colors.grid))
            .child(drive_row)
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(div().text_size(px(12.)).text_color(rgb(colors.signal)).child("Insert Delay & Sends"))
                    .child(
                        div()
                            .text_size(px(10.))
                            .text_color(rgb(colors.readout))
                            .child(format!("Rev {:.0}% · Echo {:.0}%", rev_send * 100.0, echo_send * 100.0)),
                    ),
            )
            .child(delay_canvas)
            .child(space_knobs)
    }

    fn fx_modulation_card(
        &self,
        track: &Track,
        track_accent: u32,
        pressed_keys: [u64; 2],
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let theme = self.theme();
        let colors = if self.config.light_theme {
            AnalyzerColors::LIGHT
        } else {
            AnalyzerColors::DARK
        };
        let is_sf = matches!(track.instrument, Instrument::Soundfont { .. });
        let tid_add = track.id.clone();

        // Compact 48-key live MIDI keyboard strip (C2=36 .. B5=83)
        let key_strip = (36u8..84u8).map(|pitch| {
            let word = pressed_keys[usize::from(pitch) / 64];
            let held = (word & (1u64 << (pitch % 64))) != 0;
            let black = matches!(pitch % 12, 1 | 3 | 6 | 8 | 10);
            div()
                .flex_1()
                .h(px(if black { 14. } else { 20. }))
                .rounded_sm()
                .bg(rgb(if held {
                    track_accent
                } else if black {
                    colors.grid
                } else {
                    colors.scanline
                }))
        });

        let header = div()
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().text_size(px(13.)).text_color(rgb(colors.signal)).child("MIDI, Instrument & LFO Modulation")),
            )
            .child(
                theme
                    .cell_btn("fx-add-lfo", "+ Add LFO", false, track_accent)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.undo.record("add lfo", &this.st.project);
                        this.st.project.add_modulator(
                            &tid_add,
                            Modulator {
                                dest: ModDest::Cutoff,
                                shape: LfoShape::Sine,
                                rate_hz: 0.4,
                                depth: 0.25,
                                phase: 0.0,
                            },
                        );
                        this.push_live();
                        cx.notify();
                    })),
            );

        let sf_knobs = is_sf.then(|| {
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_2()
                .children(
                    [EffectParam::Chorus, EffectParam::Resonance, EffectParam::LfoDepth]
                        .into_iter()
                        .map(|p| self.track_knob(&track.id, &track.effects, p, colors.right, 34.0, cx)),
                )
        });

        let play_sec = self.st.playhead_seconds() as f32;
        let lfo_rows = track.modulators.iter().enumerate().map(|(mi, m)| {
            let m_shape = m.shape;
            let m_phase = m.phase;
            let m_depth = m.depth;
            let m_rate = m.rate_hz;
            let tid_dest = track.id.clone();
            let tid_shape = track.id.clone();
            let tid_del = track.id.clone();
            let tid_rate = track.id.clone();
            let tid_depth = track.id.clone();
            let tid_phase = track.id.clone();

            let base = daw_core::sequencer::engine::mod_base01(m.dest, track);
            let live_val = daw_core::sequencer::engine::modulated_value(m, base, play_sec);
            let cur_phase = ((play_sec * m.rate_hz + m.phase).fract() + 1.0).fract();

            let lfo_canvas = gpui::canvas(
                |_, _, _| (),
                move |bounds, _, window, _| {
                    grid(colors, window, bounds, [0.5].into_iter());
                    fill_plot(window, bounds, 0.0, 0.5, 1.0, 1.0 / f32::from(bounds.size.height).max(1.0), colors.grid);
                    let mut wave = gpui::PathBuilder::stroke(px(1.8));
                    for i in 0..=40 {
                        let p = i as f32 / 40.0;
                        let ph = ((p + m_phase).fract() + 1.0).fract();
                        let s = match m_shape {
                            LfoShape::Sine => (ph * std::f32::consts::TAU).sin(),
                            LfoShape::Triangle => 1.0 - 4.0 * (ph - 0.5).abs(),
                            LfoShape::Saw => 2.0 * ph - 1.0,
                            LfoShape::Square => if ph < 0.5 { 1.0 } else { -1.0 },
                        };
                        let y = (0.5 - 0.40 * m_depth * s).clamp(0.05, 0.95);
                        let pt = bounds.origin + gpui::point(bounds.size.width * p, bounds.size.height * y);
                        if i == 0 {
                            wave.move_to(pt);
                        } else {
                            wave.line_to(pt);
                        }
                    }
                    if let Ok(built) = wave.build() {
                        window.paint_path(built, rgb(colors.signal));
                    }
                    // Moving phase dot
                    let ph_y = 1.0 - live_val;
                    let dot = bounds.origin
                        + gpui::point(
                            bounds.size.width * cur_phase - px(3.),
                            bounds.size.height * ph_y.clamp(0.05, 0.95) - px(3.),
                        );
                    window.paint_quad(gpui::fill(Bounds::new(dot, size(px(6.), px(6.))), rgb(colors.right)));
                },
            )
            .w(px(108.))
            .h(px(44.))
            .flex_shrink_0();

            let rate_knob = rotary_knob(
                theme,
                KnobSpec::new(
                    format!("lfo-rate-{mi}"),
                    "Rate",
                    format!("{m_rate:.2} Hz"),
                    ((m_rate - 0.05) / 7.95).clamp(0.0, 1.0),
                    (0.4 - 0.05) / 7.95,
                    track_accent,
                ),
                move |this, norm| {
                    this.edit("lfo rate", |p| {
                        if let Some(t) = p.tracks.iter_mut().find(|t| t.id == tid_rate) {
                            if let Some(modulator) = t.modulators.get_mut(mi) {
                                modulator.rate_hz = (0.05 + norm * 7.95).clamp(0.05, 8.0);
                            }
                        }
                    });
                },
                cx,
            );
            let depth_knob = rotary_knob(
                theme,
                KnobSpec::new(
                    format!("lfo-depth-{mi}"),
                    "Depth",
                    format!("{:.0}%", m_depth * 100.0),
                    m_depth,
                    0.25,
                    colors.right,
                ),
                move |this, norm| {
                    this.edit("lfo depth", |p| {
                        if let Some(t) = p.tracks.iter_mut().find(|t| t.id == tid_depth) {
                            if let Some(modulator) = t.modulators.get_mut(mi) {
                                modulator.depth = norm.clamp(0.0, 1.0);
                            }
                        }
                    });
                },
                cx,
            );
            let phase_knob = rotary_knob(
                theme,
                KnobSpec::new(
                    format!("lfo-phase-{mi}"),
                    "Phase",
                    format!("{:.0}°", m_phase * 360.0),
                    m_phase,
                    0.0,
                    colors.signal,
                ),
                move |this, norm| {
                    this.edit("lfo phase", |p| {
                        if let Some(t) = p.tracks.iter_mut().find(|t| t.id == tid_phase) {
                            if let Some(modulator) = t.modulators.get_mut(mi) {
                                modulator.phase = norm.clamp(0.0, 1.0);
                            }
                        }
                    });
                },
                cx,
            );

            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_2()
                .p_2()
                .rounded_md()
                .bg(rgb(colors.scanline))
                .child(lfo_canvas)
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            theme.cell_btn(format!("lfo-dest-{mi}"), m.dest.label(), true, track_accent).on_click(
                                cx.listener(move |this, _, _, cx| {
                                    this.edit("lfo dest", |p| {
                                        if let Some(t) = p.tracks.iter_mut().find(|t| t.id == tid_dest) {
                                            if let Some(modulator) = t.modulators.get_mut(mi) {
                                                let pos = ModDest::ALL.iter().position(|d| *d == modulator.dest).unwrap_or(0);
                                                modulator.dest = ModDest::ALL[(pos + 1) % ModDest::ALL.len()];
                                            }
                                        }
                                    });
                                    cx.notify();
                                }),
                            ),
                        )
                        .child(
                            theme.cell_btn(format!("lfo-shape-{mi}"), m.shape.label(), false, theme.panel_alt).on_click(
                                cx.listener(move |this, _, _, cx| {
                                    this.edit("lfo shape", |p| {
                                        if let Some(t) = p.tracks.iter_mut().find(|t| t.id == tid_shape) {
                                            if let Some(modulator) = t.modulators.get_mut(mi) {
                                                let pos = LfoShape::ALL.iter().position(|s| *s == modulator.shape).unwrap_or(0);
                                                modulator.shape = LfoShape::ALL[(pos + 1) % LfoShape::ALL.len()];
                                            }
                                        }
                                    });
                                    cx.notify();
                                }),
                            ),
                        ),
                )
                .child(rate_knob)
                .child(depth_knob)
                .child(phase_knob)
                .child(div().flex_1())
                .child(
                    theme.cell_btn(format!("lfo-del-{mi}"), "✕", false, theme.panel_alt).on_click(
                        cx.listener(move |this, _, _, cx| {
                            this.undo.record("remove lfo", &this.st.project);
                            this.st.project.remove_modulator(&tid_del, mi);
                            this.push_live();
                            cx.notify();
                        }),
                    ),
                )
        });

        div()
            .id("fx-modulation-card")
            .debug_selector(|| "fx-modulation-card".into())
            .flex()
            .flex_col()
            .gap_2()
            .p_3()
            .rounded_lg()
            .bg(rgb(colors.screen))
            .border_1()
            .border_color(rgb(colors.grid))
            .child(header)
            .child(div().flex().items_end().gap(px(1.)).children(key_strip))
            .children(sf_knobs)
            .children((track.modulators.is_empty()).then(|| {
                div()
                    .text_size(px(11.))
                    .text_color(rgb(colors.readout))
                    .child("No LFO modulators active · Click + Add LFO to sweep Cutoff, Resonance, Volume or Pan.")
            }))
            .children(lfo_rows)
    }

    fn fx_return_visual(&self, ri: usize, cx: &mut Context<Self>) -> gpui::Stateful<gpui::Div> {
        let colors = if self.config.light_theme {
            AnalyzerColors::LIGHT
        } else {
            AnalyzerColors::DARK
        };
        let accent = self.accent();
        let an = self.track_analyzer.analysis();
        let bars = an.spectrum;
        let is_rev = ri == 0;
        let ret = &self.st.project.returns;
        let (low_cut, high_cut) = if is_rev {
            (ret.reverb.low_cut_hz, ret.reverb.high_cut_hz)
        } else {
            (ret.delay.low_cut_hz, ret.delay.high_cut_hz)
        };
        let params: &[ReturnParam] = if is_rev {
            &ReturnParam::REVERB
        } else {
            &ReturnParam::DELAY
        };

        let rev_room = ret.reverb.room_size;
        let rev_pre = ret.reverb.predelay_ms;
        let rev_gain = ret.reverb.gain;
        let dly_fb = ret.delay.feedback;
        let dly_gain = ret.delay.gain;
        let dly_ping = ret.delay.mode == daw_core::project::EchoMode::PingPong;

        let spectrum_canvas = gpui::canvas(
            |_, _, _| (),
            move |bounds, _, window, _| {
                grid(
                    colors,
                    window,
                    bounds,
                    FREQ_TICKS.into_iter().map(|(hz, _)| frequency_offset(hz)),
                );
                let column = 1.0 / bars.len() as f32;
                for (i, &h) in bars.iter().enumerate() {
                    if h <= 0.0 {
                        continue;
                    }
                    fill_plot(window, bounds, i as f32 * column, 1.0 - h, column * 0.76, h, colors.fill);
                    fill_plot(window, bounds, i as f32 * column, 1.0 - h, column * 0.76, h.min(0.025), colors.signal);
                }
                if low_cut > 20.0 {
                    let x = frequency_offset(low_cut.clamp(SPECTRUM_MIN_HZ, SPECTRUM_MAX_HZ));
                    fill_plot(window, bounds, x, 0.0, 2.0 / f32::from(bounds.size.width).max(1.0), 1.0, colors.right);
                }
                if high_cut < 19_500.0 {
                    let x = frequency_offset(high_cut.clamp(SPECTRUM_MIN_HZ, SPECTRUM_MAX_HZ));
                    fill_plot(window, bounds, x, 0.0, 2.0 / f32::from(bounds.size.width).max(1.0), 1.0, colors.right);
                }
            },
        )
        .w_full()
        .h(px(120.))
        .flex_shrink_0();

        let env_canvas = gpui::canvas(
            |_, _, _| (),
            move |bounds, _, window, _| {
                grid(colors, window, bounds, (1..4).map(|i| i as f32 / 4.0));
                if is_rev {
                    let pre_x = (rev_pre as f32 / 250.0) * 0.25;
                    let mut path = gpui::PathBuilder::stroke(px(2.0));
                    for i in 0..=48 {
                        let t = i as f32 / 48.0;
                        let val = if t < pre_x {
                            0.0
                        } else {
                            let decay = 1.2 + (1.0 - rev_room) * 4.0;
                            rev_gain.min(1.0) * (-decay * (t - pre_x) * 2.5).exp()
                        };
                        let y = (1.0 - val * 0.85 - 0.05).clamp(0.05, 0.95);
                        let pt = bounds.origin + gpui::point(bounds.size.width * t, bounds.size.height * y);
                        if i == 0 {
                            path.move_to(pt);
                        } else {
                            path.line_to(pt);
                        }
                    }
                    if let Ok(built) = path.build() {
                        window.paint_path(built, rgb(colors.right));
                    }
                } else {
                    let mut amp = (dly_gain * 0.8).clamp(0.15, 0.95);
                    for tap in 0..8 {
                        let x = 0.08 + tap as f32 * 0.11;
                        let color = if dly_ping && tap % 2 == 1 { colors.right } else { colors.signal };
                        fill_plot(window, bounds, x, 1.0 - amp, 0.04, amp, color);
                        amp *= dly_fb.max(0.08);
                    }
                }
            },
        )
        .w_full()
        .h(px(74.))
        .flex_shrink_0();

        let knobs = div()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_around()
            .gap_2()
            .children(
                params
                    .iter()
                    .copied()
                    .map(|p| self.return_knob(ri, p, accent, 38.0, cx)),
            );

        div()
            .id("fx-return-visual")
            .debug_selector(|| "fx-return-visual".into())
            .flex()
            .flex_col()
            .gap_2()
            .p_3()
            .rounded_lg()
            .bg(rgb(colors.screen))
            .border_1()
            .border_color(rgb(colors.grid))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(div().text_size(px(14.)).text_color(rgb(colors.signal)).child(if is_rev {
                        "Reverb Return · Live Spectrum & Decay"
                    } else {
                        "Echo Return · Live Spectrum & Taps"
                    }))
                    .child(
                        div()
                            .font_family("monospace")
                            .text_size(px(11.))
                            .text_color(rgb(colors.readout))
                            .child(format!("RMS {}", level_db(an.rms))),
                    ),
            )
            .child(spectrum_canvas)
            .child(env_canvas)
            .child(knobs)
    }
}

trait ReadoutTint {
    fn text_label(self, color: u32) -> u32;
}

impl ReadoutTint for AnalyzerColors {
    fn text_label(self, color: u32) -> u32 {
        if color == self.fill {
            self.readout
        } else {
            color
        }
    }
}
