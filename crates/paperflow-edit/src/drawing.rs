//! Standard PDF geometry. Points arrive in normalized top-left page coordinates.
use super::{array_numbers, nums};
use crate::geometry::Frame;
use crate::{Error, Result, pdf, require};
use lopdf::{Dictionary, Document, Object, Stream, dictionary};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Kind {
    #[default]
    Standard,
    Underline,
    StrikeOut,
    Ink,
    Line,
    Square,
    Circle,
    Stamp,
}

impl Kind {
    pub fn name(self, has_rects: bool) -> &'static str {
        match self {
            Self::Standard if has_rects => "Highlight",
            Self::Standard => "Text",
            Self::Underline => "Underline",
            Self::StrikeOut => "StrikeOut",
            Self::Ink => "Ink",
            Self::Line => "Line",
            Self::Square => "Square",
            Self::Circle => "Circle",
            Self::Stamp => "Stamp",
        }
    }
    pub fn drawing(self) -> bool {
        matches!(
            self,
            Self::Ink | Self::Line | Self::Square | Self::Circle | Self::Stamp
        )
    }
    pub fn label(self, selected: bool) -> &'static str {
        match self {
            Self::Standard if selected => "Маркер",
            Self::Standard => "Заметка",
            Self::Underline => "Подчёркивание",
            Self::StrikeOut => "Зачёркивание",
            Self::Ink => "Карандаш",
            Self::Line => "Линия",
            Self::Square => "Прямоугольник",
            Self::Circle => "Эллипс",
            Self::Stamp => "Подпись из изображения",
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Style {
    pub kind: Kind,
    pub points: Vec<(f32, f32)>,
    pub width: f32,
    pub stamp: Option<super::Stamp>,
}

impl Style {
    pub(super) fn validate(&self, selected: bool, reply: bool) -> Result<()> {
        require(
            (self.kind == Kind::Stamp) == self.stamp.is_some(),
            "annotation_geometry",
        )?;
        let n = self.points.len();
        let valid = match self.kind {
            Kind::Stamp => !selected && !reply && n == 0,
            Kind::Standard => n == 0,
            Kind::Underline | Kind::StrikeOut => selected && !reply && n == 0,
            kind => {
                !selected
                    && !reply
                    && (if kind == Kind::Ink {
                        (2..=4096).contains(&n)
                    } else {
                        n == 2
                    })
                    && (0.5..=12.0).contains(&self.width)
                    && self
                        .points
                        .iter()
                        .all(|(x, y)| (0.0..=1.0).contains(x) && (0.0..=1.0).contains(y))
            }
        };
        require(valid, "annotation_geometry")
    }
}

pub(super) fn draw(
    doc: &mut Document,
    dict: &mut Dictionary,
    mark: &super::Mark,
    frame: Frame,
) -> Result<()> {
    let (w, h) = frame.size();
    use std::fmt::Write;
    let Style {
        kind,
        points,
        width,
        ..
    } = &mark.style;
    let points: Vec<_> = points.iter().map(|(x, y)| (x * w, (1. - y) * h)).collect();
    let [x0, y0, x1, y1] = points
        .iter()
        .fold([w, h, 0f32, 0f32], |[l, b, r, t], &(x, y)| {
            [l.min(x), b.min(y), r.max(x), t.max(y)]
        });
    let (dx, dy) = (x1 - x0, y1 - y0);
    require(
        if matches!(kind, Kind::Square | Kind::Circle) {
            dx >= 1. && dy >= 1.
        } else {
            dx.max(dy) >= 1.
        },
        "annotation_geometry",
    )?;
    let pad = width * 0.5;
    let (l, b, r, t) = (
        (x0 - pad).max(0.),
        (y0 - pad).max(0.),
        (x1 + pad).min(w),
        (y1 + pad).min(h),
    );
    dict.set("Subtype", kind.name(false));
    dict.set("Rect", nums(frame.rect_to_user([l, b, r, t])));
    dict.set("BS", dictionary! {"Type"=>"Border","S"=>"S","W"=>*width});
    let [red, green, blue] = mark.rgb.map(|n| f32::from(n) / 255.);
    let mut paint = format!("q {red} {green} {blue} RG {width} w 1 J 1 j\n");
    let (x, y) = (x0 - l, y0 - b);
    match kind {
        Kind::Ink | Kind::Line => {
            let coords = nums(points.iter().flat_map(|&(x, y)| frame.to_user([x, y])));
            if *kind == Kind::Ink {
                dict.set("InkList", Object::Array(vec![coords]));
            } else {
                dict.set("L", coords);
            }
            for (i, (px, py)) in points.iter().enumerate() {
                writeln!(
                    paint,
                    "{:.4} {:.4} {}",
                    px - l,
                    py - b,
                    if i == 0 { "m" } else { "l" }
                )
                .unwrap();
            }
        }
        Kind::Square | Kind::Circle => {
            // RD insets are left, top, right, bottom of the user-space Rect.
            let outer = frame.rect_to_user([l, b, r, t]);
            let inner = frame.rect_to_user([x0, y0, x1, y1]);
            dict.set(
                "RD",
                nums([
                    inner[0] - outer[0],
                    outer[3] - inner[3],
                    outer[2] - inner[2],
                    inner[1] - outer[1],
                ]),
            );
            if *kind == Kind::Square {
                writeln!(paint, "{x} {y} {dx} {dy} re").unwrap();
            } else {
                let (a, c) = (dx / 2., dy / 2.);
                let (cx, cy) = (x + a, y + c);
                let (kx, ky) = (a * 0.5522848, c * 0.5522848);
                let (right, top) = (x + dx, y + dy);
                writeln!(paint, "{right} {cy} m").unwrap();
                for [u, v, i, j, p, q] in [
                    [right, cy + ky, cx + kx, top, cx, top],
                    [cx - kx, top, x, cy + ky, x, cy],
                    [x, cy - ky, cx - kx, y, cx, y],
                    [cx + kx, y, right, cy - ky, right, cy],
                ] {
                    writeln!(paint, "{u} {v} {i} {j} {p} {q} c").unwrap();
                }
                paint.push_str("h\n");
            }
        }
        _ => return Err(Error::new("annotation_geometry")),
    }
    paint.push_str("S Q\n");
    let mut fields = dictionary! {"Type"=>"XObject","Subtype"=>"Form","FormType"=>1,
    "BBox"=>nums([0.,0.,r-l,t-b]),"Resources"=>Dictionary::new()};
    if let Some(matrix) = frame.matrix() {
        fields.set("Matrix", matrix);
    }
    let stream = Stream::new(fields, paint.into_bytes());
    dict.set("AP", dictionary! {"N"=>doc.add_object(stream)});
    Ok(())
}

fn distance(p: [f32; 2], a: &[f32], b: &[f32]) -> f32 {
    let (x, y) = (p[0] - a[0], p[1] - a[1]);
    let (dx, dy) = (b[0] - a[0], b[1] - a[1]);
    let t = ((x * dx + y * dy) / (dx * dx + dy * dy).max(f32::EPSILON)).clamp(0., 1.);
    (x - t * dx).hypot(y - t * dy)
}

fn hit(doc: &Document, d: &Dictionary, frame: Frame, p: [f32; 2], tolerance: f32) -> Result<bool> {
    let name = d
        .get(b"Subtype")
        .and_then(Object::as_name)
        .unwrap_or_default();
    if !matches!(
        name,
        b"Text"
            | b"Highlight"
            | b"StrikeOut"
            | b"Underline"
            | b"Line"
            | b"Square"
            | b"Circle"
            | b"Ink"
            | b"Stamp"
    ) {
        return Ok(false);
    }
    let [l, b, r, t]: [f32; 4] = array_numbers(doc, d, b"Rect", 4)?
        .try_into()
        .map_err(|_| Error::new("annotation_geometry"))?;
    let [x, y] = p;
    if x < l - tolerance || x > r + tolerance || y < b - tolerance || y > t + tolerance {
        return Ok(false);
    }
    let width = pdf::opt(doc, d, b"BS")?
        .and_then(|v| pdf::dict(doc, v).ok())
        .and_then(|bs| pdf::get(doc, bs, b"W").ok())
        .and_then(|v| pdf::number(v).ok())
        .unwrap_or(1.) as f32;
    let tol = tolerance + width.clamp(0., 12.) / 2.;
    Ok(match name {
        b"Text" | b"Stamp" => true,
        b"Underline" | b"StrikeOut" | b"Highlight" => array_numbers(doc, d, b"QuadPoints", 2048)?
            .as_chunks::<8>()
            .0
            .iter()
            .any(|q| {
                // Stripes are relative to the displayed text direction.
                let q = super::quad_to_display(frame, q);
                let [x, y] = frame.to_display(p);
                let (top, bottom) = (q[1], q[5]);
                x >= q[0] - tolerance
                    && x <= q[2] + tolerance
                    && match name {
                        b"Highlight" => y >= bottom - tolerance && y <= top + tolerance,
                        _ => (y - stripe(name, bottom, top).0).abs() <= tol,
                    }
            }),
        b"Square" => {
            (x - l)
                .abs()
                .min((x - r).abs())
                .min((y - b).abs())
                .min((y - t).abs())
                <= tol
        }
        b"Circle" => {
            let (a, c) = ((r - l) / 2., (t - b) / 2.);
            let (dx, dy) = ((x - l - a).abs(), (y - b - c).abs());
            (dx / (a + tol)).hypot(dy / (c + tol)) <= 1.
                && (a <= tol || c <= tol || (dx / (a - tol)).hypot(dy / (c - tol)) >= 1.)
        }
        b"Line" => {
            let v = array_numbers(doc, d, b"L", 4)?;
            v.len() == 4 && distance(p, &v[..2], &v[2..]) <= tol
        }
        b"Ink" => {
            let paths = pdf::array(pdf::get(doc, d, b"InkList")?)?;
            let mut budget = 8192usize;
            for path in paths {
                let seq = pdf::array(pdf::resolve(doc, path)?)?;
                require(
                    seq.len() >= 4 && seq.len() % 2 == 0 && seq.len() <= budget,
                    "annotation_geometry",
                )?;
                budget -= seq.len();
                let mut prev: Option<[f32; 2]> = None;
                for pair in seq.as_chunks::<2>().0 {
                    let cur = [pdf::number(&pair[0])? as f32, pdf::number(&pair[1])? as f32];
                    if let Some(last) = prev
                        && distance(p, &last, &cur) <= tol
                    {
                        return Ok(true);
                    }
                    prev = Some(cur);
                }
            }
            false
        }
        _ => false,
    })
}

pub(super) fn stripe(kind: &[u8], bottom: f32, top: f32) -> (f32, f32) {
    let h = top - bottom;
    let thick = (h * 0.085).clamp(0.65, 2.5).min(h);
    (
        bottom
            + if kind == b"Underline" {
                thick / 2.
            } else {
                h * 0.48
            },
        thick,
    )
}

pub(crate) fn pick(
    source: &[u8],
    page: u32,
    point: [f32; 2],
    tol: f32,
    cancel: &std::sync::atomic::AtomicBool,
) -> Result<usize> {
    require(
        point.iter().all(|n| (0.0..=1.0).contains(n)) && (0.25..=10.).contains(&tol),
        "annotation_geometry",
    )?;
    let doc = pdf::load(source)?;
    let (id, frame) = crate::audit::annotation_page(&doc, page)?;
    let (w, h) = frame.size();
    let p = frame.to_user([point[0] * w, (1. - point[1]) * h]);
    let page = doc
        .get_dictionary(id)
        .map_err(|_| Error::new("invalid_page_reference"))?;
    let list =
        pdf::array(pdf::get(&doc, page, b"Annots").map_err(|_| Error::new("annotation_miss"))?)?;
    require(list.len() <= 4096, "annotation_count_limit")?;
    for (i, v) in list.iter().enumerate().rev() {
        crate::checkpoint(cancel)?;
        if let Ok(d) = pdf::dict(&doc, v)
            && hit(&doc, d, frame, p, tol).unwrap_or(false)
        {
            return Ok(i);
        }
    }
    Err(Error::new("annotation_miss"))
}
