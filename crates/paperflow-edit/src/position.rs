//! Page-space offsets applied to one show, without changing text/line cursors.
use crate::{Result, require};
use lopdf::{Object, content::Operation};

pub(crate) fn validate(value: Option<[f32; 2]>) -> Result<[f32; 2]> {
    let value = value.unwrap_or([0.0; 2]);
    require(
        value.iter().all(|n| n.is_finite() && n.abs() <= 10000.0),
        "format_invalid_position",
    )?;
    Ok(value)
}
pub(crate) fn matrix(mut old: [f32; 6], offset: [f32; 2]) -> [f32; 6] {
    old[4] += offset[0];
    old[5] += offset[1];
    old
}
pub(crate) fn concatenate(old: [f64; 6], next: [f64; 6]) -> [f64; 6] {
    let [a, b, c, d, e, f] = old;
    let [aa, bb, cc, dd, ee, ff] = next;
    [
        a * aa + c * bb,
        b * aa + d * bb,
        a * cc + c * dd,
        b * cc + d * dd,
        a * ee + c * ff + e,
        b * ee + d * ff + f,
    ]
}
pub(crate) fn start(offset: [f32; 2], ctm: [f64; 6]) -> Result<Vec<Operation>> {
    if offset == [0.0; 2] {
        return Ok(Vec::new());
    }
    let [a, b, c, d, _, _] = ctm;
    let det = a * d - b * c;
    require(
        ctm.iter().all(|n| n.is_finite()) && det.abs() > 1e-8,
        "format_position_transform",
    )?;
    let x = (d * f64::from(offset[0]) - c * f64::from(offset[1])) / det;
    let y = (-b * f64::from(offset[0]) + a * f64::from(offset[1])) / det;
    require(
        x.is_finite() && y.is_finite() && x.abs() <= 1e7 && y.abs() <= 1e7,
        "format_position_transform",
    )?;
    // q/Q save graphics state, not the text and text-line matrices. Wrapping
    // this show translates its ink while preserving subsequent text advances.
    Ok(vec![
        Operation::new("q", vec![]),
        Operation::new(
            "cm",
            vec![
                1.into(),
                0.into(),
                0.into(),
                1.into(),
                Object::Real(x as f32),
                Object::Real(y as f32),
            ],
        ),
    ])
}
pub(crate) fn finish(ops: &mut Vec<Operation>, offset: [f32; 2]) {
    if offset != [0.0; 2] {
        ops.push(Operation::new("Q", vec![]));
    }
}
