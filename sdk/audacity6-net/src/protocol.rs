//! Wire protocol definitions for Audacity6 multiplayer UDP communication.

use audacity6_runtime::{ClientEntityReport, EventPayload, NetId, SyncOp};
use serde::{Deserialize, Serialize};

/// 4-byte protocol magic `"AUD6"`.
pub const PROTOCOL_MAGIC: u32 = 0x4155_4436;
/// Current wire protocol version.
pub const PROTOCOL_VERSION: u16 = 2;
/// Maximum UDP datagram payload size accepted by server/client.
pub const MAX_PACKET_BYTES: usize = 32 * 1024;

/// Top-level framed datagram sent between [`UdpGameServer`] and [`UdpGameClient`].
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PacketEnvelope {
    pub magic: u32,
    pub version: u16,
    pub seq: u64,
    pub ack: u64,
    /// Reliable item number when `kind` rides the reliable lane ([`crate::reliable`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rel: Option<u32>,
    /// Reliable ack: every item up to `rack` arrived.
    #[serde(default)]
    pub rack: u32,
    /// Reliable ack mask: bit i set = item `rack + 2 + i` arrived.
    #[serde(default)]
    pub rmask: u32,
    pub kind: PacketKind,
}

impl PacketEnvelope {
    pub fn new(seq: u64, ack: u64, kind: PacketKind) -> Self {
        Self {
            magic: PROTOCOL_MAGIC,
            version: PROTOCOL_VERSION,
            seq,
            ack,
            rel: None,
            rack: 0,
            rmask: 0,
            kind,
        }
    }

    pub fn encode(&self) -> Result<Vec<u8>, serde_json::Error> {
        serde_json::to_vec(self)
    }

    pub fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() > MAX_PACKET_BYTES {
            return None;
        }
        let env: Self = serde_json::from_slice(bytes).ok()?;
        if env.magic != PROTOCOL_MAGIC || env.version != PROTOCOL_VERSION {
            return None;
        }
        Some(env)
    }
}

/// Typed multiplayer messages transported inside [`PacketEnvelope`].
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum PacketKind {
    AuthHello {
        player_name: String,
        license_id: String,
        build_version: u32,
        /// Optional BLAKE3-keyed token proving authorization for private servers.
        auth_token_hex: String,
    },
    AuthAccept {
        player_id: u32,
        avatar_net_id: NetId,
        tick_rate_hz: u16,
        server_name: String,
    },
    AuthReject {
        reason: String,
    },
    Heartbeat {
        timestamp_ms: u64,
    },
    HeartbeatAck {
        server_time_ms: u64,
        /// The `Heartbeat`'s `timestamp_ms`, echoed for the round trip.
        #[serde(default)]
        echo_ms: u64,
    },
    SyncBatch(Vec<SyncOp>),
    ClientReports(Vec<ClientEntityReport>),
    NetEvent {
        name: String,
        payload: EventPayload,
    },
    Command {
        line: String,
    },
    VoiceFrame {
        sender_id: u32,
        sequence: u32,
        /// Opus-encoded audio frame bytes.
        opus_frame: Vec<u8>,
        /// Optional encrypted radio frequency (`None` = proximity local voice).
        radio_channel: Option<u32>,
    },
    Disconnect {
        reason: String,
    },
    /// Carries only the envelope's reliable ack.
    Ack,
}
