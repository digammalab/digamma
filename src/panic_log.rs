//! A bounded crash trace. Panic payloads, arguments, file paths and stack
//! traces can contain document text, so none of them enter the profile.
use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

const LIMIT: u64 = 64 * 1024;

pub fn install() {
    let directory = crate::settings::Store::system().ok().map(|s| s.directory);
    #[cfg(debug_assertions)]
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if let Some(dir) = &directory {
            let (line, column) = info
                .location()
                .map_or((0, 0), |loc| (loc.line(), loc.column()));
            let _ = record(dir, line, column);
        }
        #[cfg(debug_assertions)]
        previous(info);
    }));
}

fn record(directory: &Path, line: u32, column: u32) -> std::io::Result<()> {
    fs::create_dir_all(directory)?;
    let path = directory.join("panic.log");
    if path.symlink_metadata().is_ok_and(|m| !m.is_file()) {
        return Ok(());
    }
    let mut output = OpenOptions::new().create(true).append(true).open(path)?;
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let entry = format!(
        "utc={timestamp} version={} operation={} panic line={line} column={column}\n",
        env!("CARGO_PKG_VERSION"),
        crate::document_worker::operation(),
    );
    if output.metadata()?.len() <= LIMIT.saturating_sub(entry.len() as u64) {
        output.write_all(entry.as_bytes())?;
    }
    Ok(())
}
