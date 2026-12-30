//! AC-18. Recover a small editable TeX expression from PDF text geometry.
//! All positions are fractions of the displayed page. Compare x with widths
//! and y with heights: normalized x and y units have different physical sizes.
use crate::document_reader::{PageTextLayout, TextRect};
use unicode_segmentation::UnicodeSegmentation;

#[derive(Debug)]
pub struct Formula {
    /// Math body only. The Markdown editor owns the delimiters.
    pub tex: String,
    pub warnings: Vec<String>,
}

#[derive(Clone, Copy, PartialEq)]
enum Script {
    Sub,
    Super,
}

struct Atom {
    rect: TextRect,
    tex: String,
    explicit: Option<Script>,
}

fn cx(r: TextRect) -> f32 {
    r.x + 0.5 * r.width
}

fn cy(r: TextRect) -> f32 {
    r.y + 0.5 * r.height
}

fn contains(region: TextRect, r: TextRect) -> bool {
    r.width > 0.0
        && r.height > 0.0
        && (region.x..=region.x + region.width).contains(&cx(r))
        && (region.y..=region.y + region.height).contains(&cy(r))
}

fn warn(warnings: &mut Vec<String>, message: String) {
    if warnings.len() < 4 && !warnings.contains(&message) {
        warnings.push(message);
    }
}

const TOO_LONG: &str = "Слишком сложная формула. Выделите меньший фрагмент.";

/// The caller can supply horizontal strokes from a raster or vector layer.
/// PDF glyphs need not be in reading order, including across a fraction bar.
pub fn recognize(
    layout: &PageTextLayout,
    region: TextRect,
    rules: &[TextRect],
) -> Result<Formula, String> {
    let mut atoms = Vec::new();
    let mut warnings = Vec::new();
    let mut previous = None;
    let mut coarse = false;
    for glyph in &layout.glyphs {
        let rect = glyph.rect;
        if !contains(region, rect) || previous == Some(&glyph.range) {
            continue;
        }
        if rect.coarse {
            coarse = true;
            continue;
        }
        // PageTextLayout expands base and combining marks to the same range.
        previous = Some(&glyph.range);
        let text = layout.text.get(glyph.range.clone()).unwrap_or("?");
        let clusters = text.graphemes(true).filter(|s| !s.trim().is_empty());
        let count = clusters.clone().take(513).count();
        if atoms.len() + count > 512 {
            return Err(TOO_LONG.into());
        }
        if count > 1 {
            warn(
                &mut warnings,
                "Проверьте порядок знаков с общей рамкой.".into(),
            );
        }
        for (i, cluster) in clusters.enumerate() {
            // A single PDF glyph may map to more than one Unicode character.
            let width = rect.width / count as f32;
            let rect = TextRect {
                x: rect.x + i as f32 * width,
                width,
                ..rect
            };
            atoms.push(read_atom(cluster, rect, &mut warnings));
        }
    }
    if atoms.is_empty() {
        return Err(if coarse {
            "Для формулы нужны координаты отдельных символов PDF.".into()
        } else {
            "В выделенной области нет текста PDF. Распознавание сканов пока недоступно.".into()
        });
    }
    if coarse {
        warn(
            &mut warnings,
            "Пропущены зоны без координат отдельных символов.".into(),
        );
    }
    atoms.sort_by(|a, b| {
        a.rect
            .x
            .total_cmp(&b.rect.x)
            .then_with(|| a.rect.y.total_cmp(&b.rect.y))
    });
    // Some fonts simulate bold by drawing a glyph twice.
    atoms.dedup_by(|a, b| a.rect == b.rect && a.tex == b.tex && a.explicit == b.explicit);
    let mut heights: Vec<_> = atoms.iter().map(|a| a.rect.height).collect();
    heights.sort_by(f32::total_cmp);
    let h = heights[heights.len() / 2];
    let mut bars: Vec<_> = rules
        .iter()
        .copied()
        .filter(|&r| contains(region, r) && r.height < h * 0.4)
        .take(128)
        .collect();
    bars.extend(
        atoms
            .iter()
            .filter(|a| a.tex == "-" && a.rect.height < h * 0.4)
            .map(|a| a.rect),
    );
    // Fold short bars first so a nested fraction behaves as one atom.
    bars.sort_by(|a, b| a.width.total_cmp(&b.width));
    for (i, &bar) in bars.iter().enumerate() {
        fold_fraction(&mut atoms, bar, &bars[i + 1..], h, &mut warnings);
    }
    let tex = row(&atoms.iter().collect::<Vec<_>>(), &mut warnings);
    // Keep in sync with the Markdown preview budget in markdown/science.rs.
    if tex.len() > 2048 || tex.matches(['{', '\\', '^', '_']).count() > 192 {
        return Err(TOO_LONG.into());
    }
    Ok(Formula { tex, warnings })
}

fn read_atom(cluster: &str, rect: TextRect, warnings: &mut Vec<String>) -> Atom {
    let mut chars = cluster.chars();
    let (ch, explicit) = canonical(chars.next().unwrap_or('?'));
    let mut tex = symbol(ch, warnings);
    if let Some(mark) = chars.next() {
        let accent = match mark {
            '\u{302}' => Some(r"\hat"),
            '\u{304}' => Some(r"\bar"),
            '\u{307}' => Some(r"\dot"),
            '\u{308}' => Some(r"\ddot"),
            '\u{20D7}' => Some(r"\vec"),
            _ => None,
        };
        if let Some(command) = accent {
            tex = format!("{command}{{{tex}}}");
        }
        if accent.is_none() || chars.next().is_some() {
            warn(warnings, format!("Проверьте составной знак «{tex}»."));
        }
    }
    Atom {
        rect,
        tex,
        explicit,
    }
}

fn fold_fraction(
    atoms: &mut Vec<Atom>,
    bar: TextRect,
    outer: &[TextRect],
    h: f32,
    warnings: &mut Vec<String>,
) {
    let mut top_limit = cy(bar) - 2.6 * h;
    let mut bottom_limit = cy(bar) + 2.6 * h;
    // Do not swallow the opposite side of an enclosing fraction.
    for &line in outer {
        if line.x <= cx(bar) && line.x + line.width >= cx(bar) {
            if cy(line) < cy(bar) - 0.4 * h {
                top_limit = top_limit.max(cy(line));
            } else if cy(line) > cy(bar) + 0.4 * h {
                bottom_limit = bottom_limit.min(cy(line));
            }
        }
    }
    let mut numerator = Vec::new();
    let mut denominator = Vec::new();
    let mut indices = Vec::new();
    for (i, a) in atoms.iter().enumerate() {
        let r = a.rect;
        if !(bar.x..=bar.x + bar.width).contains(&cx(r)) {
            continue;
        }
        let dy = cy(r) - cy(bar);
        // Ignore distant rows, a horizontal glyph representing the bar itself,
        // and reject strokes through a glyph (e.g. the bars in = or +).
        if !(top_limit..bottom_limit).contains(&cy(r)) {
            continue;
        }
        indices.push(i);
        if a.tex == "-" && dy.abs() < 0.18 * h && r.width >= 0.7 * bar.width {
            continue;
        }
        if dy.abs() <= 0.5 * r.height + 0.2 * bar.height {
            return;
        }
        if dy < 0.0 {
            numerator.push(a);
        } else {
            denominator.push(a);
        }
    }
    if numerator.is_empty() || denominator.is_empty() {
        return;
    }
    let top = row(&numerator, warnings);
    let bottom = row(&denominator, warnings);
    let frac = Atom {
        tex: format!(r"\frac{{{top}}}{{{bottom}}}"),
        rect: TextRect {
            y: cy(bar) - h * 0.5,
            height: h,
            ..bar
        },
        explicit: None,
    };
    for &i in indices.iter().rev() {
        atoms.remove(i);
    }
    let i = atoms.partition_point(|a| a.rect.x < bar.x);
    atoms.insert(i, frac);
}

// PDFium supplies tight ink bounds. Account for descenders before comparing
// baselines; a lower-case p or Greek beta isn't an index just because it
// extends below the base letter.
fn baseline(a: &Atom) -> f32 {
    let descent = match a.tex.as_str() {
        "g" | "j" | "p" | "q" | "y" | r"\beta" | r"\gamma" | r"\rho" | r"\mu" | r"\phi"
        | r"\varphi" | r"\psi" => 0.22,
        _ => 0.0,
    };
    a.rect.y + (1.0 - descent) * a.rect.height
}

fn script(base: &Atom, a: &Atom) -> Option<Script> {
    if a.explicit.is_some() {
        return a.explicit;
    }
    let b = base.rect;
    let r = a.rect;
    let start = baseline(base);
    let end = baseline(a);
    let height = start - b.y;
    let dy = 0.5 * (r.y + end - b.y - start) / height;
    let shift = (end - start) / height;
    if r.height > b.height * 1.5 || matches!(a.tex.as_str(), ")" | "]" | "," | "." | "=" | r"\sqrt")
    {
        return None;
    }
    if dy < -0.28 && shift < -0.27 {
        Some(Script::Super)
    } else if dy > 0.27 && shift > 0.08 {
        Some(Script::Sub)
    } else {
        None
    }
}

fn append(tex: &mut String, token: &str) {
    // A control word must end before a letter: \alpha x, never \alphax.
    if token.starts_with(|c: char| c.is_ascii_alphabetic())
        && let Some((_, tail)) = tex.rsplit_once('\\')
        && tail.chars().all(|c| c.is_ascii_alphabetic())
    {
        tex.push(' ');
    }
    tex.push_str(token);
}

fn row(atoms: &[&Atom], warnings: &mut Vec<String>) -> String {
    let mut result = String::new();
    let mut i = 0;
    while i < atoms.len() {
        let radical = atoms[i].tex == r"\sqrt";
        if radical {
            i += 1;
            if i == atoms.len() || matches!(atoms[i].tex.as_str(), "=" | "+" | "-" | r"\sqrt") {
                result.push_str(r"\sqrt{?}");
                continue;
            }
            result.push_str(r"\sqrt{");
        }
        let base = atoms[i];
        append(&mut result, &base.tex);
        i += 1;
        if base.explicit.is_some() {
            warn(
                warnings,
                format!("Проверьте основание индекса «{}».", base.tex),
            );
        }
        if matches!(
            base.tex.as_str(),
            "=" | "+"
                | "-"
                | "."
                | ","
                | "("
                | "["
                | r"\cdot"
                | r"\times"
                | r"\pm"
                | r"\le"
                | r"\ge"
                | r"\ne"
        ) {
            if radical {
                result.push('}');
            }
            continue;
        }
        let mut sub = String::new();
        let mut sup = String::new();
        let mut right = base.rect.x + base.rect.width;
        while i < atoms.len() {
            let next = atoms[i];
            let r = next.rect;
            let b = base.rect;
            if cx(r) < b.x + b.width * 0.8 && (cy(r) - cy(b)).abs() > 0.65 * b.height {
                warn(
                    warnings,
                    format!("Проверьте расположение знаков у «{}».", base.tex),
                );
                break;
            }
            if r.x > right + 1.25 * b.width.max(r.width) {
                break;
            }
            let Some(position) = script(base, next) else {
                break;
            };
            if (r.height >= b.height * 0.95 || (cy(r) - cy(b)).abs() > 1.25 * b.height)
                && next.explicit.is_none()
            {
                warn(
                    warnings,
                    format!("Проверьте индекс или степень у «{}».", base.tex),
                );
            }
            append(
                match position {
                    Script::Sub => &mut sub,
                    Script::Super => &mut sup,
                },
                &next.tex,
            );
            right = right.max(r.x + r.width);
            i += 1;
        }
        if !sub.is_empty() {
            result.push_str(&format!("_{{{sub}}}"));
        }
        if !sup.is_empty() {
            result.push_str(&format!("^{{{sup}}}"));
        }
        if radical {
            result.push('}');
        }
    }
    result
}

// Normalize mathematical alphabets used in embedded OpenType math fonts.
// A PDF generally has no information about the author's choice of TeX font.
fn canonical(ch: char) -> (char, Option<Script>) {
    let n = ch as u32;
    let c = match n {
        0x1D400..=0x1D6A3 => {
            let i = ((n - 0x1D400) % 52) as u8;
            if i < 26 {
                (b'A' + i) as char
            } else {
                (b'a' + i - 26) as char
            }
        }
        0x1D6A8..=0x1D7C9 => "ΑΒΓΔΕΖΗΘΙΚΛΜΝΞΟΠΡϴΣΤΥΦΧΨΩ∇αβγδεζηθικλμνξοπρςστυφχψω∂ϵϑϰϕϱϖ"
            .chars()
            .nth(((n - 0x1D6A8) % 58) as usize)
            .unwrap_or(ch),
        0x1D7CE..=0x1D7FF => (b'0' + ((n - 0x1D7CE) % 10) as u8) as char,
        _ => ch,
    };
    for (from, to, script) in [
        ("⁰¹²³⁴⁵⁶⁷⁸⁹⁺⁻⁼⁽⁾ⁿⁱ", "0123456789+-=()ni", Script::Super),
        (
            "₀₁₂₃₄₅₆₇₈₉₊₋₌₍₎ₐₑₕᵢⱼₖₗₘₙₒₚᵣₛₜᵤᵥₓ",
            "0123456789+-=()aehijklmnoprstuvx",
            Script::Sub,
        ),
    ] {
        if let Some((_, plain)) = from
            .chars()
            .zip(to.chars())
            .find(|&(source, _)| source == c)
        {
            return (plain, Some(script));
        }
    }
    (c, None)
}

/// Never treat PDF text as a command stream. Emit TeX only from known symbols.
fn symbol(c: char, warnings: &mut Vec<String>) -> String {
    if c.is_ascii_alphanumeric() || "+-=*/.,:;()[]<>!|'".contains(c) {
        return c.to_string();
    }
    let tex = match c {
        'α' => r"\alpha",
        'β' => r"\beta",
        'γ' => r"\gamma",
        'δ' => r"\delta",
        'ε' => r"\varepsilon",
        'ϵ' => r"\epsilon",
        'ζ' => r"\zeta",
        'η' => r"\eta",
        'θ' => r"\theta",
        'ϑ' => r"\vartheta",
        'ι' => r"\iota",
        'κ' | 'ϰ' => r"\kappa",
        'λ' => r"\lambda",
        'μ' | 'µ' => r"\mu",
        'ν' => r"\nu",
        'ξ' => r"\xi",
        'ο' => "o",
        'π' => r"\pi",
        'ϖ' => r"\varpi",
        'ρ' => r"\rho",
        'ϱ' => r"\varrho",
        'σ' => r"\sigma",
        'ς' => r"\varsigma",
        'τ' => r"\tau",
        'υ' => r"\upsilon",
        'φ' => r"\varphi",
        'ϕ' => r"\phi",
        'χ' => r"\chi",
        'ψ' => r"\psi",
        'ω' => r"\omega",
        'Γ' => r"\Gamma",
        'Δ' => r"\Delta",
        'Θ' | 'ϴ' => r"\Theta",
        'Λ' => r"\Lambda",
        'Ξ' => r"\Xi",
        'Π' => r"\Pi",
        'Σ' => r"\Sigma",
        'Υ' => r"\Upsilon",
        'Φ' => r"\Phi",
        'Ψ' => r"\Psi",
        'Ω' | 'Ω' => r"\Omega",
        'Α' => "A",
        'Β' => "B",
        'Ε' => "E",
        'Ζ' => "Z",
        'Η' => "H",
        'Ι' => "I",
        'Κ' => "K",
        'Μ' => "M",
        'Ν' => "N",
        'Ο' => "O",
        'Ρ' => "P",
        'Τ' => "T",
        'Χ' => "X",
        'ℎ' => "h",
        'ℏ' => r"\hbar",
        'ℓ' => r"\ell",
        'ℂ' => r"\mathbb{C}",
        'ℕ' => r"\mathbb{N}",
        'ℚ' => r"\mathbb{Q}",
        'ℝ' => r"\mathbb{R}",
        'ℤ' => r"\mathbb{Z}",
        '−' | '–' | '—' | '‐' => "-",
        '⋅' | '·' | '∙' => r"\cdot",
        '×' => r"\times",
        '÷' => r"\div",
        '⁄' | '∕' => "/",
        '±' => r"\pm",
        '∓' => r"\mp",
        '≤' => r"\le",
        '≥' => r"\ge",
        '≠' => r"\ne",
        '≡' => r"\equiv",
        '≈' => r"\approx",
        '∼' => r"\sim",
        '∝' => r"\propto",
        '∂' => r"\partial",
        '∇' => r"\nabla",
        '∞' => r"\infty",
        '∫' => r"\int",
        '∑' => r"\sum",
        '∏' => r"\prod",
        '∈' => r"\in",
        '∉' => r"\notin",
        '∩' => r"\cap",
        '∪' => r"\cup",
        '→' => r"\to",
        '←' => r"\leftarrow",
        '⇒' => r"\Rightarrow",
        '↔' => r"\leftrightarrow",
        '½' => r"\frac{1}{2}",
        '¼' => r"\frac{1}{4}",
        '¾' => r"\frac{3}{4}",
        '′' => "'",
        '″' => "''",
        '…' => r"\ldots",
        '⋯' => r"\cdots",
        '{' => r"\{",
        '}' => r"\}",
        '%' => r"\%",
        '&' => r"\&",
        '#' => r"\#",
        '√' => {
            warn(warnings, "Проверьте границы выражения под корнем.".into());
            r"\sqrt"
        }
        _ => {
            warn(
                warnings,
                format!("Неизвестный знак U+{:04X} заменён на «?».", c as u32),
            );
            "?"
        }
    };
    tex.into()
}
