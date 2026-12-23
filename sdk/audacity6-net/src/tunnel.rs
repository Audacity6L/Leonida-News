//! Zero-port-forwarding WebSocket Relay Tunnel for Audacity6 multiplayer.
//!
//! Bridges local UDP game traffic (`UdpGameServer` / `UdpGameClient`) over an outbound
//! TLS WebSocket (`wss://`) to the Audacity6 Cloudflare Worker `TunnelRoom` Durable Object.
//! Windows uses the built-in `winhttp.dll` WebSocket API; other platforms (the Linux
//! dedicated server) use rustls + tungstenite over a plain `TcpStream`.

use std::collections::HashMap;
use std::io;
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::protocol::MAX_PACKET_BYTES;

/// Default public Cloudflare Worker WebSocket relay endpoint.
pub const DEFAULT_TUNNEL_BASE: &str = "wss://audacity-bot.auda6.workers.dev/api/tunnel/ws";

const ROOM_ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";

/// Generates a readable room code such as `"A6-K7M4P2"`.
pub fn generate_room_code() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0x9E37_79B9_7F4A_7C15, |d| d.as_nanos() as u64);
    let pid = u64::from(std::process::id());
    let mut state = now ^ pid.rotate_left(21) ^ 0xA6A6_5EED_1234_5678;
    let mut code = String::from("A6-");
    for _ in 0..6 {
        state ^= state >> 12;
        state ^= state << 25;
        state ^= state >> 27;
        let idx = (state.wrapping_mul(0x2545_F491_4F6C_DD1D) % (ROOM_ALPHABET.len() as u64)) as usize;
        code.push(ROOM_ALPHABET[idx] as char);
    }
    code
}

/// Sanitizes a user-supplied room code (`4..=20` uppercase ASCII alphanumeric or `-`).
pub fn sanitize_room_code(raw: &str) -> Option<String> {
    let cleaned: String = raw
        .trim()
        .to_ascii_uppercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .collect();
    if (4..=20).contains(&cleaned.len()) {
        Some(cleaned)
    } else {
        None
    }
}

/// Parses a multiplayer server address to determine whether it should connect via the relay tunnel.
///
/// Recognized formats:
/// - `"tunnel://A6-K7M4P2"` -> `(DEFAULT_TUNNEL_BASE, "A6-K7M4P2")`
/// - `"A6-K7M4P2"` (bare room code without `:` or `.`) -> `(DEFAULT_TUNNEL_BASE, "A6-K7M4P2")`
/// - `"wss://host/api/tunnel/ws?room=CODE"` -> `("wss://host/api/tunnel/ws", "CODE")`
///
/// Regular `"IP:Port"` strings like `"127.0.0.1:30120"` return `None`.
pub fn parse_tunnel_target(input: &str) -> Option<(String, String)> {
    let s = input.trim();
    if s.is_empty() {
        return None;
    }
    if let Some(rest) = s.strip_prefix("tunnel://").or_else(|| s.strip_prefix("TUNNEL://")) {
        let rest = rest.trim_matches('/');
        if let Some((host, room)) = rest.rsplit_once('/') {
            let clean = sanitize_room_code(room)?;
            let base = if host.starts_with("ws://") || host.starts_with("wss://") {
                host.to_owned()
            } else {
                format!("wss://{host}/api/tunnel/ws")
            };
            return Some((base, clean));
        }
        let clean = sanitize_room_code(rest)?;
        return Some((DEFAULT_TUNNEL_BASE.to_owned(), clean));
    }
    if (s.starts_with("wss://") || s.starts_with("ws://"))
        && let Some((base, query)) = s.split_once('?')
    {
        for pair in query.split('&') {
            if let Some(val) = pair.strip_prefix("room=") {
                let clean = sanitize_room_code(val)?;
                return Some((base.to_owned(), clean));
            }
        }
    }
    // Bare room code: no ':' (not IP:port) and no '.' (not hostname/IPv4)
    if !s.contains(':') && !s.contains('.') {
        let clean = sanitize_room_code(s)?;
        return Some((DEFAULT_TUNNEL_BASE.to_owned(), clean));
    }
    None
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedWsUrl {
    secure: bool,
    host: String,
    port: u16,
    path: String,
}

fn parse_ws_url(url: &str) -> io::Result<ParsedWsUrl> {
    let (secure, rest) = if let Some(r) = url.strip_prefix("wss://") {
        (true, r)
    } else if let Some(r) = url.strip_prefix("ws://") {
        (false, r)
    } else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("tunnel URL must start with wss:// or ws:// (got '{url}')"),
        ));
    };
    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], rest[idx..].to_owned()),
        None => (rest, "/".to_owned()),
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => (
            h.to_owned(),
            p.parse::<u16>()
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid port in ws URL"))?,
        ),
        None => (authority.to_owned(), if secure { 443 } else { 80 }),
    };
    if host.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "empty host in ws URL"));
    }
    if !secure {
        let is_loopback = host.eq_ignore_ascii_case("localhost")
            || host == "127.0.0.1"
            || host == "[::1]";
        if !is_loopback {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "insecure ws:// tunnel is only permitted for loopback; use wss://",
            ));
        }
    }
    Ok(ParsedWsUrl {
        secure,
        host,
        port,
        path,
    })
}

fn frame_peer_packet(peer_id: u32, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + payload.len());
    out.extend_from_slice(&peer_id.to_be_bytes());
    out.extend_from_slice(payload);
    out
}

fn unframe_peer_packet(buf: &[u8]) -> Option<(u32, &[u8])> {
    if buf.len() < 5 {
        return None;
    }
    let peer_id = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]);
    Some((peer_id, &buf[4..]))
}

#[cfg(windows)]
mod winws {
    use super::*;
    use std::ffi::c_void;
    use std::ptr;

    type Hinternet = *mut c_void;

    const WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY: u32 = 4;
    const WINHTTP_FLAG_SECURE: u32 = 0x0080_0000;
    const WINHTTP_OPTION_UPGRADE_TO_WEB_SOCKET: u32 = 114;
    const WINHTTP_WEB_SOCKET_BINARY_MESSAGE_BUFFER_TYPE: u32 = 0;
    const WINHTTP_WEB_SOCKET_BINARY_FRAGMENT_BUFFER_TYPE: u32 = 1;
    const WINHTTP_WEB_SOCKET_CLOSE_BUFFER_TYPE: u32 = 4;
    const WINHTTP_WEB_SOCKET_SUCCESS_CLOSE_STATUS: u16 = 1000;
    const ERROR_SUCCESS: u32 = 0;

    #[link(name = "winhttp")]
    unsafe extern "system" {
        fn WinHttpOpen(
            agent: *const u16,
            access_type: u32,
            proxy: *const u16,
            proxy_bypass: *const u16,
            flags: u32,
        ) -> Hinternet;
        fn WinHttpConnect(
            session: Hinternet,
            server_name: *const u16,
            server_port: u16,
            reserved: u32,
        ) -> Hinternet;
        fn WinHttpOpenRequest(
            connect: Hinternet,
            verb: *const u16,
            object_name: *const u16,
            version: *const u16,
            referrer: *const u16,
            accept_types: *const *const u16,
            flags: u32,
        ) -> Hinternet;
        fn WinHttpSetOption(
            handle: Hinternet,
            option: u32,
            buffer: *const c_void,
            buffer_len: u32,
        ) -> i32;
        fn WinHttpSendRequest(
            request: Hinternet,
            headers: *const u16,
            headers_len: u32,
            optional: *const c_void,
            optional_len: u32,
            total_len: u32,
            context: usize,
        ) -> i32;
        fn WinHttpReceiveResponse(request: Hinternet, reserved: *mut c_void) -> i32;
        fn WinHttpWebSocketCompleteUpgrade(request: Hinternet, context: usize) -> Hinternet;
        fn WinHttpWebSocketSend(
            ws: Hinternet,
            buffer_type: u32,
            buffer: *const c_void,
            buffer_len: u32,
        ) -> u32;
        fn WinHttpWebSocketReceive(
            ws: Hinternet,
            buffer: *mut c_void,
            buffer_len: u32,
            bytes_read: *mut u32,
            buffer_type: *mut u32,
        ) -> u32;
        fn WinHttpWebSocketClose(
            ws: Hinternet,
            status: u16,
            reason: *const c_void,
            reason_len: u32,
        ) -> u32;
        fn WinHttpCloseHandle(handle: Hinternet) -> i32;
    }

    #[link(name = "bcrypt")]
    unsafe extern "system" {
        fn BCryptGenRandom(
            alg: *mut c_void,
            buf: *mut u8,
            len: u32,
            flags: u32,
        ) -> i32;
    }

    const BCRYPT_USE_SYSTEM_PREFERRED_RNG: u32 = 0x0000_0002;

    /// Generates a cryptographically secure 256-bit hex host key using Windows CSPRNG.
    pub fn generate_host_key() -> String {
        let mut bytes = [0u8; 32];
        let status = unsafe {
            BCryptGenRandom(
                ptr::null_mut(),
                bytes.as_mut_ptr(),
                bytes.len() as u32,
                BCRYPT_USE_SYSTEM_PREFERRED_RNG,
            )
        };
        if status != 0 {
            // Fallback to blake3 of high-resolution timestamp + PID if BCrypt fails
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0u128, |d| d.as_nanos());
            let mut h = blake3::Hasher::new();
            h.update(&nanos.to_le_bytes());
            h.update(&std::process::id().to_le_bytes());
            bytes = *h.finalize().as_bytes();
        }
        let mut hex = String::with_capacity(64);
        for b in bytes {
            hex.push_str(&format!("{b:02x}"));
        }
        hex
    }

    fn to_wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub type Ws = WinHttpWs;

    pub struct WinHttpWs {
        session: Hinternet,
        connect: Hinternet,
        ws: Hinternet,
        send_lock: Mutex<()>,
    }

    // SAFETY: WinHTTP WebSocket handles support full-duplex concurrent send + receive
    // from separate threads; sends are additionally serialized by `send_lock`.
    unsafe impl Send for WinHttpWs {}
    unsafe impl Sync for WinHttpWs {}

    impl WinHttpWs {
        pub fn connect(full_url: &str) -> io::Result<Self> {
            Self::connect_with_headers(full_url, None)
        }

        pub fn connect_with_headers(full_url: &str, extra_headers: Option<&str>) -> io::Result<Self> {
            let parsed = parse_ws_url(full_url)?;
            let agent = to_wide("Audacity6-Tunnel/1.0");
            let host = to_wide(&parsed.host);
            let verb = to_wide("GET");
            let path = to_wide(&parsed.path);
            let hdr_wide = extra_headers.map(to_wide);
            let (hdr_ptr, hdr_len) = match &hdr_wide {
                Some(w) if w.len() > 1 => (w.as_ptr(), (w.len() - 1) as u32),
                _ => (ptr::null(), 0),
            };

            unsafe {
                let session = WinHttpOpen(
                    agent.as_ptr(),
                    WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
                    ptr::null(),
                    ptr::null(),
                    0,
                );
                if session.is_null() {
                    return Err(io::Error::last_os_error());
                }

                let connect = WinHttpConnect(session, host.as_ptr(), parsed.port, 0);
                if connect.is_null() {
                    let err = io::Error::last_os_error();
                    WinHttpCloseHandle(session);
                    return Err(err);
                }

                let flags = if parsed.secure { WINHTTP_FLAG_SECURE } else { 0 };
                let request = WinHttpOpenRequest(
                    connect,
                    verb.as_ptr(),
                    path.as_ptr(),
                    ptr::null(),
                    ptr::null(),
                    ptr::null(),
                    flags,
                );
                if request.is_null() {
                    let err = io::Error::last_os_error();
                    WinHttpCloseHandle(connect);
                    WinHttpCloseHandle(session);
                    return Err(err);
                }

                if WinHttpSetOption(request, WINHTTP_OPTION_UPGRADE_TO_WEB_SOCKET, ptr::null(), 0) == 0 {
                    let err = io::Error::last_os_error();
                    WinHttpCloseHandle(request);
                    WinHttpCloseHandle(connect);
                    WinHttpCloseHandle(session);
                    return Err(err);
                }

                if WinHttpSendRequest(request, hdr_ptr, hdr_len, ptr::null(), 0, 0, 0) == 0
                    || WinHttpReceiveResponse(request, ptr::null_mut()) == 0
                {
                    let err = io::Error::last_os_error();
                    WinHttpCloseHandle(request);
                    WinHttpCloseHandle(connect);
                    WinHttpCloseHandle(session);
                    return Err(err);
                }

                let ws = WinHttpWebSocketCompleteUpgrade(request, 0);
                WinHttpCloseHandle(request);
                if ws.is_null() {
                    let err = io::Error::last_os_error();
                    WinHttpCloseHandle(connect);
                    WinHttpCloseHandle(session);
                    return Err(err);
                }

                Ok(Self {
                    session,
                    connect,
                    ws,
                    send_lock: Mutex::new(()),
                })
            }
        }

        pub fn send_binary(&self, data: &[u8]) -> io::Result<()> {
            let _guard = self.send_lock.lock().unwrap_or_else(|e| e.into_inner());
            let rc = unsafe {
                WinHttpWebSocketSend(
                    self.ws,
                    WINHTTP_WEB_SOCKET_BINARY_MESSAGE_BUFFER_TYPE,
                    data.as_ptr().cast(),
                    data.len() as u32,
                )
            };
            if rc == ERROR_SUCCESS {
                Ok(())
            } else {
                Err(io::Error::from_raw_os_error(rc as i32))
            }
        }

        pub fn recv_binary(&self, out: &mut Vec<u8>) -> io::Result<bool> {
            out.clear();
            let mut chunk = [0u8; 4096];
            loop {
                let mut bytes_read: u32 = 0;
                let mut buf_type: u32 = 0;
                let rc = unsafe {
                    WinHttpWebSocketReceive(
                        self.ws,
                        chunk.as_mut_ptr().cast(),
                        chunk.len() as u32,
                        &mut bytes_read,
                        &mut buf_type,
                    )
                };
                if rc != ERROR_SUCCESS {
                    return Err(io::Error::from_raw_os_error(rc as i32));
                }
                if buf_type == WINHTTP_WEB_SOCKET_CLOSE_BUFFER_TYPE {
                    return Ok(false);
                }
                let n = bytes_read as usize;
                if out.len() + n <= MAX_PACKET_BYTES + 16 {
                    out.extend_from_slice(&chunk[..n]);
                }
                if buf_type != WINHTTP_WEB_SOCKET_BINARY_FRAGMENT_BUFFER_TYPE {
                    return Ok(true);
                }
            }
        }

        pub fn close(&self) {
            unsafe {
                let _ = WinHttpWebSocketClose(
                    self.ws,
                    WINHTTP_WEB_SOCKET_SUCCESS_CLOSE_STATUS,
                    ptr::null(),
                    0,
                );
            }
        }
    }

    impl Drop for WinHttpWs {
        fn drop(&mut self) {
            unsafe {
                WinHttpCloseHandle(self.ws);
                WinHttpCloseHandle(self.connect);
                WinHttpCloseHandle(self.session);
            }
        }
    }
}

#[cfg(windows)]
use winws as wsimpl;
#[cfg(not(windows))]
use unixws as wsimpl;

/// rustls + tungstenite WebSocket for platforms without WinHTTP (the Linux dedicated server).
/// One mutex guards the stream; reads time out after a few ms so the other thread can send.
#[cfg(not(windows))]
mod unixws {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{Shutdown, TcpStream};
    use tungstenite::client::IntoClientRequest;
    use tungstenite::http::HeaderValue;
    use tungstenite::{Error as WsError, Message, WebSocket};

    const READ_SLICE: Duration = Duration::from_millis(10);
    const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);

    enum Stream {
        Plain(TcpStream),
        Tls(Box<rustls::StreamOwned<rustls::ClientConnection, TcpStream>>),
    }

    impl Read for Stream {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            match self {
                Self::Plain(s) => s.read(buf),
                Self::Tls(s) => s.read(buf),
            }
        }
    }

    impl Write for Stream {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            match self {
                Self::Plain(s) => s.write(buf),
                Self::Tls(s) => s.write(buf),
            }
        }
        fn flush(&mut self) -> io::Result<()> {
            match self {
                Self::Plain(s) => s.flush(),
                Self::Tls(s) => s.flush(),
            }
        }
    }

    fn other(err: impl std::fmt::Display) -> io::Error {
        io::Error::other(err.to_string())
    }

    /// A 256-bit hex host key from the kernel's CSPRNG.
    pub fn generate_host_key() -> String {
        let mut bytes = [0u8; 32];
        let filled = std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut bytes));
        if filled.is_err() {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0u128, |d| d.as_nanos());
            let mut h = blake3::Hasher::new();
            h.update(&nanos.to_le_bytes());
            h.update(&std::process::id().to_le_bytes());
            bytes = *h.finalize().as_bytes();
        }
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    pub struct Ws {
        socket: Mutex<WebSocket<Stream>>,
        tcp: TcpStream,
    }

    impl Ws {
        pub fn connect(full_url: &str) -> io::Result<Self> {
            Self::connect_with_headers(full_url, None)
        }

        /// `extra_headers` uses the WinHTTP form: `"Name: value\r\n"` lines.
        pub fn connect_with_headers(full_url: &str, extra_headers: Option<&str>) -> io::Result<Self> {
            let parsed = parse_ws_url(full_url)?;
            let tcp = TcpStream::connect((parsed.host.as_str(), parsed.port))?;
            tcp.set_nodelay(true)?;
            tcp.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
            tcp.set_write_timeout(Some(HANDSHAKE_TIMEOUT))?;
            let control = tcp.try_clone()?;
            let stream = if parsed.secure {
                let mut roots = rustls::RootCertStore::empty();
                roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
                #[expect(deprecated, reason = "ring has no post-quantum key exchange; the relay does not need it")]
                let provider = rustls::crypto::ring::default_provider();
                let config = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
                .with_safe_default_protocol_versions()
                .map_err(other)?
                .with_root_certificates(roots)
                .with_no_client_auth();
                let name = rustls::pki_types::ServerName::try_from(parsed.host.clone()).map_err(other)?;
                let conn = rustls::ClientConnection::new(Arc::new(config), name).map_err(other)?;
                Stream::Tls(Box::new(rustls::StreamOwned::new(conn, tcp)))
            } else {
                Stream::Plain(tcp)
            };

            let mut request = full_url.into_client_request().map_err(other)?;
            let headers = request.headers_mut();
            headers.insert("User-Agent", HeaderValue::from_static("Audacity6-Tunnel/1.0"));
            for line in extra_headers.unwrap_or("").split("\r\n") {
                if let Some((name, value)) = line.split_once(':') {
                    let name = tungstenite::http::HeaderName::from_bytes(name.trim().as_bytes()).map_err(other)?;
                    headers.insert(name, HeaderValue::from_str(value.trim()).map_err(other)?);
                }
            }
            let (socket, _response) = tungstenite::client::client(request, stream).map_err(other)?;

            control.set_read_timeout(Some(READ_SLICE))?;
            control.set_write_timeout(Some(Duration::from_secs(10)))?;
            Ok(Self {
                socket: Mutex::new(socket),
                tcp: control,
            })
        }

        pub fn send_binary(&self, data: &[u8]) -> io::Result<()> {
            let mut ws = self.socket.lock().unwrap_or_else(|e| e.into_inner());
            ws.send(Message::binary(data.to_vec())).map_err(other)
        }

        pub fn recv_binary(&self, out: &mut Vec<u8>) -> io::Result<bool> {
            out.clear();
            loop {
                let read = {
                    let mut ws = self.socket.lock().unwrap_or_else(|e| e.into_inner());
                    ws.read()
                };
                match read {
                    Ok(Message::Binary(data)) => {
                        if data.len() <= MAX_PACKET_BYTES + 16 {
                            out.extend_from_slice(&data);
                        }
                        return Ok(true);
                    }
                    Ok(Message::Close(_)) => return Ok(false),
                    Ok(_) => {}
                    Err(WsError::Io(e))
                        if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) =>
                    {
                        // Let a waiting sender have the socket before reading again.
                        thread::sleep(Duration::from_micros(500));
                    }
                    Err(WsError::ConnectionClosed | WsError::AlreadyClosed) => return Ok(false),
                    Err(e) => return Err(other(e)),
                }
            }
        }

        pub fn close(&self) {
            if let Ok(mut ws) = self.socket.try_lock() {
                let _ = ws.close(None);
                let _ = ws.flush();
            }
            let _ = self.tcp.shutdown(Shutdown::Both);
        }
    }
}

/// Host-side tunnel bridge: connects `audacity6-server`'s local UDP socket to the
/// Cloudflare Worker WebSocket relay so any player can join via `tunnel://<ROOM>`
/// without router port forwarding.
pub struct TunnelHostBridge {
    room_code: String,
    relay_url: String,
    running: Arc<AtomicBool>,
    connected: Arc<AtomicBool>,
    active_ws: Arc<Mutex<Option<Arc<wsimpl::Ws>>>>,
    worker: Option<JoinHandle<()>>,
}

fn encode_query_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else if b == b' ' {
            out.push('+');
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

impl TunnelHostBridge {
    pub fn start(
        local_server_addr: SocketAddr,
        relay_base: &str,
        room_code: &str,
        server_name: &str,
        max_players: usize,
        trust: &str,
        mods: &str,
    ) -> io::Result<Self> {
        Self::start_keyed(local_server_addr, relay_base, room_code, server_name, max_players, trust, mods, None)
    }

    /// As [`Self::start`], with the key the relay ties the room to. A key that
    /// stays the same across restarts lets a restarted server take its room back
    /// at once instead of waiting for the relay to drop the old session.
    #[expect(clippy::too_many_arguments, reason = "start's arguments plus the key")]
    pub fn start_keyed(
        local_server_addr: SocketAddr,
        relay_base: &str,
        room_code: &str,
        server_name: &str,
        max_players: usize,
        trust: &str,
        mods: &str,
        host_key: Option<String>,
    ) -> io::Result<Self> {
        let room = sanitize_room_code(room_code)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid tunnel room code"))?;
        let target_server = if local_server_addr.ip().is_unspecified() {
            SocketAddr::from(([127, 0, 0, 1], local_server_addr.port()))
        } else {
            local_server_addr
        };
        let encoded_name = encode_query_component(server_name);
        let max_p = max_players.clamp(1, 256);
        let trust_clean = if trust.eq_ignore_ascii_case("community") {
            "community"
        } else {
            "verified"
        };
        let encoded_mods = encode_query_component(mods);
        let relay_url = format!(
            "{relay_base}?room={room}&role=host&name={encoded_name}&max={max_p}&trust={trust_clean}&mods={encoded_mods}"
        );
        let running = Arc::new(AtomicBool::new(true));
        let connected = Arc::new(AtomicBool::new(false));
        let active_ws: Arc<Mutex<Option<Arc<wsimpl::Ws>>>> = Arc::new(Mutex::new(None));
        let r_run = running.clone();
        let r_conn = connected.clone();
        let r_ws = active_ws.clone();
        let url_clone = relay_url.clone();
        let room_clone = room.clone();

        let host_key_header = format!(
            "X-Tunnel-Host-Key: {}\r\n",
            host_key.unwrap_or_else(wsimpl::generate_host_key)
        );
        let handle = thread::Builder::new()
            .name("tunnel-host".into())
            .spawn(move || {
                while r_run.load(Ordering::Relaxed) {
                    match wsimpl::Ws::connect_with_headers(&url_clone, Some(&host_key_header)) {
                        Ok(ws) => {
                            let ws = Arc::new(ws);
                            if let Ok(mut g) = r_ws.lock() {
                                *g = Some(ws.clone());
                            }
                            r_conn.store(true, Ordering::Relaxed);
                            tracing::info!(room = %room_clone, "tunnel relay connected (host)");
                            run_host_session(ws, target_server, &r_run);
                            if let Ok(mut g) = r_ws.lock() {
                                *g = None;
                            }
                            r_conn.store(false, Ordering::Relaxed);
                            if r_run.load(Ordering::Relaxed) {
                                tracing::warn!(room = %room_clone, "tunnel relay disconnected, reconnecting in 3s...");
                            }
                        }
                        Err(err) => {
                            r_conn.store(false, Ordering::Relaxed);
                            tracing::warn!(room = %room_clone, %err, "tunnel relay connect failed, retrying in 3s...");
                        }
                    }
                    for _ in 0..30 {
                        if !r_run.load(Ordering::Relaxed) {
                            break;
                        }
                        thread::sleep(Duration::from_millis(100));
                    }
                }
            })?;

        Ok(Self {
            room_code: room,
            relay_url,
            running,
            connected,
            active_ws,
            worker: Some(handle),
        })
    }


    pub fn room_code(&self) -> &str {
        &self.room_code
    }

    pub fn share_uri(&self) -> String {
        format!("tunnel://{}", self.room_code)
    }

    pub fn relay_url(&self) -> &str {
        &self.relay_url
    }

    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::Relaxed)
    }
}

impl Drop for TunnelHostBridge {
    fn drop(&mut self) {
        self.running.store(false, Ordering::Relaxed);
        if let Ok(g) = self.active_ws.lock()
            && let Some(ws) = g.as_ref()
        {
            ws.close();
        }
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }
}

fn run_host_session(ws: Arc<wsimpl::Ws>, target_server: SocketAddr, running: &Arc<AtomicBool>) {
    let session_alive = Arc::new(AtomicBool::new(true));
    let peers: Arc<Mutex<HashMap<u32, (UdpSocket, Instant)>>> =
        Arc::new(Mutex::new(HashMap::new()));

    // Thread pumping replies from local UdpGameServer back to the WebSocket relay
    let pump_ws = ws.clone();
    let pump_peers = peers.clone();
    let pump_alive = session_alive.clone();
    let pump_run = running.clone();
    let pump_handle = thread::Builder::new()
        .name("tunnel-host-udp".into())
        .spawn(move || {
            let mut buf = vec![0u8; MAX_PACKET_BYTES];
            let mut last_keepalive = Instant::now();
            while pump_run.load(Ordering::Relaxed) && pump_alive.load(Ordering::Relaxed) {
                let mut any_io = false;
                let now = Instant::now();
                if now.duration_since(last_keepalive) >= Duration::from_secs(40) {
                    last_keepalive = now;
                    // 1-byte keepalive frame keeps the server listed in the live directory even when empty
                    if pump_ws.send_binary(&[0u8]).is_err() {
                        pump_alive.store(false, Ordering::Relaxed);
                        return;
                    }
                }
                let mut stale = Vec::new();
                if let Ok(mut map) = pump_peers.lock() {
                    for (&peer_id, (sock, last_seen)) in map.iter_mut() {
                        if now.duration_since(*last_seen) > Duration::from_secs(60) {
                            stale.push(peer_id);
                            continue;
                        }
                        loop {
                            match sock.recv(&mut buf) {
                                Ok(n) if n > 0 => {
                                    any_io = true;
                                    *last_seen = now;
                                    let framed = frame_peer_packet(peer_id, &buf[..n]);
                                    if pump_ws.send_binary(&framed).is_err() {
                                        pump_alive.store(false, Ordering::Relaxed);
                                        return;
                                    }
                                }
                                _ => break,
                            }
                        }
                    }
                    for pid in stale {
                        map.remove(&pid);
                    }
                }
                if !any_io {
                    thread::sleep(Duration::from_millis(2));
                }
            }
        });

    // Main loop receiving [peer_id:u32][datagram] from relay and forwarding to UdpGameServer
    const MAX_HOST_TUNNEL_PEERS: usize = 256;
    let mut frame = Vec::with_capacity(MAX_PACKET_BYTES + 8);
    while running.load(Ordering::Relaxed) && session_alive.load(Ordering::Relaxed) {
        match ws.recv_binary(&mut frame) {
            Ok(true) => {
                if let Some((peer_id, payload)) = unframe_peer_packet(&frame)
                    && let Ok(mut map) = peers.lock()
                {
                    if let Some(entry) = map.get_mut(&peer_id) {
                        entry.1 = Instant::now();
                        let _ = entry.0.send_to(payload, target_server);
                    } else if map.len() < MAX_HOST_TUNNEL_PEERS
                        && let Ok(s) = UdpSocket::bind("127.0.0.1:0")
                    {
                        let _ = s.set_nonblocking(true);
                        let _ = s.send_to(payload, target_server);
                        map.insert(peer_id, (s, Instant::now()));
                    }
                }
            }
            Ok(false) | Err(_) => break,
        }
    }

    session_alive.store(false, Ordering::Relaxed);
    ws.close();
    if let Ok(h) = pump_handle {
        let _ = h.join();
    }
}

/// Client-side tunnel bridge: opens an outbound WebSocket to the relay room and exposes a
/// local UDP loopback address (`127.0.0.1:<ephemeral>`) for `UdpGameClient::connect`.
pub struct TunnelClientBridge {
    local_addr: SocketAddr,
    running: Arc<AtomicBool>,
    ws: Arc<wsimpl::Ws>,
    threads: Vec<JoinHandle<()>>,
}

impl TunnelClientBridge {
    pub fn connect(relay_base: &str, room_code: &str) -> io::Result<Self> {
        let room = sanitize_room_code(room_code)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid tunnel room code"))?;
        let full_url = format!("{relay_base}?room={room}&role=client");
        let ws = Arc::new(wsimpl::Ws::connect(&full_url)?);

        let udp = UdpSocket::bind("127.0.0.1:0")?;
        let local_addr = udp.local_addr()?;
        udp.set_read_timeout(Some(Duration::from_millis(50)))?;
        let udp_tx = udp.try_clone()?;

        let running = Arc::new(AtomicBool::new(true));
        let client_peer: Arc<Mutex<Option<SocketAddr>>> = Arc::new(Mutex::new(None));

        // Thread 1: local UDP (from UdpGameClient) -> WebSocket binary frame
        let ws_up = ws.clone();
        let run_up = running.clone();
        let peer_up = client_peer.clone();
        let t_up = thread::Builder::new()
            .name("tunnel-client-up".into())
            .spawn(move || {
                let mut buf = vec![0u8; MAX_PACKET_BYTES];
                while run_up.load(Ordering::Relaxed) {
                    match udp.recv_from(&mut buf) {
                        Ok((n, src)) if n > 0 => {
                            if let Ok(mut guard) = peer_up.lock() {
                                *guard = Some(src);
                            }
                            if ws_up.send_binary(&buf[..n]).is_err() {
                                run_up.store(false, Ordering::Relaxed);
                                break;
                            }
                        }
                        Err(e)
                            if matches!(
                                e.kind(),
                                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                            ) => {}
                        Err(_) => break,
                        _ => {}
                    }
                }
            })?;

        // Thread 2: WebSocket binary frame -> local UDP (to UdpGameClient)
        let ws_dn = ws.clone();
        let run_dn = running.clone();
        let peer_dn = client_peer;
        let t_dn = thread::Builder::new()
            .name("tunnel-client-down".into())
            .spawn(move || {
                let mut frame = Vec::with_capacity(MAX_PACKET_BYTES + 8);
                while run_dn.load(Ordering::Relaxed) {
                    match ws_dn.recv_binary(&mut frame) {
                        Ok(true) if !frame.is_empty() => {
                            let target = peer_dn.lock().ok().and_then(|g| *g);
                            if let Some(addr) = target {
                                let _ = udp_tx.send_to(&frame, addr);
                            }
                        }
                        Ok(false) | Err(_) => {
                            run_dn.store(false, Ordering::Relaxed);
                            break;
                        }
                        _ => {}
                    }
                }
            })?;

        Ok(Self {
            local_addr,
            running,
            ws,
            threads: vec![t_up, t_dn],
        })
    }


    /// Loopback UDP address that `UdpGameClient::connect` should dial.
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }
}

impl Drop for TunnelClientBridge {
    fn drop(&mut self) {
        self.running.store(false, Ordering::Relaxed);
        self.ws.close();
        for h in self.threads.drain(..) {
            let _ = h.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn room_code_format_is_clean() {
        let code = generate_room_code();
        assert!(code.starts_with("A6-"));
        assert_eq!(code.len(), 9);
        assert_eq!(sanitize_room_code(&code).as_deref(), Some(code.as_str()));
    }

    #[test]
    fn parse_tunnel_target_distinguishes_ip_and_rooms() {
        assert_eq!(parse_tunnel_target("127.0.0.1:30120"), None);
        assert_eq!(parse_tunnel_target("192.168.1.5:30120"), None);
        assert_eq!(
            parse_tunnel_target("tunnel://a6-k7m4p2"),
            Some((DEFAULT_TUNNEL_BASE.to_owned(), "A6-K7M4P2".to_owned()))
        );
        assert_eq!(
            parse_tunnel_target("A6-K7M4P2"),
            Some((DEFAULT_TUNNEL_BASE.to_owned(), "A6-K7M4P2".to_owned()))
        );
        assert_eq!(
            parse_tunnel_target("tunnel://relay.example.com/VCPD-99"),
            Some((
                "wss://relay.example.com/api/tunnel/ws".to_owned(),
                "VCPD-99".to_owned()
            ))
        );
    }

    #[test]
    fn peer_framing_round_trips() {
        let payload = b"hello-onesync";
        let framed = frame_peer_packet(42, payload);
        assert_eq!(unframe_peer_packet(&framed), Some((42, payload.as_slice())));
        assert_eq!(unframe_peer_packet(&[0, 1, 2]), None);
    }

    #[test]
    fn ws_url_parser_handles_wss_and_ports() {
        let p = parse_ws_url("wss://audacity-bot.auda6.workers.dev/api/tunnel/ws?room=A6-1234").unwrap();
        assert!(p.secure);
        assert_eq!(p.host, "audacity-bot.auda6.workers.dev");
        assert_eq!(p.port, 443);
        assert_eq!(p.path, "/api/tunnel/ws?room=A6-1234");

        let p2 = parse_ws_url("ws://127.0.0.1:8787/api/tunnel/ws").unwrap();
        assert!(!p2.secure);
        assert_eq!(p2.host, "127.0.0.1");
        assert_eq!(p2.port, 8787);
    }
}
