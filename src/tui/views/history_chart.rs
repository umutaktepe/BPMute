use std::collections::HashSet;

use chrono::{Local, TimeZone};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use super::super::app::TuiApp;
use super::super::hit_map::{ClickTarget, HitMap};
use super::super::trace::{
    TraceSample, TraceSeriesSpec, build_segments, clip_segments, column_to_time,
    compute_hr_y_bounds, compute_local_clock_ticks, is_valid_hr_bpm, render_horizontal_ref_lines,
    render_hr_y_labels, render_local_clock_x_axis, render_trace_series,
    render_vertical_time_gridlines, time_to_column,
};
use super::history::DerivedSessionEvents;
use crate::sleep_engine::Epoch;
use crate::storage::{SessionFullDetail, SessionListEntry, SessionStatus};

const HISTORY_MAX_GAP_MS: i64 = 30_000;

pub(super) fn render_epoch_chart(
    app: &TuiApp,
    entry: &SessionListEntry,
    detail_opt: Option<&SessionFullDetail>,
    events: &DerivedSessionEvents,
    area: Rect,
    buf: &mut Buffer,
    hit_map: &mut HitMap,
) -> u16 {
    if area.width < 10 || area.height < 4 {
        return 0;
    }

    let Some(detail) = detail_opt else {
        buf.set_string(
            area.x + 2,
            area.y + 1,
            "Loading session epoch detail...",
            app.theme.muted(),
        );
        return 0;
    };

    if detail.epochs.is_empty() {
        let msg = if entry.status == SessionStatus::Active {
            "Waiting for first 15s epoch..."
        } else {
            "Epochs were pruned by retention policy; trace unavailable."
        };
        buf.set_string(area.x + 2, area.y + 1, msg, app.theme.muted());
        return 0;
    }

    let left_label_w = 7u16; // e.g. "100bpm "
    let right_label_w = 5u16; // e.g. " 100%"
    let chart_x = area.x + left_label_w;
    let chart_w = area.width.saturating_sub(left_label_w + right_label_w);
    let show_x_axis = area.height >= 5;
    let reserved_rows = if show_x_axis { 3 } else { 2 }; // 1 top marker row, optional 1 X-axis row, 1 bottom legend row
    let chart_h = area.height.saturating_sub(reserved_rows);

    if chart_w < 5 || chart_h < 2 {
        return 0;
    }

    let chart_y = area.y + 1;
    let right_label_x = chart_x + chart_w + 1;
    let t_start = entry.start_ts_ms;
    let t_end = entry.end_ts_ms;
    let clock_ticks = compute_local_clock_ticks(t_start, t_end, chart_w, app.theme.ascii);

    let hr_samples: Vec<TraceSample> = detail
        .epochs
        .iter()
        .map(|ep| {
            let hr = ep.features.hr_bpm_60s;
            TraceSample {
                ts_ms: ep.ts_ms,
                value: is_valid_hr_bpm(hr).then_some(hr),
            }
        })
        .collect();
    let hr_segments = clip_segments(
        &build_segments(&hr_samples, HISTORY_MAX_GAP_MS),
        t_start,
        t_end,
    );

    let p_samples: Vec<TraceSample> = detail
        .epochs
        .iter()
        .map(|ep| TraceSample {
            ts_ms: ep.ts_ms,
            value: ep.p_sleep.is_finite().then(|| ep.p_sleep.clamp(0.0, 1.0)),
        })
        .collect();
    let p_sleep_segments = clip_segments(
        &build_segments(&p_samples, HISTORY_MAX_GAP_MS),
        t_start,
        t_end,
    );

    let (min_hr, max_hr) = compute_hr_y_bounds(
        hr_segments
            .iter()
            .flat_map(|seg| seg.iter().map(|pt| pt.value)),
        &[entry.warmup_mu_hr, entry.sleep_mu_hr],
    );

    // Left HR bpm Y-axis labels
    render_hr_y_labels(
        area.x,
        chart_y,
        chart_h,
        min_hr,
        max_hr,
        app.theme.muted(),
        buf,
    );

    // Right P(Sleep) percentage Y-axis labels (4-column scale)
    buf.set_string(right_label_x, chart_y, "100%", app.theme.muted());
    buf.set_string(
        right_label_x,
        chart_y + chart_h - 1,
        "  0%",
        app.theme.muted(),
    );

    // Vertical time gridlines and horizontal reference lines rendered underneath data curves
    let plot_area = Rect::new(chart_x, chart_y, chart_w, chart_h);
    render_vertical_time_gridlines(
        plot_area,
        buf,
        &clock_ticks,
        app.theme.muted(),
        app.theme.ascii,
    );
    let sleep_ref_style = app.theme.sparkline_sleep_ref().add_modifier(Modifier::DIM);
    render_horizontal_ref_lines(
        plot_area,
        buf,
        min_hr,
        max_hr,
        &[
            (entry.warmup_mu_hr, app.theme.sparkline_qw_ref()),
            (entry.sleep_mu_hr, sleep_ref_style),
        ],
        app.theme.ascii,
    );

    // Overlay P(Sleep) and HR curves (HR has foreground style priority; Braille masks ORed)
    let series = [
        TraceSeriesSpec {
            segments: &p_sleep_segments,
            y_min: 0.0,
            y_max: 1.0,
            style: app.theme.sparkline_sleep_ref(),
            ascii_point_char: '^',
        },
        TraceSeriesSpec {
            segments: &hr_segments,
            y_min: min_hr,
            y_max: max_hr,
            style: app.theme.sparkline_curve(),
            ascii_point_char: '*',
        },
    ];
    render_trace_series(plot_area, buf, t_start, t_end, &series, app.theme.ascii);

    // Topmost layer: [O], [T], [M] primary markers followed by derived [C], [R] revert markers
    let onset_char = if app.theme.ascii { 'O' } else { '▼' };
    let primary_markers = events
        .onset_ts_ms
        .iter()
        .map(|&ts| (ts, "[O]", onset_char, app.theme.warning()))
        .chain(
            events
                .trigger_ts_ms
                .iter()
                .map(|&ts| (ts, "[T]", 'T', app.theme.danger())),
        )
        .chain(
            events
                .manual_onset_ts_ms
                .into_iter()
                .map(|ts| (ts, "[M]", 'M', app.theme.success())),
        );

    let mut occupied_cols: HashSet<u16> = HashSet::new();
    let mut occupied_tag_ranges: Vec<(u16, u16)> = Vec::new();

    for (ts, tag, top_char, style) in primary_markers {
        if ts >= t_start && ts <= t_end {
            let offset = time_to_column(ts, t_start, t_end, chart_w, app.theme.ascii);
            let marker_x = chart_x + offset;
            let tag_w = tag.len() as u16;
            let max_tag_x = area.right().saturating_sub(tag_w);
            let preferred_x = marker_x.saturating_sub(1).min(max_tag_x);
            let tag_x = if occupied_tag_ranges.is_empty() {
                preferred_x
            } else {
                find_non_overlapping_tag_x(
                    preferred_x,
                    tag_w,
                    area.x,
                    max_tag_x,
                    &occupied_tag_ranges,
                )
                .unwrap_or(preferred_x)
            };
            buf.set_string(tag_x, area.y, tag, style);
            occupied_tag_ranges.push((tag_x, tag_x + tag_w));
            occupied_cols.insert(marker_x);
            draw_vertical_marker_column(buf, marker_x, chart_y, chart_h, top_char, style);
        }
    }

    let revert_markers = events
        .grace_cancel_ts_ms
        .iter()
        .map(|&ts| (ts, "[C]", 'C', app.theme.primary()))
        .chain(
            events
                .rapid_wake_ts_ms
                .iter()
                .map(|&ts| (ts, "[R]", 'R', app.theme.alert_strip(false))),
        );

    for (ts, tag, top_char, style) in revert_markers {
        if ts < t_start || ts > t_end {
            continue;
        }
        let offset = time_to_column(ts, t_start, t_end, chart_w, app.theme.ascii);
        let marker_x = chart_x + offset;
        if occupied_cols.insert(marker_x) {
            draw_vertical_marker_column(buf, marker_x, chart_y, chart_h, top_char, style);
        }
        let tag_w = tag.len() as u16;
        let max_tag_x = area.right().saturating_sub(tag_w);
        let preferred_x = marker_x.saturating_sub(1).min(max_tag_x);
        if let Some(tag_x) =
            find_non_overlapping_tag_x(preferred_x, tag_w, area.x, max_tag_x, &occupied_tag_ranges)
        {
            buf.set_string(tag_x, area.y, tag, style);
            occupied_tag_ranges.push((tag_x, tag_x + tag_w));
        }
    }

    // Emit render-aligned per-column HitMap targets across the plot area (ADR-0010)
    for col in 0..chart_w {
        hit_map.push_click(
            Rect::new(chart_x + col, chart_y, 1, chart_h),
            ClickTarget::HistoryChartCol(col),
        );
    }

    // Composite active inspect cursor highlight non-destructively onto plot column
    let inspect_col = app.history_inspect.col.map(|c| c.min(chart_w - 1));
    if let Some(col) = inspect_col {
        let cursor_x = chart_x + col;
        for row_y in chart_y..chart_y + chart_h {
            if let Some(c) = buf.cell_mut((cursor_x, row_y)) {
                let style = c.style().add_modifier(Modifier::REVERSED);
                c.set_style(style);
            }
        }
    }

    // X-axis local wall-clock row directly beneath plot area (when vertical height permits)
    let legend_y = if show_x_axis {
        let axis_y = chart_y + chart_h;
        render_local_clock_x_axis(
            chart_x,
            axis_y,
            chart_w,
            &clock_ticks,
            app.theme.muted(),
            buf,
        );
        axis_y + 1
    } else {
        chart_y + chart_h
    };

    // Legend or active inspect cursor readout line at bottom
    if legend_y < area.bottom() {
        let line = if let Some(col) = inspect_col {
            build_inspect_readout_line(
                app,
                &detail.epochs,
                col,
                t_start,
                t_end,
                chart_w,
                area.width.saturating_sub(2),
            )
        } else {
            build_legend_line(app, entry, events, area.width, sleep_ref_style)
        };
        buf.set_line(area.x + 1, legend_y, &line, area.width.saturating_sub(2));
    }

    chart_w
}

fn draw_vertical_marker_column(
    buf: &mut Buffer,
    marker_x: u16,
    chart_y: u16,
    chart_h: u16,
    top_char: char,
    style: Style,
) {
    for row_y in chart_y..chart_y + chart_h {
        if let Some(c) = buf.cell_mut((marker_x, row_y)) {
            c.set_char(if row_y == chart_y { top_char } else { '|' })
                .set_style(style);
        }
    }
}

fn find_non_overlapping_tag_x(
    preferred_x: u16,
    tag_w: u16,
    min_x: u16,
    max_x: u16,
    occupied: &[(u16, u16)],
) -> Option<u16> {
    if max_x < min_x {
        return None;
    }
    let overlaps = |x: u16| -> bool {
        let end = x + tag_w;
        occupied.iter().any(|&(s, e)| x < e && end > s)
    };
    if !overlaps(preferred_x) {
        return Some(preferred_x);
    }
    let max_dist = i32::from(max_x.saturating_sub(min_x));
    for dist in 1..=max_dist {
        for cand in [i32::from(preferred_x) + dist, i32::from(preferred_x) - dist] {
            if cand >= i32::from(min_x) && cand <= i32::from(max_x) && !overlaps(cand as u16) {
                return Some(cand as u16);
            }
        }
    }
    None
}

struct LegendMarker {
    long: &'static str,
    short: &'static str,
    style: Style,
}

fn build_legend_line<'a>(
    app: &TuiApp,
    entry: &SessionListEntry,
    events: &DerivedSessionEvents,
    area_width: u16,
    sleep_ref_style: Style,
) -> Line<'a> {
    let ref_char = if app.theme.ascii { '-' } else { '┄' };
    let has_cancel = !events.grace_cancel_ts_ms.is_empty();
    let has_rapid_wake = !events.rapid_wake_ts_ms.is_empty();
    let has_reverts = has_cancel || has_rapid_wake;
    let has_manual = events.manual_onset_ts_ms.is_some();

    let mut markers = vec![
        LegendMarker {
            long: "[O] Onset",
            short: "[O]",
            style: app.theme.warning(),
        },
        LegendMarker {
            long: "[T] Trigger",
            short: "[T]",
            style: app.theme.danger(),
        },
    ];
    if has_manual || !has_reverts {
        markers.push(LegendMarker {
            long: "[M] Manual",
            short: "[M]",
            style: app.theme.success(),
        });
    }
    if has_cancel {
        markers.push(LegendMarker {
            long: "[C] Cancel",
            short: "[C]",
            style: app.theme.primary(),
        });
    }
    if has_rapid_wake {
        markers.push(LegendMarker {
            long: "[R] Rapid Wake",
            short: "[R]",
            style: app.theme.alert_strip(false),
        });
    }

    let avail_w = usize::from(area_width.saturating_sub(2));
    let wide = area_width >= 66;
    let mut use_long = wide;
    let mut include_qw = entry.warmup_mu_hr.is_some();
    let mut include_sleep = entry.sleep_mu_hr.is_some()
        && ((!has_reverts && area_width >= 52) || (has_reverts && wide));
    let mut compact_curve = false;
    let mut marker_sep = " ";
    let prefix_sep = if has_reverts { " " } else { "  " };

    struct MeasuredLegend {
        prefixes: Vec<(String, Style)>,
        markers: Vec<(&'static str, Style)>,
        total_w: usize,
    }

    let measure = |use_long: bool,
                   include_qw: bool,
                   include_sleep: bool,
                   compact_curve: bool,
                   m_sep: &str|
     -> MeasuredLegend {
        let (hr_lbl, p_lbl) = match (app.theme.ascii, compact_curve) {
            (true, false) => ("* HR", "^ P(Sleep)"),
            (true, true) => ("*HR", "^P(S)"),
            (false, false) => ("● HR", "▲ P(Sleep)"),
            (false, true) => ("●HR", "▲P(S)"),
        };
        let mut prefixes = vec![
            (hr_lbl.to_string(), app.theme.sparkline_curve()),
            (p_lbl.to_string(), app.theme.sparkline_sleep_ref()),
        ];
        if include_qw && let Some(qw) = entry.warmup_mu_hr {
            prefixes.push((
                format!("{ref_char} QW:{qw:.0}"),
                app.theme.sparkline_qw_ref(),
            ));
        }
        if include_sleep && let Some(sl) = entry.sleep_mu_hr {
            prefixes.push((format!("{ref_char} Sleep:{sl:.0}"), sleep_ref_style));
        }
        let m_texts: Vec<(&'static str, Style)> = markers
            .iter()
            .map(|m| (if use_long { m.long } else { m.short }, m.style))
            .collect();
        let p_len: usize = prefixes.iter().map(|(s, _)| s.chars().count()).sum();
        let m_len: usize = m_texts.iter().map(|(s, _)| s.chars().count()).sum();
        let total_w = p_len
            + prefix_sep.len() * prefixes.len()
            + m_len
            + m_sep.len() * m_texts.len().saturating_sub(1);
        MeasuredLegend {
            prefixes,
            markers: m_texts,
            total_w,
        }
    };

    if has_reverts {
        let mut total = measure(
            use_long,
            include_qw,
            include_sleep,
            compact_curve,
            marker_sep,
        )
        .total_w;
        if total > avail_w && include_sleep {
            include_sleep = false;
            total = measure(
                use_long,
                include_qw,
                include_sleep,
                compact_curve,
                marker_sep,
            )
            .total_w;
        }
        if total > avail_w && use_long {
            use_long = false;
            total = measure(
                use_long,
                include_qw,
                include_sleep,
                compact_curve,
                marker_sep,
            )
            .total_w;
        }
        if total > avail_w && include_qw {
            include_qw = false;
            total = measure(
                use_long,
                include_qw,
                include_sleep,
                compact_curve,
                marker_sep,
            )
            .total_w;
        }
        if total > avail_w {
            marker_sep = "";
            total = measure(
                use_long,
                include_qw,
                include_sleep,
                compact_curve,
                marker_sep,
            )
            .total_w;
        }
        if total > avail_w {
            compact_curve = true;
        }
    }

    let mut measured = measure(
        use_long,
        include_qw,
        include_sleep,
        compact_curve,
        marker_sep,
    );
    // Preserve `[T] Trigger` on wide terminals (`>= 66`) even if other markers had to compact
    if wide && !use_long {
        for (idx, item) in measured.markers.iter_mut().enumerate() {
            if markers[idx].short == "[T]" {
                let candidate_extra =
                    markers[idx].long.chars().count() - markers[idx].short.chars().count();
                if measured.total_w + candidate_extra <= avail_w {
                    item.0 = markers[idx].long;
                    measured.total_w += candidate_extra;
                }
            }
        }
    }

    let mut spans = Vec::new();
    for (idx, (text, style)) in measured.prefixes.into_iter().enumerate() {
        if idx > 0 {
            spans.push(Span::styled(prefix_sep, app.theme.muted()));
        }
        spans.push(Span::styled(text, style));
    }
    spans.push(Span::styled(prefix_sep, app.theme.muted()));
    for (idx, (text, style)) in measured.markers.into_iter().enumerate() {
        if idx > 0 && !marker_sep.is_empty() {
            spans.push(Span::styled(marker_sep, app.theme.muted()));
        }
        spans.push(Span::styled(text, style));
    }
    Line::from(spans)
}

fn build_inspect_readout_line<'a>(
    app: &TuiApp,
    epochs: &[Epoch],
    col: u16,
    t_start: i64,
    t_end: i64,
    chart_w: u16,
    avail_w: u16,
) -> Line<'a> {
    let col_ts = column_to_time(col, t_start, t_end, chart_w, app.theme.ascii);
    let step_ms = if chart_w > 1 && t_end > t_start {
        (t_end - t_start) / i64::from(chart_w - 1)
    } else {
        0
    };
    let tolerance_ms = (step_ms / 2).max(HISTORY_MAX_GAP_MS / 2);

    let mut has_any_epoch = false;
    let mut best_hr: Option<(i64, f64)> = None;
    let mut best_p: Option<(i64, f64)> = None;

    for ep in epochs {
        if ep.ts_ms < t_start || ep.ts_ms > t_end {
            continue;
        }
        let dist = (ep.ts_ms - col_ts).abs();
        if dist > tolerance_ms {
            continue;
        }
        has_any_epoch = true;
        if is_valid_hr_bpm(ep.features.hr_bpm_60s)
            && best_hr.is_none_or(|(best_d, _)| dist < best_d)
        {
            best_hr = Some((dist, ep.features.hr_bpm_60s));
        }
        if ep.p_sleep.is_finite() && best_p.is_none_or(|(best_d, _)| dist < best_d) {
            best_p = Some((dist, ep.p_sleep.clamp(0.0, 1.0)));
        }
    }

    let hms = format_local_hhmmss(col_ts).unwrap_or_else(|| "00:00:00".to_string());
    let hr_str = best_hr.map_or_else(|| "--".to_string(), |(_, v)| format!("{v:.0}"));
    let p_str = best_p.map_or_else(|| "--".to_string(), |(_, p)| format!("{:.0}", p * 100.0));
    let is_gap = !has_any_epoch;

    let mut spans = vec![Span::styled(format!("@ {hms}"), app.theme.primary())];
    if avail_w < 36 {
        if is_gap {
            spans.push(Span::styled(" -- (gap)", app.theme.warning()));
        } else {
            spans.push(Span::styled(
                format!(" {hr_str}bpm"),
                app.theme.sparkline_curve(),
            ));
            spans.push(Span::styled(
                format!(" {p_str}%"),
                app.theme.sparkline_sleep_ref(),
            ));
        }
        return Line::from(spans);
    }

    let sep = if is_gap && avail_w < 44 { " " } else { "  " };
    spans.push(Span::styled(format!("{sep}HR: "), app.theme.muted()));
    spans.push(Span::styled(
        format!("{hr_str} bpm"),
        if best_hr.is_some() {
            app.theme.sparkline_curve()
        } else {
            app.theme.muted()
        },
    ));
    spans.push(Span::styled(format!("{sep}P(Sleep): "), app.theme.muted()));
    spans.push(Span::styled(
        format!("{p_str}%"),
        if best_p.is_some() {
            app.theme.sparkline_sleep_ref()
        } else {
            app.theme.muted()
        },
    ));
    if is_gap {
        spans.push(Span::styled(format!("{sep}(gap)"), app.theme.warning()));
    }
    Line::from(spans)
}

fn format_local_hhmmss(ts_ms: i64) -> Option<String> {
    Local
        .timestamp_millis_opt(ts_ms)
        .earliest()
        .map(|dt| dt.format("%H:%M:%S").to_string())
}
