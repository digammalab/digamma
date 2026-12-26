# Сборка Digamma 0.5.22

Корень репозитория содержит исходники приложения, ядро PDF в crates/paperflow-edit, интерфейс Slint, значки и файлы Cargo. Для сборки на Windows x64 установите Rust stable MSVC с rustup и Visual Studio Build Tools с компонентом «Разработка классических приложений на C++» и Windows SDK.

Из архива Digamma-0.5.22-Windows-x64.zip в разделе Releases извлеките pdfium.dll рядом с Cargo.toml. Откройте PowerShell в корне репозитория.

```powershell
$env:PAPERFLOW_PDFIUM_DLL = (Resolve-Path .\pdfium.dll).Path
cargo build --locked --release --bin paperflow
Copy-Item .\target\release\paperflow.exe .\target\release\Digamma.exe
Copy-Item .\pdfium.dll .\target\release\pdfium.dll
.\target\release\Digamma.exe
```

Первый запуск Cargo загружает зависимости. Если они уже есть в кэше, добавьте `--offline`. Используйте комплектную PDFium Chromium 7881 x64. Имя цели Cargo остаётся paperflow. Собирать вспомогательные программы отдельно не требуется.

В архиве Windows файл SHA256SUMS.txt содержит SHA-256 файлов поставки. Сравнить хеш приложения можно командой `Get-FileHash .\Digamma.exe` из корня комплекта.
