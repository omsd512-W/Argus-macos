//! Window placement on macOS.
//!
//! The frame is read from and written to AppKit directly: GPUI's window
//! bounds are converted from the display's coordinates, while the frame
//! Core Graphics uses round-trips exactly, including the title bar. The
//! placement lives in `preferences.json` (`argus_app::preferences`), as on
//! Windows; `rect` holds `[x, y, x + width, y + height]` in Cocoa screen
//! coordinates (y grows upward from the bottom of the primary display).
use std::path::PathBuf;
use std::sync::OnceLock;

use argus_app::preferences::WindowPlacement;
use gpui_kit::gpui::{App, Window};

use crate::macos_native;
use crate::native_runtime::HWND;

static FILE: OnceLock<PathBuf> = OnceLock::new();

/// Restores the saved placement and remembers where to save it again.
pub fn install(_window: &mut Window, _cx: &mut App, file: PathBuf) {
    if let Some(saved) = argus_app::preferences::window(&file) {
        macos_native::set_main_window_frame(reachable(
            frame_of(saved),
            &macos_native::work_areas(),
        ));
        // The saved frame is normally the zoomed one; only zoom when the
        // window does not already fill the screen.
        if saved.maximized {
            macos_native::zoom_main_window();
        }
    }
    let _ = FILE.set(file);
}

/// A hidden start shows at its created size on macOS.
pub fn prepare_show(_hwnd: HWND) {}

/// Saves the current placement (also before the process exits).
pub fn flush() {
    let Some(file) = FILE.get() else {
        return;
    };
    let Some(frame) = macos_native::main_window_frame() else {
        return;
    };
    let saved = placement_of(frame, macos_native::main_window_zoomed());
    if !saved.valid() {
        return;
    }
    if let Err(error) = argus_app::preferences::save_window(file, saved) {
        argus_core::diagnostics::warn("save window placement", argus_core::diagnostics::io(&error));
    }
}

fn placement_of(frame: [f64; 4], maximized: bool) -> WindowPlacement {
    let [x, y, width, height] = frame.map(|value| value.round() as i32);
    WindowPlacement {
        rect: [x, y, x + width, y + height],
        maximized,
    }
}

fn frame_of(placement: WindowPlacement) -> [f64; 4] {
    let [left, bottom, right, top] = placement.rect;
    [
        f64::from(left),
        f64::from(bottom),
        f64::from(right - left),
        f64::from(top - bottom),
    ]
}

/// `frame` where its title bar can be seen and taken hold of, or else moved
/// into the nearest of `displays`: the one it was on may be gone. AppKit
/// leaves such a window a strip of 40 px at the edge.
fn reachable(frame: [f64; 4], displays: &[[f64; 4]]) -> [f64; 4] {
    const BAR: f64 = 48.;
    const HOLD: f64 = 160.;
    let [x, y, width, height] = frame;
    let held = displays.iter().any(|&[left, bottom, across, up]| {
        let wide = (x + width).min(left + across) - x.max(left);
        let high = (y + height).min(bottom + up) - (y + height - BAR).max(bottom);
        wide >= HOLD.min(width) && high >= BAR / 2.
    });
    if held {
        return frame;
    }
    let (middle_x, middle_y) = (x + width / 2., y + height / 2.);
    let away = |&[left, bottom, across, up]: &[f64; 4]| {
        (middle_x - middle_x.clamp(left, left + across))
            .hypot(middle_y - middle_y.clamp(bottom, bottom + up))
    };
    let Some(&[left, bottom, across, up]) = displays
        .iter()
        .filter(|[_, _, across, up]| *across > 0. && *up > 0.)
        .min_by(|a, b| away(a).total_cmp(&away(b)))
    else {
        return frame;
    };
    let (width, height) = (width.min(across), height.min(up));
    [
        x.clamp(left, left + across - width),
        y.clamp(bottom, bottom + up - height),
        width,
        height,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    const DESK: [f64; 4] = [0., 60., 2560., 1350.];

    #[test]
    fn a_window_of_a_display_that_is_gone_moves_into_the_nearest_one() {
        for (saved, moved) in [
            // To the right, the left, above and below.
            ([6000., 200., 900., 600.], [1660., 200., 900., 600.]),
            ([-2600., 200., 900., 600.], [0., 200., 900., 600.]),
            ([200., 4000., 900., 600.], [200., 810., 900., 600.]),
            ([200., -2000., 900., 600.], [200., 60., 900., 600.]),
            // Larger than what is left.
            ([4000., 0., 3000., 1800.], [0., 60., 2560., 1350.]),
        ] {
            assert_eq!(reachable(saved, &[DESK]), moved);
        }
        // Of two displays, the one it was beside.
        let left = [-1440., 0., 1440., 900.];
        assert_eq!(
            reachable([-3000., 100., 900., 600.], &[DESK, left]),
            [-1440., 100., 900., 600.]
        );
    }

    #[test]
    fn a_window_that_can_be_taken_hold_of_stays_where_it_was() {
        for frame in [
            [100., 100., 900., 600.],
            // Partly off the display, as the user left it.
            [2300., 200., 900., 600.],
            [-700., 200., 900., 600.],
            [100., -400., 900., 600.],
        ] {
            assert_eq!(reachable(frame, &[DESK]), frame);
        }
        assert_eq!(reachable([6000., 0., 900., 600.], &[])[0], 6000.);
    }

    #[test]
    fn frames_round_trip_through_the_placement() {
        let frame = [120.4, -40.6, 980.0, 720.0];
        let placement = placement_of(frame, true);
        assert_eq!(placement.rect, [120, -41, 1100, 679]);
        assert!(placement.valid());
        assert_eq!(frame_of(placement), [120.0, -41.0, 980.0, 720.0]);
        assert!(placement_of(frame, true).maximized);
    }
}
