//! Subdivide in screen space. A steep straight line is valid, an unresolved
//! discontinuity is a pen lift. Never clamp function values into horizontal lines.
use std::fmt::Write;

type Point = (f64, f64);
const TOP: f64 = 24.;
const BOTTOM: f64 = 324.;
const INTERVALS: usize = 1024;

#[derive(Default)]
struct Path {
    svg: String,
    endpoint: Option<Point>,
    evaluations: usize,
}

impl Path {
    fn segment(&mut self, a: Point, b: Point) {
        let dy = b.1 - a.1;
        if !dy.is_finite() || a.1.min(b.1) > BOTTOM || a.1.max(b.1) < TOP {
            self.endpoint = None;
            return;
        }
        let clip = |(x, y): Point| {
            let edge = y.clamp(TOP, BOTTOM);
            if edge == y {
                (x, y)
            } else {
                (x + (edge - y) / dy * (b.0 - a.0), edge)
            }
        };
        let (start, end) = (clip(a), clip(b));
        if start == end {
            return;
        }
        if self.endpoint != Some(start) {
            write!(self.svg, "M{:.3} {:.3}", start.0, start.1).unwrap();
        }
        write!(self.svg, "L{:.3} {:.3}", end.0, end.1).unwrap();
        self.endpoint = Some(end);
    }

    fn trace(
        &mut self,
        a: Point,
        b: Point,
        depth: u8,
        eval: &impl Fn(f64) -> f64,
    ) -> Result<(), String> {
        self.evaluations += 1;
        if self.evaluations > 32768 {
            return Err("Слишком много колебаний. Уменьшите диапазон x".into());
        }
        let mid = (a.0 + b.0) * 0.5;
        let m = (mid, eval(mid));
        let ys = [a.1, m.1, b.1];
        if ys.iter().all(|v| !v.is_finite())
            || ys.iter().all(|v| *v < TOP)
            || ys.iter().all(|v| *v > BOTTOM)
        {
            self.endpoint = None;
        } else if (m.1 - (a.1 * 0.5 + b.1 * 0.5)).abs() <= 0.22 {
            self.segment(a, b);
        } else if depth > 0 {
            self.trace(a, m, depth - 1, eval)?;
            self.trace(m, b, depth - 1, eval)?;
        } else {
            self.endpoint = None;
        }
        Ok(())
    }
}

pub(super) fn path(eval: impl Fn(f64) -> f64) -> Result<String, String> {
    let mut path = Path::default();
    let mut a = (80., eval(80.));
    for n in 1..=INTERVALS {
        let x = 80. + 636. * n as f64 / INTERVALS as f64;
        let b = (x, eval(x));
        path.trace(a, b, 13, &eval)?;
        a = b;
    }
    Ok(path.svg)
}

pub(super) fn bounds(
    curves: &[(&str, exmex::FlatEx<f64>)],
    x: (f64, f64),
) -> Result<(f64, f64), String> {
    let (mut lo, mut hi) = (f64::INFINITY, f64::NEG_INFINITY);
    for (_, expr) in curves {
        for n in 0..=2 * INTERVALS {
            let v = value(expr, x.0 + (x.1 - x.0) * n as f64 / (2 * INTERVALS) as f64);
            if v.is_finite() {
                lo = lo.min(v);
                hi = hi.max(v)
            }
        }
    }
    if !lo.is_finite() || lo.abs().max(hi.abs()) > 1e7 {
        return Err("Для этой функции задайте границы y вручную".into());
    }
    let padding = if hi == lo {
        (hi.abs() * 0.1).max(1.)
    } else {
        ((hi - lo) * 0.08).max(0.00001)
    };
    Ok((lo - padding, hi + padding))
}

pub(super) fn value(expr: &exmex::FlatEx<f64>, x: f64) -> f64 {
    use exmex::Express;
    expr.eval(&[x][..expr.var_names().len()])
        .unwrap_or(f64::NAN)
}
