use crate::events::{Ride, Seen};
use crate::people;
use crate::policecam::is_law;
use audacity6_sdk::natives::{entity, fire, ped, player, vehicle};
use audacity6_sdk::runtime::{invoke, push_arg};
use audacity6_sdk::prelude::*;
use audacity6_sdk::types::joaat;
use audacity6_sdk::ModLog;
use std::collections::HashMap;

const LOOK_EVERY: f64 = 0.5;
const REACH: f32 = 40.0;
/// Killed from a car this long after the last shot: it was the car.
const SHOT_SECONDS: f64 = 3.0;
const HIGH_UP: f32 = 25.0;
const REMEMBER: usize = 1000;
/// Pulling somebody out and getting in takes less than this.
const JACK_SECONDS: f64 = 10.0;
/// `ENTITY::GET_ENTITY_MODEL`: the SDK cuts the model key in half.
const GET_ENTITY_MODEL: u64 = 0x6DEF_2C9A_2589_560C;
const DRIVERS: [(&str, &str); 2] = [("player_jason", "Jason Duval"), ("player_lucia", "Lucia Caminos")];

/// Watches what the player does to others and in what state.
#[derive(Default)]
pub struct Crime {
    look_at: f64,
    shot_at: Option<f64>,
    car: Option<Vehicle>,
    /// Everyone harmed so far, and whether they were dead when last seen.
    victims: HashMap<Ped, bool>,
    /// Alive and near when last looked: the game may leave the dead out of its list.
    around: Vec<Ped>,
    /// Who was pulled out of a car last.
    jacked: Option<(f64, Ped)>,
    /// Who died where.
    fallen: Vec<([f32; 3], Ped)>,
    /// Every car driven so far, and who was pulled out of it.
    rides: HashMap<(u64, u64), (Ride, Option<Ped>)>,
}

impl Crime {
    pub fn look(&mut self, me: Player, now: f64, shooting: bool, clock: (i32, i32)) -> Seen {
        let p = me.ped();
        if shooting {
            self.shot_at = Some(now);
        }
        let riding = ped::is_ped_in_any_vehicle(p, false, false, false);
        let car = Some(ped::get_vehicle_ped_is_using(p, false)).filter(|c| riding && c.is_valid());
        let driving = car.filter(|&c| vehicle::get_driver_of_vehicle(c) == p);
        self.car = driving.or(self.car);
        let mut seen = Seen {
            drunk: ped::_is_ped_drunk(p),
            burning: fire::is_entity_on_fire(p),
            swimming: ped::is_ped_swimming(p),
            parachute: matches!(ped::get_ped_parachute_state(p), 1 | 2),
            car: driving.map(|c| (c.a, c.b)),
            ..Seen::default()
        };
        if ped::is_ped_jacking(p) {
            self.jacked = Some((now, ped::get_jack_target(p)));
        }
        if let Some(c) = driving {
            seen.ride = Some(self.ride(c, now, clock));
            seen.siren = vehicle::is_vehicle_siren_on(c);
            seen.bike = ped::is_ped_on_any_bike(p);
            seen.flying = entity::get_entity_height_above_ground(c, false) > HIGH_UP;
            seen.speed = if seen.flying { 0.0 } else { entity::get_entity_speed(c) };
        }
        if now >= self.look_at {
            self.look_at = now + LOOK_EVERY;
            self.count_victims(p, me.pos(), driving.is_some(), now, &mut seen);
        }
        seen
    }

    /// Where the one who died at `spot` lies now: the dead fall, roll and slide.
    pub fn body(&self, spot: [f32; 3]) -> Option<[f32; 3]> {
        let p = self.fallen.iter().find(|f| f.0 == spot)?.1;
        people::exists(p).then(|| entity::get_entity_coords(p, false)).map(|at| [at.x, at.y, at.z])
    }

    fn ride(&mut self, c: Vehicle, now: f64, clock: (i32, i32)) -> Ride {
        if self.rides.len() > REMEMBER {
            self.rides.clear();
        }
        let jacked = self.jacked;
        let (ride, owner) = self.rides.entry((c.a, c.b)).or_insert_with(|| {
            let owner = jacked.filter(|j| now - j.0 < JACK_SECONDS).map(|j| j.1);
            let model: u64 = invoke(GET_ENTITY_MODEL, |a| push_arg(a, &c));
            let who = player::vi_get_player_character_hash(player::get_player_index()) as u32;
            let driver = DRIVERS.iter().find(|d| joaat(d.0) == who).map_or("", |d| d.1);
            let ride = Ride { model, stolen: false, jacked: owner.is_some(), silent: false, since: clock, driver };
            ModLog::info(&format!("car 0x{model:016X}, jacked {}, stolen {}, driver 0x{who:08X} {driver}", ride.jacked, vehicle::is_vehicle_stolen(c)));
            (ride, owner)
        });
        ride.stolen |= ride.jacked || vehicle::is_vehicle_stolen(c);
        ride.silent |= owner.is_some_and(|o| people::exists(o) && ped::is_ped_dead_or_dying(o, true));
        *ride
    }

    fn count_victims(&mut self, me: Ped, at: Vector3, driving: bool, now: f64, seen: &mut Seen) {
        if self.victims.len() > REMEMBER {
            self.victims.clear();
            self.fallen.clear();
        }
        let shot = self.shot_at.is_some_and(|s| now - s < SHOT_SECONDS);
        let mut near = people::near(me, at, REACH, true);
        let gone: Vec<Ped> = self.around.drain(..).filter(|&p| !near.contains(&p) && people::exists(p)).collect();
        near.extend(gone);
        for p in near {
            let before = self.victims.get(&p).copied();
            if before == Some(true) {
                continue;
            }
            let dead = ped::is_ped_dead_or_dying(p, true);
            if !dead && entity::get_entity_coords(p, true).distance_to(at) <= REACH {
                self.around.push(p);
            }
            if before.is_some() && !dead {
                continue;
            }
            let killer = if dead { ped::get_ped_source_of_death(p) } else { Ped::NONE };
            // Who sits in a car that was rammed was not run over.
            let struck = self.car.is_some_and(|c| {
                dead && killer == c || !ped::is_ped_in_any_vehicle(p, false, false, false) && entity::has_entity_been_damaged_by_entity(p, c, true, false)
            });
            let mine = dead && killer == me;
            if !struck && !mine && before.is_none() {
                continue;
            }
            if before.is_none() && (struck || driving && !shot) {
                seen.hit += 1;
            } else if mine && before.is_none() && !is_law(p) {
                seen.bystanders += 1;
            }
            if dead && is_law(p) {
                seen.officers += 1;
            }
            // Driving over somebody who was dead already is no killing.
            if mine || dead && (before.is_some() || self.car.is_some_and(|c| killer == c)) {
                seen.killed += 1;
                let at = entity::get_entity_coords(p, false);
                let at = [at.x, at.y, at.z];
                self.fallen.push((at, p));
                seen.body = Some(at);
            }
            self.victims.insert(p, dead);
        }
    }
}
