//! Where to put the popup so it reopens where the user left it without ever ending up off-screen.
//! All values are physical pixels. Pure, so it can be tested without a window.

/// A monitor's area on the virtual desktop. `x` and `y` are negative for monitors left of or
/// above the primary one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Area {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

/// The popup is moved by dragging its header, so this much of its top edge must be on a monitor
/// for the user to be able to grab it again.
const GRIP_HEIGHT: i32 = 60;
const MIN_GRIP_WIDTH: i32 = 100;
const MIN_GRIP_VISIBLE: i32 = 30;

fn overlap(a_start: i32, a_len: i32, b_start: i32, b_len: i32) -> i32 {
    let end = a_start.saturating_add(a_len).min(b_start.saturating_add(b_len));
    end.saturating_sub(a_start.max(b_start)).max(0)
}

/// True when a window of `width` at `pos` still shows enough of its header on some monitor.
pub fn is_reachable(pos: (i32, i32), width: i32, monitors: &[Area]) -> bool {
    monitors.iter().any(|m| {
        overlap(pos.0, width, m.x, m.width) >= MIN_GRIP_WIDTH.min(width)
            && overlap(pos.1, GRIP_HEIGHT, m.y, m.height) >= MIN_GRIP_VISIBLE
    })
}

/// Keep the top-left corner, nudged so a window of `size` fits on the monitor it mostly sits on.
/// `old_size` is used to pick that monitor. None when it is on no monitor at all.
pub fn fit_after_resize(
    pos: (i32, i32),
    old_size: (i32, i32),
    size: (i32, i32),
    monitors: &[Area],
) -> Option<(i32, i32)> {
    let shared = |m: &Area| {
        i64::from(overlap(pos.0, old_size.0, m.x, m.width))
            * i64::from(overlap(pos.1, old_size.1, m.y, m.height))
    };
    let monitor = monitors
        .iter()
        .filter(|m| shared(m) > 0)
        .max_by_key(|m| shared(m))?;
    let fit = |at: i32, len: i32, start: i32, room: i32| {
        // A window larger than the monitor is aligned to its start.
        at.min(start.saturating_add(room).saturating_sub(len)).max(start)
    };
    Some((
        fit(pos.0, size.0, monitor.x, monitor.width),
        fit(pos.1, size.1, monitor.y, monitor.height),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAIN: Area = Area { x: 0, y: 0, width: 1920, height: 1080 };
    const LEFT: Area = Area { x: -1920, y: 0, width: 1920, height: 1080 };

    #[test]
    fn a_position_on_a_monitor_is_reachable() {
        assert!(is_reachable((100, 100), 880, &[MAIN]));
        assert!(is_reachable((-1500, 200), 880, &[MAIN, LEFT]));
        // Mostly off the right edge, but enough header left to grab.
        assert!(is_reachable((1800, 100), 880, &[MAIN]));
    }

    #[test]
    fn a_position_that_cannot_be_grabbed_is_not_reachable() {
        // The monitor it was on has been unplugged.
        assert!(!is_reachable((-1500, 200), 880, &[MAIN]));
        assert!(!is_reachable((1900, 100), 880, &[MAIN]));
        // Header above the top of the screen, and Windows' parking spot for minimized windows.
        assert!(!is_reachable((100, -50), 880, &[MAIN]));
        assert!(!is_reachable((-32000, -32000), 880, &[MAIN]));
        assert!(!is_reachable((100, 100), 880, &[]));
    }

    #[test]
    fn resizing_keeps_the_corner_when_it_fits() {
        assert_eq!(
            fit_after_resize((100, 100), (380, 440), (880, 580), &[MAIN]),
            Some((100, 100))
        );
    }

    #[test]
    fn widening_near_an_edge_nudges_back_onto_that_monitor() {
        assert_eq!(
            fit_after_resize((1500, 700), (380, 440), (880, 580), &[MAIN, LEFT]),
            Some((1040, 500))
        );
        assert_eq!(
            fit_after_resize((-400, 100), (380, 440), (880, 580), &[MAIN, LEFT]),
            Some((-880, 100))
        );
    }

    #[test]
    fn resizing_off_every_monitor_gives_no_position() {
        assert_eq!(
            fit_after_resize((5000, 5000), (380, 440), (880, 580), &[MAIN]),
            None
        );
    }
}
