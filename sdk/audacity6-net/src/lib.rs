//! Multiplayer UDP transport, authentication, rate-limiting, ACE permissions,
//! and proximity Opus voice relay for Audacity6 servers and clients.

pub mod protocol;
pub mod reliable;
pub mod security;
pub mod transport;
pub mod tunnel;
pub mod voice;

pub use protocol::{PacketEnvelope, PacketKind, PROTOCOL_MAGIC, PROTOCOL_VERSION};
pub use security::{AcePermissions, AuthPolicy, EventGuard, RateLimitConfig, RateLimiter};
pub use transport::{ClientEvent, ServerNetworkConfig, UdpGameClient, UdpGameServer};
pub use tunnel::{
    generate_room_code, parse_tunnel_target, sanitize_room_code, TunnelClientBridge,
    TunnelHostBridge, DEFAULT_TUNNEL_BASE,
};
pub use voice::{VoiceConfig, VoiceRelay};
