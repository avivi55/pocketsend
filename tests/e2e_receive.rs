/*
 * This program is free software. It comes without any warranty, to
 * the extent permitted by applicable law. You can redistribute it
 * and/or modify it under the terms of the Do What The Fuck You Want
 * To Public License, Version 2, as published by Sam Hocevar. See
 * http://www.wtfpl.net/ for more details.
 */

use std::net::{Ipv4Addr, SocketAddrV4};
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt, Full, StreamBody};
use hyper::body::Frame;
use hyper::{Method, Request, StatusCode};
use hyper_util::rt::TokioIo;
use pocketsend::bridge::{ApprovalDecision, UiEvent};
use pocketsend::receiver::discovery::DeviceInfo;
use pocketsend::receiver::identity;
use pocketsend::receiver::server::PrepareUploadResponse;
use pocketsend::receiver::storage;
use pocketsend::receiver::{self, ReceiverOptions};
use rustls::pki_types::ServerName;
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

async fn https_send<B>(
    port: u16,
    method: Method,
    uri: &str,
    content_type: Option<&str>,
    body: B,
) -> (StatusCode, Bytes)
where
    B: hyper::body::Body<Data = Bytes> + Send + 'static,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    let tls_cfg = identity::build_insecure_client_config().expect("client tls cfg");
    let connector = TlsConnector::from(tls_cfg);
    let addr = SocketAddrV4::new(Ipv4Addr::LOCALHOST, port);
    let tcp = TcpStream::connect(addr).await.expect("tcp connect");
    let server_name = ServerName::try_from("127.0.0.1".to_string()).expect("server name");
    let tls = connector
        .connect(server_name, tcp)
        .await
        .expect("tls connect");

    let io = TokioIo::new(tls);
    let (mut sender, conn) = hyper::client::conn::http1::handshake(io)
        .await
        .expect("http1 handshake");
    tokio::spawn(async move {
        let _ = conn.await;
    });

    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(hyper::header::HOST, format!("127.0.0.1:{port}"));
    if let Some(ct) = content_type {
        builder = builder.header(hyper::header::CONTENT_TYPE, ct);
    }
    let req = builder.body(body).expect("build request");
    let resp = sender.send_request(req).await.expect("send request");
    let status = resp.status();
    let collected = resp.into_body().collect().await.expect("collect body");
    (status, collected.to_bytes())
}

#[tokio::test]
async fn e2e_receive_info_register_upload_verify_mismatch_and_cancel() {
    let config_dir = TempDir::new().expect("config dir");
    let save_dir = TempDir::new().expect("save dir");
    let custom_dir = TempDir::new().expect("custom dir");
    let new_default_dir = TempDir::new().expect("new default dir");

    let mut opts = ReceiverOptions::new(
        "E2E-PocketBook".to_string(),
        "Era".to_string(),
        save_dir.path().to_path_buf(),
        config_dir.path().to_path_buf(),
    );
    opts.port = 0;
    opts.bind_ip = Ipv4Addr::LOCALHOST;
    opts.advertise_ip = Some(Ipv4Addr::LOCALHOST);
    opts.enable_discovery = false;
    opts.quick_save_default = false;
    opts.approval_timeout = Duration::from_secs(5);

    let mut worker = receiver::start_worker(opts).expect("start worker");
    let port = worker.listen_port;
    let expected_fp = worker.fingerprint.clone();

    // Auto-approve incoming requests coming over the UI channel.
    let mut ui_rx = std::mem::replace(&mut worker.ui_rx, tokio::sync::mpsc::channel(1).1);
    let custom_dir_for_ui = custom_dir.path().to_path_buf();
    let ui_task = tokio::spawn(async move {
        let mut approved = 0usize;
        let mut completed = 0usize;
        let mut saved_paths = Vec::new();
        while let Some(ev) = ui_rx.recv().await {
            match ev {
                UiEvent::IncomingRequest {
                    files, responder, ..
                } => {
                    approved += 1;
                    let decision = if files.iter().any(|f| f.file_name == "oneoff.epub") {
                        ApprovalDecision::accept_to(custom_dir_for_ui.clone())
                    } else {
                        ApprovalDecision::accept_default()
                    };
                    let _ = responder.send(decision);
                }
                UiEvent::FileSaved { path } => {
                    saved_paths.push(path);
                }
                UiEvent::TransferComplete { .. } => {
                    completed += 1;
                }
                _ => {}
            }
        }
        (approved, completed, saved_paths)
    });

    // 1. GET /api/localsend/v2/info
    let (status, body) = https_send(
        port,
        Method::GET,
        "/api/localsend/v2/info",
        None,
        Full::new(Bytes::new()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let info: DeviceInfo = serde_json::from_slice(&body).expect("parse info");
    assert_eq!(info.alias, "E2E-PocketBook");
    assert_eq!(info.version, "2.0");
    assert_eq!(info.fingerprint, expected_fp);
    assert_eq!(info.fingerprint.len(), 64);

    // 2. POST /api/localsend/v2/register
    let reg_payload = serde_json::json!({
        "alias": "PeerLaptop",
        "version": "2.0",
        "deviceModel": "Linux",
        "deviceType": "desktop",
        "fingerprint": "B".repeat(64),
        "port": 53317,
        "protocol": "https",
        "download": false
    });
    let (status, body) = https_send(
        port,
        Method::POST,
        "/api/localsend/v2/register",
        Some("application/json"),
        Full::new(Bytes::from(serde_json::to_vec(&reg_payload).unwrap())),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let reg_resp: DeviceInfo = serde_json::from_slice(&body).expect("parse register");
    assert_eq!(reg_resp.fingerprint, expected_fp);

    // 3. Prepare + chunked upload with matching SHA-256 (> 64 KiB)
    let payload: Vec<u8> = (0..(80 * 1024)).map(|i| (i % 251) as u8).collect();
    let payload_sha = hex::encode(Sha256::digest(&payload));

    let prep_body = serde_json::json!({
        "info": { "alias": "PeerLaptop" },
        "files": {
            "f1": {
                "id": "f1",
                "fileName": "novel.epub",
                "size": payload.len(),
                "fileType": "application/epub+zip",
                "sha256": payload_sha
            }
        }
    });
    let (status, body) = https_send(
        port,
        Method::POST,
        "/api/localsend/v2/prepare-upload",
        Some("application/json"),
        Full::new(Bytes::from(serde_json::to_vec(&prep_body).unwrap())),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let prep: PrepareUploadResponse = serde_json::from_slice(&body).expect("parse prepare");
    let tok = prep.files.get("f1").expect("token").clone();

    let chunks: Vec<Result<Frame<Bytes>, std::io::Error>> = payload
        .chunks(10 * 1024)
        .map(|c| Ok(Frame::data(Bytes::copy_from_slice(c))))
        .collect();
    let chunked_body = StreamBody::new(futures_util::stream::iter(chunks));

    let (status, _) = https_send(
        port,
        Method::POST,
        &format!(
            "/api/localsend/v2/upload?sessionId={}&fileId=f1&token={}",
            prep.session_id, tok
        ),
        Some("application/octet-stream"),
        chunked_body,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        std::fs::read(save_dir.path().join("novel.epub")).expect("read saved"),
        payload
    );
    assert_eq!(storage::cleanup_part_files(save_dir.path()), 0);

    // 4. Chunked upload with wrong SHA-256 -> 422 and .part removed
    let prep_bad = serde_json::json!({
        "info": { "alias": "PeerLaptop" },
        "files": {
            "f2": {
                "id": "f2",
                "fileName": "corrupt.epub",
                "size": 100,
                "fileType": "application/epub+zip",
                "sha256": "0".repeat(64)
            }
        }
    });
    let (status, body) = https_send(
        port,
        Method::POST,
        "/api/localsend/v2/prepare-upload",
        Some("application/json"),
        Full::new(Bytes::from(serde_json::to_vec(&prep_bad).unwrap())),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let prep2: PrepareUploadResponse = serde_json::from_slice(&body).expect("parse prep2");
    let tok2 = prep2.files.get("f2").expect("token2").clone();

    let (status, _) = https_send(
        port,
        Method::POST,
        &format!(
            "/api/localsend/v2/upload?sessionId={}&fileId=f2&token={}",
            prep2.session_id, tok2
        ),
        Some("application/octet-stream"),
        Full::new(Bytes::from_static(b"not-matching-the-hash")),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(!save_dir.path().join("corrupt.epub").exists());
    assert_eq!(storage::cleanup_part_files(save_dir.path()), 0);

    // 5. Cancel active session cleans up .part files and frees the session slot
    let prep_cancel = serde_json::json!({
        "info": { "alias": "PeerLaptop" },
        "files": {
            "f3": {
                "id": "f3",
                "fileName": "aborted.epub",
                "size": 1024,
                "fileType": "application/epub+zip"
            }
        }
    });
    let (status, body) = https_send(
        port,
        Method::POST,
        "/api/localsend/v2/prepare-upload",
        Some("application/json"),
        Full::new(Bytes::from(serde_json::to_vec(&prep_cancel).unwrap())),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let prep3: PrepareUploadResponse = serde_json::from_slice(&body).expect("parse prep3");
    std::fs::write(save_dir.path().join(".aborted.epub.part"), b"partial").unwrap();

    let (status, _) = https_send(
        port,
        Method::POST,
        &format!("/api/localsend/v2/cancel?sessionId={}", prep3.session_id),
        None,
        Full::new(Bytes::new()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(!save_dir.path().join(".aborted.epub.part").exists());

    // Subsequent prepare-upload succeeds (slot returned to Idle).
    let (status, body) = https_send(
        port,
        Method::POST,
        "/api/localsend/v2/prepare-upload",
        Some("application/json"),
        Full::new(Bytes::from(serde_json::to_vec(&prep_cancel).unwrap())),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let prep_reopen: PrepareUploadResponse = serde_json::from_slice(&body).expect("parse reopen");
    let _ = https_send(
        port,
        Method::POST,
        &format!(
            "/api/localsend/v2/cancel?sessionId={}",
            prep_reopen.session_id
        ),
        None,
        Full::new(Bytes::new()),
    )
    .await;

    // 6. Per-transfer override folder writes to custom_dir, not save_dir.
    let oneoff_payload = b"one-off transfer bytes";
    let prep_oneoff = serde_json::json!({
        "info": { "alias": "PeerLaptop" },
        "files": {
            "f4": {
                "id": "f4",
                "fileName": "oneoff.epub",
                "size": oneoff_payload.len(),
                "fileType": "application/epub+zip"
            }
        }
    });
    let (status, body) = https_send(
        port,
        Method::POST,
        "/api/localsend/v2/prepare-upload",
        Some("application/json"),
        Full::new(Bytes::from(serde_json::to_vec(&prep_oneoff).unwrap())),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let prep4: PrepareUploadResponse = serde_json::from_slice(&body).expect("parse prep4");
    let tok4 = prep4.files.get("f4").expect("tok4").clone();
    let (status, _) = https_send(
        port,
        Method::POST,
        &format!(
            "/api/localsend/v2/upload?sessionId={}&fileId=f4&token={}",
            prep4.session_id, tok4
        ),
        Some("application/octet-stream"),
        Full::new(Bytes::from_static(oneoff_payload)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        std::fs::read(custom_dir.path().join("oneoff.epub")).expect("read oneoff"),
        oneoff_payload
    );
    assert!(!save_dir.path().join("oneoff.epub").exists());

    // 7. Live default folder change with Quick Save writes to new_default_dir.
    worker
        .control
        .set_default_save_dir(new_default_dir.path().to_path_buf());
    worker.control.set_quick_save(true);
    let new_def_payload = b"saved to new default";
    let prep_new_def = serde_json::json!({
        "info": { "alias": "PeerLaptop" },
        "files": {
            "f5": {
                "id": "f5",
                "fileName": "newdef.epub",
                "size": new_def_payload.len(),
                "fileType": "application/epub+zip"
            }
        }
    });
    let (status, body) = https_send(
        port,
        Method::POST,
        "/api/localsend/v2/prepare-upload",
        Some("application/json"),
        Full::new(Bytes::from(serde_json::to_vec(&prep_new_def).unwrap())),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let prep5: PrepareUploadResponse = serde_json::from_slice(&body).expect("parse prep5");
    let tok5 = prep5.files.get("f5").expect("tok5").clone();
    let (status, _) = https_send(
        port,
        Method::POST,
        &format!(
            "/api/localsend/v2/upload?sessionId={}&fileId=f5&token={}",
            prep5.session_id, tok5
        ),
        Some("application/octet-stream"),
        Full::new(Bytes::from_static(new_def_payload)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        std::fs::read(new_default_dir.path().join("newdef.epub")).expect("read newdef"),
        new_def_payload
    );
    assert!(!save_dir.path().join("newdef.epub").exists());

    worker.shutdown_and_join(Duration::from_secs(2));
    let (approved, completed, saved_paths) = ui_task.await.expect("ui task");
    assert_eq!(approved, 5);
    assert_eq!(completed, 3);
    assert_eq!(saved_paths.len(), 3);
    let expected_saved = [
        std::fs::canonicalize(save_dir.path())
            .expect("canon save")
            .join("novel.epub"),
        std::fs::canonicalize(custom_dir.path())
            .expect("canon custom")
            .join("oneoff.epub"),
        std::fs::canonicalize(new_default_dir.path())
            .expect("canon new default")
            .join("newdef.epub"),
    ];
    for expected in &expected_saved {
        assert!(
            saved_paths.contains(expected),
            "expected saved path {} in {:?}",
            expected.display(),
            saved_paths
        );
    }
    assert!(
        !saved_paths
            .iter()
            .any(|p| p.file_name().and_then(|n| n.to_str()) == Some("corrupt.epub"))
    );
    assert!(
        !saved_paths
            .iter()
            .any(|p| p.file_name().and_then(|n| n.to_str()) == Some("aborted.epub"))
    );
}
