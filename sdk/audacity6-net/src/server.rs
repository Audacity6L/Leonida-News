//! Non-blocking UDP multiplayer server bridging [`ServerWorld`] & [`ServerRuntime`] to clients.

use std::collections::HashMap;
use std::net::{SocketAddr, UdpSocket};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use audacity6_runtime::{
    execute_command, register_player, trigger_event, ClientSyncBatch, EventPayload, PlayerId,
    PlayerInfo, ServerRuntime, ServerWorld,
};
use audacity6_types::Ped;

use crate::protocol::{decode_packet, encode_packet, NetError, NetPacket, PacketKind, MAX_PACKET_BYTES, PROTOCOL_VERSION};
use crate::security::{AcePermissions, AuthConfig, EventSecurityPolicy, RateLimitConfig, RateLimiter};
use crate::voice::{VoiceConfig, VoicePeerState, VoiceRouter};

#[derive(Clone, Debug)]
pub struct NetServerConfig {
    pub bind_addr: String,
    pub max_players: usize,
    pub heartbeat_timeout: Duration,
    pub auth: AuthConfig,
    pub rate_limit: RateLimitConfig,
    pub event_policy: EventSecurityPolicy,
    pub voice: VoiceConfig,
}

impl Default for NetServerConfig {
    fn default() -> Self {
        Self {
            bind_addr: "0.0.0.0:30120".to_owned(),
            max_players: 100,
            heartbeat_timeout: Duration::from_secs(20),
            auth: AuthConfig::default(),
            rate_limit: RateLimitConfig::default(),
            event_policy: EventSecurityPolicy::default(),
            voice: VoiceConfig::default(),
        }
    }
}

#[derive(Clone, Debug)]
pub enum ServerEvent {
    PlayerJoined { player_id: u32, name: String, addr: SocketAddr },
    PlayerLeft { player_id: u32, reason: String },
    RateLimited { addr: SocketAddr },
}

#[derive(Debug)]
struct PendingPeer {
    player_name: String,
    identifiers: Vec<String>,
    nonce: [u8; 32],
    created_at: Instant,
}

#[derive(Debug)]
struct ConnectedPeer {
    player_id: u32,
    addr: SocketAddr,
    name: String,
    identifiers: Vec<String>,
    next_seq: u64,
    last_recv_seq: u64,
    last_seen: Instant,
    limiter: RateLimiter,
}

/// UDP game server supporting 100+ clients, auth, rate-limiting, ACE, and spatial voice.
pub struct NetServer {
    socket: UdpSocket,
    config: NetServerConfig,
    next_player_id: u32,
    pending: HashMap<SocketAddr, PendingPeer>,
    peers_by_addr: HashMap<SocketAddr, u32>,
    peers: HashMap<u32, ConnectedPeer>,
    ace: AcePermissions,
    voice: VoiceRouter,
    recv_buf: Vec<u8>,
    events: Vec<ServerEvent>,
}

impl NetServer {
    /// Binds a non-blocking UDP socket on `config.bind_addr`.
    pub fn bind(config: NetServerConfig) -> Result<Self, NetError> {
        let socket = UdpSocket::bind(&config.bind_addr)?;
        socket.set_nonblocking(true)?;
        Ok(Self {
            socket,
            voice: VoiceRouter::new(config.voice),
            config,
            next_player_id: 1,
            pending: HashMap::new(),
            peers_by_addr: HashMap::new(),
            peers: HashMap::new(),
            ace: AcePermissions::default(),
            recv_buf: vec![0u8; MAX_PACKET_BYTES],
            events: Vec::new(),
        })
    }

    pub fn local_addr(&self) -> Result<SocketAddr, NetError> {
        Ok(self.socket.local_addr()?)
    }

    pub fn ace_mut(&mut self) -> &mut AcePermissions {
        &mut self.ace
    }

    pub fn drain_events(&mut self) -> Vec<ServerEvent> {
        std::mem::take(&mut self.events)
    }

    pub fn connected_count(&self) -> usize {
        self.peers.len()
    }

    /// Processes all pending UDP datagrams, dispatches events/reports/voice, and prunes timeouts.
    pub fn poll(&mut self, world: &mut ServerWorld) {
        let now = Instant::now();
        loop {
            match self.socket.recv_from(&mut self.recv_buf) {
                Ok((len, addr)) => {
                    let slice = &self.recv_buf[..len];
                    if let Ok(packet) = decode_packet(slice) {
                        self.handle_packet(addr, len, packet, world, now);
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(_) => break,
            }
        }

        // Prune stale pending auth handshakes & timed-out clients
        self.pending
            .retain(|_, p| now.duration_since(p.created_at) < Duration::from_secs(10));

        let timeout = self.config.heartbeat_timeout;
        let timed_out: Vec<u32> = self
            .peers
            .iter()
            .filter(|(_, p)| now.duration_since(p.last_seen) > timeout)
            .map(|(&id, _)| id)
            .collect();
        for pid in timed_out {
            self.disconnect_peer(pid, "heartbeat timeout", world);
        }

        // Flush outbound FiveM TriggerClientEvent queue
        for out in ServerRuntime::global().drain_outbound_events() {
            let kind = PacketKind::NetEvent {
                name: out.name,
                payload: out.payload,
            };
            match out.target {
                PlayerId::All => {
                    let ids: Vec<u32> = self.peers.keys().copied().collect();
                    for pid in ids {
                        self.send_to_peer(pid, kind.clone(), true);
                    }
                }
                PlayerId::Client(pid) => {
                    self.send_to_peer(pid, kind, true);
                }
                PlayerId::Server => {}
            }
        }
    }

    /// Runs `world.step_sync` and sends spatial AOI delta batches to every connected client.
    pub fn tick_world(&mut self, world: &mut ServerWorld, now_ms: u64) {
        let batches: Vec<ClientSyncBatch> = world.step_sync(now_ms);
        for batch in batches {
            if let Some(ent) = world.entity(audacity6_runtime::NetId(batch.player_id as u64)) {
                self.voice.upsert_peer(
                    batch.player_id,
                    VoicePeerState {
                        position: ent.transform.position,
                        bucket: ent.bucket,
                        radio_channel: 0,
                        muted: false,
                        proximity_override: None,
                    },
                );
            }
            let pid = batch.player_id;
            self.send_to_peer(pid, PacketKind::SyncBatch(batch), false);
        }
    }

    /// Kicks a player with a reason.
    pub fn disconnect_peer(&mut self, player_id: u32, reason: &str, world: &mut ServerWorld) {
        if let Some(peer) = self.peers.remove(&player_id) {
            self.peers_by_addr.remove(&peer.addr);
            self.voice.remove_peer(player_id);
            world.remove_player(player_id);
            audacity6_runtime::drop_player(player_id, reason);
            let _ = self.send_raw(
                peer.addr,
                &NetPacket {
                    protocol: PROTOCOL_VERSION,
                    seq: peer.next_seq,
                    ack: peer.last_recv_seq,
                    reliable: true,
                    kind: PacketKind::Disconnect {
                        reason: reason.to_owned(),
                    },
                },
            );
            self.events.push(ServerEvent::PlayerLeft {
                player_id,
                reason: reason.to_owned(),
            });
        }
    }

    fn handle_packet(
        &mut self,
        addr: SocketAddr,
        raw_len: usize,
        packet: NetPacket,
        world: &mut ServerWorld,
        now: Instant,
    ) {
        if packet.protocol != PROTOCOL_VERSION {
            return;
        }

        if let Some(&pid) = self.peers_by_addr.get(&addr) {
            let allowed = if let Some(peer) = self.peers.get_mut(&pid) {
                peer.last_seen = now;
                peer.last_recv_seq = peer.last_recv_seq.max(packet.seq);
                peer.limiter.allow_packet(raw_len, &self.config.rate_limit, now)
            } else {
                false
            };
            if !allowed {
                self.events.push(ServerEvent::RateLimited { addr });
                return;
            }
            self.handle_authed_packet(pid, packet.kind, world, now);
            return;
        }

        match packet.kind {
            PacketKind::AuthHello {
                player_name,
                identifiers,
            } => {
                if self.peers.len() >= self.config.max_players {
                    let _ = self.send_raw(
                        addr,
                        &NetPacket {
                            protocol: PROTOCOL_VERSION,
                            seq: 1,
                            ack: packet.seq,
                            reliable: true,
                            kind: PacketKind::AuthResult {
                                accepted: false,
                                player_id: 0,
                                reason: "server is full".to_owned(),
                            },
                        },
                    );
                    return;
                }
                let nonce = make_nonce(addr);
                self.pending.insert(
                    addr,
                    PendingPeer {
                        player_name,
                        identifiers,
                        nonce,
                        created_at: now,
                    },
                );
                let _ = self.send_raw(
                    addr,
                    &NetPacket {
                        protocol: PROTOCOL_VERSION,
                        seq: 1,
                        ack: packet.seq,
                        reliable: true,
                        kind: PacketKind::AuthChallenge { nonce },
                    },
                );
            }
            PacketKind::AuthResponse { proof } => {
                let Some(pend) = self.pending.remove(&addr) else {
                    return;
                };
                if let Err(reason) = self.config.auth.verify(&pend.nonce, &proof, &pend.identifiers) {
                    let _ = self.send_raw(
                        addr,
                        &NetPacket {
                            protocol: PROTOCOL_VERSION,
                            seq: 2,
                            ack: packet.seq,
                            reliable: true,
                            kind: PacketKind::AuthResult {
                                accepted: false,
                                player_id: 0,
                                reason,
                            },
                        },
                    );
                    return;
                }
                let player_id = self.next_player_id;
                self.next_player_id += 1;
                self.peers_by_addr.insert(addr, player_id);
                self.peers.insert(
                    player_id,
                    ConnectedPeer {
                        player_id,
                        addr,
                        name: pend.player_name.clone(),
                        identifiers: pend.identifiers.clone(),
                        next_seq: 1,
                        last_recv_seq: packet.seq,
                        last_seen: now,
                        limiter: RateLimiter::default(),
                    },
                );
                let spawn_pos = audacity6_types::vec3(0.0, 0.0, 22.0);
                world.add_player(player_id, &pend.player_name, 0x1000_0001, spawn_pos, 0);
                register_player(PlayerInfo {
                    id: player_id,
                    name: pend.player_name.clone(),
                    ped: Ped::NONE,
                    identifiers: pend.identifiers,
                    ping_ms: 0,
                });
                self.voice.upsert_peer(
                    player_id,
                    VoicePeerState {
                        position: spawn_pos,
                        bucket: 0,
                        radio_channel: 0,
                        muted: false,
                        proximity_override: None,
                    },
                );
                self.send_to_peer(
                    player_id,
                    PacketKind::AuthResult {
                        accepted: true,
                        player_id,
                        reason: "welcome".to_owned(),
                    },
                    true,
                );
                self.events.push(ServerEvent::PlayerJoined {
                    player_id,
                    name: pend.player_name,
                    addr,
                });
            }
            _ => {}
        }
    }

    fn handle_authed_packet(
        &mut self,
        pid: u32,
        kind: PacketKind,
        world: &mut ServerWorld,
        now: Instant,
    ) {
        match kind {
            PacketKind::Heartbeat { .. } => {}
            PacketKind::EntityReports(reports) => {
                for r in &reports {
                    world.apply_client_report(pid, r);
                }
            }
            PacketKind::NetEvent { name, payload } => {
                let allowed = self
                    .peers
                    .get_mut(&pid)
                    .is_some_and(|p| p.limiter.allow_net_event(&self.config.rate_limit, now));
                if !allowed || !self.config.event_policy.validate(&name, payload.args.len()) {
                    return;
                }
                trigger_event(&name, PlayerId::Client(pid), &payload);
            }
            PacketKind::CommandRequest { raw_command } => {
                let cmd_name = raw_command.split_whitespace().next().unwrap_or("");
                let ace_obj = format!("command.{cmd_name}");
                let identifiers = self
                    .peers
                    .get(&pid)
                    .map(|p| p.identifiers.clone())
                    .unwrap_or_default();
                let _ace_ok = self.ace.is_allowed(&identifiers, &ace_obj);
                // Execute command with player source; restricted commands can check ACE in handlers.
                let _ = execute_command(PlayerId::Client(pid), &raw_command);
            }
            PacketKind::VoiceFrame {
                frame_seq,
                radio_channel,
                opus_payload,
                ..
            } => {
                if opus_payload.len() > self.voice.max_frame_bytes() {
                    return;
                }
                let allowed = self
                    .peers
                    .get_mut(&pid)
                    .is_some_and(|p| p.limiter.allow_voice_frame(&self.config.rate_limit, now));
                if !allowed {
                    return;
                }
                for target_id in self.voice.route_recipients(pid, radio_channel) {
                    self.send_to_peer(
                        target_id,
                        PacketKind::VoiceFrame {
                            sender_id: pid,
                            frame_seq,
                            radio_channel,
                            opus_payload: opus_payload.clone(),
                        },
                        false,
                    );
                }
            }
            PacketKind::Disconnect { reason } => {
                self.disconnect_peer(pid, &reason, world);
            }
            _ => {}
        }
    }

    fn send_to_peer(&mut self, pid: u32, kind: PacketKind, reliable: bool) {
        let Some(peer) = self.peers.get_mut(&pid) else {
            return;
        };
        let seq = peer.next_seq;
        peer.next_seq += 1;
        let ack = peer.last_recv_seq;
        let addr = peer.addr;
        let _ = self.send_raw(
            addr,
            &NetPacket {
                protocol: PROTOCOL_VERSION,
                seq,
                ack,
                reliable,
                kind,
            },
        );
    }

    fn send_raw(&self, addr: SocketAddr, packet: &NetPacket) -> Result<(), NetError> {
        let bytes = encode_packet(packet)?;
        self.socket.send_to(&bytes, addr)?;
        Ok(())
    }
}

fn make_nonce(addr: SocketAddr) -> [u8; 32] {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let mut hasher = blake3::Hasher::new();
    hasher.update(&nanos.to_le_bytes());
    hasher.update(addr.to_string().as_bytes());
    *hasher.finalize().as_bytes()
}
