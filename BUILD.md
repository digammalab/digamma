# Сборка Digamma 0.5.46 для Windows x64

Если нужна готовая программа, распакуйте архив `Digamma-0.5.46-Windows-x64.zip` и запустите `Digamma.exe`. Следующие шаги нужны для сборки из исходников.

## Подготовка

- Установите Rust через rustup, выбрав стабильную цепочку MSVC для `x86_64-pc-windows-msvc`. Манифест задаёт минимум Rust 1.92 и редакцию 2024. Файл `rust-toolchain.toml` выбирает stable.
- В Visual Studio Build Tools установите «Разработка классических приложений на C++» и Windows SDK. Сборка использует компоновщик MSVC и компилятор ресурсов `rc.exe`.
- Для запуска нужна **PDFium Chromium 7881 x64**. Готовая DLL входит в Windows ZIP. В архиве исходников её нет.
- Сохраните папки `ui/fonts` и `ui/icons` в составе исходников. Slint встраивает в программу четыре начертания Onest и значки. Устанавливать шрифт в Windows не требуется. Значок EXE создаётся при сборке из `ui/icons/brand.svg`.

## Выберите свой комплект

**Из Windows ZIP.** Откройте PowerShell рядом с `Digamma.exe` и выполните обе команды.

```powershell
$env:PAPERFLOW_PDFIUM_DLL = (Resolve-Path .\pdfium.dll).Path
Set-Location .\Source
```

**Из GitHub или Source ZIP.** Откройте PowerShell в папке с `Cargo.toml`. Скопируйте туда `pdfium.dll` из соответствующего Windows ZIP. Также можно взять `bin\pdfium.dll` из архива, указанного в `.github/workflows/ci.yml`, сверив SHA-256 самого архива со значением `PDFIUM_SHA256` в этом файле.

```powershell
$env:PAPERFLOW_PDFIUM_DLL = (Resolve-Path .\pdfium.dll).Path
```

## Соберите и запустите

В обоих случаях текущей должна быть папка с `Cargo.toml`, `Cargo.lock`, `src`, `ui` и `crates`. Укажите каталог сборки явно, чтобы путь к готовому приложению оставался предсказуемым.

```powershell
$ErrorActionPreference = 'Stop'
cargo build --locked --release --bin paperflow --target-dir .\target
if ($LASTEXITCODE -ne 0) { throw 'Сборка Digamma завершилась с ошибкой' }
Copy-Item -LiteralPath .\target\release\paperflow.exe -Destination .\target\release\Digamma.exe
Copy-Item -LiteralPath $env:PAPERFLOW_PDFIUM_DLL -Destination .\target\release\pdfium.dll
.\target\release\Digamma.exe
```

При первом запуске Cargo загрузит зависимости. Если всё уже есть в кэше, можно добавить `--offline`. Имя цели Cargo — `paperflow`. Модуль `paperflow-edit` собирается вместе с приложением. В исходниках выпуска отсутствуют внутренние стенды, тестовые документы и инструменты профилирования.

## Если что-то пошло не так

| Симптом | Что проверить |
| --- | --- |
| Не найден `link.exe` или `rc.exe` | Проверьте компоненты C++ и Windows SDK. Откройте Developer PowerShell для x64. |
| Cargo не видит манифест | Запустите `Test-Path .\Cargo.toml`. В комплекте Windows манифест находится внутри `Source`. |
| Не загружается PDFium | Для готовой сборки нужна 64-разрядная `pdfium.dll` рядом с EXE. В командах выше переменная `PAPERFLOW_PDFIUM_DLL` указывает, откуда скопировать библиотеку. При запуске её учитывает только отладочная или тестовая сборка. |

Файл `SHA256SUMS.txt` внутри Windows ZIP относится к файлам поставки. Сравнивайте с ним исходный `Digamma.exe` из архива. Архивы Windows и исходников имеют собственные контрольные суммы.

[Лицензия Digamma](LICENSE.md) · [Сторонние компоненты](Licenses/README.md)
