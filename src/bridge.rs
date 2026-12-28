/*
 * This program is free software. It comes without any warranty, to
 * the extent permitted by applicable law. You can redistribute it
 * and/or modify it under the terms of the Do What The Fuck You Want
 * To Public License, Version 2, as published by Sam Hocevar. See
 * http://www.wtfpl.net/ for more details.
 */

use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};

use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

/// Metadata preview shown to the user before accepting an incoming transfer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilePreview {
    pub id: String,
    pub file_name: String,
    pub size: u64,
    pub file_type: String,
}

/// User decision returned for an incoming `/prepare-upload` prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApprovalDecision {
    Accept { save_dir: Option<PathBuf> },
    Reject,
}

impl ApprovalDecision {
    /// Accepts the transfer into the current default save directory.
    pub fn accept_default() -> Self {
        Self::Accept { save_dir: None }
    }

    /// Accepts the transfer into an explicit per-transfer override directory.
    pub fn accept_to(dir: PathBuf) -> Self {
        Self::Accept {
            save_dir: Some(dir),
        }
    }
}

/// Events sent from the background LocalSend worker thread to the platform UI thread.
#[derive(Debug)]
pub enum UiEvent {
    Listening {
        alias: String,
        ip: Ipv4Addr,
        port: u16,
        fingerprint: String,
    },
    NetworkStatus(String),
    IncomingRequest {
        sender_alias: String,
        files: Vec<FilePreview>,
        total_bytes: u64,
        responder: oneshot::Sender<ApprovalDecision>,
    },
    TransferStarted {
        session_id: String,
        total_files: usize,
        total_bytes: u64,
    },
    TransferProgress {
        file_name: String,
        file_bytes_received: u64,
        file_total_bytes: u64,
        session_bytes_received: u64,
        session_total_bytes: u64,
    },
    FileSaved {
        path: PathBuf,
    },
    TransferComplete {
        files_saved: usize,
        save_dir: PathBuf,
    },
    TransferCancelled,
    Error(String),
}

/// Non-blocking sender wrapper used by the worker runtime to publish UI events.
#[derive(Debug, Clone)]
pub struct UiEventSender {
    tx: mpsc::Sender<UiEvent>,
}

impl UiEventSender {
    /// Attempts to enqueue a UI event without blocking the caller.
    /// Returns `false` if the queue is full or closed.
    pub fn try_send(&self, event: UiEvent) -> bool {
        self.tx.try_send(event).is_ok()
    }

    /// Sends a UI event asynchronously, returning `false` if the receiver has been dropped.
    pub async fn send(&self, event: UiEvent) -> bool {
        self.tx.send(event).await.is_ok()
    }
}

/// Creates a bounded UI event channel pair.
pub fn ui_channel(capacity: usize) -> (UiEventSender, mpsc::Receiver<UiEvent>) {
    let (tx, rx) = mpsc::channel(capacity);
    (UiEventSender { tx }, rx)
}

/// Cloneable control handle shared between the platform UI thread and background worker.
#[derive(Debug, Clone)]
pub struct ControlHandle {
    quick_save: Arc<AtomicBool>,
    default_save_dir: Arc<RwLock<PathBuf>>,
    shutdown: CancellationToken,
    cancel_active_tx: mpsc::UnboundedSender<()>,
}

impl ControlHandle {
    pub fn new(
        quick_save: bool,
        default_save_dir: PathBuf,
        shutdown: CancellationToken,
        cancel_active_tx: mpsc::UnboundedSender<()>,
    ) -> Self {
        Self {
            quick_save: Arc::new(AtomicBool::new(quick_save)),
            default_save_dir: Arc::new(RwLock::new(default_save_dir)),
            shutdown,
            cancel_active_tx,
        }
    }

    pub fn is_quick_save(&self) -> bool {
        self.quick_save.load(Ordering::Acquire)
    }

    pub fn set_quick_save(&self, enabled: bool) {
        self.quick_save.store(enabled, Ordering::Release);
    }

    pub fn toggle_quick_save(&self) -> bool {
        !self.quick_save.fetch_xor(true, Ordering::AcqRel)
    }

    pub fn quick_save_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.quick_save)
    }

    pub fn default_save_dir(&self) -> PathBuf {
        match self.default_save_dir.read() {
            Ok(guard) => guard.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    pub fn set_default_save_dir(&self, dir: PathBuf) {
        match self.default_save_dir.write() {
            Ok(mut guard) => *guard = dir,
            Err(poisoned) => *poisoned.into_inner() = dir,
        }
    }

    pub fn default_save_dir_lock(&self) -> Arc<RwLock<PathBuf>> {
        Arc::clone(&self.default_save_dir)
    }

    pub fn shutdown_token(&self) -> CancellationToken {
        self.shutdown.clone()
    }

    pub fn trigger_shutdown(&self) {
        self.shutdown.cancel();
    }

    pub fn request_cancel_active(&self) {
        let _ = self.cancel_active_tx.send(());
    }
}
