//! Proximity & radio-channel Opus voice routing for 30–100+ players.

use std::collections::{HashMap, HashSet};
use audacity6_runtime::RoutingBucket;
use audacity6_types::Vector3;

/// Voice proximity and radio settings.
#[derive(Clone, Copy, Debug)]
pub struct VoiceConfig {
    /// Maximum hearing distance for local proximity voice (default: `32.0` m).
    pub proximity_range: f32,
    /// Maximum Opus packet payload bytes accepted per frame (default: `1024`).
    pub max_frame_bytes: usize,
}

impl Default for VoiceConfig {
    fn default() -> Self {
        Self {
            proximity_range: 32.0,
            max_frame_bytes: 1024,
        }
    }
}

/// Tracks per-player radio channels and mutes to route voice frames with zero waste.
#[derive(Default)]
pub struct VoiceRelay {
    config: VoiceConfig,
    muted_players: HashSet<u32>,
    radio_subscriptions: HashMap<u32, HashSet<u32>>,
}

impl VoiceRelay {
    pub fn new(config: VoiceConfig) -> Self {
        Self {
            config,
            muted_players: HashSet::new(),
            radio_subscriptions: HashMap::new(),
        }
    }

    pub fn set_muted(&mut self, player_id: u32, muted: bool) {
        if muted {
            self.muted_players.insert(player_id);
        } else {
            self.muted_players.remove(&player_id);
        }
    }

    pub fn join_radio(&mut self, player_id: u32, channel: u32) {
        self.radio_subscriptions
            .entry(player_id)
            .or_default()
            .insert(channel);
    }

    pub fn leave_radio(&mut self, player_id: u32, channel: u32) {
        if let Some(set) = self.radio_subscriptions.get_mut(&player_id) {
            set.remove(&channel);
        }
    }

    pub fn remove_player(&mut self, player_id: u32) {
        self.muted_players.remove(&player_id);
        self.radio_subscriptions.remove(&player_id);
    }

    /// Computes which target players should receive a voice frame from `sender_id`.
    pub fn route_targets<'a, I>(
        &self,
        sender_id: u32,
        sender_pos: Vector3,
        sender_bucket: RoutingBucket,
        radio_channel: Option<u32>,
        frame_len: usize,
        listeners: I,
    ) -> Vec<u32>
    where
        I: Iterator<Item = (u32, Vector3, RoutingBucket)>,
    {
        if self.muted_players.contains(&sender_id) || frame_len == 0 || frame_len > self.config.max_frame_bytes {
            return Vec::new();
        }
        let max_d2 = self.config.proximity_range * self.config.proximity_range;
        let mut targets = Vec::new();
        for (pid, pos, bucket) in listeners {
            if pid == sender_id {
                continue;
            }
            if let Some(ch) = radio_channel {
                let subscribed = self
                    .radio_subscriptions
                    .get(&pid)
                    .is_some_and(|s| s.contains(&ch));
                if subscribed {
                    targets.push(pid);
                    continue;
                }
            }
            if bucket == sender_bucket && sender_pos.distance_squared(pos) <= max_d2 {
                targets.push(pid);
            }
        }
        targets
    }
}
