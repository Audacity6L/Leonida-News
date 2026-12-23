//! Non-blocking UDP server and client transports connecting [`ServerWorld`] and
//! [`ServerRuntime`] to live GTA VI clients.

use std::collections::{HashMap, VecDeque};
use std::io;
use std::net::{SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

use audacity6_runtime::{
    execute_command, register_player, trigger_event, ClientEntityReport, EventPayload, NetId,
    PlayerId, PlayerInfo, ServerRuntime, ServerWorld, SyncOp,
};
use audacity6_types::{vec3, Entity, ModelKey, Vector3};

use crate::protocol::{PacketEnvelope, PacketKind, MAX_PACKET_BYTES};
use crate::reliable::{split_by_size, ReliableLane, DATAGRAM_BUDGET};
use crate::security::{AcePermissions, AuthPolicy, EventGuard, RateLimitConfig, RateLimiter};
use crate::voice::{VoiceConfig, VoiceRelay};

/// Configuration for [`UdpGameServer`].
#[derive(Clone, Debug)]
pub struct ServerNetworkConfig {
    pub server_name: String,
    pub max_players: usize,
    pub tick_rate_hz: u16,
    pub client_timeout_ms: u64,
    pub default_spawn: Vector3,
    pub default_player_model: ModelKey,
    pub auth_policy: AuthPolicy,
    pub rate_limits: RateLimitConfig,
    pub event_guard: EventGuard,
    pub voice_config: VoiceConfig,
}

impl Default for ServerNetworkConfig {
    fn default() -> Self {
        Self {
            server_name: "Audacity6 Dedicated Server".to_owned(),
            max_players: 100,
            tick_rate_hz: 20,
            client_timeout_ms: 15_000,
            default_spawn: vec3(0.0, 0.0, 22.0),
            default_player_model: 0x1000_0001,
            auth_policy: AuthPolicy::default(),
            rate_limits: RateLimitConfig::default(),
            event_guard: EventGuard::default(),
            voice_config: VoiceConfig::default(),
        }
    }
}

#[derive(Debug)]
struct ConnectedPeer {
    player_id: u32,
    addr: SocketAddr,
    name: String,
    license_id: String,
    avatar_net_id: NetId,
    last_seen_ms: u64,
    send_seq: u64,
    recv_seq: u64,
    /// Newest envelope seq of an unreliable datagram handled (older ones are stale).
    last_unrel_seq: u64,
    lane: ReliableLane,
    limiter: RateLimiter,
}

/// Envelope overhead kept free of the datagram budget when splitting batches.
const ENVELOPE_SLACK: usize = 160;

/// Whether `kind` must arrive: it rides the reliable lane.
fn rides_reliable(kind: &PacketKind) -> bool {
    matches!(
        kind,
        PacketKind::NetEvent { .. } | PacketKind::Command { .. } | PacketKind::Disconnect { .. }
    )
}

/// A transform-only update is superseded by the next one; anything else must arrive.
fn sync_op_reliable(op: &SyncOp) -> bool {
    !matches!(
        op,
        SyncOp::Update {
            flags: None,
            data: None,
            owner: None,
            ..
        }
    )
}

/// Splits `ops` into datagram-sized batches: `(reliable, batch)`.
fn sync_batches(ops: Vec<SyncOp>) -> Vec<(bool, Vec<SyncOp>)> {
    let (rel, unrel): (Vec<SyncOp>, Vec<SyncOp>) = ops.into_iter().partition(sync_op_reliable);
    let size = |run: &[SyncOp]| serde_json::to_vec(run).map_or(usize::MAX, |b| b.len());
    let budget = DATAGRAM_BUDGET - ENVELOPE_SLACK;
    let mut out = Vec::new();
    for (flag, list) in [(true, rel), (false, unrel)] {
        if list.is_empty() {
            continue;
        }
        for run in split_by_size(&list, budget, size) {
            out.push((flag, run));
        }
    }
    out
}

/// Encodes one envelope, filling in the reliable ack, and sends it.
fn send_envelope(
    socket: &UdpSocket,
    addr: SocketAddr,
    seq: u64,
    ack: u64,
    lane: &mut ReliableLane,
    rel: Option<u32>,
    kind: PacketKind,
) {
    let (rack, rmask) = lane.ack_header();
    let mut env = PacketEnvelope::new(seq, ack, kind);
    env.rel = rel;
    env.rack = rack;
    env.rmask = rmask;
    if env.encode().is_ok_and(|bytes| socket.send_to(&bytes, addr).is_ok()) {
        lane.ack_sent();
    }
}

/// Non-blocking UDP multiplayer server driving [`ServerWorld`] + [`ServerRuntime`].
pub struct UdpGameServer {
    socket: UdpSocket,
    config: ServerNetworkConfig,
    start_instant: Instant,
    next_player_id: u32,
    peers_by_id: HashMap<u32, ConnectedPeer>,
    id_by_addr: HashMap<SocketAddr, u32>,
    ace: AcePermissions,
    voice: VoiceRelay,
    restricted_commands: HashMap<String, String>,
    recv_buf: Vec<u8>,
    guard: GuardCounts,
}

/// Traffic that should not happen from real players: undecodable datagrams and
/// refused joins. Reported at most every 10 s, without names or addresses, under
/// the `a6guard` target so a host-side watcher can raise an alarm.
#[derive(Default)]
struct GuardCounts {
    junk: u32,
    rejected: u32,
    last_reason: &'static str,
    last_report_ms: u64,
}

impl UdpGameServer {
    /// Binds a non-blocking UDP socket on `bind_addr` (e.g. `"0.0.0.0:30120"`).
    pub fn bind(bind_addr: &str, config: ServerNetworkConfig) -> io::Result<Self> {
        let socket = UdpSocket::bind(bind_addr)?;
        socket.set_nonblocking(true)?;
        let voice = VoiceRelay::new(config.voice_config);
        Ok(Self {
            socket,
            config,
            start_instant: Instant::now(),
            next_player_id: 1,
            peers_by_id: HashMap::with_capacity(128),
            id_by_addr: HashMap::with_capacity(128),
            ace: AcePermissions::new(),
            voice,
            restricted_commands: HashMap::new(),
            recv_buf: vec![0u8; MAX_PACKET_BYTES],
            guard: GuardCounts::default(),
        })
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.socket.local_addr()
    }

    pub fn ace_mut(&mut self) -> &mut AcePermissions {
        &mut self.ace
    }

    pub fn voice_mut(&mut self) -> &mut VoiceRelay {
        &mut self.voice
    }

    /// Requires `ace_perm` before a player can run `command_name` remotely.
    pub fn restrict_command(&mut self, command_name: impl Into<String>, ace_perm: impl Into<String>) {
        self.restricted_commands
            .insert(command_name.into().to_ascii_lowercase(), ace_perm.into());
    }

    pub fn uptime_ms(&self) -> u64 {
        self.start_instant.elapsed().as_millis() as u64
    }

    pub fn connected_count(&self) -> usize {
        self.peers_by_id.len()
    }

    fn send_to_addr(&self, addr: SocketAddr, seq: u64, ack: u64, kind: PacketKind) {
        if let Ok(bytes) = PacketEnvelope::new(seq, ack, kind).encode() {
            let _ = self.socket.send_to(&bytes, addr);
        }
    }

    /// Sends `kind` now, or queues it on the reliable lane ([`rides_reliable`]).
    fn send_to_player(&mut self, player_id: u32, kind: PacketKind) {
        if let Some(peer) = self.peers_by_id.get_mut(&player_id) {
            if rides_reliable(&kind) {
                peer.lane.queue(kind);
                return;
            }
            peer.send_seq += 1;
            send_envelope(&self.socket, peer.addr, peer.send_seq, peer.recv_seq, &mut peer.lane, None, kind);
        }
    }

    /// Sends one replication batch per datagram budget, reliable ops on the lane.
    fn send_sync(&mut self, player_id: u32, ops: Vec<SyncOp>) {
        let Some(peer) = self.peers_by_id.get_mut(&player_id) else {
            return;
        };
        for (reliable, run) in sync_batches(ops) {
            if reliable {
                peer.lane.queue(PacketKind::SyncBatch(run));
            } else {
                peer.send_seq += 1;
                send_envelope(
                    &self.socket,
                    peer.addr,
                    peer.send_seq,
                    peer.recv_seq,
                    &mut peer.lane,
                    None,
                    PacketKind::SyncBatch(run),
                );
            }
        }
    }

    /// (Re)sends due reliable items and owed acks to every peer.
    fn flush_reliable(&mut self) {
        let now = Instant::now();
        for peer in self.peers_by_id.values_mut() {
            let due = peer.lane.due(now);
            let sent_any = !due.is_empty();
            for (rel, kind) in due {
                peer.send_seq += 1;
                send_envelope(&self.socket, peer.addr, peer.send_seq, peer.recv_seq, &mut peer.lane, Some(rel), kind);
            }
            if !sent_any && peer.lane.ack_owed() {
                peer.send_seq += 1;
                send_envelope(&self.socket, peer.addr, peer.send_seq, peer.recv_seq, &mut peer.lane, None, PacketKind::Ack);
            }
        }
    }

    /// Pumps incoming UDP datagrams, advances [`ServerWorld::step_sync`], flushes
    /// `OutboundNetEvent`s, and evicts timed-out peers.
    fn report_guard(&mut self, now_ms: u64) {
        let g = &mut self.guard;
        if (g.junk > 0 || g.rejected > 0) && now_ms.saturating_sub(g.last_report_ms) >= 10_000 {
            tracing::warn!(
                target: "a6guard",
                junk = g.junk,
                rejected = g.rejected,
                last_reason = g.last_reason,
                "suspicious traffic"
            );
            g.junk = 0;
            g.rejected = 0;
            g.last_report_ms = now_ms;
        }
    }

    fn reject(&mut self, src: SocketAddr, ack: u64, reason: &'static str) {
        self.guard.rejected += 1;
        self.guard.last_reason = reason;
        self.send_to_addr(src, 1, ack, PacketKind::AuthReject { reason: reason.into() });
    }

    pub fn tick(&mut self, world: &mut ServerWorld) {
        let now_ms = self.uptime_ms();

        loop {
            match self.socket.recv_from(&mut self.recv_buf) {
                Ok((len, src)) => {
                    let bytes = self.recv_buf[..len].to_vec();
                    self.handle_datagram(src, &bytes, now_ms, world);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => break,
            }
        }
        self.report_guard(now_ms);

        // Evict timed-out players
        let timed_out: Vec<u32> = self
            .peers_by_id
            .iter()
            .filter(|(_, p)| now_ms.saturating_sub(p.last_seen_ms) > self.config.client_timeout_ms)
            .map(|(&id, _)| id)
            .collect();
        for pid in timed_out {
            self.disconnect_player(pid, "timed out", world);
        }

        // Flush FiveM TriggerClientEvent queue from ServerRuntime
        for ev in ServerRuntime::global().drain_outbound_events() {
            let kind = PacketKind::NetEvent {
                name: ev.name,
                payload: ev.payload,
            };
            match ev.target {
                PlayerId::All => {
                    let all_ids: Vec<u32> = self.peers_by_id.keys().copied().collect();
                    for pid in all_ids {
                        self.send_to_player(pid, kind.clone());
                    }
                }
                PlayerId::Client(pid) => self.send_to_player(pid, kind),
                PlayerId::Server => {}
            }
        }

        // Spatial AOI + delta replication tick
        for batch in world.step_sync(now_ms) {
            self.send_sync(batch.player_id, batch.ops);
        }

        self.flush_reliable();
    }

    pub fn disconnect_player(&mut self, player_id: u32, reason: &str, world: &mut ServerWorld) {
        if let Some(peer) = self.peers_by_id.remove(&player_id) {
            self.id_by_addr.remove(&peer.addr);
            self.voice.remove_player(player_id);
            world.remove_player(player_id);
            let _ = audacity6_runtime::drop_player(player_id, reason);
            // The peer is gone with its lane: say it three times instead.
            for n in 1..=3 {
                self.send_to_addr(
                    peer.addr,
                    peer.send_seq + n,
                    peer.recv_seq,
                    PacketKind::Disconnect {
                        reason: reason.to_owned(),
                    },
                );
            }
            tracing::info!(player_id, name = %peer.name, reason, "player disconnected");
        }
    }

    fn handle_datagram(&mut self, src: SocketAddr, bytes: &[u8], now_ms: u64, world: &mut ServerWorld) {
        let Some(env) = PacketEnvelope::decode(bytes) else {
            self.guard.junk += 1;
            return;
        };

        if let Some(&pid) = self.id_by_addr.get(&src) {
            let allowed = {
                let peer = self.peers_by_id.get_mut(&pid).expect("peer map consistent");
                peer.last_seen_ms = now_ms;
                peer.recv_seq = peer.recv_seq.max(env.seq);
                peer.limiter.allow_packet(now_ms, bytes.len(), self.config.rate_limits)
            };
            if !allowed {
                let violations = self.peers_by_id.get(&pid).map(|p| p.limiter.violations()).unwrap_or(0);
                if violations >= 10 {
                    self.disconnect_player(pid, "rate limit exceeded", world);
                }
                return;
            }
            let kinds = {
                let peer = self.peers_by_id.get_mut(&pid).expect("peer map consistent");
                peer.lane.on_ack(env.rack, env.rmask, Instant::now());
                match env.rel {
                    Some(rel) => peer.lane.on_receive(rel, env.kind),
                    None if env.seq <= peer.last_unrel_seq && !matches!(env.kind, PacketKind::AuthHello { .. }) => {
                        Vec::new()
                    }
                    None => {
                        peer.last_unrel_seq = env.seq;
                        vec![env.kind]
                    }
                }
            };
            for kind in kinds {
                if let PacketKind::AuthHello { .. } = kind {
                    // Our accept was lost: the client says hello again.
                    self.resend_accept(pid, src);
                    continue;
                }
                self.handle_authenticated_packet(pid, kind, now_ms, world);
            }
        } else if let PacketKind::AuthHello {
            player_name,
            license_id,
            build_version: _,
            auth_token_hex,
        } = env.kind
        {
            if self.peers_by_id.len() >= self.config.max_players {
                self.send_to_addr(
                    src,
                    1,
                    env.seq,
                    PacketKind::AuthReject {
                        reason: "server full".into(),
                    },
                );
                return;
            }
            if player_name.chars().any(char::is_control) || license_id.chars().any(char::is_control) {
                self.reject(src, env.seq, "invalid characters in identity");
                return;
            }
            let discord_id = match self
                .config
                .auth_policy
                .verify(&player_name, &license_id, &auth_token_hex)
            {
                Ok(id) => id,
                Err(why) => {
                    self.reject(src, env.seq, why);
                    return;
                }
            };
            let pid = self.next_player_id;
            self.next_player_id += 1;
            let avatar_net_id = world.add_player(
                pid,
                player_name.clone(),
                self.config.default_player_model,
                self.config.default_spawn,
                0,
            );
            register_player(PlayerInfo {
                id: pid,
                name: player_name.clone(),
                ped: Entity::from_cells(avatar_net_id.0, u64::from(pid)),
                identifiers: std::iter::once(license_id.clone())
                    .chain(discord_id.map(|id| format!("discord:{id}")))
                    .collect(),
                ping_ms: 0,
            });
            self.id_by_addr.insert(src, pid);
            self.peers_by_id.insert(
                pid,
                ConnectedPeer {
                    player_id: pid,
                    addr: src,
                    name: player_name.clone(),
                    license_id,
                    avatar_net_id,
                    last_seen_ms: now_ms,
                    send_seq: 1,
                    recv_seq: env.seq,
                    last_unrel_seq: env.seq,
                    lane: ReliableLane::new(),
                    limiter: RateLimiter::new(now_ms),
                },
            );
            self.send_to_addr(
                src,
                1,
                env.seq,
                PacketKind::AuthAccept {
                    player_id: pid,
                    avatar_net_id,
                    tick_rate_hz: self.config.tick_rate_hz,
                    server_name: self.config.server_name.clone(),
                },
            );
            trigger_event(
                "playerJoining",
                PlayerId::Client(pid),
                &EventPayload::from_values(vec![serde_json::Value::String(player_name)]),
            );
        }
    }

    fn resend_accept(&mut self, pid: u32, addr: SocketAddr) {
        let Some(peer) = self.peers_by_id.get(&pid) else {
            return;
        };
        let (avatar_net_id, recv_seq) = (peer.avatar_net_id, peer.recv_seq);
        self.send_to_addr(
            addr,
            1,
            recv_seq,
            PacketKind::AuthAccept {
                player_id: pid,
                avatar_net_id,
                tick_rate_hz: self.config.tick_rate_hz,
                server_name: self.config.server_name.clone(),
            },
        );
    }

    fn handle_authenticated_packet(
        &mut self,
        pid: u32,
        kind: PacketKind,
        now_ms: u64,
        world: &mut ServerWorld,
    ) {
        match kind {
            PacketKind::Heartbeat { timestamp_ms } => {
                self.send_to_player(
                    pid,
                    PacketKind::HeartbeatAck {
                        server_time_ms: now_ms,
                        echo_ms: timestamp_ms,
                    },
                );
            }
            PacketKind::ClientReports(reports) => {
                for r in reports.iter().take(64) {
                    let _ = world.apply_client_report(pid, r);
                }
            }
            PacketKind::NetEvent { name, payload } => {
                let event_ok = self
                    .peers_by_id
                    .get_mut(&pid)
                    .is_some_and(|p| p.limiter.allow_event(now_ms, self.config.rate_limits));
                if event_ok && self.config.event_guard.validate(&name, &payload) {
                    trigger_event(&name, PlayerId::Client(pid), &payload);
                }
            }
            PacketKind::Command { line } => {
                if line.len() > 256 || line.chars().any(char::is_control) {
                    return;
                }
                let cmd_rate_ok = self
                    .peers_by_id
                    .get_mut(&pid)
                    .is_some_and(|p| p.limiter.allow_event(now_ms, self.config.rate_limits));
                if !cmd_rate_ok {
                    return;
                }
                let cmd_name = line.split_whitespace().next().unwrap_or("").to_ascii_lowercase();
                if let Some(perm) = self.restricted_commands.get(&cmd_name) {
                    let license = self
                        .peers_by_id
                        .get(&pid)
                        .map(|p| p.license_id.as_str())
                        .unwrap_or("");
                    if !self.ace.is_allowed(license, perm) {
                        return;
                    }
                }
                let _ = execute_command(PlayerId::Client(pid), &line);
            }
            PacketKind::VoiceFrame {
                sequence,
                opus_frame,
                radio_channel,
                ..
            } => {
                let Some(sender_ent) = self
                    .peers_by_id
                    .get(&pid)
                    .and_then(|p| world.entity(p.avatar_net_id))
                else {
                    return;
                };
                let sender_pos = sender_ent.transform.position;
                let sender_bucket = sender_ent.bucket;
                let listeners: Vec<(u32, Vector3, u32)> = self
                    .peers_by_id
                    .values()
                    .filter_map(|peer| {
                        world
                            .entity(peer.avatar_net_id)
                            .map(|e| (peer.player_id, e.transform.position, e.bucket))
                    })
                    .collect();
                let targets = self.voice.route_targets(
                    pid,
                    sender_pos,
                    sender_bucket,
                    radio_channel,
                    opus_frame.len(),
                    listeners.into_iter(),
                );
                let pkt = PacketKind::VoiceFrame {
                    sender_id: pid,
                    sequence,
                    opus_frame,
                    radio_channel,
                };
                for target_pid in targets {
                    self.send_to_player(target_pid, pkt.clone());
                }
            }
            PacketKind::Disconnect { reason } => {
                self.disconnect_player(pid, &reason, world);
            }
            _ => {}
        }
    }
}

/// High-level events emitted to the client game loop by [`UdpGameClient::poll`].
#[derive(Clone, Debug)]
pub enum ClientEvent {
    Sync(Vec<SyncOp>),
    NetEvent { name: String, payload: EventPayload },
    Voice { sender_id: u32, sequence: u32, opus_frame: Vec<u8>, radio_channel: Option<u32> },
    Disconnected(String),
}

/// Heartbeat interval of [`UdpGameClient::poll`].
const HEARTBEAT_EVERY: Duration = Duration::from_secs(1);
/// Hello resend interval while connecting.
const HELLO_EVERY: Duration = Duration::from_millis(250);

/// Server-clock estimate from heartbeat round trips (the quickest of the last 8).
#[derive(Debug, Default)]
struct ClockEstimate {
    /// `(round trip ms, server ms - local ms at the reply, less half the trip)`.
    samples: VecDeque<(u64, i64)>,
    /// Timestamps of our own heartbeats still unanswered.
    sent: VecDeque<u64>,
}

impl ClockEstimate {
    fn note_sent(&mut self, local_ms: u64) {
        if self.sent.len() >= 8 {
            self.sent.pop_front();
        }
        self.sent.push_back(local_ms);
    }

    /// Takes a reply; ignores echoes of heartbeats another caller sent.
    fn on_reply(&mut self, echo_ms: u64, server_ms: u64, local_now_ms: u64) {
        let Some(i) = self.sent.iter().position(|&t| t == echo_ms) else {
            return;
        };
        self.sent.remove(i);
        let rtt = local_now_ms.saturating_sub(echo_ms);
        let offset = server_ms as i64 + (rtt / 2) as i64 - local_now_ms as i64;
        if self.samples.len() >= 8 {
            self.samples.pop_front();
        }
        self.samples.push_back((rtt, offset));
    }

    fn best(&self) -> Option<(u64, i64)> {
        self.samples.iter().min_by_key(|(rtt, _)| *rtt).copied()
    }
}

/// Non-blocking UDP client transport for connecting a GTA VI client to [`UdpGameServer`].
pub struct UdpGameClient {
    socket: UdpSocket,
    server_addr: SocketAddr,
    pub player_id: u32,
    pub avatar_net_id: NetId,
    pub server_name: String,
    send_seq: u64,
    recv_seq: u64,
    last_unrel_seq: u64,
    lane: ReliableLane,
    clock: ClockEstimate,
    started: Instant,
    last_heartbeat: Option<Instant>,
    recv_buf: Vec<u8>,
    #[cfg(test)]
    drop_incoming_until: Option<Instant>,
}

impl UdpGameClient {
    /// Connects to `server_addr` and completes the `AuthHello` -> `AuthAccept`
    /// handshake, saying hello again every 250 ms until `timeout`.
    pub fn connect(
        server_addr: SocketAddr,
        player_name: &str,
        license_id: &str,
        build_version: u32,
        auth_token_hex: &str,
        timeout: Duration,
    ) -> io::Result<Self> {
        let socket = UdpSocket::bind("0.0.0.0:0")?;
        let hello = PacketEnvelope::new(
            1,
            0,
            PacketKind::AuthHello {
                player_name: player_name.to_owned(),
                license_id: license_id.to_owned(),
                build_version,
                auth_token_hex: auth_token_hex.to_owned(),
            },
        );
        let bytes = hello.encode().map_err(io::Error::other)?;
        let deadline = Instant::now() + timeout;
        let mut buf = vec![0u8; MAX_PACKET_BYTES];

        loop {
            let now = Instant::now();
            if now >= deadline {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "no answer from the server"));
            }
            socket.send_to(&bytes, server_addr)?;
            let hello_until = (now + HELLO_EVERY).min(deadline);
            while let Some(wait) = hello_until.checked_duration_since(Instant::now()).filter(|d| !d.is_zero()) {
                socket.set_read_timeout(Some(wait))?;
                let (len, from) = match socket.recv_from(&mut buf) {
                    Ok(r) => r,
                    Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => break,
                    // Windows reports an ICMP port-unreachable as a reset: keep trying.
                    Err(e) if e.kind() == io::ErrorKind::ConnectionReset => break,
                    Err(e) => return Err(e),
                };
                if from != server_addr {
                    continue;
                }
                let Some(env) = PacketEnvelope::decode(&buf[..len]) else {
                    continue;
                };
                match env.kind {
                    PacketKind::AuthAccept {
                        player_id,
                        avatar_net_id,
                        server_name,
                        ..
                    } => {
                        socket.set_nonblocking(true)?;
                        return Ok(Self {
                            socket,
                            server_addr,
                            player_id,
                            avatar_net_id,
                            server_name,
                            send_seq: 1,
                            recv_seq: env.seq,
                            last_unrel_seq: 0,
                            lane: ReliableLane::new(),
                            clock: ClockEstimate::default(),
                            started: Instant::now(),
                            last_heartbeat: None,
                            recv_buf: buf,
                            #[cfg(test)]
                            drop_incoming_until: None,
                        });
                    }
                    PacketKind::AuthReject { reason } => {
                        return Err(io::Error::new(io::ErrorKind::PermissionDenied, reason));
                    }
                    _ => {}
                }
            }
        }
    }

    fn local_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    /// Quickest recent heartbeat round trip, once one came back.
    pub fn rtt_ms(&self) -> Option<u64> {
        self.clock.best().map(|(rtt, _)| rtt)
    }

    /// The server's uptime clock as estimated here (for interpolation timelines).
    pub fn server_time_ms(&self) -> Option<u64> {
        let (_, offset) = self.clock.best()?;
        u64::try_from(self.local_ms() as i64 + offset).ok()
    }

    /// Reliable items sent and not yet acknowledged.
    pub fn unacked(&self) -> usize {
        self.lane.unacked()
    }

    fn send_raw(&mut self, rel: Option<u32>, kind: PacketKind) -> io::Result<()> {
        self.send_seq += 1;
        let (rack, rmask) = self.lane.ack_header();
        let mut env = PacketEnvelope::new(self.send_seq, self.recv_seq, kind);
        env.rel = rel;
        env.rack = rack;
        env.rmask = rmask;
        let bytes = env.encode().map_err(io::Error::other)?;
        self.socket.send_to(&bytes, self.server_addr)?;
        self.lane.ack_sent();
        Ok(())
    }

    fn send(&mut self, kind: PacketKind) -> io::Result<()> {
        if rides_reliable(&kind) {
            self.lane.queue(kind);
            return self.flush();
        }
        self.send_raw(None, kind)
    }

    /// (Re)sends due reliable items, an owed ack, and the heartbeat.
    fn flush(&mut self) -> io::Result<()> {
        let now = Instant::now();
        let due = self.lane.due(now);
        let sent_any = !due.is_empty();
        for (rel, kind) in due {
            self.send_raw(Some(rel), kind)?;
        }
        if self.last_heartbeat.is_none_or(|t| now.duration_since(t) >= HEARTBEAT_EVERY) {
            self.last_heartbeat = Some(now);
            let ts = self.local_ms();
            self.clock.note_sent(ts);
            return self.send_raw(None, PacketKind::Heartbeat { timestamp_ms: ts });
        }
        if !sent_any && self.lane.ack_owed() {
            self.send_raw(None, PacketKind::Ack)?;
        }
        Ok(())
    }

    pub fn send_reports(&mut self, reports: Vec<ClientEntityReport>) -> io::Result<()> {
        if reports.is_empty() {
            return Ok(());
        }
        self.send(PacketKind::ClientReports(reports))
    }

    pub fn send_server_event(&mut self, name: impl Into<String>, payload: EventPayload) -> io::Result<()> {
        self.send(PacketKind::NetEvent {
            name: name.into(),
            payload,
        })
    }

    pub fn send_command(&mut self, line: impl Into<String>) -> io::Result<()> {
        self.send(PacketKind::Command { line: line.into() })
    }

    pub fn send_voice(
        &mut self,
        sequence: u32,
        opus_frame: Vec<u8>,
        radio_channel: Option<u32>,
    ) -> io::Result<()> {
        self.send(PacketKind::VoiceFrame {
            sender_id: self.player_id,
            sequence,
            opus_frame,
            radio_channel,
        })
    }

    pub fn send_heartbeat(&mut self, timestamp_ms: u64) -> io::Result<()> {
        self.send(PacketKind::Heartbeat { timestamp_ms })
    }

    fn deliver(&mut self, kind: PacketKind, out: &mut Vec<ClientEvent>) {
        match kind {
            PacketKind::SyncBatch(ops) => out.push(ClientEvent::Sync(ops)),
            PacketKind::NetEvent { name, payload } => {
                out.push(ClientEvent::NetEvent { name, payload });
            }
            PacketKind::VoiceFrame {
                sender_id,
                sequence,
                opus_frame,
                radio_channel,
            } => {
                out.push(ClientEvent::Voice {
                    sender_id,
                    sequence,
                    opus_frame,
                    radio_channel,
                });
            }
            PacketKind::HeartbeatAck { server_time_ms, echo_ms } => {
                let now = self.local_ms();
                self.clock.on_reply(echo_ms, server_time_ms, now);
            }
            PacketKind::Disconnect { reason } => {
                out.push(ClientEvent::Disconnected(reason));
            }
            _ => {}
        }
    }

    /// Drains all currently available packets from the server, then resends
    /// due reliable items, acks, and the once-a-second heartbeat.
    pub fn poll(&mut self) -> Vec<ClientEvent> {
        let mut out = Vec::new();
        loop {
            let len = match self.socket.recv_from(&mut self.recv_buf) {
                Ok((len, from)) if from == self.server_addr => len,
                Ok(_) => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::ConnectionReset => continue,
                Err(_) => break,
            };
            #[cfg(test)]
            if self.drop_incoming_until.is_some_and(|t| Instant::now() < t) {
                continue;
            }
            let Some(env) = PacketEnvelope::decode(&self.recv_buf[..len]) else {
                continue;
            };
            self.recv_seq = self.recv_seq.max(env.seq);
            self.lane.on_ack(env.rack, env.rmask, Instant::now());
            let kinds = match env.rel {
                Some(rel) => self.lane.on_receive(rel, env.kind),
                // An older unreliable datagram would snap copies back.
                None if env.seq <= self.last_unrel_seq => Vec::new(),
                None => {
                    self.last_unrel_seq = env.seq;
                    vec![env.kind]
                }
            };
            for kind in kinds {
                self.deliver(kind, &mut out);
            }
        }
        let _ = self.flush();
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use audacity6_runtime::SyncConfig;
    use std::thread;

    #[test]
    fn udp_server_client_handshake_sync_and_voice_work() {
        let mut net_cfg = ServerNetworkConfig::default();
        net_cfg.auth_policy = AuthPolicy::with_passphrase("test-key");
        let secret = net_cfg.auth_policy.shared_secret.unwrap();

        let mut server = UdpGameServer::bind("127.0.0.1:0", net_cfg).unwrap();
        let addr = server.local_addr().unwrap();
        let mut world = ServerWorld::new(SyncConfig::default());

        let tok1 = AuthPolicy::sign_license(&secret, "lic-1");
        let tok2 = AuthPolicy::sign_license(&secret, "lic-2");

        let handle1 = thread::spawn(move || {
            UdpGameClient::connect(addr, "Lucia", "lic-1", 1794606036, &tok1, Duration::from_secs(2))
        });

        // Pump server briefly while client 1 connects
        for _ in 0..20 {
            server.tick(&mut world);
            thread::sleep(Duration::from_millis(5));
        }
        let mut c1 = handle1.join().unwrap().unwrap();

        let handle2 = thread::spawn(move || {
            UdpGameClient::connect(addr, "Jason", "lic-2", 1794606036, &tok2, Duration::from_secs(2))
        });
        for _ in 0..20 {
            server.tick(&mut world);
            thread::sleep(Duration::from_millis(5));
        }
        let mut c2 = handle2.join().unwrap().unwrap();

        // Client 1 sends a proximity voice frame; Client 2 is at same spawn so receives it
        c1.send_voice(1, vec![0xAA, 0xBB, 0xCC], None).unwrap();
        for _ in 0..10 {
            server.tick(&mut world);
            thread::sleep(Duration::from_millis(5));
        }

        let c2_events = c2.poll();
        assert!(c2_events.iter().any(|e| matches!(e, ClientEvent::Sync(_))));
        assert!(c2_events.iter().any(|e| matches!(e, ClientEvent::Voice { sender_id: 1, .. })));
    }

    fn spawns(events: &[ClientEvent]) -> usize {
        events
            .iter()
            .map(|e| match e {
                ClientEvent::Sync(ops) => ops.iter().filter(|o| matches!(o, SyncOp::Spawn { .. })).count(),
                _ => 0,
            })
            .sum()
    }

    #[test]
    fn spawn_survives_lost_datagrams_and_clock_is_estimated() {
        let mut server = UdpGameServer::bind("127.0.0.1:0", ServerNetworkConfig::default()).unwrap();
        let addr = server.local_addr().unwrap();
        let mut world = ServerWorld::new(SyncConfig::default());

        let h1 = thread::spawn(move || UdpGameClient::connect(addr, "Lucia", "lic-1", 1, "", Duration::from_secs(2)));
        for _ in 0..20 {
            server.tick(&mut world);
            thread::sleep(Duration::from_millis(5));
        }
        let mut c1 = h1.join().unwrap().unwrap();
        // c1 loses everything for 150 ms, in which c2 joins and its avatar spawns.
        c1.drop_incoming_until = Some(Instant::now() + Duration::from_millis(150));

        let h2 = thread::spawn(move || UdpGameClient::connect(addr, "Jason", "lic-2", 1, "", Duration::from_secs(2)));
        let mut seen = Vec::new();
        for _ in 0..40 {
            server.tick(&mut world);
            seen.extend(c1.poll());
            thread::sleep(Duration::from_millis(5));
        }
        let _c2 = h2.join().unwrap().unwrap();
        // Past one heartbeat interval: the first reply fell in the lost window.
        for _ in 0..260 {
            server.tick(&mut world);
            seen.extend(c1.poll());
            thread::sleep(Duration::from_millis(5));
        }
        assert!(spawns(&seen) >= 1, "the lost spawn was resent");
        assert!(c1.rtt_ms().is_some(), "a heartbeat came back");
        let est = c1.server_time_ms().unwrap();
        let real = server.uptime_ms();
        assert!(est.abs_diff(real) < 100, "estimate {est} vs {real}");
    }

    #[test]
    fn hello_is_repeated_until_the_server_answers() {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        let addr = socket.local_addr().unwrap();
        let h = thread::spawn(move || UdpGameClient::connect(addr, "Lucia", "lic-1", 1, "", Duration::from_secs(2)));
        // Ignore the first hello: the client must say it again.
        let mut buf = [0u8; 4096];
        let _ = socket.recv_from(&mut buf).unwrap();
        socket.set_nonblocking(true).unwrap();
        let mut server = UdpGameServer { socket, ..UdpGameServer::bind("127.0.0.1:0", ServerNetworkConfig::default()).unwrap() };
        let mut world = ServerWorld::new(SyncConfig::default());
        for _ in 0..100 {
            server.tick(&mut world);
            thread::sleep(Duration::from_millis(5));
        }
        assert!(h.join().unwrap().is_ok());
    }

    #[test]
    fn sync_batches_split_and_classify() {
        use audacity6_runtime::{NetId, TransformState};
        let t = TransformState::default();
        let mut ops: Vec<SyncOp> = (0..200)
            .map(|i| SyncOp::Update {
                net_id: NetId(i),
                revision: 1,
                transform: Some(t),
                flags: None,
                data: None,
                owner: None,
            })
            .collect();
        ops.push(SyncOp::Despawn { net_id: NetId(9) });
        let batches = sync_batches(ops);
        assert!(batches.len() > 2);
        assert_eq!(batches.iter().filter(|(r, _)| *r).count(), 1);
        for (_, run) in &batches {
            let n = PacketEnvelope::new(u64::MAX, u64::MAX, PacketKind::SyncBatch(run.clone())).encode().unwrap().len();
            assert!(n <= DATAGRAM_BUDGET, "{n}");
        }
    }
}
