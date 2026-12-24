use crate::camera::Scene;
use crate::people;
use crate::photo::{self, Photo};
use audacity6_sdk::natives::{cam, entity, ped, shapetest};
use audacity6_sdk::prelude::*;
use audacity6_sdk::types::joaat;
use audacity6_sdk::ModLog;
use std::thread::JoinHandle;

const REACH: f32 = 45.0;
const NEAREST: f32 = 6.0;
/// A windscreen camera sees what is ahead of the car: cosine of the angle.
const AHEAD: f32 = 0.6;

/// The helicopter's crew is looked for in a sphere above the street.
const SKY_CENTRE: f32 = 100.0;
const SKY_RADIUS: f32 = 90.0;
const SKY_LOWEST: f32 = 15.0;

/// The player is out of a picture this many degrees off its middle.
const OUT_OF_VIEW: f32 = 60.0;

/// Metres that a picture of a body shows from edge to edge.
const BODY_FRAME: f32 = 5.0;

const WALL_HEIGHT: f32 = 3.5;
const WALL_LOWEST: f32 = 1.5;
const WALL_REACH: std::ops::RangeInclusive<f32> = 4.0..=22.0;
const WALL_BEST: f32 = 10.0;
const WALL_RAYS: u32 = 12;

/// Where a bystander may stand: metres away, metres above the player's
/// middle, degrees off the way the player faces.
const WITNESS_FAR: [f32; 3] = [9.0, 6.0, 13.0];
const WITNESS_HIGH: [f32; 2] = [0.8, 3.0];
const WITNESS_SIDE: [f32; 8] = [35.0, -35.0, 70.0, -70.0, 140.0, -140.0, 180.0, 0.0];

/// Buildings and props, no cars or people.
const SOLID: i32 = 1 | 16;

#[derive(Clone, Copy, PartialEq, Debug)]
struct View {
    from: [f32; 3],
    fov: f32,
    name: &'static str,
}

/// Sees the player as the police, a helicopter or a security camera would.
pub struct PoliceCam {
    me: Player,
    /// A crime scene to show instead of the player, who must not be seen.
    pub body: Option<[f32; 3]>,
    camera: Option<i32>,
    /// The last reason in the log; the same one again is not worth a line.
    noted: std::cell::RefCell<String>,
    pub view: &'static str,
}

pub fn is_law(p: Ped) -> bool {
    let group = ped::get_ped_relationship_group_hash(p);
    group == joaat("COP") || group == joaat("LAW")
}

fn xyz(v: Vector3) -> [f32; 3] {
    [v.x, v.y, v.z]
}

fn vec(p: [f32; 3]) -> Vector3 {
    Vector3::new(p[0], p[1], p[2])
}

fn distance(a: [f32; 3], b: [f32; 3]) -> f32 {
    (0..3).map(|i| (a[i] - b[i]).powi(2)).sum::<f32>().sqrt()
}

/// The first solid thing between two points: `Some(None)` if there is none,
/// `None` if the game gave no answer.
fn probe(from: [f32; 3], to: [f32; 3], ignore: Ped) -> Option<Option<([f32; 3], [f32; 3])>> {
    let test = shapetest::start_expensive_synchronous_shape_test_los_probe(vec(from), vec(to), SOLID, ignore, 7);
    #[repr(C, align(16))]
    #[derive(Default)]
    struct Out([[u32; 4]; 4]);
    let mut out = Out::default();
    let first = &raw mut out.0 as u64;
    let [hit, place, normal, thing] = [0, 16, 32, 48].map(|o| Any::from(first + o));
    let state = shapetest::get_shape_test_result(test, hit, place, normal, thing, false);
    // SAFETY: a live local; volatile because the native writes it through the raw addresses.
    let out = unsafe { std::ptr::read_volatile(&out) }.0;
    let point = |i: usize| [0, 1, 2].map(|k| f32::from_bits(out[i][k]));
    (state == 2).then(|| (out[0][0] & 0xFF != 0).then(|| (point(1), point(2))))
}

fn clear(from: [f32; 3], to: [f32; 3], ignore: Ped) -> bool {
    probe(from, to, ignore) == Some(None)
}

/// Degrees that show some 25 m around the player.
fn zoom(far: f32) -> f32 {
    (2.0 * (12.5 / far).atan().to_degrees()).clamp(8.0, 50.0)
}

/// The spot on a wall whose distance suits a security camera best.
fn best_wall(hits: impl Iterator<Item = (f32, [f32; 3], [f32; 3])>) -> Vec<[f32; 3]> {
    let mut walls: Vec<(f32, [f32; 3])> = hits
        .filter(|(far, _, normal)| WALL_REACH.contains(far) && normal[2].abs() < 0.3)
        .map(|(far, at, normal)| ((far - WALL_BEST).abs(), [0, 1, 2].map(|i| at[i] + normal[i] * 0.4)))
        .collect();
    walls.sort_by(|a, b| a.0.total_cmp(&b.0));
    walls.into_iter().map(|w| w.1).collect()
}

/// `far` metres from `at`, turned `side` degrees off `ahead`.
fn beside(at: [f32; 3], ahead: [f32; 2], side: f32, far: f32, high: f32) -> [f32; 3] {
    let (s, c) = (ahead[1].atan2(ahead[0]) + side.to_radians()).sin_cos();
    [at[0] + c * far, at[1] + s * far, at[2] + high]
}

/// The first view there is that was not used last time, else that one again.
fn choose(last: &str, views: [&dyn Fn() -> Option<View>; 3]) -> Option<View> {
    let mut again = None;
    for look in views {
        match look() {
            Some(v) if v.name != last => return Some(v),
            Some(v) => again = Some(v),
            None => {}
        }
    }
    again
}

impl PoliceCam {
    pub fn new(me: Player) -> Self {
        Self { me, body: None, camera: None, noted: Default::default(), view: "" }
    }

    pub fn follow(&mut self, me: Player) {
        self.me = me;
    }

    fn target(&self) -> [f32; 3] {
        self.body.unwrap_or_else(|| xyz(self.me.pos()))
    }

    /// Whether a picture from there would give the player away.
    fn tells(&self, from: [f32; 3]) -> bool {
        let Some(body) = self.body else { return false };
        let me = xyz(self.me.pos());
        angle(from, body, me) < OUT_OF_VIEW && !matches!(probe(from, me, self.me.ped()), Some(Some(_)))
    }

    fn helicopter(&self) -> Option<View> {
        let target = xyz(self.me.pos());
        let centre = vec([target[0], target[1], target[2] + SKY_CENTRE]);
        let crew = people::near(self.me.ped(), centre, SKY_RADIUS, false).into_iter().find(|&p| {
            entity::get_entity_coords(p, true).z - target[2] > SKY_LOWEST
                && ped::is_ped_in_any_vehicle(p, false, false, false)
                && is_law(p)
        })?;
        let craft = ped::get_vehicle_ped_is_using(crew, false);
        if !craft.is_valid() {
            return None;
        }
        let from = xyz(entity::get_offset_from_entity_in_world_coords(craft, Vector3::new(0.0, 2.0, -1.8)));
        clear(from, target, self.me.ped()).then(|| View { from, fov: zoom(distance(from, target)), name: "helicopter" })
    }

    /// On a wall near the player. The game's own camera props are part of the
    /// buildings and cannot be asked for.
    fn security_camera(&self) -> Option<View> {
        let me = self.me.ped();
        let target = self.target();
        let up = |h: f32| [target[0], target[1], target[2] + h];
        let height = match probe(up(0.8), up(WALL_HEIGHT + 0.5), me)? {
            None => WALL_HEIGHT,
            Some((ceiling, _)) => ceiling[2] - target[2] - 0.4,
        };
        if height < WALL_LOWEST {
            return None;
        }
        let start = up(height);
        let hits = (0..WALL_RAYS).filter_map(|i| {
            let (s, c) = (i as f32 * std::f32::consts::TAU / WALL_RAYS as f32).sin_cos();
            let reach = *WALL_REACH.end();
            let (at, normal) = probe(start, [start[0] + c * reach, start[1] + s * reach, start[2]], me)??;
            Some((distance(start, at), at, normal))
        });
        let from = best_wall(hits).into_iter().find(|&from| clear(from, up(0.5), me) && !self.tells(from))?;
        Some(View { from, fov: 65.0, name: "security camera" })
    }

    /// From the chest or the car of the nearest officer who sees the player.
    fn officer(&self) -> Option<View> {
        let me = self.me.ped();
        let target = self.me.pos();
        let mut best: Option<(f32, View)> = None;
        for cop in people::near(me, target, REACH, false) {
            if !is_law(cop) {
                continue;
            }
            let at = entity::get_entity_coords(cop, true);
            let (dx, dy) = (target.x - at.x, target.y - at.y);
            let far = dx.hypot(dy);
            if !(NEAREST..=REACH).contains(&far) || best.as_ref().is_some_and(|b| b.0 <= far) {
                continue;
            }
            if !entity::has_entity_clear_los_to_entity(cop, me, true, true) {
                continue;
            }
            let (from, name) = if ped::is_ped_in_any_vehicle(cop, false, false, false) {
                let car = ped::get_vehicle_ped_is_using(cop, false);
                let ahead = entity::get_entity_forward_vector(car);
                if !car.is_valid() || (ahead.x * dx + ahead.y * dy) / far < AHEAD {
                    continue;
                }
                (entity::get_offset_from_entity_in_world_coords(car, Vector3::new(0.0, 0.9, 0.95)), "dashcam")
            } else {
                (Vector3::new(at.x + dx / far * 0.4, at.y + dy / far * 0.4, at.z + 0.4), "bodycam")
            };
            best = Some((far, View { from: xyz(from), fov: 60.0, name }));
        }
        best.map(|b| b.1)
    }

    fn place(&self) -> Option<View> {
        if self.body.is_some() {
            let view = self.security_camera().or_else(|| self.witness())?;
            let far = distance(view.from, self.target());
            return Some(View { fov: (2.0 * (BODY_FRAME / 2.0 / far).atan().to_degrees()).clamp(12.0, 50.0), ..view });
        }
        choose(self.view, [&|| self.helicopter(), &|| self.officer(), &|| self.security_camera()]).or_else(|| self.witness())
    }

    /// Someone with a phone nearby: works wherever there is a free line.
    fn witness(&self) -> Option<View> {
        let me = self.me.ped();
        let target = self.target();
        let eye = [target[0], target[1], target[2] + 0.4];
        let ahead = entity::get_entity_forward_vector(me);
        for high in WITNESS_HIGH {
            for far in WITNESS_FAR {
                for side in WITNESS_SIDE {
                    let from = beside(target, [ahead.x, ahead.y], side, far, high);
                    if !matches!(probe(eye, from, me), Some(Some(_))) && !self.tells(from) {
                        return Some(View { from, fov: 55.0, name: "witness" });
                    }
                }
            }
        }
        None
    }
}

/// Degrees between two things seen from `from`.
fn angle(from: [f32; 3], a: [f32; 3], b: [f32; 3]) -> f32 {
    let dot: f32 = (0..3).map(|i| (a[i] - from[i]) * (b[i] - from[i])).sum();
    (dot / (distance(a, from) * distance(b, from)).max(0.01)).clamp(-1.0, 1.0).acos().to_degrees()
}

/// Pitch and heading in radians, the game's unit on this build.
fn aim(from: [f32; 3], at: [f32; 3]) -> (f32, f32) {
    let [x, y, z] = [0, 1, 2].map(|i| at[i] - from[i]);
    (z.atan2(x.hypot(y)), (-x).atan2(y))
}

impl Scene for PoliceCam {
    fn enter(&mut self) -> bool {
        if cam::is_screen_faded_out() {
            return false;
        }
        let Some(view) = self.place() else {
            self.note("no spot with a clear view");
            return false;
        };
        let camera = cam::create_camera(joaat("DEFAULT_SCRIPTED_CAMERA"), false);
        if camera < 0 {
            self.note("the game made no camera");
            return false;
        }
        let (pitch, heading) = aim(view.from, self.target());
        cam::set_cam_coord(camera, vec(view.from), false);
        cam::set_cam_rot(camera, Vector3::new(pitch, 0.0, heading), 2, false);
        cam::set_cam_fov(camera, view.fov);
        cam::set_cam_active(camera, true);
        cam::render_script_cams(true, false, 0, true, false, 0);
        self.camera = Some(camera);
        self.view = view.name;
        self.noted.take();
        let far = distance(view.from, self.target());
        let what = if self.body.is_some() { "crime scene, " } else { "" };
        ModLog::info(&format!("photo: {what}{} from {far:.0} m", view.name));
        true
    }

    fn leave(&mut self) {
        if let Some(camera) = self.camera.take() {
            cam::render_script_cams(false, false, 0, true, false, 0);
            cam::set_cam_active(camera, false);
            cam::destroy_cam(camera, false);
        }
    }

    fn note(&self, why: &str) {
        if self.noted.replace(why.to_string()) != why {
            ModLog::info(&format!("no photo: {why}"));
        }
    }

    fn shoot(&self) -> JoinHandle<Option<Photo>> {
        std::thread::spawn(|| photo::window_of(std::process::id()).and_then(photo::take))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f32::consts::{FRAC_PI_2, FRAC_PI_4};

    fn view(name: &'static str) -> Option<View> {
        Some(View { from: [0.0; 3], fov: 60.0, name })
    }

    #[test]
    fn views_take_turns_unless_there_is_only_one() {
        let (heli, cop) = (|| view("H"), || view("B"));
        let name = |last, views| choose(last, views).map(|v| v.name);
        assert_eq!(name("", [&heli, &cop, &|| None]), Some("H"));
        assert_eq!(name("H", [&heli, &cop, &|| None]), Some("B"));
        assert_eq!(name("H", [&heli, &|| None, &|| None]), Some("H"));
        assert_eq!(name("H", [&|| None, &|| None, &|| None]), None);
    }

    #[test]
    fn a_security_camera_hangs_off_a_wall_at_a_good_distance() {
        let wall = [1.0, 0.0, 0.0];
        let hits = [(2.0, [2.0; 3], wall), (20.0, [20.0; 3], wall), (9.0, [9.0; 3], wall), (10.0, [10.0; 3], [0.0, 0.0, 1.0])];
        assert_eq!(best_wall(hits.into_iter()), [[9.4, 9.0, 9.0], [20.4, 20.0, 20.0]]);
    }

    #[test]
    fn a_witness_stands_beside_the_way_the_player_faces() {
        let p = beside([10.0, 10.0, 1.0], [0.0, 1.0], 90.0, 5.0, 2.0);
        assert!(distance(p, [5.0, 10.0, 3.0]) < 1e-4);
    }

    #[test]
    fn the_helicopter_zooms_in_with_distance() {
        assert!(zoom(100.0) < zoom(50.0));
        assert_eq!((zoom(5.0), zoom(900.0)), (50.0, 8.0));
    }

    #[test]
    fn what_is_beside_or_behind_the_camera_is_out_of_the_picture() {
        let off = |b| angle([0.0; 3], [0.0, 5.0, 0.0], b);
        assert!(off([1.0, 9.0, 0.0]) < OUT_OF_VIEW);
        assert!(off([9.0, 0.0, 0.0]) > OUT_OF_VIEW && off([0.0, -9.0, 0.0]) > OUT_OF_VIEW);
    }

    #[test]
    fn north_is_zero_and_west_a_quarter_turn() {
        assert_eq!(aim([0.0; 3], [0.0, 5.0, 0.0]), (0.0, 0.0));
        assert_eq!(aim([0.0; 3], [-5.0, 0.0, 0.0]), (0.0, FRAC_PI_2));
        assert!((aim([0.0; 3], [0.0, 5.0, -5.0]).0 + FRAC_PI_4).abs() < 1e-6);
    }
}
