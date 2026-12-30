//! Markdown cards for solid mechanics. All processing stays local to the library.
use super::{Desk, Paper, citation, file_name, folder, library::Mechanics, templates};
use std::path::{Path, PathBuf};

pub(super) const TABLE: &str = include_str!("mdtt-table.md");
pub(super) const LIST: &str = include_str!("mdtt-list.md");

pub(super) fn template(paper: &Paper) -> &'static str {
    if paper.mechanics.compact { LIST } else { TABLE }
}

pub(in crate::markdown) fn is_pdf(path: &Path) -> bool {
    path.extension()
        .is_some_and(|s| s.eq_ignore_ascii_case("pdf"))
}

pub(super) fn book_type(path: &Path) -> &'static str {
    if is_pdf(path) { "PDF" } else { "DjVu" }
}

fn path_key(source: &Path) -> &'static str {
    if is_pdf(source) {
        "pdf_path"
    } else {
        "djvu_path"
    }
}

pub(super) fn show(d: &Desk<'_>, source: &Path, p: &Paper, linked: bool) {
    let m = &p.mechanics;
    d.set_pdf_card(is_pdf(source));
    d.set_linked_note(linked);
    d.set_citekey(if m.citekey.is_empty() {
        source
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .as_ref()
            .into()
    } else {
        m.citekey.as_str().into()
    });
    d.set_journal(m.journal.as_str().into());
    d.set_materials(m.materials.as_str().into());
    d.set_models(m.models.as_str().into());
    d.set_methods(m.methods.as_str().into());
    d.set_regime(m.regime.as_str().into());
    d.set_compact_card(m.compact);
}

pub(super) fn read(d: &Desk<'_>, mut paper: Paper) -> Result<Paper, String> {
    paper.title = d.get_name().trim().into();
    paper.author = d.get_author().trim().into();
    paper.year = d.get_year().trim().into();
    paper.doi = d.get_doi().trim().into();
    if d.get_pdf_card() {
        paper.mechanics = Mechanics {
            citekey: d.get_citekey().trim().into(),
            journal: d.get_journal().trim().into(),
            materials: d.get_materials().trim().into(),
            models: d.get_models().trim().into(),
            methods: d.get_methods().trim().into(),
            regime: d.get_regime().trim().into(),
            compact: d.get_compact_card(),
        };
    }
    if paper.title.is_empty() || paper.title.len() > 512 {
        return Err("Введите название до 512 байт".into());
    }
    Ok(paper)
}

// JSON strings and arrays are valid YAML flow values, including embedded quotes and '#'.
fn scalar(value: &str) -> String {
    serde_json::json!(if value.trim().is_empty() {
        "N/A"
    } else {
        value.trim()
    })
    .to_string()
}

fn list(text: &str) -> String {
    let separator = if text.contains(';') { ';' } else { ',' };
    let items: Vec<_> = text
        .split(separator)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    serde_json::json!(items).to_string()
}

fn wiki_name(path: &Path) -> String {
    file_name(path)
        .replace('%', "%25")
        .replace('#', "%23")
        .replace('[', "%5B")
        .replace(']', "%5D")
        .replace('|', "%7C")
}

fn book_path(source: &Path, note: &Path) -> String {
    folder::relative(note, source)
        .map(|r| r.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|| citation::url(source, None))
}

pub(super) fn quote_header(title: &str, source: &Path, note: &Path) -> String {
    let title = title.replace(['\r', '\n'], " ");
    let field = path_key(source);
    let kind = book_type(source);
    format!(
        "---\ntitle: {}\n{field}: {}\n---\n\n# {title}\n\n**Оригинал** · [Открыть {kind}]({})",
        scalar(&title),
        scalar(&book_path(source, note)),
        citation::url(source, Some(note))
    )
}

pub(super) fn header(
    title: &str,
    paper: Option<&Paper>,
    source: Option<&Path>,
    note: Option<&Path>,
    front_matter: bool,
) -> String {
    let blank = Paper::default();
    let p = paper.unwrap_or(&blank);
    let m = &p.mechanics;
    let source = source.filter(|s| is_pdf(s));
    let suggested = source.filter(|_| note.is_none()).map(suggested_note);
    let note = note.or(suggested.as_deref());
    let wiki = source
        .map(|path| format!("[[{}]]", wiki_name(path)))
        .unwrap_or_default();
    let mut text = String::new();
    if front_matter {
        let year = if p.year.len() == 4
            && !p.year.starts_with('0')
            && p.year.bytes().all(|b| b.is_ascii_digit())
        {
            p.year.clone()
        } else {
            scalar(&p.year)
        };
        let key = if m.citekey.is_empty() {
            source
                .and_then(Path::file_stem)
                .and_then(|s| s.to_str())
                .unwrap_or_default()
        } else {
            &m.citekey
        };
        let fields = [
            ("citekey", scalar(key)),
            ("authors", list(&p.author)),
            ("year", year),
            ("journal", scalar(&m.journal)),
            ("doi", scalar(&p.doi)),
            ("pdf_obsidian", scalar(&wiki)),
            (
                "pdf_path",
                scalar(
                    &source
                        .zip(note)
                        .map(|(s, n)| book_path(s, n))
                        .unwrap_or_default(),
                ),
            ),
            ("materials", list(&m.materials)),
            ("models", list(&m.models)),
            ("methods", list(&m.methods)),
            ("regime", list(&m.regime)),
        ];
        text.push_str("---\n");
        for (key, value) in fields {
            text.push_str(&format!("{key}: {value}\n"));
        }
        text.push_str("---\n\n");
    }
    text.push_str(&format!("# {}\n\n", title.replace(['\r', '\n'], " ")));
    if let Some(path) = source {
        text.push_str(&format!(
            "**Оригинал** · [Открыть PDF]({}) · {wiki}",
            citation::url(path, note)
        ));
    } else {
        text.push_str("**Оригинал** · N/A");
    }
    text
}

pub(super) fn prompt(p: &Paper, source: &Path) -> String {
    let head = header(&p.title, Some(p), Some(source), p.note.as_deref(), true);
    let (card, _) = templates::expand(template(p), &p.title, "", Some(p), &head);
    let mode = if p.mechanics.compact {
        "Заполняй материалы отдельными блоками списка. Сначала извлеки паспорт статьи и константы, затем методы и результаты. Сверь оба набора с текстом и верни одну карточку."
    } else {
        "Добавляй отдельную строку таблицы для каждой пары материала и модели. Различай калибровку авторов и данные из литературы. Сверь каждую строку с исходной таблицей, проверь сходимость сетки и условия верификации."
    };
    format!(
        "Разбери приложенную статью по механике деформируемого твёрдого тела на русском языке. Файл PDF — {}.\n\
        Верни только Markdown с YAML по образцу ниже. Сохрани citekey, pdf_path, pdf_obsidian и ссылки. Дай краткое содержательное название.\n\
        Опирайся только на статью. Для отсутствующих или нечитаемых данных укажи N/A, для пустого списка оставь []. Не додумывай числа и единицы. \
        Сохрани исходные значения, диапазоны, единицы и происхождение каждой константы. Укажи страницы PDF, номера таблиц, рисунков и уравнений. \
        Формулы запиши в LaTeX между $...$ или $$...$$. Для численных выводов укажи условия, погрешность и границы применимости.\n\
        {mode}\n\n{card}",
        file_name(source)
    )
}

pub(in crate::markdown) fn suggested_note(source: &Path) -> PathBuf {
    let dir = source.parent().unwrap_or(Path::new(""));
    let cards = dir.parent().map(|root| root.join("cards"));
    let folder = cards
        .as_deref()
        .filter(|p| {
            dir.file_name()
                .is_some_and(|name| name.eq_ignore_ascii_case("pdfs"))
                && p.is_dir()
        })
        .unwrap_or(dir);
    folder
        .join(source.file_name().unwrap_or_default())
        .with_extension("md")
}

// Only consume the flat scalars and inline lists used by the card, never rewrite user YAML.
// Ignore unchanged fields so editing the body can't undo newer library metadata.
pub(in crate::markdown) fn sync_fields(p: &mut Paper, old: &str, new: &str) {
    fn front(text: &str) -> Option<&str> {
        let (fields, _) = text.strip_prefix("---\n")?.split_once("\n---\n")?;
        (fields.len() <= 65536
            && fields.lines().any(|l| l.starts_with("pdf_path:"))
            && fields.lines().any(|l| l.starts_with("citekey:")))
        .then_some(fields)
    }
    let Some(fields) = front(new) else { return };
    let before = front(old).unwrap_or_default();
    for line in fields.lines() {
        let Some((key, raw)) = line.split_once(':') else {
            continue;
        };
        let (field, array) = match key {
            "citekey" => (&mut p.mechanics.citekey, false),
            "journal" => (&mut p.mechanics.journal, false),
            "year" => (&mut p.year, false),
            "doi" => (&mut p.doi, false),
            "authors" => (&mut p.author, true),
            "materials" => (&mut p.mechanics.materials, true),
            "models" => (&mut p.mechanics.models, true),
            "methods" => (&mut p.mechanics.methods, true),
            "regime" => (&mut p.mechanics.regime, true),
            _ => continue,
        };
        if before.lines().any(|s| s == line) {
            continue;
        }
        let raw = raw.trim();
        let value = if array {
            if let Ok(items) = serde_json::from_str::<Vec<String>>(raw) {
                items.join("; ")
            } else if let Some(items) = raw.strip_prefix('[').and_then(|s| s.strip_suffix(']'))
                && !items.contains(['[', ']', '"', '\'', '#'])
            {
                items.trim().to_owned()
            } else {
                continue;
            }
        } else if let Ok(value) = serde_json::from_str::<String>(raw) {
            value
        } else if !raw.contains(['"', '\'', '#', '|', '>']) {
            raw.to_owned()
        } else {
            continue;
        };
        if !value.contains(['\r', '\n']) && value != "N/A" {
            *field = value;
        }
    }
}

fn save_path(path: &Path) -> std::io::Result<PathBuf> {
    let name = path
        .file_name()
        .ok_or_else(|| std::io::Error::other("Нет имени заметки"))?;
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    Ok(dir.canonicalize()?.join(name))
}

pub(in crate::markdown) fn prepare_save(
    key: String,
    path: &Path,
    old: &str,
    body: &str,
) -> std::io::Result<impl FnOnce() -> Result<(), String> + use<>> {
    let path = save_path(path)?;
    let mut paper = crate::library::desk(|d| d.papers.get(&key).cloned())
        .unwrap_or_else(|| super::default_paper(&key));
    paper.note = Some(path);
    sync_fields(&mut paper, old, body);
    crate::library::prepare_desk(move |data| {
        data.papers.insert(key, paper);
    })
    .map_err(std::io::Error::other)
}

/// Rebase generated fields on first save or Save As. Preserve manual links.
pub(in crate::markdown) fn relocate(
    text: &str,
    source: &Path,
    old: Option<&Path>,
    new: &Path,
) -> Option<String> {
    relocate_pair(text, source, source, old, new)
}

pub(super) fn relocate_pair(
    text: &str,
    source: &Path,
    new_source: &Path,
    old: Option<&Path>,
    new: &Path,
) -> Option<String> {
    use pulldown_cmark::{Event, LinkType, Options, Parser, Tag};
    let options = Options::ENABLE_YAML_STYLE_METADATA_BLOCKS
        | Options::ENABLE_MATH
        | Options::ENABLE_TABLES
        | Options::ENABLE_WIKILINKS;
    let mut events = Parser::new_ext(text, options).into_offset_iter().peekable();
    // Only the unique, top-level scalar emitted by our header is eligible.
    let field = events.peek().and_then(|(event, span)| {
        if span.start != 0 || !matches!(event, Event::Start(Tag::MetadataBlock(_))) {
            return None;
        }
        let front = &text[span.clone()];
        let field = format!("\n{}:", path_key(source));
        let mut keys = front.match_indices(field.as_str());
        let (offset, key) = keys.next()?;
        if keys.next().is_some() {
            return None;
        }
        let start = offset + key.len();
        let line = front[start..].lines().next()?;
        let value = line.trim();
        let start = start + line.len() - line.trim_start().len();
        Some(start..start + value.len())
    });
    // The user may have created the cards directory in the save dialog.
    let suggested = suggested_note(source);
    let sibling = source.with_extension("md");
    let previous = field.as_ref().and_then(|r| {
        [old.unwrap_or(&suggested), old.unwrap_or(&sibling)]
            .into_iter()
            .find(|base| text[r.clone()] == scalar(&book_path(source, base)))
    });
    let path = save_path(new).ok()?;
    let old_url = citation::url(source, Some(previous.or(old).unwrap_or(&suggested)));
    let new_url = citation::url(new_source, Some(&path));
    let links = events.filter_map(|(event, span)| match event {
        Event::Start(Tag::Link {
            link_type: LinkType::Inline,
            ..
        }) => Some(span),
        _ => None,
    });
    let mut updated = text.to_owned();
    let changed = old_url != new_url
        && citation::rebase_quotes(&mut updated, source, &old_url, &new_url, links);
    if let Some(r) = field.filter(|_| previous.is_some()) {
        updated.replace_range(r, &scalar(&book_path(new_source, &path)));
        return Some(updated);
    }
    changed.then_some(updated)
}
