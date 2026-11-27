//! The blue folder: bare when it is empty, with a sheet peeking out when it holds a few things, and a stack of
//! folders when it holds many.

use super::{Painter, PathBuilder};
use crate::util::{Color, Rect};

/// 0 = empty, 1 = a few things, 2 = many.
pub fn draw(p: &mut Painter, r: Rect, level: u8) {
    let s = r.w.min(r.h);
    let (x, y) = (r.cx() - s * 0.5, r.cy() - s * 0.5);
    let u = s / 24.0;
    let body = |b: &PathBuilder, dy: f32, shrink: f32| {
        // the tab, then the body of the folder behind
        b.rounded_rect(Rect::new(x + (2.0 + shrink) * u, y + (4.0 + dy) * u, 9.0 * u, 5.0 * u), 1.8 * u, true);
        b.rounded_rect(
            Rect::new(x + (2.0 + shrink) * u, y + (6.4 + dy) * u, (20.0 - 2.0 * shrink) * u, 13.0 * u),
            2.4 * u,
            true,
        );
    };
    if level >= 2 {
        // two more folders standing behind this one
        for (dy, sh, a) in [(-2.6, 2.2, 0.55), (-1.3, 1.1, 0.8)] {
            if let Some(g) = p.path(|b| body(b, dy, sh)) {
                p.fill_geometry_vgrad(
                    &g,
                    y + (3.0 + dy) * u,
                    y + 18.0 * u,
                    &[(0.0, Color::rgba(0.40, 0.72, 1.0, a)), (1.0, Color::rgba(0.16, 0.48, 0.95, a))],
                );
            }
        }
    }
    if let Some(g) = p.path(|b| body(b, 0.0, 0.0)) {
        p.fill_geometry_vgrad(
            &g,
            y + 4.0 * u,
            y + 19.5 * u,
            &[(0.0, Color::rgba(0.30, 0.62, 1.0, 1.0)), (1.0, Color::rgba(0.12, 0.42, 0.92, 1.0))],
        );
    }
    if level == 1 {
        // a sheet of paper standing a little out of the folder
        p.fill_rounded(Rect::new(x + 4.2 * u, y + 5.4 * u, 15.6 * u, 8.0 * u), 1.4 * u, Color::white(0.95));
        p.fill_rounded(
            Rect::new(x + 6.0 * u, y + 7.4 * u, 8.0 * u, 1.1 * u),
            0.5 * u,
            Color::rgba(0.55, 0.65, 0.8, 0.8),
        );
    }
    // the front of the folder, lighter, with a bright edge along the top
    let front = |b: &PathBuilder, grow: f32| {
        b.rounded_rect(
            Rect::new(x + (2.0 - grow) * u, y + (9.4 - grow) * u, (20.0 + 2.0 * grow) * u, (10.6 + 2.0 * grow) * u),
            2.4 * u + grow * u,
            true,
        );
    };
    if let Some(g) = p.path(|b| front(b, 0.0)) {
        p.fill_geometry_vgrad(
            &g,
            y + 9.4 * u,
            y + 20.0 * u,
            &[(0.0, Color::rgba(0.45, 0.78, 1.0, 1.0)), (1.0, Color::rgba(0.17, 0.52, 0.98, 1.0))],
        );
    }
    p.fill_rounded(Rect::new(x + 3.4 * u, y + 9.5 * u, 17.2 * u, 0.9 * u), 0.45 * u, Color::white(0.45));
}
