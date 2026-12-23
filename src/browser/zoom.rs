//! Zoom ladder (percent values, D-02). Zoom is per-tab state; every value
//! entering the host is clamped onto this ladder before any wry call.

pub const ACTUAL_SIZE: f64 = 100.0;

pub const ZOOM_LADDER: &[f64] = &[
    25.0, 33.0, 50.0, 67.0, 75.0, 80.0, 90.0, 100.0, 110.0, 125.0, 150.0, 175.0, 200.0, 250.0,
    300.0, 400.0, 500.0,
];

pub fn clamp_zoom(percent: f64) -> f64 {
    if !percent.is_finite() {
        return ACTUAL_SIZE;
    }
    percent.clamp(*ZOOM_LADDER.first().unwrap(), *ZOOM_LADDER.last().unwrap())
}

/// Nearest ladder value at or above `percent` after one Zoom-In step from
/// the ladder member nearest `percent`; clamps at the top rung.
pub fn next_zoom_in(percent: f64) -> f64 {
    ZOOM_LADDER
        .iter()
        .find(|&&r| r > percent)
        .copied()
        .unwrap_or(*ZOOM_LADDER.last().unwrap())
}

pub fn next_zoom_out(percent: f64) -> f64 {
    ZOOM_LADDER
        .iter()
        .rev()
        .find(|&&r| r < percent)
        .copied()
        .unwrap_or(*ZOOM_LADDER.first().unwrap())
}

/// Nearest ladder rung to `percent` (host-side validation, T-02-01).
pub fn snap_zoom(percent: f64) -> f64 {
    let p = clamp_zoom(percent);
    *ZOOM_LADDER
        .iter()
        .min_by(|&&a, &&b| (a - p).abs().partial_cmp(&(b - p).abs()).unwrap())
        .unwrap()
}

/// wry zoom factor for a ladder percent.
pub fn zoom_factor(percent: f64) -> f64 {
    clamp_zoom(percent) / 100.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ladder_contains_actual_size_and_is_sorted() {
        assert!(ZOOM_LADDER.contains(&ACTUAL_SIZE));
        assert!(ZOOM_LADDER.windows(2).all(|w| w[0] < w[1]));
        assert_eq!(*ZOOM_LADDER.first().unwrap(), 25.0);
        assert_eq!(*ZOOM_LADDER.last().unwrap(), 500.0);
    }

    #[test]
    fn steps_to_neighbours() {
        assert_eq!(next_zoom_in(100.0), 110.0);
        assert_eq!(next_zoom_out(100.0), 90.0);
        assert_eq!(next_zoom_in(90.0), 100.0);
        assert_eq!(next_zoom_out(110.0), 100.0);
    }

    #[test]
    fn clamps_at_both_ends() {
        assert_eq!(next_zoom_in(500.0), 500.0);
        assert_eq!(next_zoom_out(25.0), 25.0);
        assert_eq!(next_zoom_in(10_000.0), 500.0);
        assert_eq!(next_zoom_out(0.0), 25.0);
        assert_eq!(clamp_zoom(10_000.0), 500.0);
        assert_eq!(clamp_zoom(-5.0), 25.0);
        assert_eq!(clamp_zoom(100.0), 100.0);
    }

    #[test]
    fn off_ladder_input_steps_from_nearest() {
        assert_eq!(next_zoom_in(105.0), 110.0);
        assert_eq!(next_zoom_out(105.0), 100.0);
    }
}
