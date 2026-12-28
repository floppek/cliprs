//! Custom-painted interactive timeline scrubber and trim bar for the clip editor.
//!
//! Features a recessed `#121419` track (`44px`), time-ruler ticks, IDR keyframe markers,
//! dimmed trimmed-out regions, accent-outlined keep window, tactile `10px` pill In/Out
//! handles that never push each other, a crisp white playhead needle, and a floating
//! monospace hover timestamp pill.

use egui::{
    Align2, Color32, CornerRadius, CursorIcon, Pos2, Rect, Sense, Stroke, StrokeKind, Ui, Vec2,
};

use crate::ui::theme::{
    font_mono, format_timestamp_precise, ACCENT, ACCENT_HOVER, ACCENT_SOFT, BG_INPUT, BORDER_HOVER,
    BORDER_SUBTLE, CORNER_CONTROL, CORNER_PILL, CORNER_SM, OVERLAY_PILL_BG, TEXT_PRIMARY,
    TEXT_SECONDARY, TIMELINE_DIM_MASK,
};

/// Minimum allowed trim span in seconds when clamping drag handles.
pub const DEFAULT_MIN_TRIM_SPAN_SECS: f64 = 0.2;

/// Active pointer drag target on the timeline widget.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TimelineDragMode {
    #[default]
    None,
    InHandle,
    OutHandle,
    Playhead,
}

/// Mutable state and clip metadata passed to [`timeline_scrubber`].
pub struct TimelineState<'a> {
    pub id_salt: &'a str,
    pub duration_secs: f64,
    pub playhead_secs: &'a mut f64,
    pub trim_in_secs: &'a mut f64,
    pub trim_out_secs: &'a mut f64,
    pub keyframes_secs: &'a [f64],
    pub snap_in_to_keyframe: bool,
    pub min_span_secs: f64,
    pub drag_mode: &'a mut TimelineDragMode,
}

/// Interaction signals emitted by [`timeline_scrubber`] on the current frame.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct TimelineOutput {
    /// Playhead position changed via click or scrub.
    pub playhead_changed: bool,
    /// Either `trim_in_secs` or `trim_out_secs` changed.
    pub trim_changed: bool,
    /// Pointer interaction began (pause active playback).
    pub interaction_started: bool,
    /// Pointer drag released or click finished (request exact final frame decode).
    pub interaction_ended: bool,
    /// Timestamp currently under the pointer (if hovered).
    pub hovered_time_secs: Option<f64>,
}

/// Render the interactive custom-painted timeline scrubber and trim bar.
pub fn timeline_scrubber(ui: &mut Ui, state: TimelineState<'_>) -> TimelineOutput {
    let mut out = TimelineOutput::default();
    let duration = if state.duration_secs.is_finite() && state.duration_secs > 0.0 {
        state.duration_secs
    } else {
        0.001
    };
    let min_span = state.min_span_secs.max(0.01).min(duration);

    let track_height = 44.0;
    let top_headroom = 10.0;
    let bottom_clearance = 4.0;
    let total_height = top_headroom + track_height + bottom_clearance;

    let avail_w = ui.available_width().max(120.0);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(avail_w, total_height), Sense::hover());
    let id = ui.make_persistent_id(state.id_salt);
    let response = ui.interact(rect, id, Sense::click_and_drag());

    let track_pad_x = 10.0;
    let track_rect = Rect::from_min_max(
        Pos2::new(rect.left() + track_pad_x, rect.top() + top_headroom),
        Pos2::new(
            (rect.right() - track_pad_x).max(rect.left() + track_pad_x + 1.0),
            rect.top() + top_headroom + track_height,
        ),
    );
    let track_w = track_rect.width().max(1.0);

    let time_to_x = |secs: f64| -> f32 {
        let frac = (secs / duration).clamp(0.0, 1.0) as f32;
        track_rect.left() + frac * track_w
    };
    let x_to_time = |x: f32| -> f64 {
        let frac = ((x - track_rect.left()) / track_w).clamp(0.0, 1.0) as f64;
        frac * duration
    };

    let in_x_before = time_to_x(*state.trim_in_secs);
    let out_x_before = time_to_x(*state.trim_out_secs);
    let handle_hit_radius = 11.0;

    // Hover cursor & hovered timestamp readout.
    let hover_pos = response.hover_pos();
    let hovered_handle = hover_pos.map(|pos| {
        pick_hit_target(
            pos,
            track_rect,
            in_x_before,
            out_x_before,
            handle_hit_radius,
        )
    });

    if let Some(pos) = hover_pos {
        out.hovered_time_secs = Some(x_to_time(pos.x));
        match hovered_handle.unwrap_or(TimelineDragMode::Playhead) {
            TimelineDragMode::InHandle | TimelineDragMode::OutHandle => {
                ui.ctx().set_cursor_icon(CursorIcon::ResizeHorizontal);
            }
            TimelineDragMode::Playhead | TimelineDragMode::None => {
                ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
            }
        }
    }

    // Begin drag
    if response.drag_started() {
        if let Some(pos) = response.interact_pointer_pos() {
            *state.drag_mode = pick_hit_target(
                pos,
                track_rect,
                in_x_before,
                out_x_before,
                handle_hit_radius,
            );
            out.interaction_started = true;
        }
    }

    // Active drag updates
    if response.dragged() {
        match *state.drag_mode {
            TimelineDragMode::InHandle | TimelineDragMode::OutHandle => {
                ui.ctx().set_cursor_icon(CursorIcon::ResizeHorizontal);
            }
            _ => {
                ui.ctx().set_cursor_icon(CursorIcon::Grabbing);
            }
        }

        if let Some(pos) = response.interact_pointer_pos() {
            let target_t = x_to_time(pos.x);
            match *state.drag_mode {
                TimelineDragMode::InHandle => {
                    let next_in = drag_trim_in(
                        target_t,
                        *state.trim_out_secs,
                        duration,
                        min_span,
                        state.snap_in_to_keyframe,
                        state.keyframes_secs,
                    );
                    if (next_in - *state.trim_in_secs).abs() > 1e-6 {
                        *state.trim_in_secs = next_in;
                        out.trim_changed = true;
                    }
                    if (next_in - *state.playhead_secs).abs() > 1e-6 {
                        *state.playhead_secs = next_in;
                        out.playhead_changed = true;
                    }
                }
                TimelineDragMode::OutHandle => {
                    let next_out = drag_trim_out(target_t, *state.trim_in_secs, duration, min_span);
                    if (next_out - *state.trim_out_secs).abs() > 1e-6 {
                        *state.trim_out_secs = next_out;
                        out.trim_changed = true;
                    }
                    if (next_out - *state.playhead_secs).abs() > 1e-6 {
                        *state.playhead_secs = next_out;
                        out.playhead_changed = true;
                    }
                }
                TimelineDragMode::Playhead | TimelineDragMode::None => {
                    let next_p = target_t.clamp(0.0, duration);
                    if (next_p - *state.playhead_secs).abs() > 1e-6 {
                        *state.playhead_secs = next_p;
                        out.playhead_changed = true;
                    }
                }
            }
        }
    } else if response.clicked() {
        if let Some(pos) = response.interact_pointer_pos() {
            let next_p = x_to_time(pos.x).clamp(0.0, duration);
            *state.playhead_secs = next_p;
            out.interaction_started = true;
            out.playhead_changed = true;
            out.interaction_ended = true;
        }
    }

    if response.drag_stopped() {
        *state.drag_mode = TimelineDragMode::None;
        out.interaction_ended = true;
    }

    if !ui.is_rect_visible(rect) {
        return out;
    }

    // Paint timeline layers.
    let painter = ui.painter();

    // 1. Recessed rounded track well (`#121419`, 44px height, 8px radius).
    painter.rect(
        track_rect,
        CORNER_CONTROL,
        BG_INPUT,
        Stroke::new(1.0, BORDER_SUBTLE),
        StrokeKind::Inside,
    );

    // 2. Subtle filmstrip dividers & smart time-ruler ticks inside track.
    let cell_stroke = Stroke::new(1.0, Color32::from_rgba_unmultiplied_const(255, 255, 255, 8));
    let cell_count = ((track_w / 56.0).round() as usize).clamp(4, 20);
    for i in 1..cell_count {
        let cx = track_rect.left() + (i as f32 / cell_count as f32) * track_w;
        painter.vline(
            cx,
            (track_rect.top() + 2.0)..=(track_rect.bottom() - 2.0),
            cell_stroke,
        );
    }

    let tick_step = choose_ruler_step_secs(duration, track_w);
    let tick_stroke = Stroke::new(
        1.0,
        Color32::from_rgba_unmultiplied_const(255, 255, 255, 22),
    );
    let mut t = tick_step;
    while t < duration - 0.01 {
        let tx = time_to_x(t);
        painter.vline(
            tx,
            (track_rect.bottom() - 7.0)..=(track_rect.bottom() - 2.0),
            tick_stroke,
        );
        t += tick_step;
    }

    // 3. IDR keyframe markers along upper rail.
    let in_x = time_to_x(*state.trim_in_secs);
    let out_x = time_to_x(*state.trim_out_secs);
    for &kf_ts in state.keyframes_secs {
        let kx = time_to_x(kf_ts);
        let inside_keep = kx >= in_x && kx <= out_x;
        let kf_color = if inside_keep {
            Color32::from_rgba_unmultiplied_const(147, 197, 253, 120)
        } else {
            Color32::from_rgba_unmultiplied_const(156, 163, 175, 58)
        };
        painter.vline(
            kx,
            (track_rect.top() + 3.0)..=(track_rect.top() + 10.0),
            Stroke::new(1.0, kf_color),
        );
        painter.circle_filled(Pos2::new(kx, track_rect.top() + 10.5), 1.4, kf_color);
    }

    // 4. Dimmed trimmed-out masks outside `[trim_in, trim_out]`.
    if in_x > track_rect.left() + 1.0 {
        let left_mask = Rect::from_min_max(track_rect.min, Pos2::new(in_x, track_rect.bottom()));
        painter.rect_filled(
            left_mask,
            CornerRadius {
                nw: 8,
                sw: 8,
                ne: 0,
                se: 0,
            },
            TIMELINE_DIM_MASK,
        );
    }
    if out_x < track_rect.right() - 1.0 {
        let right_mask = Rect::from_min_max(Pos2::new(out_x, track_rect.top()), track_rect.max);
        painter.rect_filled(
            right_mask,
            CornerRadius {
                nw: 0,
                sw: 0,
                ne: 8,
                se: 8,
            },
            TIMELINE_DIM_MASK,
        );
    }

    // 5. Accent-outlined active keep window `[trim_in, trim_out]`.
    let sel_rect = Rect::from_min_max(
        Pos2::new(in_x, track_rect.top()),
        Pos2::new(out_x.max(in_x + 2.0), track_rect.bottom()),
    );
    painter.rect_filled(sel_rect, CornerRadius::ZERO, ACCENT_SOFT);
    painter.hline(
        sel_rect.left()..=sel_rect.right(),
        track_rect.top() + 1.0,
        Stroke::new(2.0, ACCENT),
    );
    painter.hline(
        sel_rect.left()..=sel_rect.right(),
        track_rect.bottom() - 1.0,
        Stroke::new(2.0, ACCENT),
    );

    // 6. Tactile 10px wide pill trim handles (`In` and `Out`) with crisp grip lines.
    let handle_w = 10.0;
    let in_handle = Rect::from_min_max(
        Pos2::new(in_x - handle_w * 0.5, track_rect.top() - 1.0),
        Pos2::new(in_x + handle_w * 0.5, track_rect.bottom() + 1.0),
    );
    let out_handle = Rect::from_min_max(
        Pos2::new(out_x - handle_w * 0.5, track_rect.top() - 1.0),
        Pos2::new(out_x + handle_w * 0.5, track_rect.bottom() + 1.0),
    );

    let in_hot = *state.drag_mode == TimelineDragMode::InHandle
        || (*state.drag_mode == TimelineDragMode::None
            && hovered_handle == Some(TimelineDragMode::InHandle));
    let out_hot = *state.drag_mode == TimelineDragMode::OutHandle
        || (*state.drag_mode == TimelineDragMode::None
            && hovered_handle == Some(TimelineDragMode::OutHandle));

    let in_t = ui.ctx().animate_bool_responsive(id.with("in_hot"), in_hot);
    let out_t = ui
        .ctx()
        .animate_bool_responsive(id.with("out_hot"), out_hot);

    for (h_rect, hot_t) in [(in_handle, in_t), (out_handle, out_t)] {
        let fill = ACCENT.lerp_to_gamma(ACCENT_HOVER, hot_t);
        painter.rect_filled(h_rect, CORNER_SM, fill);

        let grip_col = BG_INPUT;
        let grip_top = h_rect.top() + 12.0;
        let grip_bot = h_rect.bottom() - 12.0;
        painter.vline(
            h_rect.center().x - 1.4,
            grip_top..=grip_bot,
            Stroke::new(1.1, grip_col),
        );
        painter.vline(
            h_rect.center().x + 1.4,
            grip_top..=grip_bot,
            Stroke::new(1.1, grip_col),
        );
    }

    // 7. Crisp white vertical playhead needle with dark contrast halo & rounded top cap.
    let play_x = time_to_x(*state.playhead_secs);
    let needle_top = rect.top() + 5.0;
    let needle_bottom = track_rect.bottom() + 2.0;
    painter.vline(
        play_x,
        needle_top..=needle_bottom,
        Stroke::new(4.0, Color32::from_rgba_unmultiplied_const(9, 10, 13, 140)),
    );
    painter.vline(
        play_x,
        needle_top..=needle_bottom,
        Stroke::new(2.0, Color32::WHITE),
    );

    let cap_rect =
        Rect::from_center_size(Pos2::new(play_x, rect.top() + 5.5), Vec2::new(10.0, 8.0));
    painter.rect_filled(cap_rect, CORNER_PILL, Color32::WHITE);

    // 8. Floating hover / scrub timestamp pill above the timeline.
    let pill_info = if *state.drag_mode != TimelineDragMode::None {
        let ts = match *state.drag_mode {
            TimelineDragMode::InHandle => *state.trim_in_secs,
            TimelineDragMode::OutHandle => *state.trim_out_secs,
            TimelineDragMode::Playhead | TimelineDragMode::None => *state.playhead_secs,
        };
        Some((time_to_x(ts), ts, true))
    } else {
        hover_pos.map(|pos| {
            (
                pos.x.clamp(track_rect.left(), track_rect.right()),
                x_to_time(pos.x),
                false,
            )
        })
    };

    if let Some((px, ts, is_dragging)) = pill_info {
        let label = format_timestamp_precise(ts);
        let text_col = if is_dragging {
            TEXT_PRIMARY
        } else {
            TEXT_SECONDARY
        };
        let galley = painter.layout_no_wrap(label, font_mono(11.0), text_col);
        let pill_size = galley.size() + Vec2::new(12.0, 5.0);
        let half_w = pill_size.x * 0.5;
        let clamped_x = px.clamp(rect.left() + half_w, rect.right() - half_w);
        let pill_rect = Align2::CENTER_BOTTOM
            .anchor_size(Pos2::new(clamped_x, track_rect.top() - 6.0), pill_size);
        painter.rect(
            pill_rect,
            CORNER_SM,
            OVERLAY_PILL_BG,
            Stroke::new(1.0, BORDER_HOVER),
            StrokeKind::Inside,
        );
        painter.galley(pill_rect.center() - galley.size() * 0.5, galley, text_col);
    }

    out
}

// ============================================================================
// Pure Timeline Geometry & Non-Pushing Drag Clamping Math (Unit-Tested)
// ============================================================================

/// Pick which timeline element a pointer hit (Playhead cap, In handle, Out handle, or scrub).
pub fn pick_hit_target(
    pos: Pos2,
    track_rect: Rect,
    in_x: f32,
    out_x: f32,
    handle_hit_radius: f32,
) -> TimelineDragMode {
    if pos.y < track_rect.top() {
        return TimelineDragMode::Playhead;
    }

    let d_in = (pos.x - in_x).abs();
    let d_out = (pos.x - out_x).abs();
    let hits_in = d_in <= handle_hit_radius;
    let hits_out = d_out <= handle_hit_radius;

    match (hits_in, hits_out) {
        (true, true) => {
            if pos.x <= (in_x + out_x) * 0.5 {
                TimelineDragMode::InHandle
            } else {
                TimelineDragMode::OutHandle
            }
        }
        (true, false) => TimelineDragMode::InHandle,
        (false, true) => TimelineDragMode::OutHandle,
        (false, false) => TimelineDragMode::Playhead,
    }
}

/// Compute the new `trim_in` timestamp during a drag without ever pushing `current_out`.
pub fn drag_trim_in(
    target_secs: f64,
    current_out: f64,
    duration: f64,
    min_span: f64,
    snap_to_keyframe: bool,
    keyframes: &[f64],
) -> f64 {
    if !duration.is_finite() || duration <= 0.0 {
        return 0.0;
    }
    let out_clamped = current_out.clamp(0.0, duration);
    let eff_min_span = min_span.max(0.0).min(duration);
    let max_in = (out_clamped - eff_min_span).max(0.0);
    let raw = if target_secs.is_finite() {
        target_secs.clamp(0.0, max_in)
    } else {
        0.0
    };

    if snap_to_keyframe && !keyframes.is_empty() {
        let threshold = raw + 0.001;
        let mut best: Option<f64> = None;
        for &kf in keyframes {
            if kf.is_finite() && kf <= threshold && kf <= max_in + 0.001 {
                best = Some(kf.clamp(0.0, max_in));
            } else if kf > threshold {
                break;
            }
        }
        best.unwrap_or(keyframes[0]).clamp(0.0, max_in)
    } else {
        raw
    }
}

/// Compute the new `trim_out` timestamp during a drag without ever pushing `current_in`.
pub fn drag_trim_out(target_secs: f64, current_in: f64, duration: f64, min_span: f64) -> f64 {
    if !duration.is_finite() || duration <= 0.0 {
        return 0.0;
    }
    let in_clamped = current_in.clamp(0.0, duration);
    let eff_min_span = min_span.max(0.0).min(duration);
    let min_out = (in_clamped + eff_min_span).min(duration);
    if target_secs.is_finite() {
        target_secs.clamp(min_out, duration)
    } else {
        duration
    }
}

/// Choose a clean human-friendly ruler tick interval (in seconds) based on duration & pixel width.
pub fn choose_ruler_step_secs(duration_secs: f64, track_width_px: f32) -> f64 {
    const CANDIDATES: [f64; 9] = [0.5, 1.0, 2.0, 5.0, 10.0, 15.0, 30.0, 60.0, 120.0];
    let max_ticks = (track_width_px / 28.0).max(2.0) as f64;
    for step in CANDIDATES {
        if duration_secs / step <= max_ticks {
            return step;
        }
    }
    120.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dragging_in_handle_clamps_without_pushing_out_handle() {
        let kfs = [0.0, 2.0, 4.0, 6.0, 8.0, 10.0];
        let current_out = 5.0;

        // Dragging past Out stops cleanly at (Out - min_span) without ever moving Out.
        let next_in = drag_trim_in(9.5, current_out, 12.0, 0.2, false, &kfs);
        assert!((next_in - 4.8).abs() < 1e-6);

        // With keyframe snapping enabled, dragging past Out snaps to the latest IDR <= max_in (4.0).
        let snapped_in = drag_trim_in(9.5, current_out, 12.0, 0.2, true, &kfs);
        assert!((snapped_in - 4.0).abs() < 1e-6);

        // Dragging negative clamps at 0.0.
        let zero_in = drag_trim_in(-3.0, current_out, 12.0, 0.2, false, &kfs);
        assert_eq!(zero_in, 0.0);
    }

    #[test]
    fn dragging_out_handle_clamps_without_pushing_in_handle() {
        let current_in = 6.0;

        // Dragging before In stops cleanly at (In + min_span) without ever moving In.
        let next_out = drag_trim_out(2.0, current_in, 12.0, 0.2);
        assert!((next_out - 6.2).abs() < 1e-6);

        // Dragging beyond EOF clamps cleanly to duration.
        let eof_out = drag_trim_out(99.0, current_in, 12.0, 0.2);
        assert_eq!(eof_out, 12.0);
    }

    #[test]
    fn hit_testing_disambiguates_overlapping_handles_and_playhead_headroom() {
        let track = Rect::from_min_max(Pos2::new(10.0, 10.0), Pos2::new(310.0, 54.0));

        // Pointer in top cap headroom always grabs Playhead.
        assert_eq!(
            pick_hit_target(Pos2::new(50.0, 4.0), track, 50.0, 200.0, 11.0),
            TimelineDragMode::Playhead
        );

        // Near In vs Out picks the right handle.
        assert_eq!(
            pick_hit_target(Pos2::new(53.0, 30.0), track, 50.0, 200.0, 11.0),
            TimelineDragMode::InHandle
        );
        assert_eq!(
            pick_hit_target(Pos2::new(196.0, 30.0), track, 50.0, 200.0, 11.0),
            TimelineDragMode::OutHandle
        );

        // Closely adjacent handles split cleanly at midpoint so neither is ever trapped.
        assert_eq!(
            pick_hit_target(Pos2::new(101.0, 30.0), track, 100.0, 108.0, 11.0),
            TimelineDragMode::InHandle
        );
        assert_eq!(
            pick_hit_target(Pos2::new(107.0, 30.0), track, 100.0, 108.0, 11.0),
            TimelineDragMode::OutHandle
        );

        // Middle of track scrubs playhead.
        assert_eq!(
            pick_hit_target(Pos2::new(125.0, 30.0), track, 50.0, 200.0, 11.0),
            TimelineDragMode::Playhead
        );
    }

    #[test]
    fn ruler_step_adapts_cleanly_to_clip_duration() {
        assert_eq!(choose_ruler_step_secs(10.0, 600.0), 0.5);
        assert_eq!(choose_ruler_step_secs(30.0, 420.0), 2.0);
        assert_eq!(choose_ruler_step_secs(120.0, 420.0), 10.0);
    }

    #[test]
    fn drag_trim_in_handles_non_zero_first_keyframe_and_tiny_clips() {
        let kfs = [0.5, 2.5, 4.5];
        // When raw < first keyframe, snap to first keyframe clamped inside max_in.
        assert!((drag_trim_in(0.1, 4.5, 6.0, 0.2, true, &kfs) - 0.5).abs() < 1e-6);
        // If max_in is smaller than the first keyframe, clamp safely to max_in.
        assert!((drag_trim_in(0.1, 0.4, 6.0, 0.2, true, &kfs) - 0.2).abs() < 1e-6);
        // Ultra-short clip shorter than default min_span clamps safely without NaN/inversion.
        let tiny_in = drag_trim_in(0.5, 0.1, 0.1, 0.2, false, &[]);
        let tiny_out = drag_trim_out(0.0, tiny_in, 0.1, 0.2);
        assert!((tiny_in - 0.0).abs() < 1e-6);
        assert!((tiny_out - 0.1).abs() < 1e-6);
    }

    #[test]
    fn timeline_clamped_handle_drag_does_not_spam_playhead_changed() {
        let ctx = egui::Context::default();
        let mut playhead = 0.0;
        let mut trim_in = 0.0;
        let mut trim_out = 10.0;
        let mut drag_mode = TimelineDragMode::None;

        let run_frame = |events: Vec<egui::Event>,
                         playhead: &mut f64,
                         trim_in: &mut f64,
                         trim_out: &mut f64,
                         drag_mode: &mut TimelineDragMode| {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(400.0, 100.0))),
                events,
                ..Default::default()
            };
            let mut result = TimelineOutput::default();
            let mut out = ctx.run_ui(input, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    result = timeline_scrubber(
                        ui,
                        TimelineState {
                            id_salt: "clamp_test",
                            duration_secs: 10.0,
                            playhead_secs: playhead,
                            trim_in_secs: trim_in,
                            trim_out_secs: trim_out,
                            keyframes_secs: &[0.0, 2.0, 4.0, 6.0, 8.0],
                            snap_in_to_keyframe: false,
                            min_span_secs: 0.2,
                            drag_mode,
                        },
                    );
                });
            });
            out.textures_delta.clear();
            result
        };

        // Initial layout frame.
        let _ = run_frame(
            vec![],
            &mut playhead,
            &mut trim_in,
            &mut trim_out,
            &mut drag_mode,
        );
        // Grab In handle at left edge (x~10-20, y~35).
        let start = Pos2::new(18.0, 35.0);
        let _ = run_frame(
            vec![
                egui::Event::PointerMoved(start),
                egui::Event::PointerButton {
                    pos: start,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            &mut playhead,
            &mut trim_in,
            &mut trim_out,
            &mut drag_mode,
        );
        // Drag further left past 0.0 -> already clamped at 0.0, should not spam playhead_changed.
        let left_past = Pos2::new(-50.0, 35.0);
        let out_drag = run_frame(
            vec![egui::Event::PointerMoved(left_past)],
            &mut playhead,
            &mut trim_in,
            &mut trim_out,
            &mut drag_mode,
        );
        assert!(!out_drag.trim_changed);
        assert!(!out_drag.playhead_changed);
        assert_eq!(trim_in, 0.0);
        assert_eq!(playhead, 0.0);

        // Release ends drag cleanly.
        let out_up = run_frame(
            vec![egui::Event::PointerButton {
                pos: left_past,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
            &mut playhead,
            &mut trim_in,
            &mut trim_out,
            &mut drag_mode,
        );
        assert!(out_up.interaction_ended);
        assert_eq!(drag_mode, TimelineDragMode::None);
    }
}
