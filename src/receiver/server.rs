/*
 * This program is free software. It comes without any warranty, to
 * the extent permitted by applicable law. You can redistribute it
 * and/or modify it under the terms of the Do What The Fuck You Want
 * To Public License, Version 2, as published by Sam Hocevar. See
 * http://www.wtfpl.net/ for more details.
 */

use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::StreamExt;
use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::server::conn::auto;
use hyper_util::service::TowerToHyperService;
use serde::{Deserialize, Serialize};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot};
use tokio_rustls::TlsAcceptor;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::bridge::{ApprovalDecision, FilePreview, UiEvent, UiEventSender};
use crate::receiver::discovery::{DeviceInfo, RegisterPayload, DEVICE_TYPE, PROTOCOL_VERSION};
use crate::receiver::storage::{self, PartWriter, StorageError};

pub const DEFAULT_APPROVAL_TIMEOUT: Duration = Duration::from_secs(60);

/// Configuration for the HTTPS LocalSend v2 server.
#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub alias: String,
    pub device_model: String,
    pub port: u16,
    pub fingerprint: String,
    pub save_dir: PathBuf,
    pub pin: Option<String>,
    pub approval_timeout: Duration,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrepareUploadRequest {
    pub info: PeerInfo,
    pub files: HashMap<String, FileMetadata>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PeerInfo {
    pub alias: String,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub device_model: Option<String>,
    #[serde(default)]
    pub device_type: Option<String>,
    #[serde(default)]
    pub fingerprint: Option<String>,
    #[serde(default)]
    pub port: Option<u16>,
    #[serde(default)]
    pub protocol: Option<String>,
    #[serde(default)]
    pub download: Option<bool>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileMetadata {
    pub id: String,
    pub file_name: String,
    pub size: u64,
    #[serde(default)]
    pub file_type: String,
    #[serde(default)]
    pub sha256: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrepareUploadResponse {
    pub session_id: String,
    pub files: HashMap<String, String>,
}

#[derive(Debug, Default, Deserialize)]
struct PrepareQuery {
    pin: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UploadQuery {
    session_id: Option<String>,
    file_id: Option<String>,
    token: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CancelQuery {
    session_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileStatus {
    Pending,
    Uploading,
    Completed,
    Failed,
}

#[derive(Debug)]
struct SessionFile {
    token: String,
    sanitized_name: String,
    #[allow(dead_code)]
    size: u64,
    sha256: Option<String>,
    status: FileStatus,
    part_path: Option<PathBuf>,
    unique_tag: Option<String>,
}

#[derive(Debug)]
struct ActiveSession {
    session_id: String,
    save_dir: PathBuf,
    cancel_token: CancellationToken,
    files: HashMap<String, SessionFile>,
    total_bytes: u64,
    received_bytes: Arc<AtomicU64>,
}

#[derive(Debug)]
enum SessionSlot {
    Idle,
    PendingApproval {
        #[allow(dead_code)]
        started_at: Instant,
    },
    Active(ActiveSession),
}

/// Shared state backing the Axum LocalSend v2 router.
pub struct ServerState {
    config: ServerConfig,
    quick_save: Arc<AtomicBool>,
    default_save_dir: Arc<RwLock<PathBuf>>,
    ui_tx: UiEventSender,
    shutdown: CancellationToken,
    session: Mutex<SessionSlot>,
    rename_lock: Mutex<()>,
}

impl ServerState {
    pub fn new(
        config: ServerConfig,
        quick_save: Arc<AtomicBool>,
        default_save_dir: Arc<RwLock<PathBuf>>,
        ui_tx: UiEventSender,
        shutdown: CancellationToken,
    ) -> Self {
        Self {
            config,
            quick_save,
            default_save_dir,
            ui_tx,
            shutdown,
            session: Mutex::new(SessionSlot::Idle),
            rename_lock: Mutex::new(()),
        }
    }

    pub fn current_default_save_dir(&self) -> PathBuf {
        match self.default_save_dir.read() {
            Ok(guard) => guard.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    pub fn device_info(&self) -> DeviceInfo {
        DeviceInfo {
            alias: self.config.alias.clone(),
            version: PROTOCOL_VERSION.to_string(),
            device_model: Some(self.config.device_model.clone()),
            device_type: Some(DEVICE_TYPE.to_string()),
            fingerprint: self.config.fingerprint.clone(),
            download: false,
        }
    }

    pub fn register_payload(&self, listen_port: u16) -> RegisterPayload {
        RegisterPayload {
            alias: self.config.alias.clone(),
            version: PROTOCOL_VERSION.to_string(),
            device_model: Some(self.config.device_model.clone()),
            device_type: Some(DEVICE_TYPE.to_string()),
            fingerprint: self.config.fingerprint.clone(),
            port: listen_port,
            protocol: "https".to_string(),
            download: false,
        }
    }

    /// Cancels the active session (if `session_id` matches, or unconditionally when `None`),
    /// deletes any incomplete `.part` files, resets state to `Idle`, and notifies the UI.
    pub fn cancel_session(&self, session_id: Option<&str>) -> bool {
        let (cancelled_token, tracked_parts, active_save_dir) = {
            let Ok(mut slot) = self.session.lock() else {
                return false;
            };
            match &*slot {
                SessionSlot::Active(active) => {
                    if let Some(expected_id) = session_id {
                        if active.session_id != expected_id {
                            return false;
                        }
                    }
                    let token = active.cancel_token.clone();
                    let parts: Vec<PathBuf> = active
                        .files
                        .values()
                        .filter_map(|f| f.part_path.clone())
                        .collect();
                    let save_dir = Some(active.save_dir.clone());
                    *slot = SessionSlot::Idle;
                    (Some(token), parts, save_dir)
                }
                SessionSlot::PendingApproval { .. } if session_id.is_none() => {
                    *slot = SessionSlot::Idle;
                    (None, Vec::new(), None)
                }
                _ => return false,
            }
        };

        if let Some(token) = cancelled_token {
            token.cancel();
        }
        for part in tracked_parts {
            let _ = std::fs::remove_file(part);
        }
        if let Some(dir) = active_save_dir {
            let _ = storage::cleanup_part_files(&dir);
        }
        let _ = storage::cleanup_part_files(&self.current_default_save_dir());
        self.ui_tx.try_send(UiEvent::TransferCancelled);
        true
    }

    fn reset_if_pending(&self) {
        if let Ok(mut slot) = self.session.lock() {
            if matches!(*slot, SessionSlot::PendingApproval { .. }) {
                *slot = SessionSlot::Idle;
            }
        }
    }

    fn is_idle(&self) -> bool {
        self.session
            .lock()
            .map(|s| matches!(*s, SessionSlot::Idle))
            .unwrap_or(false)
    }
}

/// Builds the Axum router implementing LocalSend v2 Receive Mode endpoints.
pub fn build_router(state: Arc<ServerState>) -> Router {
    Router::new()
        .route("/api/localsend/v2/info", get(handle_info))
        .route("/api/localsend/v2/register", post(handle_register))
        .route(
            "/api/localsend/v2/prepare-upload",
            post(handle_prepare_upload),
        )
        .route("/api/localsend/v2/upload", post(handle_upload))
        .route("/api/localsend/v2/cancel", post(handle_cancel))
        .with_state(state)
}

/// Binds a strict IPv4 TCP listener, wraps incoming connections with `tls_acceptor`,
/// and serves the LocalSend v2 HTTPS router until `shutdown` fires.
pub async fn bind_and_serve(
    bind_ip: Ipv4Addr,
    port: u16,
    tls_acceptor: TlsAcceptor,
    state: Arc<ServerState>,
    mut cancel_active_rx: mpsc::UnboundedReceiver<()>,
) -> Result<(SocketAddrV4, tokio::task::JoinHandle<()>), std::io::Error> {
    let bind_addr = SocketAddrV4::new(bind_ip, port);
    let listener = TcpListener::bind(bind_addr).await?;
    let local_addr = match listener.local_addr()? {
        std::net::SocketAddr::V4(v4) => v4,
        std::net::SocketAddr::V6(_) => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AddrNotAvailable,
                "IPv4 address required",
            ));
        }
    };

    let router = build_router(Arc::clone(&state));
    let shutdown = state.shutdown.clone();

    let handle = tokio::spawn(async move {
        info!(addr = %local_addr, "LocalSend v2 HTTPS server listening");
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => {
                    debug!("HTTPS server shutting down");
                    state.cancel_session(None);
                    break;
                }
                maybe_cancel = cancel_active_rx.recv() => {
                    if maybe_cancel.is_some() {
                        state.cancel_session(None);
                    }
                }
                accepted = listener.accept() => {
                    let (stream, peer) = match accepted {
                        Ok(v) => v,
                        Err(e) => {
                            warn!(error = %e, "TCP accept error");
                            continue;
                        }
                    };
                    let acceptor = tls_acceptor.clone();
                    let svc_router = router.clone();
                    let conn_shutdown = shutdown.clone();
                    tokio::spawn(async move {
                        let tls_stream = match tokio::time::timeout(
                            Duration::from_secs(10),
                            acceptor.accept(stream),
                        ).await {
                            Ok(Ok(s)) => s,
                            Ok(Err(e)) => {
                                debug!(peer = %peer, error = %e, "TLS handshake failed");
                                return;
                            }
                            Err(_) => {
                                debug!(peer = %peer, "TLS handshake timed out");
                                return;
                            }
                        };

                        let io = TokioIo::new(tls_stream);
                        let svc = TowerToHyperService::new(svc_router);
                        let builder = auto::Builder::new(TokioExecutor::new());
                        let conn = builder.serve_connection(io, svc);
                        tokio::select! {
                            res = conn => {
                                if let Err(e) = res {
                                    debug!(peer = %peer, error = %e, "HTTP connection error");
                                }
                            }
                            _ = conn_shutdown.cancelled() => {}
                        }
                    });
                }
            }
        }
    });

    Ok((local_addr, handle))
}

async fn handle_info(State(state): State<Arc<ServerState>>) -> Json<DeviceInfo> {
    Json(state.device_info())
}

async fn handle_register(
    State(state): State<Arc<ServerState>>,
    Json(peer): Json<PeerInfo>,
) -> Json<RegisterPayload> {
    debug!(alias = %peer.alias, port = ?peer.port, "peer registered via HTTPS");
    Json(state.register_payload(state.config.port))
}

async fn handle_prepare_upload(
    State(state): State<Arc<ServerState>>,
    Query(query): Query<PrepareQuery>,
    Json(req): Json<PrepareUploadRequest>,
) -> Response {
    if let Some(expected_pin) = state.config.pin.as_deref() {
        if query.pin.as_deref() != Some(expected_pin) {
            return (StatusCode::UNAUTHORIZED, "Invalid PIN").into_response();
        }
    }

    if req.files.is_empty() {
        return (StatusCode::BAD_REQUEST, "No files requested").into_response();
    }

    // Validate and sanitize all requested filenames upfront.
    let mut sanitized_entries: Vec<(String, String, FileMetadata)> =
        Vec::with_capacity(req.files.len());
    let mut seen_names: HashMap<String, usize> = HashMap::new();
    let mut total_bytes: u64 = 0;

    for (key_id, meta) in req.files {
        let safe_name = match storage::sanitize_filename(&meta.file_name) {
            Ok(n) => n,
            Err(e) => {
                warn!(file = %meta.file_name, error = %e, "rejected invalid filename in prepare-upload");
                return (StatusCode::BAD_REQUEST, format!("Invalid filename: {e}"))
                    .into_response();
            }
        };
        *seen_names.entry(safe_name.clone()).or_insert(0) += 1;
        total_bytes = total_bytes.saturating_add(meta.size);
        sanitized_entries.push((key_id, safe_name, meta));
    }

    // Atomically acquire exclusive session slot.
    {
        let Ok(mut slot) = state.session.lock() else {
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        };
        if !matches!(*slot, SessionSlot::Idle) {
            return (StatusCode::CONFLICT, "Another transfer session is active").into_response();
        }
        *slot = SessionSlot::PendingApproval {
            started_at: Instant::now(),
        };
    }

    // Approval flow (auto-accept into current default dir if Quick Save is enabled).
    let chosen_save_dir = if state.quick_save.load(Ordering::Acquire) {
        state.current_default_save_dir()
    } else {
        let previews: Vec<FilePreview> = sanitized_entries
            .iter()
            .map(|(id, safe_name, meta)| FilePreview {
                id: id.clone(),
                file_name: safe_name.clone(),
                size: meta.size,
                file_type: meta.file_type.clone(),
            })
            .collect();

        let (resp_tx, resp_rx) = oneshot::channel();
        let sent = state
            .ui_tx
            .send(UiEvent::IncomingRequest {
                sender_alias: req.info.alias.clone(),
                files: previews,
                total_bytes,
                responder: resp_tx,
            })
            .await;

        if !sent {
            state.reset_if_pending();
            return (StatusCode::FORBIDDEN, "UI unavailable").into_response();
        }

        let decision = tokio::select! {
            _ = state.shutdown.cancelled() => None,
            res = tokio::time::timeout(state.config.approval_timeout, resp_rx) => {
                match res {
                    Ok(Ok(d)) => Some(d),
                    _ => None,
                }
            }
        };

        match decision {
            Some(ApprovalDecision::Accept { save_dir }) => {
                save_dir.unwrap_or_else(|| state.current_default_save_dir())
            }
            _ => {
                state.reset_if_pending();
                return (StatusCode::FORBIDDEN, "Transfer rejected or timed out").into_response();
            }
        }
    };

    let canonical_save_dir = match storage::ensure_save_dir(&chosen_save_dir) {
        Ok(dir) => dir,
        Err(e) => {
            state.reset_if_pending();
            let msg = format!("Invalid save directory {}: {e}", chosen_save_dir.display());
            state.ui_tx.try_send(UiEvent::Error(msg.clone()));
            return (StatusCode::INTERNAL_SERVER_ERROR, msg).into_response();
        }
    };

    let session_id = Uuid::new_v4().to_string();
    let cancel_token = CancellationToken::new();
    let received_bytes = Arc::new(AtomicU64::new(0));
    let mut response_tokens: HashMap<String, String> = HashMap::with_capacity(sanitized_entries.len());
    let mut session_files: HashMap<String, SessionFile> = HashMap::with_capacity(sanitized_entries.len());

    for (key_id, safe_name, meta) in sanitized_entries {
        let token = Uuid::new_v4().to_string();
        let needs_tag = seen_names.get(&safe_name).copied().unwrap_or(0) > 1;
        let unique_tag = if needs_tag {
            Some(Uuid::new_v4().simple().to_string())
        } else {
            None
        };
        response_tokens.insert(key_id.clone(), token.clone());
        session_files.insert(
            key_id,
            SessionFile {
                token,
                sanitized_name: safe_name,
                size: meta.size,
                sha256: meta.sha256,
                status: FileStatus::Pending,
                part_path: None,
                unique_tag,
            },
        );
    }

    let total_files = session_files.len();
    {
        let Ok(mut slot) = state.session.lock() else {
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        };
        if !matches!(*slot, SessionSlot::PendingApproval { .. }) {
            return (StatusCode::CONFLICT, "Session interrupted").into_response();
        }
        *slot = SessionSlot::Active(ActiveSession {
            session_id: session_id.clone(),
            save_dir: canonical_save_dir,
            cancel_token,
            files: session_files,
            total_bytes,
            received_bytes,
        });
    }

    state.ui_tx.try_send(UiEvent::TransferStarted {
        session_id: session_id.clone(),
        total_files,
        total_bytes,
    });

    (
        StatusCode::OK,
        Json(PrepareUploadResponse {
            session_id,
            files: response_tokens,
        }),
    )
        .into_response()
}

async fn handle_upload(
    State(state): State<Arc<ServerState>>,
    Query(query): Query<UploadQuery>,
    body: Body,
) -> Response {
    let (Some(session_id), Some(file_id), Some(token)) = (
        query.session_id.filter(|s| !s.is_empty()),
        query.file_id.filter(|s| !s.is_empty()),
        query.token.filter(|s| !s.is_empty()),
    ) else {
        return (StatusCode::BAD_REQUEST, "Missing sessionId, fileId, or token").into_response();
    };

    // Validate session/file/token and transition file to Uploading.
    let (
        session_save_dir,
        sanitized_name,
        expected_sha256,
        file_size,
        unique_tag,
        cancel_token,
        received_bytes,
        total_bytes,
    ) = {
        let Ok(mut slot) = state.session.lock() else {
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        };
        let SessionSlot::Active(active) = &mut *slot else {
            return (StatusCode::FORBIDDEN, "No active session").into_response();
        };
        if active.session_id != session_id {
            return (StatusCode::FORBIDDEN, "Invalid sessionId").into_response();
        }
        let Some(file_entry) = active.files.get_mut(&file_id) else {
            return (StatusCode::FORBIDDEN, "Invalid fileId").into_response();
        };
        if file_entry.token != token {
            return (StatusCode::FORBIDDEN, "Invalid token").into_response();
        }
        if file_entry.status != FileStatus::Pending {
            return (StatusCode::CONFLICT, "File already uploading or finished").into_response();
        }
        file_entry.status = FileStatus::Uploading;
        (
            active.save_dir.clone(),
            file_entry.sanitized_name.clone(),
            file_entry.sha256.clone(),
            file_entry.size,
            file_entry.unique_tag.clone(),
            active.cancel_token.clone(),
            Arc::clone(&active.received_bytes),
            active.total_bytes,
        )
    };

    let mut writer = match PartWriter::create(
        &session_save_dir,
        &sanitized_name,
        unique_tag.as_deref(),
    ) {
        Ok(w) => w,
        Err(e) => {
            mark_file_failed(&state, &session_id, &file_id);
            let err_msg = format!("Failed to create temporary file: {e}");
            state.ui_tx.try_send(UiEvent::Error(err_msg.clone()));
            return (StatusCode::INTERNAL_SERVER_ERROR, err_msg).into_response();
        }
    };

    // Track .part path in the active session so `/cancel` can sweep it cleanly.
    if let Ok(mut slot) = state.session.lock() {
        if let SessionSlot::Active(active) = &mut *slot {
            if active.session_id == session_id {
                if let Some(f) = active.files.get_mut(&file_id) {
                    f.part_path = Some(writer.part_path().to_path_buf());
                }
            }
        }
    }

    let mut stream = body.into_data_stream();
    let mut file_received: u64 = 0;

    loop {
        let next_item = tokio::select! {
            _ = cancel_token.cancelled() => {
                drop(writer);
                return (StatusCode::CONFLICT, "Transfer cancelled").into_response();
            }
            _ = state.shutdown.cancelled() => {
                drop(writer);
                return (StatusCode::SERVICE_UNAVAILABLE, "Server shutting down").into_response();
            }
            item = stream.next() => item,
        };

        let Some(chunk_res) = next_item else {
            break;
        };

        let chunk = match chunk_res {
            Ok(c) => c,
            Err(e) => {
                drop(writer);
                mark_file_failed(&state, &session_id, &file_id);
                let msg = format!("Upload stream error: {e}");
                state.ui_tx.try_send(UiEvent::Error(msg.clone()));
                return (StatusCode::BAD_REQUEST, msg).into_response();
            }
        };

        if let Err(e) = writer.write_chunk(&chunk) {
            drop(writer);
            mark_file_failed(&state, &session_id, &file_id);
            let msg = format!("Disk write error: {e}");
            state.ui_tx.try_send(UiEvent::Error(msg.clone()));
            return (StatusCode::INTERNAL_SERVER_ERROR, msg).into_response();
        }

        let len = chunk.len() as u64;
        file_received = file_received.saturating_add(len);
        let session_received = received_bytes.fetch_add(len, Ordering::Relaxed) + len;

        state.ui_tx.try_send(UiEvent::TransferProgress {
            file_name: sanitized_name.clone(),
            file_bytes_received: file_received,
            file_total_bytes: file_size,
            session_bytes_received: session_received,
            session_total_bytes: total_bytes,
        });
    }

    if cancel_token.is_cancelled() {
        drop(writer);
        return (StatusCode::CONFLICT, "Transfer cancelled").into_response();
    }

    match writer.finalize(expected_sha256.as_deref(), &state.rename_lock) {
        Ok(saved_path) => {
            info!(path = %saved_path.display(), bytes = file_received, "file upload saved");
            tokio::select! {
                _ = state.shutdown.cancelled() => {}
                _ = tokio::time::timeout(
                    Duration::from_millis(500),
                    state.ui_tx.send(UiEvent::FileSaved { path: saved_path }),
                ) => {}
            }
            if let Some(files_saved) = mark_file_completed(&state, &session_id, &file_id) {
                tokio::select! {
                    _ = state.shutdown.cancelled() => {}
                    _ = tokio::time::timeout(
                        Duration::from_millis(500),
                        state.ui_tx.send(UiEvent::TransferComplete {
                            files_saved,
                            save_dir: session_save_dir,
                        }),
                    ) => {}
                }
            }
            StatusCode::OK.into_response()
        }
        Err(StorageError::Sha256Mismatch { expected, actual }) => {
            warn!(file = %sanitized_name, %expected, %actual, "SHA-256 verification failed");
            mark_file_failed(&state, &session_id, &file_id);
            state
                .ui_tx
                .try_send(UiEvent::Error(format!("SHA-256 mismatch for {sanitized_name}")));
            (StatusCode::UNPROCESSABLE_ENTITY, "SHA-256 checksum mismatch").into_response()
        }
        Err(e) => {
            mark_file_failed(&state, &session_id, &file_id);
            let msg = format!("Failed to finalize file: {e}");
            state.ui_tx.try_send(UiEvent::Error(msg.clone()));
            (StatusCode::INTERNAL_SERVER_ERROR, msg).into_response()
        }
    }
}

async fn handle_cancel(
    State(state): State<Arc<ServerState>>,
    Query(query): Query<CancelQuery>,
) -> Response {
    let Some(session_id) = query.session_id.filter(|s| !s.is_empty()) else {
        return (StatusCode::BAD_REQUEST, "Missing sessionId").into_response();
    };

    let _ = state.cancel_session(Some(&session_id));
    StatusCode::OK.into_response()
}

fn mark_file_completed(state: &ServerState, session_id: &str, file_id: &str) -> Option<usize> {
    let Ok(mut slot) = state.session.lock() else {
        return None;
    };
    let all_done = if let SessionSlot::Active(active) = &mut *slot {
        if active.session_id != session_id {
            return None;
        }
        if let Some(f) = active.files.get_mut(file_id) {
            f.status = FileStatus::Completed;
            f.part_path = None;
        }
        let all_finished = active
            .files
            .values()
            .all(|f| matches!(f.status, FileStatus::Completed | FileStatus::Failed));
        if all_finished {
            let saved = active
                .files
                .values()
                .filter(|f| f.status == FileStatus::Completed)
                .count();
            Some(saved)
        } else {
            None
        }
    } else {
        None
    };

    if all_done.is_some() {
        *slot = SessionSlot::Idle;
    }
    all_done
}

fn mark_file_failed(state: &ServerState, session_id: &str, file_id: &str) {
    let Ok(mut slot) = state.session.lock() else {
        return;
    };
    let should_reset = if let SessionSlot::Active(active) = &mut *slot {
        if active.session_id != session_id {
            return;
        }
        if let Some(f) = active.files.get_mut(file_id) {
            f.status = FileStatus::Failed;
            f.part_path = None;
        }
        active
            .files
            .values()
            .all(|f| matches!(f.status, FileStatus::Completed | FileStatus::Failed))
    } else {
        false
    };

    if should_reset {
        *slot = SessionSlot::Idle;
    }
}

/// Exposed for tests verifying session cleanup returns to `Idle`.
pub fn is_server_idle(state: &ServerState) -> bool {
    state.is_idle()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::ui_channel;
    use axum::http::Request;
    use sha2::{Digest, Sha256};
    use tempfile::TempDir;
    use tower::ServiceExt;

    fn make_state(
        save_dir: PathBuf,
        quick_save: bool,
        pin: Option<String>,
        timeout: Duration,
    ) -> (Arc<ServerState>, mpsc::Receiver<UiEvent>) {
        let (tx, rx) = ui_channel(32);
        let cfg = ServerConfig {
            alias: "TestPB".to_string(),
            device_model: "PocketBook".to_string(),
            port: 53317,
            fingerprint: "A".repeat(64),
            save_dir: save_dir.clone(),
            pin,
            approval_timeout: timeout,
        };
        let state = Arc::new(ServerState::new(
            cfg,
            Arc::new(AtomicBool::new(quick_save)),
            Arc::new(RwLock::new(save_dir)),
            tx,
            CancellationToken::new(),
        ));
        (state, rx)
    }

    fn prepare_body(file_name: &str, size: u64, sha256: Option<&str>) -> String {
        let sha_field = match sha256 {
            Some(s) => format!(r#","sha256":"{s}""#),
            None => String::new(),
        };
        format!(
            r#"{{"info":{{"alias":"Sender"}},"files":{{"f1":{{"id":"f1","fileName":"{file_name}","size":{size},"fileType":"application/octet-stream"{sha_field}}}}}}}"#
        )
    }

    #[tokio::test]
    async fn prepare_upload_conflict_when_active() {
        let dir = TempDir::new().expect("tempdir");
        let (state, _rx) = make_state(dir.path().to_path_buf(), true, None, Duration::from_secs(5));
        let app = build_router(Arc::clone(&state));

        let req1 = Request::builder()
            .method("POST")
            .uri("/api/localsend/v2/prepare-upload")
            .header("content-type", "application/json")
            .body(Body::from(prepare_body("a.epub", 5, None)))
            .unwrap();
        let resp1 = app.clone().oneshot(req1).await.unwrap();
        assert_eq!(resp1.status(), StatusCode::OK);

        let req2 = Request::builder()
            .method("POST")
            .uri("/api/localsend/v2/prepare-upload")
            .header("content-type", "application/json")
            .body(Body::from(prepare_body("b.epub", 5, None)))
            .unwrap();
        let resp2 = app.oneshot(req2).await.unwrap();
        assert_eq!(resp2.status(), StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn prepare_upload_reject_timeout_and_pin() {
        let dir = TempDir::new().expect("tempdir");

        // PIN validation -> 401
        let (pin_state, _rx) = make_state(
            dir.path().to_path_buf(),
            true,
            Some("1234".to_string()),
            Duration::from_secs(5),
        );
        let pin_app = build_router(Arc::clone(&pin_state));
        let bad_pin = Request::builder()
            .method("POST")
            .uri("/api/localsend/v2/prepare-upload?pin=9999")
            .header("content-type", "application/json")
            .body(Body::from(prepare_body("a.epub", 5, None)))
            .unwrap();
        assert_eq!(
            pin_app.oneshot(bad_pin).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );

        // User rejection -> 403
        let (rej_state, mut rej_rx) =
            make_state(dir.path().to_path_buf(), false, None, Duration::from_secs(5));
        let rej_app = build_router(Arc::clone(&rej_state));
        let rejector = tokio::spawn(async move {
            while let Some(ev) = rej_rx.recv().await {
                if let UiEvent::IncomingRequest { responder, .. } = ev {
                    let _ = responder.send(ApprovalDecision::Reject);
                    break;
                }
            }
        });
        let req_rej = Request::builder()
            .method("POST")
            .uri("/api/localsend/v2/prepare-upload")
            .header("content-type", "application/json")
            .body(Body::from(prepare_body("a.epub", 5, None)))
            .unwrap();
        assert_eq!(
            rej_app.oneshot(req_rej).await.unwrap().status(),
            StatusCode::FORBIDDEN
        );
        rejector.await.unwrap();
        assert!(is_server_idle(&rej_state));

        // Approval timeout -> 403
        let (to_state, _to_rx) = make_state(
            dir.path().to_path_buf(),
            false,
            None,
            Duration::from_millis(120),
        );
        let to_app = build_router(Arc::clone(&to_state));
        let req_to = Request::builder()
            .method("POST")
            .uri("/api/localsend/v2/prepare-upload")
            .header("content-type", "application/json")
            .body(Body::from(prepare_body("a.epub", 5, None)))
            .unwrap();
        assert_eq!(
            to_app.oneshot(req_to).await.unwrap().status(),
            StatusCode::FORBIDDEN
        );
        assert!(is_server_idle(&to_state));
    }

    #[tokio::test]
    async fn upload_token_validation_sha256_mismatch_and_cancel_cleanup() {
        let dir = TempDir::new().expect("tempdir");
        let (state, _rx) = make_state(dir.path().to_path_buf(), true, None, Duration::from_secs(5));
        let app = build_router(Arc::clone(&state));

        let good_sha = hex::encode(Sha256::digest(b"expected-content"));
        let prep_req = Request::builder()
            .method("POST")
            .uri("/api/localsend/v2/prepare-upload")
            .header("content-type", "application/json")
            .body(Body::from(prepare_body("book.epub", 16, Some(&good_sha))))
            .unwrap();
        let prep_resp = app.clone().oneshot(prep_req).await.unwrap();
        let prep_bytes = axum::body::to_bytes(prep_resp.into_body(), 4096)
            .await
            .unwrap();
        let prep: PrepareUploadResponse = serde_json::from_slice(&prep_bytes).unwrap();
        let tok = prep.files.get("f1").unwrap();

        // Missing query params -> 400
        let missing = Request::builder()
            .method("POST")
            .uri("/api/localsend/v2/upload")
            .body(Body::from("x"))
            .unwrap();
        assert_eq!(
            app.clone().oneshot(missing).await.unwrap().status(),
            StatusCode::BAD_REQUEST
        );

        // Wrong token -> 403
        let bad_tok = Request::builder()
            .method("POST")
            .uri(format!(
                "/api/localsend/v2/upload?sessionId={}&fileId=f1&token=wrong",
                prep.session_id
            ))
            .body(Body::from("wrong"))
            .unwrap();
        assert_eq!(
            app.clone().oneshot(bad_tok).await.unwrap().status(),
            StatusCode::FORBIDDEN
        );

        // Wrong content -> 422 and .part removed
        let bad_hash = Request::builder()
            .method("POST")
            .uri(format!(
                "/api/localsend/v2/upload?sessionId={}&fileId=f1&token={}",
                prep.session_id, tok
            ))
            .body(Body::from("corrupted-content"))
            .unwrap();
        assert_eq!(
            app.clone().oneshot(bad_hash).await.unwrap().status(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(storage::cleanup_part_files(dir.path()), 0);
        assert!(is_server_idle(&state));

        // Prepare another session, write stale .part, then /cancel cleans up and resets to Idle.
        let prep_req2 = Request::builder()
            .method("POST")
            .uri("/api/localsend/v2/prepare-upload")
            .header("content-type", "application/json")
            .body(Body::from(prepare_body("partial.epub", 100, None)))
            .unwrap();
        let prep_resp2 = app.clone().oneshot(prep_req2).await.unwrap();
        let prep_bytes2 = axum::body::to_bytes(prep_resp2.into_body(), 4096)
            .await
            .unwrap();
        let prep2: PrepareUploadResponse = serde_json::from_slice(&prep_bytes2).unwrap();
        std::fs::write(dir.path().join(".partial.epub.part"), b"half").unwrap();

        let cancel_req = Request::builder()
            .method("POST")
            .uri(format!(
                "/api/localsend/v2/cancel?sessionId={}",
                prep2.session_id
            ))
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            app.oneshot(cancel_req).await.unwrap().status(),
            StatusCode::OK
        );
        assert!(!dir.path().join(".partial.epub.part").exists());
        assert!(is_server_idle(&state));
    }

    #[tokio::test]
    async fn per_transfer_override_and_live_default_change() {
        let default_dir = TempDir::new().expect("default_dir");
        let override_dir = TempDir::new().expect("override_dir");
        let new_default_dir = TempDir::new().expect("new_default_dir");

        let (state, mut rx) = make_state(
            default_dir.path().to_path_buf(),
            false,
            None,
            Duration::from_secs(5),
        );
        let app = build_router(Arc::clone(&state));

        // 1. Accept with per-transfer override dir.
        let override_path = override_dir.path().to_path_buf();
        let approver = tokio::spawn(async move {
            while let Some(ev) = rx.recv().await {
                if let UiEvent::IncomingRequest { responder, .. } = ev {
                    let _ = responder.send(ApprovalDecision::accept_to(override_path));
                    break;
                }
            }
        });

        let prep_req = Request::builder()
            .method("POST")
            .uri("/api/localsend/v2/prepare-upload")
            .header("content-type", "application/json")
            .body(Body::from(prepare_body("custom.epub", 6, None)))
            .unwrap();
        let prep_resp = app.clone().oneshot(prep_req).await.unwrap();
        assert_eq!(prep_resp.status(), StatusCode::OK);
        let prep_bytes = axum::body::to_bytes(prep_resp.into_body(), 4096)
            .await
            .unwrap();
        let prep: PrepareUploadResponse = serde_json::from_slice(&prep_bytes).unwrap();
        let tok = prep.files.get("f1").unwrap();
        approver.await.unwrap();

        let upload_req = Request::builder()
            .method("POST")
            .uri(format!(
                "/api/localsend/v2/upload?sessionId={}&fileId=f1&token={}",
                prep.session_id, tok
            ))
            .body(Body::from("custom"))
            .unwrap();
        assert_eq!(
            app.clone().oneshot(upload_req).await.unwrap().status(),
            StatusCode::OK
        );
        assert_eq!(
            std::fs::read(override_dir.path().join("custom.epub")).unwrap(),
            b"custom"
        );
        assert!(!default_dir.path().join("custom.epub").exists());

        // 2. Switch default dir live and enable Quick Save -> writes to new default dir.
        if let Ok(mut guard) = state.default_save_dir.write() {
            *guard = new_default_dir.path().to_path_buf();
        }
        state.quick_save.store(true, Ordering::Release);

        let prep_req2 = Request::builder()
            .method("POST")
            .uri("/api/localsend/v2/prepare-upload")
            .header("content-type", "application/json")
            .body(Body::from(prepare_body("default.epub", 7, None)))
            .unwrap();
        let prep_resp2 = app.clone().oneshot(prep_req2).await.unwrap();
        assert_eq!(prep_resp2.status(), StatusCode::OK);
        let prep_bytes2 = axum::body::to_bytes(prep_resp2.into_body(), 4096)
            .await
            .unwrap();
        let prep2: PrepareUploadResponse = serde_json::from_slice(&prep_bytes2).unwrap();
        let tok2 = prep2.files.get("f1").unwrap();

        let upload_req2 = Request::builder()
            .method("POST")
            .uri(format!(
                "/api/localsend/v2/upload?sessionId={}&fileId=f1&token={}",
                prep2.session_id, tok2
            ))
            .body(Body::from("default"))
            .unwrap();
        assert_eq!(
            app.oneshot(upload_req2).await.unwrap().status(),
            StatusCode::OK
        );
        assert_eq!(
            std::fs::read(new_default_dir.path().join("default.epub")).unwrap(),
            b"default"
        );
        assert!(!default_dir.path().join("default.epub").exists());
    }
}
