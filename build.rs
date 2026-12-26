fn main() {
    println!("cargo:rerun-if-changed=ui");
    if std::env::var("TARGET").unwrap().ends_with("windows-msvc") {
        windows_icon();
    }
    let config = slint_build::CompilerConfiguration::new()
        .embed_resources(slint_build::EmbedResourcesKind::EmbedFiles);
    slint_build::compile_with_config("ui/app-window.slint", config)
        .expect("Slint UI compilation failed");
}

// Use the very same SVG for Slint and the Win32 group icon in Explorer.
fn windows_icon() {
    use resvg::{tiny_skia, usvg};
    use std::{env, fs, path::PathBuf, process::Command};
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let svg = usvg::Tree::from_data(
        include_bytes!("ui/icons/brand.svg"),
        &usvg::Options::default(),
    )
    .unwrap();
    let sizes = [16u32, 20, 24, 32, 40, 48, 64, 96, 128, 256];
    let mut ico = vec![0, 0, 1, 0, sizes.len() as u8, 0];
    let mut images = Vec::new();
    for size in sizes {
        let mut pixels = tiny_skia::Pixmap::new(size, size).unwrap();
        let scale = size as f32 / svg.size().width();
        resvg::render(
            &svg,
            tiny_skia::Transform::from_scale(scale, scale),
            &mut pixels.as_mut(),
        );
        let png = pixels.encode_png().unwrap();
        ico.extend([size as u8, size as u8, 0, 0, 1, 0, 32, 0]);
        ico.extend((png.len() as u32).to_le_bytes());
        ico.extend(((6 + 16 * sizes.len() + images.len()) as u32).to_le_bytes());
        images.extend(png);
    }
    ico.extend(images);
    fs::write(out.join("paperflow.ico"), ico).unwrap();
    // Without FileDescription Windows shows the bare file name "Digamma.exe".
    let version = env::var("CARGO_PKG_VERSION").unwrap();
    let numbers = format!("{},0", version.replace('.', ","));
    let script = format!(
        r#"1 ICON "paperflow.ico"
1 VERSIONINFO
FILEVERSION {numbers}
PRODUCTVERSION {numbers}
FILEOS 0x40004
FILETYPE 0x1
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "040904B0"
    BEGIN
      VALUE "FileDescription", "Digamma"
      VALUE "ProductName", "Digamma"
      VALUE "FileVersion", "{version}"
      VALUE "ProductVersion", "{version}"
    END
  END
  BLOCK "VarFileInfo"
  BEGIN
    VALUE "Translation", 0x0409, 1200
  END
END
"#
    );
    fs::write(out.join("paperflow.rc"), script).unwrap();
    println!("cargo:rerun-if-env-changed=RC");
    println!("cargo:rerun-if-env-changed=WindowsSdkDir");
    let rc = env::var_os("RC").map(PathBuf::from).unwrap_or_else(|| {
        let sdk = env::var_os("WindowsSdkDir")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                PathBuf::from(env::var_os("ProgramFiles(x86)").unwrap_or_default())
                    .join("Windows Kits/10")
            });
        let host = if cfg!(target_arch = "aarch64") {
            "arm64"
        } else {
            "x64"
        };
        fs::read_dir(sdk.join("bin"))
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path().join(host).join("rc.exe"))
            .filter(|file| file.is_file())
            .max()
            .unwrap_or_else(|| "rc.exe".into())
    });
    let status = Command::new(rc)
        .current_dir(&out)
        .args(["/nologo", "/fo", "paperflow.res", "paperflow.rc"])
        .status()
        .expect("Windows SDK resource compiler is required. Set RC to rc.exe");
    assert!(status.success(), "Could not embed Paperflow icon");
    println!(
        "cargo:rustc-link-arg-bin=paperflow={}",
        out.join("paperflow.res").display()
    );
}
