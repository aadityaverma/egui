//! The six plot-based visualisations, drawn with `egui_plot` 0.36:
//! `chart`, `bars`, `boxplot`, `band`, `heatmap` and `timeline`.
//!
//! Each function draws a strong title (so tests and screen readers can find it)
//! and one [`egui_plot::Plot`]. Plot ids come from the caller's `ui.id()`, which
//! `show_nodes` already makes unique per node (`push_id(index)`), so two charts
//! on one page never share zoom or pan state.

use super::model::{BarItem, BoxItem, ChartStyle, Series, TimelineRow};
use egui::{Color32, Stroke, Ui};
use egui_plot::{
    Bar, BarChart, BoxElem, BoxPlot, BoxSpread, FilledArea, GridMark, Heatmap, Legend, Line, Plot,
    PlotPoint, Points, Polygon,
};
use std::ops::RangeInclusive;

/// Height of every plot, in points. Width is whatever the parent offers.
pub const PLOT_HEIGHT: f32 = 220.0;

/// A stable categorical palette. Series and states take colours in order of
/// first appearance, so the same reply always looks the same.
const PALETTE: [Color32; 8] = [
    Color32::from_rgb(66, 133, 244),
    Color32::from_rgb(234, 67, 53),
    Color32::from_rgb(52, 168, 83),
    Color32::from_rgb(251, 188, 4),
    Color32::from_rgb(171, 71, 188),
    Color32::from_rgb(0, 172, 193),
    Color32::from_rgb(255, 112, 67),
    Color32::from_rgb(121, 134, 203),
];

pub fn palette_color(i: usize) -> Color32 {
    PALETTE[i % PALETTE.len()]
}

/// The shared plot setup: fixed height, no scroll hijacking (the wheel keeps
/// scrolling the page; zoom is ctrl/cmd + wheel or a pinch), drag to pan.
fn base_plot<'a>(ui: &Ui, kind: &str, title: &str) -> Plot<'a> {
    Plot::new(ui.id().with((kind, title)))
        .height(PLOT_HEIGHT)
        .allow_scroll(false)
}

fn axis_labels<'a>(plot: Plot<'a>, x: &str, y: &str) -> Plot<'a> {
    let plot = if x.is_empty() {
        plot
    } else {
        plot.x_axis_label(x)
    };
    if y.is_empty() {
        plot
    } else {
        plot.y_axis_label(y)
    }
}

/// Stairs: each value holds until the next x.
pub fn step_points(points: &[[f64; 2]]) -> Vec<[f64; 2]> {
    let mut out = Vec::with_capacity(points.len() * 2);
    for w in points.windows(2) {
        out.push(w[0]);
        out.push([w[1][0], w[0][1]]);
    }
    if let Some(last) = points.last() {
        out.push(*last);
    }
    out
}

/// `chart`: one plot, up to four series, each a line, step, filled area or scatter.
pub fn show_chart(ui: &mut Ui, title: &str, x_label: &str, y_label: &str, series: &[Series]) {
    ui.strong(title);
    let plot = axis_labels(base_plot(ui, "chart", title), x_label, y_label);
    let plot = if series.len() > 1 {
        plot.legend(Legend::default())
    } else {
        plot
    };
    plot.show(ui, |plot_ui| {
        for (i, s) in series.iter().enumerate() {
            let color = palette_color(i);
            match s.style {
                ChartStyle::Line => plot_ui.line(
                    Line::new(s.name.as_str(), s.points.clone())
                        .color(color)
                        .width(2.0),
                ),
                ChartStyle::Step => plot_ui.line(
                    Line::new(s.name.as_str(), step_points(&s.points))
                        .color(color)
                        .width(2.0),
                ),
                ChartStyle::Area => plot_ui.line(
                    Line::new(s.name.as_str(), s.points.clone())
                        .color(color)
                        .width(2.0)
                        .fill(0.0)
                        .fill_alpha(0.25),
                ),
                ChartStyle::Scatter => plot_ui.points(
                    Points::new(s.name.as_str(), s.points.clone())
                        .color(color)
                        .radius(3.5)
                        .filled(true),
                ),
            }
        }
    });
}

/// A label for integer grid marks (0, 1, 2 ...) that index `labels`; anything
/// between categories gets no text.
fn index_label(mark: &GridMark, labels: &[String]) -> String {
    let i = mark.value.round();
    if (mark.value - i).abs() > 1e-6 || i < 0.0 {
        return String::new();
    }
    labels.get(i as usize).cloned().unwrap_or_default()
}

/// `bars`: a vertical bar chart with the category names under the bars.
pub fn show_bars(ui: &mut Ui, title: &str, y_label: &str, bars: &[BarItem]) {
    ui.strong(title);
    let labels: Vec<String> = bars.iter().map(|b| b.label.clone()).collect();
    let color = palette_color(0);
    let items: Vec<Bar> = bars
        .iter()
        .enumerate()
        .map(|(i, b)| {
            Bar::new(i as f64, b.value)
                .name(b.label.as_str())
                .width(0.6)
        })
        .collect();
    axis_labels(base_plot(ui, "bars", title), "", y_label)
        .x_axis_formatter(move |mark, _range: &RangeInclusive<f64>| index_label(&mark, &labels))
        .include_y(0.0)
        .allow_zoom(false)
        .show(ui, |plot_ui| {
            plot_ui.bar_chart(BarChart::new(title, items).color(color));
        });
}

/// `boxplot`: one five-number box per category.
pub fn show_boxplot(ui: &mut Ui, title: &str, y_label: &str, boxes: &[BoxItem]) {
    ui.strong(title);
    let labels: Vec<String> = boxes.iter().map(|b| b.label.clone()).collect();
    let color = palette_color(0);
    let elems: Vec<BoxElem> = boxes
        .iter()
        .enumerate()
        .map(|(i, b)| {
            BoxElem::new(i as f64, BoxSpread::new(b.min, b.q1, b.median, b.q3, b.max))
                .name(b.label.as_str())
                .fill(color.gamma_multiply(0.35))
                .stroke(Stroke::new(1.5, color))
        })
        .collect();
    axis_labels(base_plot(ui, "boxplot", title), "", y_label)
        .x_axis_formatter(move |mark, _range: &RangeInclusive<f64>| index_label(&mark, &labels))
        .allow_zoom(false)
        .show(ui, |plot_ui| {
            plot_ui.box_plot(BoxPlot::new(title, elems).color(color));
        });
}

/// `band`: a mean line with a shaded `mean +/- spread` band.
pub fn show_band(
    ui: &mut Ui,
    title: &str,
    x_label: &str,
    y_label: &str,
    name: &str,
    points: &[[f64; 3]],
) {
    ui.strong(title);
    // FilledArea wants ascending x.
    let mut sorted = points.to_vec();
    sorted.sort_by(|a, b| a[0].total_cmp(&b[0]));
    let xs: Vec<f64> = sorted.iter().map(|p| p[0]).collect();
    let lo: Vec<f64> = sorted.iter().map(|p| p[1] - p[2]).collect();
    let hi: Vec<f64> = sorted.iter().map(|p| p[1] + p[2]).collect();
    let mean: Vec<[f64; 2]> = sorted.iter().map(|p| [p[0], p[1]]).collect();
    let color = palette_color(0);
    axis_labels(base_plot(ui, "band", title), x_label, y_label)
        .legend(Legend::default())
        .show(ui, |plot_ui| {
            plot_ui.add(
                FilledArea::new(format!("{name} band"), &xs, &lo, &hi)
                    .fill_color(color.gamma_multiply(0.25)),
            );
            plot_ui.line(Line::new(name, mean).color(color).width(2.0));
        });
}

fn fmt_cell(v: f64) -> String {
    if v.fract() == 0.0 {
        format!("{}", v as i64)
    } else {
        format!("{v:.2}")
            .trim_end_matches('0')
            .trim_end_matches('.')
            .to_owned()
    }
}

/// `heatmap`: a colour-scaled grid; row 0 is drawn at the top. Tile `i` is
/// centred on integer coordinate `i`, so integer grid marks carry the labels.
pub fn show_heatmap(
    ui: &mut Ui,
    title: &str,
    x_labels: &[String],
    y_labels: &[String],
    values: &[Vec<f64>],
) {
    ui.strong(title);
    let rows = values.len();
    let cols = values.first().map_or(0, Vec::len);
    // egui_plot draws row 0 at the bottom; flip so the first row reads first.
    let flat: Vec<f64> = values.iter().rev().flatten().copied().collect();
    let (min, max) = flat
        .iter()
        .fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), v| {
            (lo.min(*v), hi.max(*v))
        });
    let (xl, yl) = (x_labels.to_vec(), y_labels.to_vec());
    base_plot(ui, "heatmap", title)
        .x_axis_formatter(move |mark, _r: &RangeInclusive<f64>| index_label(&mark, &xl))
        .y_axis_formatter(move |mark, _r: &RangeInclusive<f64>| {
            let i = mark.value.round();
            if (mark.value - i).abs() > 1e-6 || i < 0.0 || i as usize >= rows {
                return String::new();
            }
            // Tile i from the bottom is row `rows - 1 - i` from the top.
            yl.get(rows - 1 - i as usize).cloned().unwrap_or_default()
        })
        .show_grid(false)
        .allow_zoom(false)
        .allow_drag(false)
        .show(ui, |plot_ui| {
            plot_ui.heatmap(
                Heatmap::new(flat, cols)
                    .at(PlotPoint::new(-0.5, -0.5))
                    .formatter(Box::new(fmt_cell))
                    .name(title),
            );
        });
    if min.is_finite() && max.is_finite() {
        ui.weak(format!("{} .. {}", fmt_cell(min), fmt_cell(max)));
    }
}

/// `timeline`: one lane per row, a coloured bar per segment, colour keyed by
/// state in order of first appearance, with a legend of states.
pub fn show_timeline(ui: &mut Ui, title: &str, rows: &[TimelineRow]) {
    ui.strong(title);
    let mut states: Vec<&str> = Vec::new();
    for s in rows.iter().flat_map(|r| &r.segments) {
        if !states.contains(&s.state.as_str()) {
            states.push(s.state.as_str());
        }
    }
    let n = rows.len();
    let labels: Vec<String> = rows.iter().map(|r| r.label.clone()).collect();
    base_plot(ui, "timeline", title)
        .legend(Legend::default())
        .y_axis_formatter(move |mark, _r: &RangeInclusive<f64>| {
            let i = mark.value.round();
            if (mark.value - i).abs() > 1e-6 || i < 0.0 || i as usize >= n {
                return String::new();
            }
            // Lane i from the bottom is row `n - 1 - i` from the top.
            labels.get(n - 1 - i as usize).cloned().unwrap_or_default()
        })
        .include_y(-0.6)
        .include_y(n as f64 - 0.4)
        .show_grid([true, false])
        .allow_zoom([true, false])
        .allow_drag([true, false])
        .show(ui, |plot_ui| {
            for (r, row) in rows.iter().enumerate() {
                let y = (n - 1 - r) as f64;
                for seg in &row.segments {
                    let idx = states
                        .iter()
                        .position(|s| *s == seg.state)
                        .unwrap_or_default();
                    let color = palette_color(idx);
                    let rect = vec![
                        [seg.start, y - 0.35],
                        [seg.end, y - 0.35],
                        [seg.end, y + 0.35],
                        [seg.start, y + 0.35],
                    ];
                    plot_ui.polygon(
                        Polygon::new(seg.state.as_str(), rect)
                            .fill_color(color.gamma_multiply(0.8))
                            .stroke(Stroke::new(1.0, color)),
                    );
                }
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn step_points_hold_each_value_until_the_next_x() {
        let s = step_points(&[[0.0, 1.0], [2.0, 3.0], [5.0, 2.0]]);
        assert_eq!(
            s,
            vec![[0.0, 1.0], [2.0, 1.0], [2.0, 3.0], [5.0, 3.0], [5.0, 2.0]]
        );
        assert!(step_points(&[]).is_empty());
        assert_eq!(step_points(&[[1.0, 1.0]]), vec![[1.0, 1.0]]);
    }

    #[test]
    fn the_palette_wraps_and_is_stable() {
        assert_eq!(palette_color(0), palette_color(PALETTE.len()));
        assert_ne!(palette_color(0), palette_color(1));
    }

    #[test]
    fn index_labels_only_appear_on_whole_numbers_inside_the_list() {
        let labels = vec!["a".to_owned(), "b".to_owned()];
        let mark = |v| GridMark {
            value: v,
            step_size: 1.0,
        };
        assert_eq!(index_label(&mark(0.0), &labels), "a");
        assert_eq!(index_label(&mark(1.0), &labels), "b");
        assert_eq!(index_label(&mark(0.5), &labels), "");
        assert_eq!(index_label(&mark(2.0), &labels), "");
        assert_eq!(index_label(&mark(-1.0), &labels), "");
    }

    #[test]
    fn cells_print_without_trailing_zeros() {
        assert_eq!(fmt_cell(1.0), "1");
        assert_eq!(fmt_cell(-0.6), "-0.6");
        assert_eq!(fmt_cell(0.126), "0.13");
    }
}
