/*
 * This program is free software. It comes without any warranty, to
 * the extent permitted by applicable law. You can redistribute it
 * and/or modify it under the terms of the Do What The Fuck You Want
 * To Public License, Version 2, as published by Sam Hocevar. See
 * http://www.wtfpl.net/ for more details.
 */

use std::ffi::CStr;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket as StdUdpSocket};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http_body_util::Full;
use hyper::body::Incoming;
use hyper::{Method, Request};
use hyper_util::rt::TokioIo;
use rustls::pki_types::ServerName;
use serde::{Deserialize, Serialize};
use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::{TcpStream, UdpSocket};
use tokio_rustls::TlsConnector;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::receiver::identity;

/// LocalSend v2 IPv4 multicast group address.
pub const MULTICAST_ADDR: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 167);
/// LocalSend v2 default UDP/TCP port.
pub const DEFAULT_PORT: u16 = 53317;
/// Protocol version announced to peers.
pub const PROTOCOL_VERSION: &str = "2.0";
/// Device type reported to peers.
pub const DEVICE_TYPE: &str = "mobile";

const REGISTER_TIMEOUT: Duration = Duration::from_secs(3);

/// Payload returned by `GET /api/localsend/v2/info`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DeviceInfo {
    pub alias: String,
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_type: Option<String>,
    pub fingerprint: String,
    #[serde(default)]
    pub download: bool,
}

/// Payload used by `POST /api/localsend/v2/register`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RegisterPayload {
    pub alias: String,
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_type: Option<String>,
    pub fingerprint: String,
    pub port: u16,
    pub protocol: String,
    #[serde(default)]
    pub download: bool,
}

/// UDP multicast discovery packet.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct MulticastPacket {
    pub alias: String,
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_type: Option<String>,
    pub fingerprint: String,
    pub port: u16,
    pub protocol: String,
    #[serde(default)]
    pub download: bool,
    #[serde(default)]
    pub announce: bool,
}

impl MulticastPacket {
    pub fn from_register(reg: &RegisterPayload, announce: bool) -> Self {
        Self {
            alias: reg.alias.clone(),
            version: reg.version.clone(),
            device_model: reg.device_model.clone(),
            device_type: reg.device_type.clone(),
            fingerprint: reg.fingerprint.clone(),
            port: reg.port,
            protocol: reg.protocol.clone(),
            download: reg.download,
            announce,
        }
    }
}

/// Detects the active local IPv4 address strictly via IPv4 mechanisms.
///
/// 1. Tries a UDP route probe against TEST-NET-1 (`192.0.2.1:80`, no packet transmitted).
/// 2. Falls back to `getifaddrs` scanning non-loopback `IFF_UP` `AF_INET` interfaces.
/// 3. Final fallback: `127.0.0.1`.
pub fn detect_local_ipv4() -> Ipv4Addr {
    if let Some(ip) = route_probe_ipv4() {
        if !ip.is_loopback() && !ip.is_unspecified() {
            return ip;
        }
    }
    if let Some(ip) = getifaddrs_ipv4() {
        return ip;
    }
    Ipv4Addr::LOCALHOST
}

fn route_probe_ipv4() -> Option<Ipv4Addr> {
    let sock = StdUdpSocket::bind(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    sock.connect(SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 1), 80))
        .ok()?;
    match sock.local_addr().ok()? {
        SocketAddr::V4(v4) => Some(*v4.ip()),
        SocketAddr::V6(_) => None,
    }
}

fn getifaddrs_ipv4() -> Option<Ipv4Addr> {
    // SAFETY: `getifaddrs` allocates a linked list freed by `freeifaddrs` before return.
    unsafe {
        let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut head) != 0 || head.is_null() {
            return None;
        }

        let mut found: Option<Ipv4Addr> = None;
        let mut cur = head;
        while !cur.is_null() {
            let ifa = &*cur;
            let flags = ifa.ifa_flags as i32;
            let is_up = (flags & libc::IFF_UP) != 0;
            let is_loopback = (flags & libc::IFF_LOOPBACK) != 0;

            if is_up && !is_loopback && !ifa.ifa_addr.is_null() {
                let sa = &*ifa.ifa_addr;
                if sa.sa_family as i32 == libc::AF_INET {
                    let sin = &*(ifa.ifa_addr as *const libc::sockaddr_in);
                    let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
                    if !ip.is_unspecified() && !ip.is_loopback() {
                        // Prefer wlan/eth interfaces if present, otherwise keep first valid.
                        let name_is_wifi = if !ifa.ifa_name.is_null() {
                            CStr::from_ptr(ifa.ifa_name)
                                .to_str()
                                .map(|n| n.starts_with("wl") || n.starts_with("eth"))
                                .unwrap_or(false)
                        } else {
                            false
                        };
                        found = Some(ip);
                        if name_is_wifi {
                            break;
                        }
                    }
                }
            }
            cur = ifa.ifa_next;
        }

        libc::freeifaddrs(head);
        found
    }
}

/// Binds a strict IPv4 UDP multicast socket on `0.0.0.0:port` and joins `224.0.0.167`.
pub fn bind_multicast_socket(port: u16, local_ip: Ipv4Addr) -> Result<UdpSocket, std::io::Error> {
    let sock = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    sock.set_reuse_address(true)?;
    #[cfg(target_os = "linux")]
    let _ = sock.set_reuse_port(true);
    sock.set_nonblocking(true)?;

    let bind_addr = SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, port);
    sock.bind(&bind_addr.into())?;

    if sock.join_multicast_v4(&MULTICAST_ADDR, &local_ip).is_err() {
        sock.join_multicast_v4(&MULTICAST_ADDR, &Ipv4Addr::UNSPECIFIED)?;
    }
    let _ = sock.set_multicast_loop_v4(false);

    let std_sock: StdUdpSocket = sock.into();
    UdpSocket::from_std(std_sock)
}

/// Runs the IPv4 UDP multicast discovery announcer and listener until `shutdown` triggers.
pub async fn run_discovery(
    self_info: RegisterPayload,
    local_ip: Ipv4Addr,
    multicast_port: u16,
    shutdown: CancellationToken,
) {
    let socket = match bind_multicast_socket(multicast_port, local_ip) {
        Ok(s) => Arc::new(s),
        Err(e) => {
            warn!(error = %e, port = multicast_port, "failed to bind UDP multicast socket");
            return;
        }
    };

    let client_tls = match identity::build_insecure_client_config() {
        Ok(cfg) => Some(TlsConnector::from(cfg)),
        Err(e) => {
            warn!(error = %e, "failed to build TLS client config for /v2/register replies");
            None
        }
    };

    let target_mcast = SocketAddrV4::new(MULTICAST_ADDR, multicast_port);

    // Broadcast startup announcement.
    send_multicast_packet(
        &socket,
        &MulticastPacket::from_register(&self_info, true),
        target_mcast,
    )
    .await;

    info!(
        multicast = %target_mcast,
        local_ip = %local_ip,
        "LocalSend v2 UDP discovery started"
    );

    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let recv = tokio::select! {
            _ = shutdown.cancelled() => {
                debug!("discovery shutting down");
                break;
            }
            res = socket.recv_from(&mut buf) => res,
        };

        let (len, peer_addr) = match recv {
            Ok(v) => v,
            Err(e) => {
                warn!(error = %e, "UDP multicast receive error");
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            }
        };

        let peer_v4 = match peer_addr {
            SocketAddr::V4(v4) => v4,
            SocketAddr::V6(_) => continue,
        };

        let Ok(pkt) = serde_json::from_slice::<MulticastPacket>(&buf[..len]) else {
            debug!(from = %peer_v4, "ignoring malformed multicast packet");
            continue;
        };

        // Ignore our own announcement echoed back.
        if pkt.fingerprint == self_info.fingerprint {
            continue;
        }

        if pkt.announce {
            debug!(
                peer = %peer_v4.ip(),
                peer_port = pkt.port,
                alias = %pkt.alias,
                "received multicast announcement"
            );
            let info_clone = self_info.clone();
            let sock_clone = Arc::clone(&socket);
            let tls_clone = client_tls.clone();
            let peer_ip = *peer_v4.ip();
            let peer_port = pkt.port;

            tokio::spawn(async move {
                let replied_via_https = if let Some(connector) = tls_clone {
                    send_register_https(connector, peer_ip, peer_port, &info_clone)
                        .await
                        .is_ok()
                } else {
                    false
                };

                if !replied_via_https {
                    debug!(peer = %peer_ip, "HTTPS /v2/register failed, falling back to UDP multicast reply");
                    let reply = MulticastPacket::from_register(&info_clone, false);
                    send_multicast_packet(&sock_clone, &reply, target_mcast).await;
                }
            });
        }
    }
}

async fn send_multicast_packet(socket: &UdpSocket, packet: &MulticastPacket, dest: SocketAddrV4) {
    let Ok(bytes) = serde_json::to_vec(packet) else {
        return;
    };
    if let Err(e) = socket.send_to(&bytes, dest).await {
        debug!(error = %e, dest = %dest, "failed to send UDP multicast packet");
    }
}

/// Sends an outbound `POST https://<peer_ip>:<peer_port>/api/localsend/v2/register` call
/// strictly over IPv4 while accepting peer self-signed TLS certificates.
pub async fn send_register_https(
    connector: TlsConnector,
    peer_ip: Ipv4Addr,
    peer_port: u16,
    payload: &RegisterPayload,
) -> Result<(), String> {
    let body_bytes = serde_json::to_vec(payload).map_err(|e| e.to_string())?;
    let addr = SocketAddrV4::new(peer_ip, peer_port);

    let fut = async {
        let tcp = TcpStream::connect(addr)
            .await
            .map_err(|e| format!("tcp connect: {e}"))?;
        let server_name = ServerName::try_from(peer_ip.to_string())
            .map_err(|e| format!("server name: {e}"))?;
        let tls = connector
            .connect(server_name, tcp)
            .await
            .map_err(|e| format!("tls connect: {e}"))?;

        let io = TokioIo::new(tls);
        let (mut sender, conn) = hyper::client::conn::http1::handshake(io)
            .await
            .map_err(|e| format!("http1 handshake: {e}"))?;

        tokio::spawn(async move {
            let _ = conn.await;
        });

        let req: Request<Full<Bytes>> = Request::builder()
            .method(Method::POST)
            .uri("/api/localsend/v2/register")
            .header(hyper::header::HOST, format!("{peer_ip}:{peer_port}"))
            .header(hyper::header::CONTENT_TYPE, "application/json")
            .body(Full::new(Bytes::from(body_bytes)))
            .map_err(|e| format!("build request: {e}"))?;

        let resp: hyper::Response<Incoming> = sender
            .send_request(req)
            .await
            .map_err(|e| format!("send request: {e}"))?;

        if resp.status().is_success() {
            Ok(())
        } else {
            Err(format!("peer responded with HTTP {}", resp.status()))
        }
    };

    tokio::time::timeout(REGISTER_TIMEOUT, fut)
        .await
        .map_err(|_| "register timeout".to_string())?
}
