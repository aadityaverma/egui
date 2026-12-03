//! Bubble charts: deterministic circle packing, painted with the egui painter.
//!
//! Area is proportional to value (radius to its square root). The packing is a
//! pure function ([`pack`]) so it is tested without egui; [`draw`] only scales
//! the result into the available rect and paints it.

use egui::{Align2, Color32, FontId, Sense, Stroke, Ui, pos2, vec2};

/// A packed circle in unit space: the largest input has radius 1.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Circle {
    pub x: f32,
    pub y: f32,
    pub r: f32,
}

/// Pack one circle per value; the result is in input order.
///
/// Circles are placed largest first. Each goes where it touches an already
/// placed circle, overlaps none, and sits closest to the centre of mass. If every
/// candidate overlaps (it cannot for the sizes used here, but the guarantee is
/// cheap) the circle is placed to the right of everything, which never overlaps.
/// Non-positive or non-finite values get a tiny radius rather than failing.
pub fn pack(values: &[f64], gap: f32) -> Vec<Circle> {
    let max = values
        .iter()
        .copied()
        .filter(|v| v.is_finite() && *v > 0.0)
        .fold(0.0_f64, f64::max);
    let radius = |v: f64| -> f32 {
        if max <= 0.0 || !v.is_finite() || v <= 0.0 {
            0.02
        } else {
            ((v / max).sqrt() as f32).max(0.02)
        }
    };

    let mut order: Vec<usize> = (0..values.len()).collect();
    // Stable sort by descending value so ties keep input order.
    order.sort_by(|&a, &b| {
        radius(values[b])
            .partial_cmp(&radius(values[a]))
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    let mut placed: Vec<(usize, Circle)> = Vec::with_capacity(values.len());
    for &i in &order {
        let r = radius(values[i]);
        let circle = if placed.is_empty() {
            Circle { x: 0.0, y: 0.0, r }
        } else {
            place(&placed, r, gap)
        };
        placed.push((i, circle));
    }

    let mut out = vec![
        Circle {
            x: 0.0,
            y: 0.0,
            r: 0.0
        };
        values.len()
    ];
    for (i, c) in placed {
        out[i] = c;
    }
    out
}

fn overlaps(placed: &[(usize, Circle)], x: f32, y: f32, r: f32, gap: f32) -> bool {
    placed.iter().any(|(_, c)| {
        let d = (c.x - x).hypot(c.y - y);
        d < c.r + r + gap - 1e-4
    })
}

fn place(placed: &[(usize, Circle)], r: f32, gap: f32) -> Circle {
    const ANGLES: usize = 72;
    // Centre of mass, weighted by area, so the cluster grows evenly.
    let (mut sx, mut sy, mut sw) = (0.0_f32, 0.0_f32, 0.0_f32);
    for (_, c) in placed {
        let w = c.r * c.r;
        sx += c.x * w;
        sy += c.y * w;
        sw += w;
    }
    let (cx, cy) = (sx / sw, sy / sw);

    let mut best: Option<(f32, Circle)> = None;
    for (_, c) in placed {
        for k in 0..ANGLES {
            let a = std::f32::consts::TAU * k as f32 / ANGLES as f32;
            let dist = c.r + r + gap;
            let (x, y) = (c.x + dist * a.cos(), c.y + dist * a.sin());
            if overlaps(placed, x, y, r, gap) {
                continue;
            }
            let score = (x - cx).powi(2) + (y - cy).powi(2);
            if best.is_none_or(|(s, _)| score < s) {
                best = Some((score, Circle { x, y, r }));
            }
        }
    }
    best.map(|(_, c)| c).unwrap_or_else(|| {
        let right = placed
            .iter()
            .map(|(_, c)| c.x + c.r)
            .fold(f32::NEG_INFINITY, f32::max);
        Circle {
            x: right + gap + r,
            y: cy,
            r,
        }
    })
}

/// Bounding box `(min_x, min_y, max_x, max_y)` of packed circles.
pub fn bounds(circles: &[Circle]) -> (f32, f32, f32, f32) {
    circles.iter().fold(
        (f32::MAX, f32::MAX, f32::MIN, f32::MIN),
        |(x0, y0, x1, y1), c| {
            (
                x0.min(c.x - c.r),
                y0.min(c.y - c.r),
                x1.max(c.x + c.r),
                y1.max(c.y + c.r),
            )
        },
    )
}

/// Stable palette index for a group; the empty group has its own neutral colour.
pub fn group_color(group: &str) -> Color32 {
    const PALETTE: [(u8, u8, u8); 8] = [
        (0x4e, 0x79, 0xa7),
        (0xf2, 0x8e, 0x2b),
        (0x59, 0xa1, 0x4f),
        (0xe1, 0x57, 0x59),
        (0xb0, 0x7a, 0xa1),
        (0x76, 0xb7, 0xb2),
        (0xed, 0xc9, 0x48),
        (0x9c, 0x75, 0x5f),
    ];
    if group.is_empty() {
        return Color32::from_rgb(0x8a, 0x93, 0xa6);
    }
    // FNV-1a: stable across runs and platforms, unlike `DefaultHasher`.
    let mut h: u32 = 0x811c_9dc5;
    for b in group.bytes() {
        h ^= u32::from(b);
        h = h.wrapping_mul(0x0100_0193);
    }
    let (r, g, b) = PALETTE[(h as usize) % PALETTE.len()];
    Color32::from_rgb(r, g, b)
}

/// A number without trailing zeros: `55`, `2.5`, `0.33`.
pub fn fmt_value(v: f64) -> String {
    let s = format!("{v:.2}");
    s.trim_end_matches('0').trim_end_matches('.').to_owned()
}

/// A bubble as drawn, in screen space.
#[derive(Clone, Debug, PartialEq)]
pub struct DrawnBubble {
    pub label: String,
    pub center: egui::Pos2,
    pub radius: f32,
    pub text_inside: bool,
}

const HEIGHT: f32 = 260.0;

/// Paint the bubbles and return where each landed (for tests and tooltips).
pub fn draw(ui: &mut Ui, items: &[(String, f64, String)]) -> Vec<DrawnBubble> {
    let width = ui.available_width().clamp(120.0, 900.0);
    let (rect, response) = ui.allocate_exact_size(vec2(width, HEIGHT), Sense::hover());
    if items.is_empty() {
        return Vec::new();
    }
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 4.0, ui.visuals().extreme_bg_color);

    let values: Vec<f64> = items.iter().map(|i| i.1).collect();
    let circles = pack(&values, 0.04);
    let (x0, y0, x1, y1) = bounds(&circles);
    let (bw, bh) = ((x1 - x0).max(1e-3), (y1 - y0).max(1e-3));
    let margin = 8.0;
    let scale = ((rect.width() - 2.0 * margin) / bw).min((rect.height() - 2.0 * margin) / bh);
    let origin = rect.center() - vec2(x0.midpoint(x1), y0.midpoint(y1)) * scale;
    let total: f64 = values.iter().filter(|v| v.is_finite() && **v > 0.0).sum();

    let hover = response.hover_pos();
    let mut hovered = None;
    let mut drawn = Vec::with_capacity(items.len());
    for (i, ((label, value, group), c)) in items.iter().zip(&circles).enumerate() {
        let center = pos2(origin.x + c.x * scale, origin.y + c.y * scale);
        let radius = c.r * scale;
        let is_hover = hover.is_some_and(|p| (p - center).length() <= radius);
        if is_hover {
            hovered = Some(i);
        }
        let color = group_color(group);
        painter.circle(
            center,
            radius,
            color.gamma_multiply(if is_hover { 1.0 } else { 0.85 }),
            Stroke::new(
                if is_hover { 2.0 } else { 1.0 },
                Color32::WHITE.gamma_multiply(0.7),
            ),
        );
        let text_inside = radius >= 16.0;
        if text_inside {
            let size = (radius * 0.42).clamp(9.0, 15.0);
            let two_lines = radius >= 26.0;
            let dy = if two_lines { -size * 0.55 } else { 0.0 };
            painter.text(
                center + vec2(0.0, dy),
                Align2::CENTER_CENTER,
                fit_text(label, radius * 1.7, size),
                FontId::proportional(size),
                Color32::WHITE,
            );
            if two_lines {
                painter.text(
                    center + vec2(0.0, size * 0.65),
                    Align2::CENTER_CENTER,
                    fmt_value(*value),
                    FontId::proportional(size * 0.85),
                    Color32::WHITE.gamma_multiply(0.85),
                );
            }
        }
        drawn.push(DrawnBubble {
            label: label.clone(),
            center,
            radius,
            text_inside,
        });
    }

    if let Some(i) = hovered {
        let (label, value, group) = &items[i];
        let share = if total > 0.0 {
            value / total * 100.0
        } else {
            0.0
        };
        response.on_hover_ui_at_pointer(|ui| {
            ui.strong(label);
            ui.label(format!("{}  ({share:.0}%)", fmt_value(*value)));
            if !group.is_empty() {
                ui.weak(group);
            }
        });
    }
    drawn
}

/// Shorten `text` with an ellipsis so it roughly fits in `max_width` at `size`.
fn fit_text(text: &str, max_width: f32, size: f32) -> String {
    let max_chars = ((max_width / (size * 0.55)).floor() as usize).max(3);
    let n = text.chars().count();
    if n <= max_chars {
        text.to_owned()
    } else {
        let mut s: String = text.chars().take(max_chars.saturating_sub(1)).collect();
        s.push('…');
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_no_overlap(circles: &[Circle]) {
        for (i, a) in circles.iter().enumerate() {
            for b in &circles[i + 1..] {
                let d = ((a.x - b.x).powi(2) + (a.y - b.y).powi(2)).sqrt();
                assert!(d >= a.r + b.r - 1e-3, "{a:?} overlaps {b:?} (d={d})");
            }
        }
    }

    #[test]
    fn area_is_proportional_to_value() {
        let c = pack(&[100.0, 25.0, 4.0], 0.04);
        // r^2 is the area up to pi: ratios must equal the value ratios.
        assert!((c[0].r.powi(2) / c[1].r.powi(2) - 4.0).abs() < 1e-3);
        assert!((c[1].r.powi(2) / c[2].r.powi(2) - 6.25).abs() < 1e-3);
        assert!((c[0].r - 1.0).abs() < 1e-6, "the largest has radius 1");
    }

    #[test]
    fn two_five_and_sixteen_items_never_overlap() {
        for n in [2usize, 5, 16] {
            let values: Vec<f64> = (0..n).map(|i| 3.0 + ((i * 7) % 11) as f64).collect();
            let c = pack(&values, 0.04);
            assert_eq!(c.len(), n);
            assert_no_overlap(&c);
            assert!(
                c.iter()
                    .all(|c| c.x.is_finite() && c.y.is_finite() && c.r > 0.0)
            );
        }
    }

    #[test]
    fn identical_values_give_identical_radii_and_no_overlap() {
        let c = pack(&[5.0; 7], 0.04);
        assert!(c.iter().all(|c| (c.r - 1.0).abs() < 1e-6));
        assert_no_overlap(&c);
    }

    #[test]
    fn packing_is_deterministic_and_keeps_input_order() {
        let v = [10.0, 40.0, 25.0, 25.0];
        let a = pack(&v, 0.04);
        assert_eq!(a, pack(&v, 0.04));
        assert!(
            a[1].r > a[2].r && a[2].r > a[0].r,
            "radii follow the values, not the order"
        );
        assert_eq!(a[2].r, a[3].r);
    }

    #[test]
    fn the_cluster_is_compact() {
        // A bounding box far larger than the total area would mean circles drifted apart.
        let v: Vec<f64> = (1..=16).map(f64::from).collect();
        let c = pack(&v, 0.04);
        let (x0, y0, x1, y1) = bounds(&c);
        let area: f32 = c.iter().map(|c| std::f32::consts::PI * c.r * c.r).sum();
        assert!((x1 - x0) * (y1 - y0) < area * 3.2, "packing is too sparse");
    }

    #[test]
    fn degenerate_values_do_not_panic() {
        let c = pack(&[0.0, -1.0, f64::NAN, 5.0], 0.04);
        assert_eq!(c.len(), 4);
        assert_no_overlap(&c);
        assert!(pack(&[], 0.04).is_empty());
        assert_eq!(
            pack(&[3.0], 0.04)[0],
            Circle {
                x: 0.0,
                y: 0.0,
                r: 1.0
            }
        );
    }

    #[test]
    fn group_colours_are_stable_and_distinguish_empty() {
        assert_eq!(group_color("backend"), group_color("backend"));
        assert_ne!(group_color(""), group_color("backend"));
        assert_ne!(group_color("frontend"), group_color("backend"));
    }

    #[test]
    fn values_format_without_trailing_zeros() {
        assert_eq!(fmt_value(55.0), "55");
        assert_eq!(fmt_value(2.5), "2.5");
        assert_eq!(fmt_value(0.333), "0.33");
        assert_eq!(fmt_value(-4.0), "-4");
    }

    #[test]
    fn long_labels_are_shortened_to_fit() {
        assert_eq!(fit_text("Web", 80.0, 12.0), "Web");
        let s = fit_text("A very long service name", 40.0, 12.0);
        assert!(s.ends_with('…') && s.chars().count() <= 6, "{s}");
    }
}
