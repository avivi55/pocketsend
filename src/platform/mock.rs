/*
 * This program is free software. It comes without any warranty, to
 * the extent permitted by applicable law. You can redistribute it
 * and/or modify it under the terms of the Do What The Fuck You Want
 * To Public License, Version 2, as published by Sam Hocevar. See
 * http://www.wtfpl.net/ for more details.
 */

use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, oneshot};

use crate::bridge::{ApprovalDecision, UiEvent};
use crate::platform::{format_bytes, is_book_file, progress_percent, RefreshThrottler};
use crate::receiver::config::AppConfig;
use crate::receiver::discovery::DEFAULT_PORT;
use crate::receiver::storage;
use crate::receiver::{self, ReceiverOptions};

struct CliArgs {
    port: u16,
    alias: String,
    save_dir: Option<PathBuf>,
    config_dir: PathBuf,
    quick_save: Option<bool>,
    pin: Option<String>,
    no_discovery: bool,
}

enum StdinCmd {
    Accept(Option<PathBuf>),
    Reject,
    SetDefaultFolder(PathBuf),
    ToggleQuickSave,
    Cancel,
    Quit,
}

fn parse_args(default_config_dir: PathBuf) -> Result<Option<CliArgs>, String> {
    let mut port = DEFAULT_PORT;
    let mut alias = "PocketBook-Mock".to_string();
    let mut save_dir = None;
    let mut config_dir = default_config_dir;
    let mut quick_save = None;
    let mut pin = None;
    let mut no_discovery = false;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                println!(
                    "pocketsend (host mock CLI)\n\
                     Usage: pocketsend [OPTIONS]\n\
                     Options:\n\
                       --port <u16>        Listen port (default: 53317)\n\
                       --alias <name>      Device alias (default: PocketBook-Mock)\n\
                       --save-dir <path>   Override default destination folder\n\
                       --config-dir <path> Folder for cert.pem, key.pem, and config.json\n\
                       --quick-save        Auto-accept incoming transfers\n\
                       --pin <pin>         Require optional PIN for /prepare-upload\n\
                       --no-discovery      Disable UDP multicast discovery\n\
                       -h, --help          Show this help"
                );
                return Ok(None);
            }
            "--port" => {
                let val = args
                    .next()
                    .ok_or_else(|| "--port requires a value".to_string())?;
                port = val
                    .parse::<u16>()
                    .map_err(|_| format!("invalid port: {val}"))?;
            }
            "--alias" => {
                alias = args
                    .next()
                    .ok_or_else(|| "--alias requires a value".to_string())?;
            }
            "--save-dir" => {
                let val = args
                    .next()
                    .ok_or_else(|| "--save-dir requires a value".to_string())?;
                save_dir = Some(PathBuf::from(val));
            }
            "--config-dir" => {
                let val = args
                    .next()
                    .ok_or_else(|| "--config-dir requires a value".to_string())?;
                config_dir = PathBuf::from(val);
            }
            "--quick-save" => quick_save = Some(true),
            "--pin" => {
                let val = args
                    .next()
                    .ok_or_else(|| "--pin requires a value".to_string())?;
                pin = Some(val);
            }
            "--no-discovery" => no_discovery = true,
            other => return Err(format!("unknown argument: {other}")),
        }
    }

    Ok(Some(CliArgs {
        port,
        alias,
        save_dir,
        config_dir,
        quick_save,
        pin,
        no_discovery,
    }))
}

pub fn run(default_config_dir: PathBuf) {
    let args = match parse_args(default_config_dir) {
        Ok(Some(a)) => a,
        Ok(None) => return,
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(2);
        }
    };

    let fallback_save_dir = args
        .config_dir
        .parent()
        .map(|p| p.join("received"))
        .unwrap_or_else(|| PathBuf::from("/tmp/pocketsend-received"));
    let loaded_cfg = AppConfig::load_or_default(&args.config_dir, fallback_save_dir);
    let mut default_save_dir = args.save_dir.unwrap_or(loaded_cfg.default_save_dir);
    let quick_save = args.quick_save.unwrap_or(loaded_cfg.quick_save);

    let mut opts = ReceiverOptions::new(
        args.alias,
        "PocketBook-HostMock".to_string(),
        default_save_dir.clone(),
        args.config_dir.clone(),
    );
    opts.port = args.port;
    opts.quick_save_default = quick_save;
    opts.pin = args.pin;
    opts.enable_discovery = !args.no_discovery;

    let mut worker = match receiver::start_worker(opts) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("failed to start receiver: {e}");
            std::process::exit(1);
        }
    };

    println!(
        "Commands: [a]ccept [dir]  [r]eject  [f <dir>] set default  [q]uick-save toggle  [c]ancel  [x]exit"
    );
    let exit_flag = Arc::new(AtomicBool::new(false));
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<StdinCmd>();

    let stdin_exit = Arc::clone(&exit_flag);
    std::thread::Builder::new()
        .name("mock-stdin".to_string())
        .spawn(move || {
            let stdin = io::stdin();
            for line in stdin.lock().lines() {
                if stdin_exit.load(Ordering::Acquire) {
                    break;
                }
                let Ok(line) = line else {
                    break;
                };
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let (verb, rest) = match trimmed.split_once(char::is_whitespace) {
                    Some((v, r)) => (v.to_ascii_lowercase(), Some(r.trim())),
                    None => (trimmed.to_ascii_lowercase(), None),
                };
                let cmd = match verb.as_str() {
                    "a" | "accept" => {
                        let override_dir = rest.filter(|s| !s.is_empty()).map(PathBuf::from);
                        Some(StdinCmd::Accept(override_dir))
                    }
                    "r" | "reject" => Some(StdinCmd::Reject),
                    "f" | "folder" => match rest.filter(|s| !s.is_empty()) {
                        Some(p) => Some(StdinCmd::SetDefaultFolder(PathBuf::from(p))),
                        None => {
                            println!("Usage: f <directory>");
                            None
                        }
                    },
                    "q" | "quicksave" => Some(StdinCmd::ToggleQuickSave),
                    "c" | "cancel" => Some(StdinCmd::Cancel),
                    "x" | "exit" | "quit" => Some(StdinCmd::Quit),
                    other => {
                        println!("Unknown command '{other}' (use a [dir]/r/f <dir>/q/c/x)");
                        None
                    }
                };
                if let Some(c) = cmd {
                    let is_quit = matches!(c, StdinCmd::Quit);
                    if cmd_tx.send(c).is_err() || is_quit {
                        break;
                    }
                }
            }
        })
        .ok();

    let mut pending_responder: Option<oneshot::Sender<ApprovalDecision>> = None;
    let mut throttler = RefreshThrottler::new();

    let mut loop_running = true;
    while loop_running {
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                StdinCmd::Accept(override_dir) => {
                    if let Some(tx) = pending_responder.take() {
                        match override_dir {
                            Some(dir) => {
                                println!("Accepted incoming transfer to {}.", dir.display());
                                let _ = tx.send(ApprovalDecision::accept_to(dir));
                            }
                            None => {
                                println!(
                                    "Accepted incoming transfer to default ({}).",
                                    default_save_dir.display()
                                );
                                let _ = tx.send(ApprovalDecision::accept_default());
                            }
                        }
                    } else {
                        println!("No pending request to accept.");
                    }
                }
                StdinCmd::Reject => {
                    if let Some(tx) = pending_responder.take() {
                        let _ = tx.send(ApprovalDecision::Reject);
                        println!("Rejected incoming transfer.");
                    } else {
                        println!("No pending request to reject.");
                    }
                }
                StdinCmd::SetDefaultFolder(dir) => match storage::ensure_save_dir(&dir) {
                    Ok(canon) => {
                        default_save_dir = canon.clone();
                        worker.control.set_default_save_dir(canon.clone());
                        let cfg = AppConfig {
                            default_save_dir: canon.clone(),
                            quick_save: worker.control.is_quick_save(),
                        };
                        if let Err(e) = cfg.save(&args.config_dir) {
                            eprintln!("Warning: failed to persist config.json: {e}");
                        }
                        println!("Default save dir updated: {}", canon.display());
                    }
                    Err(e) => {
                        eprintln!("Invalid folder '{}': {e}", dir.display());
                    }
                },
                StdinCmd::ToggleQuickSave => {
                    let enabled = worker.control.toggle_quick_save();
                    let cfg = AppConfig {
                        default_save_dir: default_save_dir.clone(),
                        quick_save: enabled,
                    };
                    if let Err(e) = cfg.save(&args.config_dir) {
                        eprintln!("Warning: failed to persist config.json: {e}");
                    }
                    println!("Quick Save: {}", if enabled { "ON" } else { "OFF" });
                }
                StdinCmd::Cancel => {
                    worker.control.request_cancel_active();
                    println!("Cancel requested.");
                }
                StdinCmd::Quit => {
                    loop_running = false;
                    break;
                }
            }
        }

        if !loop_running {
            break;
        }

        while let Ok(ev) = worker.ui_rx.try_recv() {
            match ev {
                UiEvent::Listening {
                    alias,
                    ip,
                    port,
                    fingerprint,
                } => {
                    println!(
                        "Listening: {alias} at https://{ip}:{port}\n\
                         Fingerprint: {fingerprint}\n\
                         Default save dir: {}\n\
                         Quick Save: {}",
                        default_save_dir.display(),
                        if worker.control.is_quick_save() {
                            "ON"
                        } else {
                            "OFF"
                        }
                    );
                }
                UiEvent::NetworkStatus(msg) => println!("Network: {msg}"),
                UiEvent::IncomingRequest {
                    sender_alias,
                    files,
                    total_bytes,
                    responder,
                } => {
                    println!(
                        "\nIncoming request from '{sender_alias}' ({} file(s), {}):",
                        files.len(),
                        format_bytes(total_bytes)
                    );
                    for f in &files {
                        println!("  - {} ({})", f.file_name, format_bytes(f.size));
                    }
                    println!("Default destination: {}", default_save_dir.display());
                    print!("Type 'a' (or 'a <dir>') to accept, or 'r' to reject: ");
                    let _ = io::stdout().flush();
                    pending_responder = Some(responder);
                }
                UiEvent::TransferStarted {
                    total_files,
                    total_bytes,
                    ..
                } => {
                    throttler.reset_progress();
                    println!(
                        "Transfer started: {total_files} file(s), {}",
                        format_bytes(total_bytes)
                    );
                }
                UiEvent::TransferProgress {
                    file_name,
                    session_bytes_received,
                    session_total_bytes,
                    ..
                } => {
                    let pct = progress_percent(session_bytes_received, session_total_bytes);
                    if throttler.should_draw_progress(Instant::now(), pct) {
                        println!(
                            "Progress: {pct}% ({}/{}) — {file_name}",
                            format_bytes(session_bytes_received),
                            format_bytes(session_total_bytes)
                        );
                    }
                }
                UiEvent::FileSaved { path } => {
                    if is_book_file(&path) {
                        println!(
                            "Book saved (would trigger scanner.app on parent dir): {}",
                            path.display()
                        );
                    } else {
                        println!("File saved: {}", path.display());
                    }
                }
                UiEvent::TransferComplete {
                    files_saved,
                    save_dir,
                } => {
                    println!(
                        "Transfer complete: saved {files_saved} file(s) to {}",
                        save_dir.display()
                    );
                }
                UiEvent::TransferCancelled => {
                    pending_responder = None;
                    println!("Transfer cancelled.");
                }
                UiEvent::Error(msg) => {
                    eprintln!("Error: {msg}");
                }
            }
        }

        std::thread::sleep(Duration::from_millis(50));
    }

    exit_flag.store(true, Ordering::Release);
    drop(pending_responder);
    println!("Shutting down...");
    worker.shutdown_and_join(Duration::from_millis(1500));
}
