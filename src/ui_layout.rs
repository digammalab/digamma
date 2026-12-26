//! Window sizing and side-panel policy, in logical pixels.
pub const MIN_VIEWER_WIDTH: f32 = 320.0;

/// Keep horizontal grip relative to the window and vertical grip in the caption.
pub fn drag_origin(
    origin: (i32, i32),
    cursor: (f32, f32),
    grip: (f32, f32),
    restored_width: u32,
    scale: f32,
) -> (i32, i32) {
    let dx = cursor.0 * scale - grip.0.clamp(0.0, 1.0) * restored_width as f32;
    let dy = (cursor.1 - grip.1) * scale;
    (
        origin.0.saturating_add(dx.round() as i32),
        origin.1.saturating_add(dy.round() as i32),
    )
}

/// Slint may still report the scale of the window's initial monitor. Use
/// the destination display's scale unless the app was explicitly scaled.
pub fn restore_scale(target: f64, current: f32, overridden: bool) -> f32 {
    let target = target as f32;
    if overridden || !target.is_finite() || target <= 0.0 {
        current
    } else {
        target
    }
}
#[derive(Debug, PartialEq)]
pub enum Collapse {
    Navigation,
    Inspector,
}
pub fn collapse(
    viewer_width: f32,
    navigation: bool,
    inspector: bool,
    prefer_navigation: bool,
) -> Option<Collapse> {
    if navigation && inspector && viewer_width.is_finite() && viewer_width < MIN_VIEWER_WIDTH {
        Some(if prefer_navigation {
            Collapse::Inspector
        } else {
            Collapse::Navigation
        })
    } else {
        None
    }
}
pub fn startup_size(width: u32, height: u32, scale: f32) -> Option<(f32, f32)> {
    if width == 0 || height == 0 || !scale.is_finite() || scale <= 0.0 {
        return None;
    }
    // Leave room for decorations, taskbar and placement on the current monitor.
    Some((
        (width as f32 / scale - 40.0).clamp(640.0, 1120.0),
        (height as f32 / scale - 80.0).clamp(400.0, 830.0),
    ))
}

pub fn startup_position(
    origin: (i32, i32),
    monitor: (u32, u32),
    client: (u32, u32),
    scale: f32,
) -> (i32, i32) {
    // Reserve the same conservative vertical margin as startup_size. Native
    // cascade placement can otherwise put a correctly sized window offscreen.
    let vertical_margin = (80.0 * scale).round() as u32;
    let dx = monitor.0.saturating_sub(client.0) / 2;
    let dy = monitor
        .1
        .saturating_sub(client.1)
        .saturating_sub(vertical_margin)
        / 2;
    (
        origin
            .0
            .saturating_add(i32::try_from(dx).unwrap_or(i32::MAX)),
        origin
            .1
            .saturating_add(i32::try_from(dy).unwrap_or(i32::MAX)),
    )
}
pub fn restored_size(saved: (u32, u32), monitor: (u32, u32), scale: f32) -> Option<(u32, u32)> {
    if monitor.0 == 0 || monitor.1 == 0 || !scale.is_finite() || scale <= 0.0 {
        return None;
    }
    Some((
        (saved.0 as f32)
            .clamp(640.0, (monitor.0 as f32 / scale - 40.0).max(640.0))
            .round() as u32,
        (saved.1 as f32)
            .clamp(400.0, (monitor.1 as f32 / scale - 80.0).max(400.0))
            .round() as u32,
    ))
}
pub fn restored_position(
    saved: (i32, i32),
    origin: (i32, i32),
    monitor: (u32, u32),
    client: (u32, u32),
    scale: f32,
) -> (i32, i32) {
    let right = origin
        .0
        .saturating_add(i32::try_from(monitor.0).unwrap_or(i32::MAX));
    let bottom = origin
        .1
        .saturating_add(i32::try_from(monitor.1).unwrap_or(i32::MAX));
    if saved.0 < origin.0 || saved.0 >= right || saved.1 < origin.1 || saved.1 >= bottom {
        return startup_position(origin, monitor, client, scale);
    }
    let max_x = origin
        .0
        .saturating_add(i32::try_from(monitor.0.saturating_sub(client.0)).unwrap_or(i32::MAX));
    let max_y = origin.1.saturating_add(
        i32::try_from(
            monitor
                .1
                .saturating_sub(client.1)
                .saturating_sub((80.0 * scale).round() as u32),
        )
        .unwrap_or(i32::MAX),
    );
    (
        saved.0.clamp(origin.0, max_x),
        saved.1.clamp(origin.1, max_y),
    )
}
