/*
 * This program is free software. It comes without any warranty, to
 * the extent permitted by applicable law. You can redistribute it
 * and/or modify it under the terms of the Do What The Fuck You Want
 * To Public License, Version 2, as published by Sam Hocevar. See
 * http://www.wtfpl.net/ for more details.
 */

use std::path::PathBuf;

use pocketsend::{platform, receiver};

fn resolve_config_dir() -> PathBuf {
    // PocketBook launches `.app` binaries with CWD set to `/`.
    // Always anchor config/cert storage relative to the executable path.
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            return parent.join("pocketsend-config");
        }
    }
    PathBuf::from("/mnt/ext1/applications/pocketsend-config")
}

#[cfg(all(target_os = "linux", target_arch = "arm"))]
fn init_logging(config_dir: &std::path::Path) {
    use std::fs::{File, OpenOptions};
    use std::io::Write;
    use std::sync::{Arc, Mutex};

    let log_path = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|p| p.join("pocketsend.log")))
        .unwrap_or_else(|| PathBuf::from("/mnt/ext1/applications/pocketsend.log"));

    let open_log = |p: &std::path::Path| -> Option<File> {
        OpenOptions::new().create(true).append(true).open(p).ok()
    };

    let (active_path, file_opt) = match open_log(&log_path) {
        Some(f) => (log_path, Some(f)),
        None => {
            let fallback = PathBuf::from("/mnt/ext1/applications/pocketsend.log");
            (fallback.clone(), open_log(&fallback))
        }
    };

    let Some(mut file) = file_opt else {
        return;
    };

    let exe_str = std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|e| format!("<err: {e}>"));
    let cwd_str = std::env::current_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|e| format!("<err: {e}>"));

    let _ = writeln!(
        file,
        "\n=== pocketsend starting ===\nexe: {exe_str}\ncwd: {cwd_str}\nconfig_dir: {}\nlog_path: {}",
        config_dir.display(),
        active_path.display()
    );
    let _ = file.flush();
    let _ = file.sync_all();

    let shared = Arc::new(Mutex::new(file));

    let panic_file = Arc::clone(&shared);
    std::panic::set_hook(Box::new(move |info| {
        if let Ok(mut f) = panic_file.lock() {
            let _ = writeln!(f, "PANIC: {info}");
            let _ = f.flush();
            let _ = f.sync_all();
        }
    }));

    struct SyncLogWriter(Arc<Mutex<File>>);

    impl Write for SyncLogWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            match self.0.lock() {
                Ok(mut f) => {
                    let n = f.write(buf)?;
                    let _ = f.flush();
                    Ok(n)
                }
                Err(_) => Ok(buf.len()),
            }
        }

        fn flush(&mut self) -> std::io::Result<()> {
            if let Ok(mut f) = self.0.lock() {
                f.flush()?;
            }
            Ok(())
        }
    }

    let make_writer = {
        let shared = Arc::clone(&shared);
        move || SyncLogWriter(Arc::clone(&shared))
    };

    let env_filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("debug"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(env_filter)
        .with_ansi(false)
        .with_target(false)
        .with_writer(make_writer)
        .try_init();
}

#[cfg(not(all(target_os = "linux", target_arch = "arm")))]
fn init_logging(_config_dir: &std::path::Path) {
    let env_filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(env_filter)
        .with_target(false)
        .try_init();
}

fn main() {
    let config_dir = resolve_config_dir();
    init_logging(&config_dir);

    tracing::info!(config_dir = %config_dir.display(), "initializing crypto provider");
    receiver::identity::init_crypto_provider();
    platform::run(config_dir);
}
