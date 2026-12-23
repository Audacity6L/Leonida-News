use crate::events::Seen;
use crate::policecam::{is_law, peds_near};
use audacity6_sdk::natives::{entity, fire, ped, vehicle};
use audacity6_sdk::prelude::*;
use std::collections::HashMap;

const LOOK_EVERY: f64 = 0.5;
const REACH: f32 = 40.0;
/// Killed from a car this long after the last shot: it was the car.
const SHOT_SECONDS: f64 = 3.0;
const HIGH_UP: f32 = 25.0;
const REMEMBER: usize = 1000;

/// Watches what the player does to others and in what state.
#[derive(Default)]
pub struct Crime {
    look_at: f64,
    shot_at: Option<f64>,
    car: Option<Vehicle>,
    /// Everyone harmed so far, and whether they were dead when last seen.
    victims: HashMap<Ped, bool>,
}

impl Crime {
    pub fn look(&mut self, me: Player, now: f64, shooting: bool) -> Seen {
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
        if let Some(c) = driving {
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

    fn count_victims(&mut self, me: Ped, at: Vector3, driving: bool, now: f64, seen: &mut Seen) {
        if self.victims.len() > REMEMBER {
            self.victims.clear();
        }
        let shot = self.shot_at.is_some_and(|s| now - s < SHOT_SECONDS);
        for p in peds_near(at, REACH, true) {
            let before = self.victims.get(&p).copied();
            if p == me || before == Some(true) {
                continue;
            }
            let dead = ped::is_ped_dead_or_dying(p, true);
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
            self.victims.insert(p, dead);
        }
    }
}
