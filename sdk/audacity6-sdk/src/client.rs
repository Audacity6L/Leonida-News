//! Client-side synchronization executor (`ClientSyncApplier`).
//!
//! Runs on the GTA VI client (under `AudacityHook.dll` or a future PC invoker),
//! translates server [`SyncOp`] batches into real `audacity6-natives` calls, maps
//! server [`NetId`]s to local 16-byte [`Entity`] handles, and collects simulation
//! reports for entities owned by this client.

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use crate::natives::{clock, entity, interior, misc, object, ped, streaming, vehicle, weapon};
use crate::runtime::{
    spawn_object, spawn_ped, spawn_vehicle, ClientEntityReport, EntityData, EntityFlags,
    EntityKind, InteriorPatch, NetId, PedData, PedTask, SyncOp, TransformState, VehicleData,
    WorldEnvironment,
};
use crate::types::{Entity, ModelKey, Vector3};

/// Remote entity render delay behind live snapshots (smooths 20 Hz jitter).
const INTERP_DELAY: Duration = Duration::from_millis(100);
/// Maximum dead-reckoning extrapolation window when a packet arrives late.
const MAX_EXTRAPOLATION_SECS: f32 = 0.15;
/// Distance above which a remote ped snaps directly instead of walking via task.
const PED_TELEPORT_DRIFT_METERS: f32 = 4.5;
/// Distance above which a remote vehicle snaps directly instead of blending.
const VEH_TELEPORT_DRIFT_METERS: f32 = 6.0;
/// Minimum interval between re-issuing `task_go_straight_to_coord` for a remote ped.
const PED_TASK_REFRESH_INTERVAL: Duration = Duration::from_millis(100);
/// Maximum number of buffered snapshots retained per remote entity.
const MAX_INTERP_SAMPLES: usize = 16;

#[derive(Clone, Debug)]
struct InterpSample {
    at: Instant,
    transform: TransformState,
}

#[derive(Clone, Debug, Default)]
struct InterpBuffer {
    samples: VecDeque<InterpSample>,
}

impl InterpBuffer {
    fn push(&mut self, at: Instant, transform: TransformState) {
        if self.samples.len() >= MAX_INTERP_SAMPLES {
            self.samples.pop_front();
        }
        self.samples.push_back(InterpSample { at, transform });
    }

    /// Evaluates the interpolated transform at `now - INTERP_DELAY`, falling back to
    /// bounded velocity extrapolation if the newest snapshot is older than `render_time`.
    fn sample(&self, now: Instant) -> Option<TransformState> {
        let latest = self.samples.back()?;
        if self.samples.len() == 1 {
            return Some(latest.transform);
        }
        let render_time = now.checked_sub(INTERP_DELAY).unwrap_or(now);

        // Before oldest sample: clamp to oldest.
        let oldest = self.samples.front()?;
        if render_time <= oldest.at {
            return Some(oldest.transform);
        }

        // After latest sample: bounded velocity extrapolation.
        if render_time >= latest.at {
            let dt = render_time
                .duration_since(latest.at)
                .as_secs_f32()
                .min(MAX_EXTRAPOLATION_SECS);
            let mut tr = latest.transform;
            tr.position = Vector3::new(
                tr.position.x + tr.velocity.x * dt,
                tr.position.y + tr.velocity.y * dt,
                tr.position.z + tr.velocity.z * dt,
            );
            return Some(tr);
        }

        // Find the bracketing pair [prev, next] around render_time.
        for pair in self.samples.iter().zip(self.samples.iter().skip(1)) {
            let (a, b) = pair;
            if render_time >= a.at && render_time <= b.at {
                let span = b.at.duration_since(a.at).as_secs_f32();
                let t = if span > 1e-5 {
                    (render_time.duration_since(a.at).as_secs_f32() / span).clamp(0.0, 1.0)
                } else {
                    1.0
                };
                return Some(lerp_transform(&a.transform, &b.transform, t));
            }
        }
        Some(latest.transform)
    }
}

fn lerp_f32(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

fn lerp_vec3(a: Vector3, b: Vector3, t: f32) -> Vector3 {
    Vector3::new(
        lerp_f32(a.x, b.x, t),
        lerp_f32(a.y, b.y, t),
        lerp_f32(a.z, b.z, t),
    )
}

/// Shortest-arc angle interpolation in degrees (handles 359° -> 1° wraparound).
fn lerp_angle_deg(a: f32, b: f32, t: f32) -> f32 {
    let mut delta = (b - a) % 360.0;
    if delta > 180.0 {
        delta -= 360.0;
    } else if delta < -180.0 {
        delta += 360.0;
    }
    let mut res = (a + delta * t) % 360.0;
    if res < 0.0 {
        res += 360.0;
    }
    res
}

fn lerp_transform(a: &TransformState, b: &TransformState, t: f32) -> TransformState {
    TransformState {
        position: lerp_vec3(a.position, b.position, t),
        rotation: Vector3::new(
            lerp_angle_deg(a.rotation.x, b.rotation.x, t),
            lerp_angle_deg(a.rotation.y, b.rotation.y, t),
            lerp_angle_deg(a.rotation.z, b.rotation.z, t),
        ),
        velocity: lerp_vec3(a.velocity, b.velocity, t),
        heading: lerp_angle_deg(a.heading, b.heading, t),
    }
}

fn distance_3d(a: Vector3, b: Vector3) -> f32 {
    let dx = b.x - a.x;
    let dy = b.y - a.y;
    let dz = b.z - a.z;
    (dx * dx + dy * dy + dz * dz).sqrt()
}

fn speed_2d(v: Vector3) -> f32 {
    (v.x * v.x + v.y * v.y).sqrt()
}

#[derive(Clone, Debug)]
struct LocalReplica {
    local: Entity,
    kind: EntityKind,
    owner: Option<u32>,
    last_repair_seq: u32,
    label: String,
    is_local_avatar: bool,
    interp: InterpBuffer,
    last_task_at: Option<Instant>,
    last_reported_pos: Option<Vector3>,
}

/// Applies server [`SyncOp`] batches to the local GTA VI world via `audacity6-natives`.
pub struct ClientSyncApplier {
    local_player_id: u32,
    replicas: HashMap<NetId, LocalReplica>,
}

impl ClientSyncApplier {
    /// Creates a client sync applier for `local_player_id`.
    pub fn new(local_player_id: u32) -> Self {
        Self {
            local_player_id,
            replicas: HashMap::with_capacity(256),
        }
    }

    /// Returns the local GTA VI `Entity` handle corresponding to a server `NetId`.
    pub fn local_entity(&self, net_id: NetId) -> Option<Entity> {
        self.replicas.get(&net_id).map(|r| r.local)
    }

    /// Returns how many replicated entities are currently active on this client.
    pub fn replica_count(&self) -> usize {
        self.replicas.len()
    }

    /// Binds this client's real local player ped (`PLAYER_PED_ID()`) to the server-assigned
    /// `avatar_net_id` so we upload our live position/rotation and never spawn a duplicate ped.
    pub fn bind_local_avatar(&mut self, avatar_net_id: NetId, local_ped: Entity) {
        self.replicas.insert(
            avatar_net_id,
            LocalReplica {
                local: local_ped,
                kind: EntityKind::Player,
                owner: Some(self.local_player_id),
                last_repair_seq: 0,
                label: format!("Player #{}", self.local_player_id),
                is_local_avatar: true,
                interp: InterpBuffer::default(),
                last_task_at: None,
                last_reported_pos: None,
            },
        );
    }

    /// Returns `(net_id, local_entity, display_label)` for all currently spawned remote players.
    pub fn remote_players(&self) -> Vec<(NetId, Entity, String)> {
        self.replicas
            .iter()
            .filter(|(_, r)| r.kind == EntityKind::Player && !r.is_local_avatar)
            .map(|(&nid, r)| (nid, r.local, r.label.clone()))
            .collect()
    }

    /// Despawns all remote replicas (e.g. on disconnect) while preserving the local player ped.
    pub fn clear_remote_replicas(&mut self) {
        let remote_ids: Vec<NetId> = self
            .replicas
            .iter()
            .filter(|(_, r)| !r.is_local_avatar)
            .map(|(&nid, _)| nid)
            .collect();
        for nid in remote_ids {
            self.handle_despawn(nid);
        }
        self.replicas.clear();
    }

    /// Applies an entire [`SyncOp`] batch from [`ServerWorld::step_sync`].
    pub fn apply_batch(&mut self, ops: &[SyncOp]) {
        for op in ops {
            self.apply_op(op);
        }
    }

    /// Applies a single [`SyncOp`] to the local GTA VI world.
    pub fn apply_op(&mut self, op: &SyncOp) {
        match op {
            SyncOp::Spawn {
                net_id,
                model_key,
                kind,
                transform,
                flags,
                data,
                owner,
            } => {
                self.handle_spawn(*net_id, *model_key, *kind, *transform, *flags, data, *owner);
            }
            SyncOp::Update {
                net_id,
                transform,
                flags,
                data,
                owner,
                ..
            } => {
                self.handle_update(*net_id, *transform, *flags, data.as_ref(), *owner);
            }
            SyncOp::Despawn { net_id } => {
                self.handle_despawn(*net_id);
            }
            SyncOp::InteriorUpdate(patch) => {
                Self::apply_interior_patch(patch);
            }
            SyncOp::WorldEnv(env) => {
                Self::apply_world_env(env);
            }
        }
    }

    fn handle_spawn(
        &mut self,
        net_id: NetId,
        model_key: ModelKey,
        kind: EntityKind,
        transform: TransformState,
        flags: EntityFlags,
        data: &EntityData,
        owner: Option<u32>,
    ) {
        // Never spawn a duplicate ped for our own local player avatar or an existing replica.
        if self.replicas.contains_key(&net_id) {
            return;
        }
        if kind == EntityKind::Player && owner == Some(self.local_player_id) {
            let local_ped = crate::natives::player::player_ped_id();
            if local_ped.is_valid() {
                self.bind_local_avatar(net_id, local_ped);
            }
            return;
        }
        let local = match kind {
            EntityKind::Player | EntityKind::Ped => {
                spawn_ped(model_key, transform.position, transform.heading).or_else(|| {
                    let me = crate::natives::player::player_ped_id();
                    if me.is_valid() {
                        let fallback_model = entity::get_entity_model(me);
                        spawn_ped(u64::from(fallback_model), transform.position, transform.heading)
                    } else {
                        None
                    }
                })
            }
            EntityKind::Vehicle => spawn_vehicle(model_key, transform.position, transform.heading),
            EntityKind::Object => spawn_object(model_key, transform.position),
        };
        let Some(ent) = local else {
            return;
        };
        entity::set_entity_as_mission_entity(ent, true, true);
        Self::apply_transform(ent, &transform);
        Self::apply_flags(ent, &flags);
        let mut repair_seq = 0;
        let label = match data {
            EntityData::Player(pl) => format!("{} (#{})", pl.name, pl.player_id),
            EntityData::Vehicle(v) => {
                repair_seq = v.repair_seq;
                format!("Vehicle #{}", net_id.0)
            }
            _ => format!("Entity #{}", net_id.0),
        };
        self.apply_entity_data(ent, data, 0);
        let mut interp = InterpBuffer::default();
        interp.push(Instant::now(), transform);
        self.replicas.insert(
            net_id,
            LocalReplica {
                local: ent,
                kind,
                owner,
                last_repair_seq: repair_seq,
                label,
                is_local_avatar: false,
                interp,
                last_task_at: None,
                last_reported_pos: None,
            },
        );
    }

    fn handle_update(
        &mut self,
        net_id: NetId,
        transform: Option<TransformState>,
        flags: Option<EntityFlags>,
        data: Option<&EntityData>,
        owner: Option<u32>,
    ) {
        let Some(rep) = self.replicas.get(&net_id).cloned() else {
            return;
        };
        if let Some(new_owner) = owner {
            if let Some(entry) = self.replicas.get_mut(&net_id) {
                entry.owner = Some(new_owner);
            }
        }
        let is_local_owner = rep.owner == Some(self.local_player_id);
        if let Some(tr) = transform {
            if !is_local_owner {
                if let Some(entry) = self.replicas.get_mut(&net_id) {
                    entry.interp.push(Instant::now(), tr);
                }
            }
        }
        if let Some(fl) = flags {
            Self::apply_flags(rep.local, &fl);
        }
        if let Some(d) = data {
            let new_repair = self.apply_entity_data(rep.local, d, rep.last_repair_seq);
            if let Some(entry) = self.replicas.get_mut(&net_id) {
                entry.last_repair_seq = new_repair;
            }
        }
    }

    /// Advances smooth 100 ms snapshot interpolation for all non-owned remote replicas.
    /// Call once per game tick (handled automatically by `Net::poll_and_sync`).
    pub fn tick_interpolation(&mut self) {
        let now = Instant::now();
        for rep in self.replicas.values_mut() {
            if rep.is_local_avatar || rep.owner == Some(self.local_player_id) {
                continue;
            }
            if !entity::does_entity_exist(rep.local) {
                continue;
            }
            let Some(target) = rep.interp.sample(now) else {
                continue;
            };
            match rep.kind {
                EntityKind::Player | EntityKind::Ped => {
                    Self::apply_interpolated_ped(rep, &target, now);
                }
                EntityKind::Vehicle => {
                    Self::apply_interpolated_vehicle(rep.local, &target);
                }
                EntityKind::Object => {
                    Self::apply_transform(rep.local, &target);
                }
            }
        }
    }

    fn apply_interpolated_ped(rep: &mut LocalReplica, target: &TransformState, now: Instant) {
        let current = entity::get_entity_coords(rep.local, false);
        let dist = distance_3d(current, target.position);
        if dist > PED_TELEPORT_DRIFT_METERS {
            Self::apply_transform(rep.local, target);
            rep.last_task_at = Some(now);
            return;
        }
        let horiz_speed = speed_2d(target.velocity);
        if dist > 0.18 || horiz_speed > 0.25 {
            // Map horizontal m/s to GTA move blend ratio (~1.0 walk, ~2.0 run, ~3.0 sprint).
            let blend_speed = (horiz_speed.max(dist * 2.0) / 2.2).clamp(1.0, 3.0);
            let should_issue = rep
                .last_task_at
                .is_none_or(|t| now.duration_since(t) >= PED_TASK_REFRESH_INTERVAL);
            if should_issue {
                crate::natives::task::task_go_straight_to_coord(
                    rep.local,
                    target.position.x,
                    target.position.y,
                    target.position.z,
                    blend_speed,
                    0,
                    250,
                    0,
                    target.heading,
                    0.25,
                    0,
                );
                rep.last_task_at = Some(now);
            }
            entity::set_entity_velocity(rep.local, target.velocity);
        } else {
            let cur_h = entity::get_entity_heading(rep.local);
            entity::set_entity_heading(rep.local, lerp_angle_deg(cur_h, target.heading, 0.25));
        }
    }

    fn apply_interpolated_vehicle(ent: Entity, target: &TransformState) {
        let current = entity::get_entity_coords(ent, false);
        let dist = distance_3d(current, target.position);
        if dist > VEH_TELEPORT_DRIFT_METERS {
            Self::apply_transform(ent, target);
            return;
        }
        let cur_rot = entity::get_entity_rotation(ent, 2);
        let cur_h = entity::get_entity_heading(ent);
        let blend = if dist > 1.5 { 0.45 } else { 0.28 };
        let blended = TransformState {
            position: lerp_vec3(current, target.position, blend),
            rotation: Vector3::new(
                lerp_angle_deg(cur_rot.x, target.rotation.x, blend),
                lerp_angle_deg(cur_rot.y, target.rotation.y, blend),
                lerp_angle_deg(cur_rot.z, target.rotation.z, blend),
            ),
            velocity: target.velocity,
            heading: lerp_angle_deg(cur_h, target.heading, blend),
        };
        Self::apply_transform(ent, &blended);
    }

    fn handle_despawn(&mut self, net_id: NetId) {
        let Some(mut rep) = self.replicas.remove(&net_id) else {
            return;
        };
        if rep.is_local_avatar || !entity::does_entity_exist(rep.local) {
            return;
        }
        entity::set_entity_as_mission_entity(rep.local, true, true);
        let ptr = (&mut rep.local as *mut Entity) as u64;
        match rep.kind {
            EntityKind::Vehicle => vehicle::delete_vehicle(ptr),
            EntityKind::Ped | EntityKind::Player => ped::delete_ped(ptr),
            EntityKind::Object => object::delete_object(ptr),
        }
    }

    fn apply_transform(ent: Entity, tr: &TransformState) {
        entity::set_entity_coords(ent, tr.position, false, false, false, false, -1.0);
        entity::set_entity_rotation(ent, tr.rotation, 2, true);
        entity::set_entity_heading(ent, tr.heading);
        entity::set_entity_velocity(ent, tr.velocity);
    }

    fn apply_flags(ent: Entity, fl: &EntityFlags) {
        entity::freeze_entity_position(ent, fl.frozen);
        entity::set_entity_invincible(ent, fl.invincible);
        entity::set_entity_visible(ent, fl.visible);
        entity::set_entity_alpha(ent, i32::from(fl.alpha), false);
        entity::set_entity_collision(ent, fl.collision, false, false);
        entity::set_entity_max_health(ent, fl.max_health);
        entity::set_entity_health(ent, fl.health, Entity::NONE, false, false);
    }

    fn apply_entity_data(&self, ent: Entity, data: &EntityData, prev_repair_seq: u32) -> u32 {
        match data {
            EntityData::Ped(p) => {
                self.apply_ped_data(ent, p);
                prev_repair_seq
            }
            EntityData::Vehicle(v) => {
                self.apply_vehicle_data(ent, v, prev_repair_seq);
                v.repair_seq
            }
            EntityData::Object(o) => {
                entity::set_entity_dynamic(ent, o.dynamic_physics);
                object::set_object_tint_index(ent, o.tint_index);
                prev_repair_seq
            }
            EntityData::Player(pl) => {
                ped::set_ped_max_health(ent, 200);
                // Sync passenger / driver vehicle seat for remote players
                if let Some((veh_net, seat)) = pl.in_vehicle {
                    if let Some(veh_local) = self.local_entity(veh_net)
                        && !ped::is_ped_in_vehicle(ent, veh_local, false, false, false)
                    {
                        ped::set_ped_into_vehicle(ent, veh_local, seat);
                    }
                }
                // Sync visible held weapon for remote players
                if pl.current_weapon != 0 {
                    weapon::set_current_ped_weapon(ent, pl.current_weapon, true, 0, false, false, 0);
                }
                prev_repair_seq
            }
        }
    }

    fn apply_ped_data(&self, ent: Entity, p: &PedData) {
        if let Some((veh_net, seat)) = p.in_vehicle {
            if let Some(veh_local) = self.local_entity(veh_net) {
                if !ped::is_ped_in_vehicle(ent, veh_local, false, false, false) {
                    ped::set_ped_into_vehicle(ent, veh_local, seat);
                }
            }
        }
        match p.task {
            PedTask::Idle => {}
            PedTask::Wander => {
                crate::natives::task::task_wander_standard(ent, 10.0, 10);
            }
            PedTask::GoTo { target, speed } => {
                crate::natives::task::task_go_straight_to_coord(
                    ent, target.x, target.y, target.z, speed, 0, -1, 0, 0.0, 0.0, 0,
                );
            }
            PedTask::EnterVehicle { vehicle: vnet, seat } => {
                if let Some(veh_local) = self.local_entity(vnet) {
                    crate::natives::task::task_enter_vehicle(ent, veh_local, -1, seat, 2.0, 1);
                }
            }
            PedTask::Scenario(hash) => {
                crate::natives::task::task_start_scenario_in_place_hash(ent, hash, 0, true, 0, -1.0, false);
            }
        }
    }

    fn apply_vehicle_data(&self, ent: Entity, v: &VehicleData, prev_repair_seq: u32) {
        if v.repair_seq > prev_repair_seq {
            vehicle::set_vehicle_fixed(ent);
        }
        vehicle::set_vehicle_engine_on(ent, v.engine_on, true, false);
        vehicle::set_vehicle_engine_health(ent, v.engine_health);
        vehicle::set_vehicle_body_health(ent, v.body_health);
        for wheel in 0..8i32 {
            let should_burst = (v.burst_tires & (1u8 << wheel)) != 0;
            let is_burst = vehicle::is_vehicle_tyre_burst(ent, wheel, false);
            if should_burst && !is_burst {
                vehicle::set_vehicle_tyre_burst(ent, wheel, true, 1000.0);
            } else if !should_burst && is_burst {
                vehicle::set_vehicle_tyre_fixed(ent, wheel);
            }
        }
        vehicle::set_vehicle_doors_locked(ent, v.doors_locked);
        vehicle::set_vehicle_lights(ent, v.lights_mode);
        vehicle::set_vehicle_act_as_if_has_siren_on(ent, v.siren_on);
        vehicle::set_vehicle_mod_kit(ent, v.mod_kit);
        for (door_idx, &open) in v.doors_open.iter().enumerate() {
            if open {
                vehicle::set_vehicle_door_open(ent, door_idx as i32, false, false);
            } else if vehicle::is_vehicle_door_fully_open(ent, door_idx as i32) {
                vehicle::set_vehicle_door_shut(ent, door_idx as i32, false);
            }
        }
        if v.exploded {
            vehicle::explode_vehicle(ent, true, false, Entity::NONE);
        }
    }

    fn apply_interior_patch(patch: &InteriorPatch) {
        match patch {
            InteriorPatch::SetEntitySet {
                interior_id,
                set_hash,
                active,
                ..
            } => {
                if *active {
                    interior::activate_interior_entity_set(*interior_id, *set_hash as i32, 0, true);
                } else {
                    interior::deactivate_interior_entity_set(*interior_id, *set_hash as i32, true);
                }
            }
            InteriorPatch::SetIpl { ipl_hash, active, .. } => {
                if *active {
                    streaming::request_ipl_hash(*ipl_hash);
                } else {
                    streaming::remove_ipl(u64::from(*ipl_hash));
                }
            }
            InteriorPatch::SetDoor { .. } => {
                // Door system natives will bind here once mapped in NativeDB.
            }
            InteriorPatch::PinInterior {
                interior_id,
                pinned,
                ..
            } => {
                if *pinned {
                    interior::pin_interior_in_memory(*interior_id);
                } else {
                    interior::unpin_interior(*interior_id);
                }
            }
        }
    }

    fn apply_world_env(env: &WorldEnvironment) {
        clock::set_clock_time(
            i32::from(env.hour),
            i32::from(env.minute),
            i32::from(env.second),
            !env.time_frozen,
        );
        misc::set_weather_type(env.weather_hash, false, false, true, 0.0, false, false);
    }

    /// Collects live transforms, visible weapon, passenger seat, and vehicle damage
    /// for all entities currently owned by this client to send back to [`ServerWorld::apply_client_report`].
    pub fn collect_owned_reports(&mut self, dt_secs: f32) -> Vec<ClientEntityReport> {
        let mut reports = Vec::new();
        // Snapshot local vehicle handle -> NetId mapping for passenger seat resolution
        let vehicle_map: Vec<(Entity, NetId)> = self
            .replicas
            .iter()
            .filter(|(_, r)| r.kind == EntityKind::Vehicle)
            .map(|(&nid, r)| (r.local, nid))
            .collect();

        for (&net_id, rep) in &mut self.replicas {
            if rep.owner != Some(self.local_player_id) {
                continue;
            }
            if !entity::does_entity_exist(rep.local) {
                continue;
            }
            let pos = entity::get_entity_coords(rep.local, true);
            let rot = entity::get_entity_rotation(rep.local, 2);
            let heading = entity::get_entity_heading(rep.local);
            let health = entity::get_entity_health(rep.local);
            let velocity = if let Some(prev) = rep.last_reported_pos
                && dt_secs > 1e-3
                && distance_3d(prev, pos) < 80.0
            {
                Vector3::new(
                    (pos.x - prev.x) / dt_secs,
                    (pos.y - prev.y) / dt_secs,
                    (pos.z - prev.z) / dt_secs,
                )
            } else {
                Vector3::ZERO
            };
            rep.last_reported_pos = Some(pos);

            let mut current_weapon = None;
            let mut in_vehicle = None;
            let mut vehicle_engine_health = None;
            let mut vehicle_body_health = None;
            let mut vehicle_burst_tires = None;

            if rep.kind == EntityKind::Player {
                let mut w_hash: u32 = 0;
                if weapon::get_current_ped_weapon(rep.local, (&mut w_hash as *mut u32) as u64, 0, false) {
                    current_weapon = Some(w_hash);
                }
                if ped::is_ped_in_any_vehicle(rep.local, false, false, false) {
                    let veh_ent = ped::get_vehicle_ped_is_using(rep.local, false);
                    let seat = ped::get_seat_ped_is_using(rep.local);
                    if let Some(&(_, vnet)) = vehicle_map.iter().find(|&&(e, _)| e == veh_ent) {
                        in_vehicle = Some(Some((vnet, seat)));
                    }
                } else {
                    in_vehicle = Some(None);
                }
            } else if rep.kind == EntityKind::Vehicle {
                vehicle_engine_health = Some(vehicle::get_vehicle_engine_health(rep.local));
                vehicle_body_health = Some(vehicle::get_vehicle_body_health(rep.local));
                let mut mask: u8 = 0;
                for wheel in 0..8i32 {
                    if vehicle::is_vehicle_tyre_burst(rep.local, wheel, false) {
                        mask |= 1u8 << wheel;
                    }
                }
                vehicle_burst_tires = Some(mask);
            }

            reports.push(ClientEntityReport {
                net_id,
                transform: TransformState {
                    position: pos,
                    rotation: rot,
                    velocity,
                    heading,
                },
                health: Some(health),
                dt_secs,
                current_weapon,
                in_vehicle,
                vehicle_engine_health,
                vehicle_body_health,
                vehicle_burst_tires,
            });
        }
        reports
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn angle_lerp_takes_shortest_arc_across_zero() {
        let mid = lerp_angle_deg(350.0, 10.0, 0.5);
        assert!((mid - 0.0).abs() < 1e-3 || (mid - 360.0).abs() < 1e-3, "got {mid}");

        let quarter = lerp_angle_deg(10.0, 350.0, 0.5);
        assert!((quarter - 0.0).abs() < 1e-3 || (quarter - 360.0).abs() < 1e-3, "got {quarter}");
    }

    #[test]
    fn interp_buffer_interpolates_at_100ms_delay() {
        let t0 = Instant::now();
        let mut buf = InterpBuffer::default();
        buf.push(
            t0,
            TransformState {
                position: Vector3::new(0.0, 0.0, 0.0),
                rotation: Vector3::ZERO,
                velocity: Vector3::new(10.0, 0.0, 0.0),
                heading: 0.0,
            },
        );
        buf.push(
            t0 + Duration::from_millis(100),
            TransformState {
                position: Vector3::new(10.0, 0.0, 0.0),
                rotation: Vector3::ZERO,
                velocity: Vector3::new(10.0, 0.0, 0.0),
                heading: 90.0,
            },
        );

        let sampled = buf.sample(t0 + Duration::from_millis(150)).unwrap();
        assert!((sampled.position.x - 5.0).abs() < 1e-2, "got {}", sampled.position.x);
        assert!((sampled.heading - 45.0).abs() < 1e-2, "got {}", sampled.heading);
    }
}
