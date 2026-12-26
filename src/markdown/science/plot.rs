//! Function plots in a fixed logical viewport, rasterised at double resolution.
use exmex::Express;
mod sampling;
use std::fmt::Write;

const COLORS: [&str; 4] = ["#5046d8", "#008477", "#d14a24", "#ac3784"];

fn limits(line: &str) -> Result<(f64, f64), String> {
    let values = line
        .split_whitespace()
        .map(str::parse::<f64>)
        .collect::<Result<Vec<_>, _>>();
    if let Ok(v) = values
        && let &[a, b] = v.as_slice()
        && a.abs() <= 1e7
        && b.abs() <= 1e7
        && b - a >= 0.00001
    {
        return Ok((a, b));
    }
    Err("Нужны две возрастающие границы, например x: -5 5".into())
}

fn ticks((a, b): (f64, f64), count: f64) -> Vec<(f64, String)> {
    let step = (b - a) / count;
    let unit = 10f64.powf(step.log10().floor());
    let step = [1., 2., 5., 10.]
        .into_iter()
        .find(|f| f * unit >= step)
        .unwrap_or(10.)
        * unit;
    let digits = (-step.log10().floor()).max(0.) as usize;
    let start = (a / step).ceil() as i64;
    let end = (b / step).floor() as i64;
    (start..=end)
        .map(|i| {
            let v = i as f64 * step;
            (v, format!("{v:.digits$}"))
        })
        .collect()
}

pub(super) fn build(src: &str) -> Result<String, String> {
    let (mut x, mut y) = ((-6., 6.), (-3., 3.));
    let mut auto_y = false;
    let mut curves = Vec::new();
    for line in src.lines().map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(bounds) = line.strip_prefix("x:") {
            x = limits(bounds)?
        } else if let Some(bounds) = line.strip_prefix("y:") {
            auto_y = bounds.trim().eq_ignore_ascii_case("auto");
            if !auto_y {
                y = limits(bounds)?;
            }
        } else {
            let formula = line
                .split_once('=')
                .filter(|(l, _)| matches!(l.trim(), "y" | "f(x)"))
                .map_or(line, |(_, v)| v.trim());
            if curves.len() >= 4
                || formula.len() > 160
                || formula.contains(['<', '>', '&', '"', '\''])
            {
                return Err("Допускается до четырёх функций x длиной до 160 байт".into());
            }
            let expr =
                exmex::parse::<f64>(formula).map_err(|e| format!("Проверьте функцию · {e}"))?;
            if expr.var_names().iter().any(|name| name != "x") {
                return Err("Допустима только переменная x".into());
            }
            curves.push((formula, expr));
        }
    }
    if curves.is_empty() {
        return Err("Добавьте функцию, например sin(x)".into());
    }
    if auto_y {
        y = sampling::bounds(&curves, x)?;
    }
    let px = |v: f64| 80. + 636. * ((v - x.0) / (x.1 - x.0));
    let py = |v: f64| 324. - 300. * ((v - y.0) / (y.1 - y.0));
    let bottom = 365
        + 24 * curves
            .iter()
            .map(|(name, _)| name.chars().count().div_ceil(65))
            .sum::<usize>();
    let mut top = 370;
    let mut svg = format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="748" height="{bottom}" font-family="Segoe UI" font-size="13" fill="#43516a"><defs><clipPath id="grid"><rect x="80" y="24" width="636" height="300"/></clipPath></defs>"##
    );
    for (v, s) in ticks(x, 9.) {
        let t = px(v);
        write!(svg,r##"<path d="M{t} 24 V324" stroke="#e1e6f0"/><text x="{t}" y="346" text-anchor="middle">{s}</text>"##).unwrap();
    }
    for (v, s) in ticks(y, 7.) {
        let t = py(v);
        write!(svg,r##"<path d="M80 {t} H716" stroke="#e1e6f0"/><text x="70" y="{}" text-anchor="end">{s}</text>"##,t+4.).unwrap();
    }
    write!(svg,r##"<path d="M{} 24 V324 M80 {} H716" stroke="#77859f" stroke-width="1.3"/><text x="728" y="327">x</text><text x="76" y="15">y</text>"##,px(0f64.clamp(x.0,x.1)),py(0f64.clamp(y.0,y.1))).unwrap();
    for (i, (formula, expr)) in curves.iter().enumerate() {
        let color = COLORS[i];
        let path = sampling::path(|screen| {
            let v = x.0 + (x.1 - x.0) * ((screen - 80.) / 636.);
            py(sampling::value(expr, v))
        })?;
        if path.is_empty() {
            return Err(format!(
                "Нет видимых значений {formula}. Проверьте диапазоны x и y"
            ));
        }
        write!(svg,r#"<path d="{path}" clip-path="url(#grid)" stroke="{color}" stroke-width="2.4" stroke-linejoin="round" fill="none"/><path d="M80 {top} h22" stroke="{color}" stroke-width="3"/>"#).unwrap();
        let legend: Vec<_> = formula.chars().collect();
        for (index, line) in legend.chunks(65).enumerate() {
            let prefix = if index == 0 { "y = " } else { "" };
            write!(svg,r#"<text x="112" y="{}" fill="{color}" font-family="Consolas" font-size="14">{prefix}{}</text>"#,top+5,line.iter().collect::<String>()).unwrap();
            top += 24;
        }
    }
    svg.push_str("</svg>");
    Ok(svg)
}
