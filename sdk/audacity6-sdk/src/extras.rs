//! High-level Multiplayer (`Net`), FiveM-style HTML Overlay (`Nui`), and Custom `Audio` APIs
//! for GTA VI Rust resources (`audacity6-sdk`).

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::net::SocketAddr;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use audacity6_net::{parse_tunnel_target, ClientEvent, TunnelClientBridge, UdpGameClient};
use audacity6_runtime::{trigger_event, EventPayload, PlayerId};
use serde_json::{json, Value};

use crate::client::ClientSyncApplier;
use crate::easy::{Player, Ui};
use crate::natives::entity;
use crate::runtime;
use crate::types::Vector3;

// ─── 1. Real UDP Multiplayer Client Bridge (`Net`) ───────────────────────────

struct NetState {
    client: Option<UdpGameClient>,
    tunnel: Option<TunnelClientBridge>,
    applier: ClientSyncApplier,
    radio_channel: u16,
    voice_seq: u32,
    last_heartbeat: Instant,
    last_report: Instant,
    started_at: Instant,
}

static NET_STATE: OnceLock<Mutex<NetState>> = OnceLock::new();

type Opened = Result<(UdpGameClient, Option<TunnelClientBridge>, String), String>;

/// The thread of a [`Net::connect_in_background`] still to be collected.
static PENDING_CONNECT: Mutex<Option<std::thread::JoinHandle<Opened>>> = Mutex::new(None);

fn net_state() -> &'static Mutex<NetState> {
    NET_STATE.get_or_init(|| {
        Mutex::new(NetState {
            client: None,
            tunnel: None,
            applier: ClientSyncApplier::new(0),
            radio_channel: 0,
            voice_seq: 0,
            last_heartbeat: Instant::now(),
            last_report: Instant::now(),
            started_at: Instant::now(),
        })
    })
}

/// Real UDP Multiplayer Client connecting your `.asi` resource to `audacity6-server`
/// (supports both direct `IP:Port` and zero-port-forwarding `tunnel://<ROOM>` codes).
pub struct Net;

impl Net {
    /// Connects to an `audacity6-server` endpoint (`"127.0.0.1:30120"` or `"tunnel://A6-XXXXXX"`).
    pub fn connect(server_addr: &str, player_name: &str, auth_token_hex: &str) -> Result<u32, String> {
        let (client, tunnel_bridge) = Self::open(server_addr, player_name, auth_token_hex)?;
        Ok(Self::adopt(client, tunnel_bridge, server_addr))
    }

    /// [`Net::connect`] on a thread of its own: the handshake waits up to
    /// 3 s (6 s through a tunnel), which on the script thread freezes the
    /// game. `false` when a connect is already under way. Collect the result
    /// on the script thread with [`Net::finish_connect`].
    pub fn connect_in_background(server_addr: &str, player_name: &str, auth_token_hex: &str) -> bool {
        let mut pending = PENDING_CONNECT.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if pending.is_some() {
            return false;
        }
        let (server, name, token) = (server_addr.to_owned(), player_name.to_owned(), auth_token_hex.to_owned());
        let spawned = std::thread::Builder::new().name("mp connect".into()).spawn(move || {
            Self::open(&server, &name, &token).map(|(client, bridge)| (client, bridge, server))
        });
        match spawned {
            Ok(handle) => {
                *pending = Some(handle);
                true
            }
            Err(_) => false,
        }
    }

    /// Whether a background connect is under way.
    pub fn is_connecting() -> bool {
        PENDING_CONNECT
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .is_some_and(|handle| !handle.is_finished())
    }

    /// The result of [`Net::connect_in_background`] once its thread is done
    /// (the player id, or why not); `None` while it runs or when none was
    /// started. Call it from the script thread.
    pub fn finish_connect() -> Option<Result<u32, String>> {
        let handle = {
            let mut pending = PENDING_CONNECT.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if !pending.as_ref()?.is_finished() {
                return None;
            }
            pending.take()?
        };
        Some(match handle.join() {
            Ok(Ok((client, bridge, server))) => Ok(Self::adopt(client, bridge, &server)),
            Ok(Err(why)) => Err(why),
            Err(_) => Err("the connect thread panicked".to_owned()),
        })
    }

    /// The network half of a connect: the tunnel and the handshake.
    fn open(
        server_addr: &str,
        player_name: &str,
        auth_token_hex: &str,
    ) -> Result<(UdpGameClient, Option<TunnelClientBridge>), String> {
        let (addr, tunnel_bridge, timeout): (SocketAddr, Option<TunnelClientBridge>, Duration) =
            if let Some((relay_url, room)) = parse_tunnel_target(server_addr) {
                runtime::log_line(&format!(
                    "[Net] Opening WebSocket tunnel to room '{room}' via {relay_url}..."
                ));
                let bridge = TunnelClientBridge::connect(&relay_url, &room)
                    .map_err(|e| format!("tunnel connect failed ({room}): {e}"))?;
                let local = bridge.local_addr();
                (local, Some(bridge), Duration::from_secs(6))
            } else {
                let direct: SocketAddr = server_addr
                    .parse()
                    .map_err(|e| format!("invalid address '{server_addr}': {e}"))?;
                (direct, None, Duration::from_secs(3))
            };
        let client = UdpGameClient::connect(
            addr,
            player_name,
            &format!("license:{player_name}"),
            runtime::game_version(),
            auth_token_hex,
            timeout,
        )
        .map_err(|e| format!("{e}"))?;
        Ok((client, tunnel_bridge))
    }

    /// The game half of a connect, on the script thread: the client becomes
    /// the session's and the local player its avatar.
    fn adopt(client: UdpGameClient, tunnel_bridge: Option<TunnelClientBridge>, server_addr: &str) -> u32 {
        let pid = client.player_id;
        let avatar_net_id = client.avatar_net_id;
        let sname = client.server_name.clone();
        if let Ok(mut guard) = net_state().lock() {
            guard.applier.clear_remote_replicas();
            guard.applier = ClientSyncApplier::new(pid);
            if let Some(me) = Player::me() {
                guard.applier.bind_local_avatar(avatar_net_id, me.ped());
            }
            guard.client = Some(client);
            guard.tunnel = tunnel_bridge;
            guard.last_heartbeat = Instant::now();
            guard.last_report = Instant::now();
        }
        runtime::log_line(&format!(
            "[Net] Connected to '{sname}' ({server_addr}) as Player #{pid}!"
        ));
        runtime::show_notification(&format!("Online: {sname} (Player #{pid})"));
        pid
    }

    /// Returns `true` while connected to a multiplayer server.
    pub fn is_connected() -> bool {
        net_state()
            .lock()
            .ok()
            .and_then(|g| g.client.as_ref().map(|_| ()))
            .is_some()
    }

    /// Returns the assigned multiplayer `player_id`, if connected.
    pub fn player_id() -> Option<u32> {
        net_state()
            .lock()
            .ok()
            .and_then(|g| g.client.as_ref().map(|c| c.player_id))
    }

    /// Sends a real UDP FiveM-style NetEvent (`PacketKind::NetEvent`) to `audacity6-server`.
    pub fn send_event(name: &str, data: Value) -> bool {
        if let Ok(mut guard) = net_state().lock()
            && let Some(client) = guard.client.as_mut()
        {
            return client
                .send_server_event(name, EventPayload::from_values(vec![data]))
                .is_ok();
        }
        false
    }

    /// Sends a server console/chat command (e.g. `"say hello"`) over UDP.
    pub fn send_command(cmd: &str) -> bool {
        if let Ok(mut guard) = net_state().lock()
            && let Some(client) = guard.client.as_mut()
        {
            return client.send_command(cmd).is_ok();
        }
        false
    }

    /// Sets the active voice radio channel (`0` = proximity voice only, `1` = VCPD, `2` = Crew, `3` = Race).
    pub fn set_radio_channel(channel: u16) {
        if let Ok(mut guard) = net_state().lock() {
            guard.radio_channel = channel;
        }
        let label = match channel {
            0 => "Proximity Only",
            1 => "Ch 1 (VCPD)",
            2 => "Ch 2 (Crew)",
            3 => "Ch 3 (Race)",
            _ => "Custom Radio",
        };
        runtime::show_notification(&format!("Voice Radio: {label}"));
    }

    /// Returns the currently selected voice radio channel.
    pub fn radio_channel() -> u16 {
        net_state().lock().map(|g| g.radio_channel).unwrap_or(0)
    }

    /// Sends an Opus voice frame over UDP using the active radio channel.
    pub fn send_voice_frame(opus_frame: Vec<u8>) -> bool {
        if let Ok(mut guard) = net_state().lock() {
            let ch = (guard.radio_channel > 0).then_some(u32::from(guard.radio_channel));
            guard.voice_seq = guard.voice_seq.wrapping_add(1);
            let seq = guard.voice_seq;
            if let Some(client) = guard.client.as_mut() {
                return client.send_voice(seq, opus_frame, ch).is_ok();
            }
        }
        false
    }

    /// Polls incoming UDP packets, uploads our own live player/owned-entity transforms at 20 Hz,
    /// applies remote entity sync batches, sends heartbeats, and dispatches incoming server
    /// `NetEvent`s directly to `add_event_handler(...)`.
    pub fn poll_and_sync(me: Player) -> Vec<ClientEvent> {
        let mut out = Vec::new();
        if let Ok(mut guard) = net_state().lock() {
            let Some(avatar_net_id) = guard.client.as_ref().map(|c| c.avatar_net_id) else {
                return out;
            };
            // Always keep our local player avatar bound to the active player ped
            if guard.applier.local_entity(avatar_net_id) != Some(me.ped()) {
                guard.applier.bind_local_avatar(avatar_net_id, me.ped());
            }

            let uptime_ms = guard.started_at.elapsed().as_millis() as u64;
            let need_hb = guard.last_heartbeat.elapsed() >= Duration::from_secs(2);
            let report_elapsed = guard.last_report.elapsed();
            let need_report = report_elapsed >= Duration::from_millis(50);

            let reports = if need_report {
                guard.last_report = Instant::now();
                guard.applier.collect_owned_reports(report_elapsed.as_secs_f32())
            } else {
                Vec::new()
            };

            let events = if let Some(client) = guard.client.as_mut() {
                if need_hb {
                    let _ = client.send_heartbeat(uptime_ms);
                }
                if !reports.is_empty() {
                    let _ = client.send_reports(reports);
                }
                client.poll()
            } else {
                return out;
            };
            if need_hb {
                guard.last_heartbeat = Instant::now();
            }
            let mut disconnected = false;
            for ev in events {
                match &ev {
                    ClientEvent::Sync(ops) => {
                        guard.applier.apply_batch(ops);
                    }
                    ClientEvent::NetEvent { name, payload } => {
                        let _ = trigger_event(name, PlayerId::Server, payload);
                    }
                    ClientEvent::Disconnected(reason) => {
                        runtime::log_line(&format!("[Net] Disconnected: {reason}"));
                        runtime::show_notification(&format!("MP Disconnected: {reason}"));
                        disconnected = true;
                    }
                    _ => {}
                }
                out.push(ev);
            }
            if disconnected {
                guard.applier.clear_remote_replicas();
                guard.client = None;
                guard.tunnel = None;
            } else {
                guard.applier.tick_interpolation();
            }
        }
        out
    }

    /// Returns the number of remote players currently spawned around us.
    pub fn remote_player_count() -> usize {
        net_state()
            .lock()
            .ok()
            .map(|g| g.applier.remote_players().len())
            .unwrap_or(0)
    }

    /// Draws floating 3D nametags above every currently synced remote player.
    pub fn draw_nametags() {
        let remotes = net_state()
            .lock()
            .ok()
            .map(|g| g.applier.remote_players())
            .unwrap_or_default();
        for (_net_id, ent, label) in remotes {
            if !entity::does_entity_exist(ent) {
                continue;
            }
            let p = entity::get_entity_coords(ent, false);
            let tag_pos = Vector3::new(p.x, p.y, p.z + 1.15);
            Ui::draw_text_3d(tag_pos, &label, 0.022, 0x00F0_FFFF);
        }
    }

    /// Disconnects the UDP client cleanly and despawns all remote replicas.
    pub fn disconnect() {
        if let Ok(mut guard) = net_state().lock() {
            guard.applier.clear_remote_replicas();
            guard.client = None;
            guard.tunnel = None;
        }
        runtime::log_line("[Net] Disconnected from multiplayer server.");
        runtime::show_notification("Multiplayer disconnected");
    }
}

// ─── 2. FiveM-Style HTML/CSS/JS NUI Overlay Bridge (`Nui`) ──────────────────

const NUI_OUTBOX: &str = "mods\\nui_outbox.jsonl";
const NUI_INBOX: &str = "mods\\nui_inbox.jsonl";

static NUI_INBOX_OFFSET: OnceLock<Mutex<u64>> = OnceLock::new();

fn append_nui_cmd(val: Value) {
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(NUI_OUTBOX) {
        let _ = writeln!(f, "{}", val);
    }
}

/// FiveM-style HTML/CSS/JS Browser Overlay (`SendNUIMessage` + `RegisterNUICallback`).
/// Pairs with `Start_NuiHost.bat` (`Audacity6/tools/NuiHost.ps1`).
pub struct Nui;

impl Nui {
    /// Opens an HTML/CSS/JS page (file path or URL) in the NUI overlay window.
    pub fn open(html_path_or_url: &str) {
        append_nui_cmd(json!({
            "cmd": "open",
            "url": html_path_or_url,
        }));
    }

    /// Sends a JSON message to JavaScript (`window.addEventListener('message', e => ...)`),
    /// matching FiveM's `SendNUIMessage`.
    pub fn send_message(data: Value) {
        append_nui_cmd(json!({
            "cmd": "message",
            "data": data,
        }));
    }

    /// Toggles interactive focus (`true` = clickable HTML UI, `false` = click-through HUD).
    pub fn set_focus(focused: bool) {
        append_nui_cmd(json!({
            "cmd": "focus",
            "focused": focused,
        }));
    }

    /// Hides/closes the NUI overlay.
    pub fn close() {
        append_nui_cmd(json!({ "cmd": "close" }));
    }

    /// Polls any callbacks sent from JavaScript (`window.nuiCallback(name, data)`).
    pub fn poll_callbacks() -> Vec<(String, Value)> {
        let mut out = Vec::new();
        let lock = NUI_INBOX_OFFSET.get_or_init(|| Mutex::new(0));
        let Ok(mut offset) = lock.lock() else {
            return out;
        };
        let Ok(bytes) = fs::read(NUI_INBOX) else {
            return out;
        };
        if (bytes.len() as u64) < *offset {
            *offset = 0;
        }
        let start = *offset as usize;
        if start >= bytes.len() {
            return out;
        }
        let slice = String::from_utf8_lossy(&bytes[start..]);
        for line in slice.lines() {
            if let Ok(v) = serde_json::from_str::<Value>(line)
                && let Some(name) = v.get("name").and_then(|n| n.as_str())
            {
                let data = v.get("data").cloned().unwrap_or(Value::Null);
                out.push((name.to_owned(), data));
            }
        }
        *offset = bytes.len() as u64;
        out
    }
}

// ─── 3. Custom Audio / Music / Radio Player (`Audio`) ───────────────────────

#[cfg(windows)]
#[link(name = "winmm")]
unsafe extern "system" {
    fn PlaySoundW(psz_sound: *const u16, hmod: *mut core::ffi::c_void, fdw_sound: u32) -> i32;
    fn mciSendStringW(
        lpsz_command: *const u16,
        lpsz_return_string: *mut u16,
        cch_return: u32,
        hwnd_callback: *mut core::ffi::c_void,
    ) -> u32;
}

#[cfg(windows)]
fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Custom `.wav` SFX & `.mp3`/stream music playback using native Windows `winmm.dll`
/// (zero external dependencies).
pub struct Audio;

impl Audio {
    /// Plays a `.wav` sound effect asynchronously without blocking the game thread.
    pub fn play_sfx(wav_path: &str) -> bool {
        #[cfg(windows)]
        {
            const SND_ASYNC: u32 = 0x0001;
            const SND_FILENAME: u32 = 0x0002_0000;
            const SND_NODEFAULT: u32 = 0x0002;
            let wide = to_wide(wav_path);
            unsafe { PlaySoundW(wide.as_ptr(), std::ptr::null_mut(), SND_ASYNC | SND_FILENAME | SND_NODEFAULT) != 0 }
        }
        #[cfg(not(windows))]
        {
            let _ = wav_path;
            false
        }
    }

    /// Plays a custom `.mp3` / `.wav` music track (optionally looping) via Windows MCI.
    pub fn play_music(path: &str, repeat: bool) -> bool {
        #[cfg(windows)]
        {
            Self::stop_music();
            let open_cmd = to_wide(&format!("open \"{}\" type mpegvideo alias aud6_bgm", path));
            let play_cmd = to_wide(if repeat {
                "play aud6_bgm repeat"
            } else {
                "play aud6_bgm"
            });
            unsafe {
                if mciSendStringW(open_cmd.as_ptr(), std::ptr::null_mut(), 0, std::ptr::null_mut()) != 0 {
                    return false;
                }
                mciSendStringW(play_cmd.as_ptr(), std::ptr::null_mut(), 0, std::ptr::null_mut()) == 0
            }
        }
        #[cfg(not(windows))]
        {
            let _ = (path, repeat);
            false
        }
    }

    /// Sets custom music volume (`0` = mute, `100` = max).
    pub fn set_volume(percent: u32) {
        #[cfg(windows)]
        {
            let vol = (percent.min(100)) * 10; // MCI uses 0..1000
            let cmd = to_wide(&format!("setaudio aud6_bgm volume to {vol}"));
            unsafe {
                mciSendStringW(cmd.as_ptr(), std::ptr::null_mut(), 0, std::ptr::null_mut());
            }
        }
        #[cfg(not(windows))]
        {
            let _ = percent;
        }
    }

    /// Stops currently playing custom music.
    pub fn stop_music() {
        #[cfg(windows)]
        {
            let stop_cmd = to_wide("stop aud6_bgm");
            let close_cmd = to_wide("close aud6_bgm");
            unsafe {
                mciSendStringW(stop_cmd.as_ptr(), std::ptr::null_mut(), 0, std::ptr::null_mut());
                mciSendStringW(close_cmd.as_ptr(), std::ptr::null_mut(), 0, std::ptr::null_mut());
            }
        }
    }
}
