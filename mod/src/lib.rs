mod articles;
mod camera;
mod crime;
mod events;
mod phone;
mod photo;
mod picture;
mod policecam;
mod shutter;

use articles::{parse_streets, Article, Config, Newsroom};
use audacity6_sdk::natives::{cam, clock, pathfind, ped, player};
use audacity6_sdk::prelude::*;
use audacity6_sdk::{ModApi, ModLog};
use camera::{Calm, Camera, Fuse};
use crime::Crime;
use events::{Detector, Sample};
use phone::{Live, Own, Phone};
use picture::Pictures;
use policecam::PoliceCam;
use shutter::Shutter;
use std::collections::HashSet;
use std::ffi::CString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

const NEWS_FILE: &str = include_str!("../data/news.txt");
const STREETS_FILE: &str = include_str!("../data/streets.tsv");
const SYNC_SECONDS: f64 = 3.0;
/// A full check now and then, in case the game loaded its texts anew.
const FULL_SECONDS: f64 = 60.0;
/// How long a due article waits for its photo.
const PHOTO_SECONDS: f64 = 60.0;
/// The slot of the special ability that slows time and tints the picture.
const FOCUS: i32 = 0;
/// The hand is still moving after the phone task has ended.
const AWAY_SECONDS: f64 = 2.0;
/// Farther away than this a photo no longer shows the place of the news.
const SCENE_METRES: f32 = 150.0;
const RESCAN_SECONDS: f64 = 15.0;

static STOP: AtomicBool = AtomicBool::new(false);
static APP: Mutex<Option<App>> = Mutex::new(None);

fn app() -> MutexGuard<'static, Option<App>> {
    APP.lock().unwrap_or_else(|e| e.into_inner())
}

audacity6_sdk::mod_entry! {
    id: "news",
    on_start: || {
        *app() = Some(App::new());
        ModLog::info("loaded");
    },
    on_tick: |me| {
        if let Some(app) = app().as_mut() {
            app.tick(me);
        }
    },
    on_stop: || {
        if let Some(mut app) = app().take() {
            STOP.store(true, Ordering::Relaxed);
            if let Some(search) = app.search.take() {
                let _ = search.join();
            }
            if let Some(scene) = &mut app.scene {
                app.camera.stop(scene);
            }
            if let Some(shutter) = &mut app.shutter {
                shutter.stop();
            }
            app.phone.restore(&Own);
            app.pictures.remove_hook();
            app.fuse.put_out();
        }
    },
}

struct App {
    start: Instant,
    detector: Detector,
    crime: Crime,
    room: Newsroom,
    street: u32,
    street_at: f64,
    logged: HashSet<u32>,
    phone: Phone,
    usable: bool,
    live: Vec<Live>,
    sync_at: f64,
    full_at: f64,
    search: Option<JoinHandle<Option<usize>>>,
    scan_at: f64,
    missed: bool,
    problem: &'static str,
    photos: bool,
    camera: Camera,
    scene: Option<PoliceCam>,
    waiting: Option<f64>,
    calm: Calm,
    /// Where the police last had the player.
    scene_at: Vector3,
    held_at: Option<f64>,
    shutter: Option<Shutter>,
    pictures: Pictures,
    fuse: Fuse,
    drawn: bool,
}

/// The game's car chase article: police cars at night, a cop holding back
/// onlookers. The one police picture seen in the app, so it serves
/// every article that has no photo of its own.
const TEMPLATE: u32 = 0x1776_6798;

/// Never freed: the game may still read words it looked up earlier.
fn leak(text: String) -> usize {
    CString::new(text.replace('\0', "")).unwrap_or_default().into_raw() as usize
}

fn load(dir: &Path, name: &str, default: &str) -> String {
    let path = dir.join(name);
    if !path.exists() {
        let _ = std::fs::create_dir_all(dir);
        let _ = std::fs::write(&path, default);
    }
    std::fs::read_to_string(&path).unwrap_or_else(|e| {
        ModLog::info(&format!("{} not readable ({e}), using the default", path.display()));
        default.to_string()
    })
}

fn street_at(pos: Vector3) -> u32 {
    let (mut street, mut crossing) = (0u64, 0u64);
    pathfind::get_street_name_at_coord(
        pos,
        Any::from(&mut street as *mut u64 as u64),
        Any::from(&mut crossing as *mut u64 as u64),
    );
    // SAFETY: a live local; volatile because the native writes it through the raw address.
    unsafe { std::ptr::read_volatile(&street) as u32 }
}

impl App {
    fn new() -> Self {
        let dir = ModApi::config_path()
            .and_then(|p| p.parent().map(Path::to_path_buf))
            .unwrap_or_else(|| PathBuf::from("mods/a6config/news"));
        let config = Config::parse(&load(&dir, "news.txt", NEWS_FILE));
        let (photos, flash) = (config.photos, config.flash);
        let streets = parse_streets(&load(&dir, "streets.tsv", STREETS_FILE));
        let seed = SystemTime::now().duration_since(UNIX_EPOCH).map_or(1, |d| d.as_nanos() as u64);
        let phone = Phone::new(audacity6_sdk::runtime::game_base());
        let usable = phone.known_build(&Own);
        let (fuse, blown) = Fuse::new(dir.join("photo.test"));
        if blown {
            ModLog::info("the game ended while trying out a photo, no photos this time");
        }
        if !usable {
            ModLog::info("unknown game version, leaving the News app alone");
        }
        let room = Newsroom::new(config, streets, seed);
        if room.is_empty() {
            ModLog::info("news.txt has no articles, delete it to get the default back");
        }
        Self {
            start: Instant::now(),
            detector: Detector::default(),
            crime: Crime::default(),
            room,
            street: 0,
            street_at: f64::NEG_INFINITY,
            logged: HashSet::new(),
            phone,
            usable,
            live: Vec::new(),
            sync_at: 0.0,
            full_at: 0.0,
            search: None,
            scan_at: 0.0,
            missed: false,
            problem: "",
            photos: photos && usable && !blown,
            camera: Camera::default(),
            scene: None,
            waiting: None,
            calm: Calm::default(),
            scene_at: Vector3::default(),
            held_at: None,
            shutter: flash.then(|| Shutter::new(dir.join("camera.wav"))),
            pictures: Pictures::new(audacity6_sdk::runtime::game_base()),
            fuse,
            drawn: false,
        }
    }

    fn tick(&mut self, me: Player) {
        let now = self.start.elapsed().as_secs_f64();
        if now - self.street_at >= 1.0 {
            self.street_at = now;
            self.street = street_at(me.pos());
        }
        let p = me.ped();
        let shooting = ped::is_ped_shooting(p);
        let sample = Sample {
            now,
            shooting,
            seen: self.crime.look(me, now, shooting),
            wanted: player::get_player_wanted_level(p),
            dead: ped::is_ped_dead_or_dying(p, true),
            arrested: player::is_player_being_arrested(p, true),
            street: self.street,
            clock: (clock::get_clock_hours(), clock::get_clock_minutes()),
        };
        let in_hand = ped::is_ped_running_mobile_phone_task(p, false);
        if in_hand {
            self.held_at = Some(now);
        }
        let busy = self.held_at.is_some_and(|h| now - h < AWAY_SECONDS);
        if sample.wanted > 0 {
            self.scene_at = me.pos();
        }
        if self.photos {
            let scene = self.scene.get_or_insert_with(|| PoliceCam::new(me));
            scene.follow(me);
            // Not in the hospital or at the police station.
            let there = me.pos().distance_to(self.scene_at) < SCENE_METRES;
            let news = sample.wanted > 0 || (there && self.room.needs_photo() && !self.camera.has_any(now));
            let aiming = cam::is_aim_cam_active() || player::is_player_free_aiming(player::get_player_index());
            let calm = self.calm.update(now, sample.shooting || aiming || player::is_special_ability_active(p, FOCUS));
            let taken = self.camera.update(now, news && calm && !sample.dead && !sample.arrested && !busy, scene);
            if let Some(shutter) = &mut self.shutter {
                if taken {
                    shutter.fire(now);
                }
                shutter.draw(now);
            }
        }
        if let Some(e) = self.detector.update(sample) {
            let f = &e.facts;
            ModLog::info(&format!(
                "{:?}: {} stars, {:.0} s, {} shots, {} hit, {} officers, {} bystanders, {:.0} m/s, {} cars, drunk {}, street 0x{:08X}",
                e.kind, e.stars, f.seconds, f.shots, f.hit, f.officers, f.bystanders, f.top_speed, f.cars.len(), f.drunk, e.street
            ));
            if e.street != 0 && !self.room.knows(e.street) && self.logged.insert(e.street) {
                let c = me.pos();
                ModLog::info(&format!("unknown street 0x{:08X} near {:.0}, {:.0}", e.street, c.x, c.y));
            }
            self.room.report(e, now, self.camera.hand_out(now));
        }
        if self.usable {
            self.update_phone(now, busy);
            self.watch_photos(now, in_hand);
        }
    }

    fn update_phone(&mut self, now: f64, busy: bool) {
        if !self.phone.found() {
            self.search_list(now);
            return;
        }
        // Never move articles around under the player's finger.
        let due = self.room.is_due(now);
        if busy {
            self.waiting = None;
        }
        if busy || now < self.sync_at || (self.live.is_empty() && !due) {
            return;
        }
        if due && self.photos && self.room.needs_photo() && !self.camera.has_any(now) {
            if now - *self.waiting.get_or_insert(now) < PHOTO_SECONDS {
                return;
            }
        }
        self.waiting = None;
        self.sync_at = now + SYNC_SECONDS;
        if !due && now < self.full_at && self.phone.settled(&Own) {
            return;
        }
        self.full_at = now + FULL_SECONDS;
        let Some(delivered) = self.phone.delivered(&Own) else { return };
        let began = Instant::now();
        let mut fresh = false;
        while let Some(a) = self.room.publish_due(now).cloned() {
            let a = Article { photo: a.photo.clone().or_else(|| self.camera.any(now)), ..a };
            fresh = true;
            let picture = self.develop(&a, now);
            let live = self.compose(&a, delivered, picture);
            self.live.insert(0, live);
            let with = if picture.is_some() { format!(" (photo: {})", self.scene.as_ref().map_or("", |s| s.view)) } else { String::new() };
            ModLog::info(&format!("in the News app: {}{with}", a.title));
        }
        self.live.truncate(self.room.articles.len());
        // The game may deliver the article whose picture we borrowed.
        if let Some(free) = self.phone.free_pictures(&Own) {
            for l in &mut self.live {
                l.picture = l.picture.filter(|k| free.contains(k));
            }
            let keep: Vec<u64> = self.live.iter().filter_map(|l| l.picture).collect();
            self.pictures.retain(&keep);
        }
        let problem = self.phone.show(&Own, &self.live).err().unwrap_or("");
        if fresh {
            ModLog::info(&format!("publishing took {} ms", began.elapsed().as_millis()));
        }
        if problem != self.problem {
            self.problem = problem;
            if !problem.is_empty() {
                ModLog::info(problem);
            }
        }
    }

    /// The first drawing of a photo is the risky moment.
    fn watch_photos(&mut self, now: f64, in_hand: bool) {
        if !self.drawn && self.live.iter().any(|l| l.picture.is_some()) {
            if self.pictures.drawn() > 0 {
                self.drawn = true;
                self.fuse.light(now);
                ModLog::info("photo shown on the phone");
            } else if in_hand {
                self.fuse.light(now);
            }
        }
        self.fuse.update(now);
    }

    /// Puts the article's photo under a picture key no shown article uses.
    fn develop(&mut self, a: &Article, now: f64) -> Option<u64> {
        let photo = a.photo.as_ref().filter(|_| self.photos)?;
        let keep: Vec<u64> = self.live.iter().filter_map(|l| l.picture).collect();
        let key = self.phone.free_pictures(&Own)?.into_iter().find(|k| !keep.contains(k))?;
        self.fuse.light(now);
        match self.pictures.add(key, photo, &keep) {
            Ok(()) => Some(key),
            Err(why) => {
                ModLog::info(why);
                None
            }
        }
    }

    fn search_list(&mut self, now: f64) {
        match self.search.take_if(|s| s.is_finished()) {
            Some(done) => match done.join().ok().flatten() {
                Some(at) => {
                    self.missed = false;
                    self.phone.use_list(at);
                    ModLog::info(&format!("found the article list of the News app (0x{at:X})"));
                }
                None => {
                    self.scan_at = now + RESCAN_SECONDS;
                    if !self.missed {
                        self.missed = true;
                        ModLog::info("article list not found, still looking");
                    }
                }
            },
            None if self.search.is_none() && now >= self.scan_at => {
                let phone = Phone::new(audacity6_sdk::runtime::game_base());
                STOP.store(false, Ordering::Relaxed);
                self.search = Some(std::thread::spawn(move || phone.find_list(&Own, &STOP)));
            }
            None => {}
        }
    }

    fn compose(&self, a: &Article, pos: usize, picture: Option<u64>) -> Live {
        let body = match self.phone.author(&Own, TEMPLATE) {
            Some(name) => format!("By {name}~n~~n~{}", a.body),
            None => a.body.clone(),
        };
        Live { title: leak(a.title.clone()), body: leak(body), template: TEMPLATE, picture, pos }
    }
}
