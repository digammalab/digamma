use crate::{AppWindow, LibraryInfo};
use slint::{ComponentHandle, Model, ModelRc, VecModel};

// Selected components of the desktop build. The distribution includes full notices.
const PDFIUM: (&str, &str, &str) = (
    "PDFium",
    "151.0.7881.0",
    "BSD-3-Clause и лицензии компонентов",
);
const ONEST: (&str, &str, &str) = ("Onest", "2.001", "SIL Open Font License 1.1");
const DUAL: &str = "MIT или Apache-2.0";
const LIBRARIES: &[(&str, &str, &str)] = &[
    ("slint", "1.18.1", "GPL-3.0-only или лицензии Slint"),
    ONEST,
    ("ratex-render", "0.1.16", "MIT"),
    ("mermaid-rs-renderer", "0.3.1", "MIT"),
    ("exmex", "0.22.0", DUAL),
    ("resvg", "0.48.1", "Apache-2.0 или MIT"),
    ("pulldown-cmark", "0.13.6", "MIT"),
    ("tempfile", "3.27.0", DUAL),
    ("tiny-skia", "0.12.0", "BSD-3-Clause"),
    ("winit", "0.30.13", "Apache-2.0"),
    PDFIUM,
    ("pdfium-render", "0.9.4", DUAL),
    ("djvu-rs", "0.46.0", "MIT"),
    ("lopdf", "0.47.0", "MIT"),
    ("parley", "0.11.1", DUAL),
    ("swash", "0.2.10", DUAL),
    ("ttf-parser", "0.25.1", DUAL),
    ("unicode-segmentation", "1.13.3", DUAL),
    ("arboard", "3.7.0", DUAL),
    ("rfd", "0.17.2", "MIT"),
    ("serde", "1.0.230", DUAL),
    ("serde_json", "1.0.157", DUAL),
    ("sha2", "0.11.3", DUAL),
    ("windows-sys", "0.61.2", DUAL),
];

pub(crate) fn setup(window: &AppWindow) {
    let platform = match std::env::consts::OS {
        "windows" => "Windows",
        "macos" => "macOS",
        "linux" => "Linux",
        name => name,
    };
    window.set_app_version(
        format!(
            "Версия {}  ·  {} {}",
            env!("CARGO_PKG_VERSION"),
            platform,
            std::env::consts::ARCH
        )
        .into(),
    );
    window.set_app_license("DigammaLab · © 2026 Alexander Kraus
Автор и правообладатель: Alexander Kraus (alxkraus@bk.ru).
Бесплатное распространение. Изменения кода и производные продукты допускаются только на бесплатных некоммерческих условиях Digamma NC 1.0. Монетизация запрещена. Полный текст: LICENSE.md.".into());
    // The About dialog opens the author's mail client: percent-escape the space in
    // the subject so the whole mailto link stays one valid URL.
    let subject = format!("Digamma%20{}", env!("CARGO_PKG_VERSION"));
    window.set_author_mail(format!("mailto:alxkraus@bk.ru?subject={subject}").into());
    let items = LIBRARIES
        .iter()
        .map(|&(name, version, license)| LibraryInfo {
            name: if name == "slint" { "Slint" } else { name }.into(),
            version: version.into(),
            license: license.into(),
        })
        .collect::<Vec<_>>();
    window.set_libraries(ModelRc::new(VecModel::from(items)));
    let weak = window.as_weak();
    window.on_copy_about(move || {
        let Some(ui) = weak.upgrade() else {
            return false;
        };
        let libs = ui
            .get_libraries()
            .iter()
            .map(|l| format!("{} {} · {}", l.name, l.version, l.license))
            .collect::<Vec<_>>()
            .join("\n");
        let text = format!(
            "Digamma · {}\n{}\n\n{}",
            ui.get_app_version(),
            ui.get_app_license(),
            libs
        );
        arboard::Clipboard::new()
            .and_then(|mut c| c.set_text(text))
            .is_ok()
    });
}
