//! Server security: BLAKE3 token authentication, sliding-window rate limiting,
//! payload validation, and FiveM-style ACE permissions.

use std::collections::{HashMap, HashSet};

use audacity6_runtime::EventPayload;

/// Authentication policy for incoming `AuthHello` handshakes.
#[derive(Clone, Debug)]
pub struct AuthPolicy {
    /// If `Some`, clients must provide `blake3::keyed_hash(secret, license_id.as_bytes())`.
    pub shared_secret: Option<[u8; 32]>,
    /// Ed25519 public keys of the login Worker. When not empty, a signed v2 token
    /// (`a6v2.…`, see [`AuthPolicy::verify`]) is the way in; no secret is needed on the server.
    pub discord_keys: Vec<[u8; 32]>,
    pub allow_empty_license: bool,
    pub max_name_len: usize,
}

/// Prefix of a Worker-signed join token.
pub const TOKEN_V2_PREFIX: &str = "a6v2.";
const TOKEN_V2_CONTEXT: &[u8] = b"audacity6-auth-v2\0";
const TOKEN_V2_MAX_PAYLOAD: usize = 512;

#[derive(serde::Deserialize)]
struct TokenClaims {
    /// Player name the token was issued for.
    n: String,
    /// Discord user id.
    d: String,
    /// Expiry, Unix seconds.
    e: u64,
}

fn decode_hex(hex: &str) -> Option<Vec<u8>> {
    if !hex.len().is_multiple_of(2) {
        return None;
    }
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok())
        .collect()
}

impl Default for AuthPolicy {
    fn default() -> Self {
        Self {
            shared_secret: None,
            discord_keys: Vec::new(),
            allow_empty_license: false,
            max_name_len: 32,
        }
    }
}

impl AuthPolicy {
    /// Derives a 32-byte server secret from any UTF-8 passphrase using BLAKE3.
    pub fn with_passphrase(passphrase: &str) -> Self {
        let key = *blake3::hash(passphrase.as_bytes()).as_bytes();
        Self {
            shared_secret: Some(key),
            discord_keys: Vec::new(),
            allow_empty_license: false,
            max_name_len: 32,
        }
    }

    /// Also lets in players with a token signed by one of `keys` (the login Worker).
    pub fn with_discord_keys(mut self, keys: Vec<[u8; 32]>) -> Self {
        self.discord_keys = keys;
        self
    }

    /// Computes the expected auth token hex for `license_id` when `shared_secret` is configured.
    pub fn sign_license(secret: &[u8; 32], license_id: &str) -> String {
        blake3::keyed_hash(secret, license_id.as_bytes()).to_hex().to_string()
    }

    /// Validates an `AuthHello` payload. A Worker-signed token yields the player's Discord id.
    pub fn verify(&self, player_name: &str, license_id: &str, token_hex: &str) -> Result<Option<String>, &'static str> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        self.verify_at(player_name, license_id, token_hex, now)
    }

    /// [`Self::verify`] at Unix time `now`.
    ///
    /// In order: a v2 token when Discord keys are set; else the passphrase token when a
    /// passphrase is set; else, with Discord keys set, refused; else open.
    pub fn verify_at(
        &self,
        player_name: &str,
        license_id: &str,
        token_hex: &str,
        now: u64,
    ) -> Result<Option<String>, &'static str> {
        let trimmed = player_name.trim();
        if trimmed.is_empty() || trimmed.len() > self.max_name_len {
            return Err("invalid player name");
        }
        if !self.allow_empty_license && license_id.trim().is_empty() {
            return Err("missing license identifier");
        }
        let token = token_hex.trim();
        if !self.discord_keys.is_empty() && token.starts_with(TOKEN_V2_PREFIX) {
            return self.verify_v2(trimmed, token, now).map(Some);
        }
        if let Some(secret) = &self.shared_secret {
            let expected = Self::sign_license(secret, license_id);
            if !constant_time_eq(expected.as_bytes(), token.as_bytes()) {
                return Err("invalid auth token");
            }
            return Ok(None);
        }
        if !self.discord_keys.is_empty() {
            return Err("log in with Discord in the launcher");
        }
        Ok(None)
    }

    fn verify_v2(&self, player_name: &str, token: &str, now: u64) -> Result<String, &'static str> {
        use ed25519_dalek::{Signature, VerifyingKey};
        const BAD: &str = "invalid auth token";
        let (payload_hex, sig_hex) = token[TOKEN_V2_PREFIX.len()..].split_once('.').ok_or(BAD)?;
        if payload_hex.len() > TOKEN_V2_MAX_PAYLOAD * 2 {
            return Err(BAD);
        }
        let payload = decode_hex(payload_hex).ok_or(BAD)?;
        let sig = Signature::from_slice(&decode_hex(sig_hex).ok_or(BAD)?).map_err(|_| BAD)?;
        let mut message = Vec::with_capacity(TOKEN_V2_CONTEXT.len() + payload.len());
        message.extend_from_slice(TOKEN_V2_CONTEXT);
        message.extend_from_slice(&payload);
        let signed = self.discord_keys.iter().any(|key| {
            VerifyingKey::from_bytes(key).is_ok_and(|key| key.verify_strict(&message, &sig).is_ok())
        });
        if !signed {
            return Err(BAD);
        }
        let claims: TokenClaims = serde_json::from_slice(&payload).map_err(|_| BAD)?;
        if claims.n != player_name {
            return Err("auth token is for another player name");
        }
        if claims.e <= now {
            return Err("auth token expired, log in with Discord again");
        }
        Ok(claims.d)
    }

    /// Parses Worker public keys given as 64 hex digits; others are skipped.
    pub fn parse_keys<'a>(hex_keys: impl IntoIterator<Item = &'a str>) -> Vec<[u8; 32]> {
        hex_keys
            .into_iter()
            .filter_map(|k| decode_hex(k.trim())?.try_into().ok())
            .collect()
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Per-client sliding 1-second packet/byte/event flood limits.
#[derive(Clone, Copy, Debug)]
pub struct RateLimitConfig {
    pub max_packets_per_sec: u32,
    pub max_bytes_per_sec: u32,
    pub max_events_per_sec: u32,
}

impl Default for RateLimitConfig {
    fn default() -> Self {
        Self {
            max_packets_per_sec: 160,
            max_bytes_per_sec: 256 * 1024,
            max_events_per_sec: 40,
        }
    }
}

/// Per-connection sliding-window rate limiter.
#[derive(Clone, Debug)]
pub struct RateLimiter {
    window_start_ms: u64,
    packets: u32,
    bytes: u32,
    events: u32,
    violations: u32,
}

impl RateLimiter {
    pub fn new(now_ms: u64) -> Self {
        Self {
            window_start_ms: now_ms,
            packets: 0,
            bytes: 0,
            events: 0,
            violations: 0,
        }
    }

    fn roll_window(&mut self, now_ms: u64) {
        if now_ms.saturating_sub(self.window_start_ms) >= 1000 {
            self.window_start_ms = now_ms;
            self.packets = 0;
            self.bytes = 0;
            self.events = 0;
        }
    }

    /// Checks whether an incoming datagram of `byte_len` is within rate limits.
    pub fn allow_packet(&mut self, now_ms: u64, byte_len: usize, cfg: RateLimitConfig) -> bool {
        self.roll_window(now_ms);
        self.packets = self.packets.saturating_add(1);
        self.bytes = self.bytes.saturating_add(byte_len as u32);
        let ok = self.packets <= cfg.max_packets_per_sec && self.bytes <= cfg.max_bytes_per_sec;
        if !ok {
            self.violations = self.violations.saturating_add(1);
        }
        ok
    }

    /// Checks whether a `TriggerServerEvent` is within per-second event limits.
    pub fn allow_event(&mut self, now_ms: u64, cfg: RateLimitConfig) -> bool {
        self.roll_window(now_ms);
        self.events = self.events.saturating_add(1);
        let ok = self.events <= cfg.max_events_per_sec;
        if !ok {
            self.violations = self.violations.saturating_add(1);
        }
        ok
    }

    pub fn violations(&self) -> u32 {
        self.violations
    }
}

/// Validates incoming `TriggerServerEvent` names and payload complexity.
#[derive(Clone, Debug)]
pub struct EventGuard {
    pub max_args: usize,
    pub max_serialized_bytes: usize,
    pub allowed_events: Option<HashSet<String>>,
}

impl Default for EventGuard {
    fn default() -> Self {
        Self {
            max_args: 16,
            max_serialized_bytes: 8 * 1024,
            allowed_events: None,
        }
    }
}

impl EventGuard {
    pub fn validate(&self, name: &str, payload: &EventPayload) -> bool {
        if name.is_empty() || name.len() > 128 {
            return false;
        }
        if payload.args.len() > self.max_args {
            return false;
        }
        if let Some(set) = &self.allowed_events {
            if !set.contains(name) {
                return false;
            }
        }
        serde_json::to_vec(payload).is_ok_and(|b| b.len() <= self.max_serialized_bytes)
    }
}

/// FiveM-style Access Control Entries (`add_ace` / `add_principal` / `IsPlayerAceAllowed`).
#[derive(Clone, Debug, Default)]
pub struct AcePermissions {
    /// principal (e.g. `"license:abc"` or `"group.admin"`) -> inherited parent groups.
    principals: HashMap<String, HashSet<String>>,
    /// principal -> allowed/denied permissions (`(perm, allow)`).
    aces: HashMap<String, HashMap<String, bool>>,
}

impl AcePermissions {
    pub fn new() -> Self {
        Self::default()
    }

    /// FiveM `add_principal <child> <parent>` (e.g. `add_principal("license:1", "group.admin")`).
    pub fn add_principal(&mut self, child: impl Into<String>, parent: impl Into<String>) {
        self.principals
            .entry(child.into())
            .or_default()
            .insert(parent.into());
    }

    /// FiveM `add_ace <principal> <permission> <allow|deny>`.
    pub fn add_ace(&mut self, principal: impl Into<String>, perm: impl Into<String>, allow: bool) {
        self.aces
            .entry(principal.into())
            .or_default()
            .insert(perm.into(), allow);
    }

    /// Checks whether `principal` (or any inherited group) is allowed `permission`.
    pub fn is_allowed(&self, principal: &str, permission: &str) -> bool {
        let mut stack = vec![principal.to_owned()];
        let mut visited = HashSet::new();
        let mut allowed = false;

        while let Some(cur) = stack.pop() {
            if !visited.insert(cur.clone()) {
                continue;
            }
            if let Some(map) = self.aces.get(&cur) {
                if let Some(&flag) = map.get(permission).or_else(|| map.get("*")) {
                    if !flag {
                        return false; // explicit deny wins
                    }
                    allowed = true;
                }
            }
            if let Some(parents) = self.principals.get(&cur) {
                for p in parents {
                    stack.push(p.clone());
                }
            }
        }
        allowed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auth_and_ace_permissions_work() {
        let policy = AuthPolicy::with_passphrase("super-secret");
        let secret = policy.shared_secret.unwrap();
        let token = AuthPolicy::sign_license(&secret, "license:player1");
        assert!(policy.verify("Lucia", "license:player1", &token).is_ok());
        assert!(policy.verify("Lucia", "license:player1", "bad").is_err());

        let mut ace = AcePermissions::new();
        ace.add_ace("group.admin", "command.kick", true);
        ace.add_principal("license:player1", "group.admin");
        assert!(ace.is_allowed("license:player1", "command.kick"));
        assert!(!ace.is_allowed("license:player2", "command.kick"));
    }

    // Made by the Worker's `src/authtoken.js` (Node WebCrypto) with a throwaway key:
    // name "Lucia", Discord id 123456789012345678, signed at 1_800_000_000 (+90 days).
    const WORKER_KEY: &str = "7dee0f0cb0ffebb6336a44d0cda8437641165e0375c26cf33b54f4f26795aacf";
    const WORKER_TOKEN: &str = "a6v2.7b226e223a224c75636961222c2264223a22313233343536373839303132333435363738222c2265223a313830373737363030307d.719362207759e53ba5eeef9e01d117102a844f628fa8342dd2680584b397ec02d6668a1e258cba373b711bc7399bad8a9a7e6032c00b3a4d3c441ad38e03ab0e";
    const SIGNED_AT: u64 = 1_800_000_000;

    fn discord_policy() -> AuthPolicy {
        AuthPolicy::default().with_discord_keys(AuthPolicy::parse_keys([WORKER_KEY]))
    }

    #[test]
    fn a_token_the_worker_signed_lets_its_player_in() {
        let id = discord_policy().verify_at("Lucia", "license:Lucia", WORKER_TOKEN, SIGNED_AT + 60);
        assert_eq!(id, Ok(Some("123456789012345678".to_owned())));
    }

    #[test]
    fn a_signed_token_is_refused_for_another_name_late_or_altered() {
        let policy = discord_policy();
        assert!(policy.verify_at("Lucio", "license:Lucio", WORKER_TOKEN, SIGNED_AT).is_err());
        assert!(policy.verify_at("Lucia", "license:Lucia", WORKER_TOKEN, SIGNED_AT + 91 * 86_400).is_err());
        let altered = WORKER_TOKEN.replacen("4c75636961", "4c75636962", 1);
        assert!(policy.verify_at("Lucib", "license:Lucib", &altered, SIGNED_AT).is_err());
        let other_key = AuthPolicy::default().with_discord_keys(vec![[7u8; 32]]);
        assert!(other_key.verify_at("Lucia", "license:Lucia", WORKER_TOKEN, SIGNED_AT).is_err());
    }

    #[test]
    fn with_discord_keys_a_server_without_passphrase_is_not_open() {
        let policy = discord_policy();
        assert!(policy.verify_at("Lucia", "license:Lucia", "", SIGNED_AT).is_err());
        assert!(policy.verify_at("Lucia", "license:Lucia", "deadbeef", SIGNED_AT).is_err());
        assert_eq!(AuthPolicy::default().verify_at("Lucia", "license:Lucia", "", SIGNED_AT), Ok(None));
    }
}
