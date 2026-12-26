/*
 * This program is free software. It comes without any warranty, to
 * the extent permitted by applicable law. You can redistribute it
 * and/or modify it under the terms of the Do What The Fuck You Want
 * To Public License, Version 2, as published by Sam Hocevar. See
 * http://www.wtfpl.net/ for more details.
 */

pub mod config;
pub mod discovery;
pub mod identity;
pub mod server;
pub mod storage;

use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use thiserror::Error;
use tokio::sync::mpsc;
use tokio_rustls::TlsAcceptor;
use tokio_util::sync::CancellationToken;
use tracing::{error, info};

use crate::bridge::{ui_channel, ControlHandle, UiEvent};
use crate::receiver::discovery::DEFAULT_PORT;
use crate::receiver::identity::Identity;
use crate::receiver::server::{ServerConfig, ServerState, DEFAULT_APPROVAL_TIMEOUT};

#[derive(Debug, Error)]
pub enum ReceiverError {
    #[error("failed to spawn worker thread: {0}")]
    Spawn(#[from] std::io::Error),
    #[error("worker failed to initialize: {0}")]
    Init(String),
}

/// Startup options for the background LocalSend v2 receiver engine.
#[derive(Debug, Clone)]
pub struct ReceiverOptions {
    pub alias: String,
    pub device_model: String,
    pub port: u16,
    pub bind_ip: Ipv4Addr,
    pub advertise_ip: Option<Ipv4Addr>,
    pub save_dir: PathBuf,
    pub config_dir: PathBuf,
    pub pin: Option<String>,
    pub quick_save_default: bool,
    pub enable_discovery: bool,
    pub approval_timeout: Duration,
}

impl ReceiverOptions {
    pub fn new(alias: String, device_model: String, save_dir: PathBuf, config_dir: PathBuf) -> Self {
        Self {
            alias,
            device_model,
            port: DEFAULT_PORT,
            bind_ip: Ipv4Addr::UNSPECIFIED,
            advertise_ip: None,
            save_dir,
            config_dir,
            pin: None,
            quick_save_default: false,
            enable_discovery: true,
            approval_timeout: DEFAULT_APPROVAL_TIMEOUT,
        }
    }
}

/// Handle returned to the platform UI thread for polling events and clean shutdown.
pub struct WorkerHandle {
    pub control: ControlHandle,
    pub ui_rx: mpsc::Receiver<UiEvent>,
    pub save_dir: PathBuf,
    pub listen_port: u16,
    pub fingerprint: String,
    join_handle: Option<JoinHandle<()>>,
}

impl WorkerHandle {
    /// Signals shutdown, cancels any active transfer, joins the worker thread with a bounded
    /// timeout, and removes any leftover `.part` files in `save_dir`.
    ///
    /// Crucial on PocketBook because InkView calls `_exit(0)` after `EVT_EXIT`, skipping `Drop`.
    pub fn shutdown_and_join(&mut self, timeout: Duration) {
        self.control.request_cancel_active();
        self.control.trigger_shutdown();

        if let Some(handle) = self.join_handle.take() {
            let deadline = Instant::now() + timeout;
            while !handle.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(25));
            }
            if handle.is_finished() {
                let _ = handle.join();
            } else {
                error!("worker thread did not finish within shutdown timeout");
            }
        }

        let removed = storage::cleanup_part_files(&self.save_dir);
        let current_default = self.control.default_save_dir();
        let removed_extra = if current_default != self.save_dir {
            storage::cleanup_part_files(&current_default)
        } else {
            0
        };
        let total_removed = removed + removed_extra;
        if total_removed > 0 {
            info!(removed = total_removed, "cleaned up incomplete .part files during shutdown");
        }
    }
}

/// Bootstraps the background Tokio runtime (2 worker threads) on a dedicated OS thread
/// and starts the HTTPS server + optional UDP multicast discovery.
pub fn start_worker(opts: ReceiverOptions) -> Result<WorkerHandle, ReceiverError> {
    identity::init_crypto_provider();

    let (ui_tx, ui_rx) = ui_channel(64);
    let shutdown = CancellationToken::new();
    let (cancel_active_tx, cancel_active_rx) = mpsc::unbounded_channel();
    let control = ControlHandle::new(
        opts.quick_save_default,
        opts.save_dir.clone(),
        shutdown.clone(),
        cancel_active_tx,
    );

    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<(u16, String), String>>(1);

    let worker_control = control.clone();
    let save_dir_ret = opts.save_dir.clone();

    let join_handle = std::thread::Builder::new()
        .name("localsend-worker".to_string())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .thread_name("localsend-rt")
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    let _ = ready_tx.send(Err(format!("tokio runtime error: {e}")));
                    return;
                }
            };

            rt.block_on(async move {
                if let Err(e) = storage::ensure_save_dir(&opts.save_dir) {
                    let _ = ready_tx.send(Err(format!("save dir error: {e}")));
                    return;
                }

                let ident = match Identity::load_or_generate(&opts.config_dir) {
                    Ok(i) => i,
                    Err(e) => {
                        let _ = ready_tx.send(Err(format!("identity error: {e}")));
                        return;
                    }
                };
                let fingerprint = ident.fingerprint().to_string();

                let tls_cfg = match ident.server_config() {
                    Ok(cfg) => cfg,
                    Err(e) => {
                        let _ = ready_tx.send(Err(format!("TLS server config error: {e}")));
                        return;
                    }
                };
                let acceptor = TlsAcceptor::from(tls_cfg);

                let local_ip = opts
                    .advertise_ip
                    .unwrap_or_else(discovery::detect_local_ipv4);

                let srv_cfg = ServerConfig {
                    alias: opts.alias.clone(),
                    device_model: opts.device_model.clone(),
                    port: opts.port,
                    fingerprint: fingerprint.clone(),
                    save_dir: opts.save_dir.clone(),
                    pin: opts.pin.clone(),
                    approval_timeout: opts.approval_timeout,
                };
                let state = Arc::new(ServerState::new(
                    srv_cfg,
                    worker_control.quick_save_flag(),
                    worker_control.default_save_dir_lock(),
                    ui_tx.clone(),
                    shutdown.clone(),
                ));

                let (bound_addr, server_task) = match server::bind_and_serve(
                    opts.bind_ip,
                    opts.port,
                    acceptor,
                    Arc::clone(&state),
                    cancel_active_rx,
                )
                .await
                {
                    Ok(v) => v,
                    Err(e) => {
                        let _ = ready_tx.send(Err(format!("HTTPS bind failed: {e}")));
                        return;
                    }
                };

                let bound_port = bound_addr.port();
                let _ = ready_tx.send(Ok((bound_port, fingerprint.clone())));

                ui_tx.try_send(UiEvent::Listening {
                    alias: opts.alias.clone(),
                    ip: local_ip,
                    port: bound_port,
                    fingerprint,
                });

                let discovery_task = if opts.enable_discovery {
                    let reg = state.register_payload(bound_port);
                    let disc_shutdown = shutdown.clone();
                    Some(tokio::spawn(async move {
                        discovery::run_discovery(reg, local_ip, bound_port, disc_shutdown).await;
                    }))
                } else {
                    None
                };

                let _ = server_task.await;
                if let Some(dt) = discovery_task {
                    let _ = dt.await;
                }
            });
        })?;

    let (listen_port, fingerprint) = match ready_rx.recv() {
        Ok(Ok(info)) => info,
        Ok(Err(msg)) => return Err(ReceiverError::Init(msg)),
        Err(e) => return Err(ReceiverError::Init(format!("worker exited early: {e}"))),
    };

    Ok(WorkerHandle {
        control,
        ui_rx,
        save_dir: save_dir_ret,
        listen_port,
        fingerprint,
        join_handle: Some(join_handle),
    })
}
