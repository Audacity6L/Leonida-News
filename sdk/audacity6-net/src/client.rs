//! Non-blocking UDP multiplayer client connecting a GTA VI client hook to `NetServer`.

use std::net::UdpSocket;
use std::time::{Duration, Instant};

use audacity6_runtime::{ClientEntityReport, EventPayload};

use crate::protocol::{decode_packet, encode_packet, NetError, NetPacket, PacketKind, MAX_PACKET_BYTES, PROTOCOL_VERSION};
use crate::security::AuthConfig;

#[derive(Clone, Debug)]
pub enum ClientNetEvent {
    Authenticated { player_id: u32 },
    AuthRejected { reason: String },
    SyncBatch(audacity6_runtime::ClientSyncBatch),
    NetEvent { name: String, payload: EventPayload },
    VoiceFrame { sender_id: u32, frame_seq: u32, radio_channel: u32, opus_payload: Vec<u8> },
    Disconnected { reason: String },
}

/// UDP client managing handshake, heartbeats, sync batches, net events, and voice frames.
pub struct NetClient {
    socket: UdpSocket,
    shared_secret: String,
    player_id: Option<u32>,
    next_seq: u64,
    last_recv_seq: u64,
    last_heartbeat: Instant,
    recv_buf: Vec<u8>,
}

impl NetClient {
    pub fn connect(
        server_addr: &str,
        player_name: &str,
        identifiers: Vec<String>,
        shared_secret: impl Into<String>,
    ) -> Result<Self, NetError> {
        let socket = UdpSocket::bind("0.0.0.0:0")?;
        socket.connect(server_addr)?;
        socket.set_nonblocking(true)?;
        let mut client = Self {
            socket,
            shared_secret: shared_secret.into(),
            player_id: None,
            next_seq: 1,
            last_recv_seq: 0,
            last_heartbeat: Instant::now(),
            recv_buf: vec![0u8; MAX_PACKET_BYTES],
        };
        client.send_kind(
            PacketKind::AuthHello {
                player_name: player_name.to_owned(),
                identifiers,
            },
            true,
        )?;
        Ok(client)
    }

    pub fn player_id(&self) -> Option<u32> {
        self.player_id
    }

    pub fn poll(&mut self) -> Vec<ClientNetEvent> {
        let mut events = Vec::new();
        loop {
            match self.socket.recv(&mut self.recv_buf) {
                Ok(len) => {
                    if let Ok(pkt) = decode_packet(&self.recv_buf[..len]) {
                        self.last_recv_seq = self.last_recv_seq.max(pkt.seq);
                        match pkt.kind {
                            PacketKind::AuthChallenge { nonce } => {
                                let cfg = AuthConfig {
                                    require_token: true,
                                    shared_secret: self.shared_secret.clone(),
                                    ..Default::default()
                                };
                                let proof = cfg.compute_proof(&nonce);
                                let _ = self.send_kind(PacketKind::AuthResponse { proof }, true);
                            }
                            PacketKind::AuthResult {
                                accepted,
                                player_id,
                                reason,
                            } => {
                                if accepted {
                                    self.player_id = Some(player_id);
                                    events.push(ClientNetEvent::Authenticated { player_id });
                                } else {
                                    events.push(ClientNetEvent::AuthRejected { reason });
                                }
                            }
                            PacketKind::SyncBatch(batch) => {
                                events.push(ClientNetEvent::SyncBatch(batch));
                            }
                            PacketKind::NetEvent { name, payload } => {
                                events.push(ClientNetEvent::NetEvent { name, payload });
                            }
                            PacketKind::VoiceFrame {
                                sender_id,
                                frame_seq,
                                radio_channel,
                                opus_payload,
                            } => {
                                events.push(ClientNetEvent::VoiceFrame {
                                    sender_id,
                                    frame_seq,
                                    radio_channel,
                                    opus_payload,
                                });
                            }
                            PacketKind::Disconnect { reason } => {
                                self.player_id = None;
                                events.push(ClientNetEvent::Disconnected { reason });
                            }
                            _ => {}
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(_) => break,
            }
        }

        if self.player_id.is_some() && self.last_heartbeat.elapsed() >= Duration::from_secs(2) {
            self.last_heartbeat = Instant::now();
            let _ = self.send_kind(PacketKind::Heartbeat { timestamp_ms: 0 }, false);
        }

        events
    }

    pub fn send_entity_reports(&mut self, reports: Vec<ClientEntityReport>) -> Result<(), NetError> {
        self.send_kind(PacketKind::EntityReports(reports), false)
    }

    pub fn trigger_server_event(&mut self, name: &str, payload: EventPayload) -> Result<(), NetError> {
        self.send_kind(
            PacketKind::NetEvent {
                name: name.to_owned(),
                payload,
            },
            true,
        )
    }

    pub fn send_command(&mut self, raw_command: &str) -> Result<(), NetError> {
        self.send_kind(
            PacketKind::CommandRequest {
                raw_command: raw_command.to_owned(),
            },
            true,
        )
    }

    pub fn send_voice_frame(
        &mut self,
        frame_seq: u32,
        radio_channel: u32,
        opus_payload: Vec<u8>,
    ) -> Result<(), NetError> {
        self.send_kind(
            PacketKind::VoiceFrame {
                sender_id: self.player_id.unwrap_or(0),
                frame_seq,
                radio_channel,
                opus_payload,
            },
            false,
        )
    }

    fn send_kind(&mut self, kind: PacketKind, reliable: bool) -> Result<(), NetError> {
        let seq = self.next_seq;
        self.next_seq += 1;
        let bytes = encode_packet(&NetPacket {
            protocol: PROTOCOL_VERSION,
            seq,
            ack: self.last_recv_seq,
            reliable,
            kind,
        })?;
        self.socket.send(&bytes)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::security::AuthConfig;
    use crate::server::{NetServer, NetServerConfig};
    use audacity6_runtime::{ServerWorld, SyncConfig};

    #[test]
    fn udp_auth_sync_event_and_voice_roundtrip() {
        let mut world = ServerWorld::new(SyncConfig::default());
        let cfg = NetServerConfig {
            bind_addr: "127.0.0.1:0".into(),
            auth: AuthConfig {
                require_token: true,
                shared_secret: "test-secret".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        let mut server = NetServer::bind(cfg).unwrap();
        let addr = server.local_addr().unwrap().to_string();

        let mut c1 = NetClient::connect(&addr, "Jason", vec!["license:1".into()], "test-secret").unwrap();
        let mut c2 = NetClient::connect(&addr, "Lucia", vec!["license:2".into()], "test-secret").unwrap();

        let mut c1_authed = false;
        let mut c2_authed = false;
        for _ in 0..20 {
            server.poll(&mut world);
            for ev in c1.poll() {
                if matches!(ev, ClientNetEvent::Authenticated { .. }) {
                    c1_authed = true;
                }
            }
            for ev in c2.poll() {
                if matches!(ev, ClientNetEvent::Authenticated { .. }) {
                    c2_authed = true;
                }
            }
            if c1_authed && c2_authed {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(c1_authed && c2_authed);

        server.tick_world(&mut world, 100);
        c1.send_voice_frame(1, 0, vec![0xAA, 0xBB, 0xCC]).unwrap();

        let mut c2_got_sync = false;
        let mut c2_got_voice = false;
        for _ in 0..20 {
            server.poll(&mut world);
            for ev in c2.poll() {
                match ev {
                    ClientNetEvent::SyncBatch(b) if !b.ops.is_empty() => c2_got_sync = true,
                    ClientNetEvent::VoiceFrame { opus_payload, .. } if opus_payload == vec![0xAA, 0xBB, 0xCC] => {
                        c2_got_voice = true;
                    }
                    _ => {}
                }
            }
            if c2_got_sync && c2_got_voice {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(c2_got_sync);
        assert!(c2_got_voice);
    }
}
