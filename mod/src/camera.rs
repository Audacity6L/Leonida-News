use crate::photo::Photo;
use std::path::PathBuf;
use std::sync::Arc;
use std::thread::JoinHandle;

const LOOK_EVERY: f64 = 1.0;
/// Older photos no longer show the scene.
const FRESH: f64 = 180.0;
/// After a failed try: no flicker of views.
const RETRY: f64 = 10.0;
/// Better an earlier real photo than a stock picture.
const REUSE: f64 = 900.0;
/// Until the picture on screen has settled on the other view.
const SETTLE_TICKS: u32 = 6;
/// The player gets the view back after this, photo or not.
const LONGEST: f64 = 1.0;

/// Another view of the scene, which the player sees too while it lasts.
pub trait Scene {
    fn enter(&mut self) -> bool;
    fn leave(&mut self);
    fn note(&self, why: &str);
    fn shoot(&self) -> JoinHandle<Option<Photo>>;
}

struct Shot {
    since: f64,
    ticks: u32,
    job: Option<JoinHandle<Option<Photo>>>,
}

/// Takes one photo per article while something is going on.
#[derive(Default)]
pub struct Camera {
    shot: Option<Shot>,
    last: Option<(f64, Arc<Photo>)>,
    before: Option<(f64, Arc<Photo>)>,
    next_at: f64,
}

impl Camera {
    /// Says whether a photo was taken just now.
    pub fn update(&mut self, now: f64, action: bool, scene: &mut impl Scene) -> bool {
        if let Some(shot) = &mut self.shot {
            shot.ticks += 1;
            if shot.ticks == SETTLE_TICKS && action {
                shot.job = Some(scene.shoot());
            }
            let done = shot.job.as_ref().is_some_and(|j| j.is_finished());
            if done || !action || now - shot.since >= LONGEST {
                scene.leave();
                let photo = shot.job.take().filter(|_| done && action).and_then(|j| j.join().ok().flatten());
                self.last = photo.map(|p| (now, Arc::new(p)));
                if self.last.is_none() && action {
                    scene.note(if done { "empty picture" } else { "picture took too long" });
                }
                self.shot = None;
                self.next_at = now + if self.last.is_some() || !action { LOOK_EVERY } else { RETRY };
                return self.last.is_some();
            }
            return false;
        }
        let have = self.last.as_ref().is_some_and(|l| now - l.0 <= FRESH);
        if action && !have && now >= self.next_at {
            self.next_at = now + LOOK_EVERY;
            if scene.enter() {
                self.shot = Some(Shot { since: now, ticks: 0, job: None });
            } else {
                self.next_at = now + RETRY / 2.0;
            }
        }
        false
    }

    /// The latest photo, for one article; the next article gets a new one.
    pub fn hand_out(&mut self, now: f64) -> Option<Arc<Photo>> {
        let photo = self.last.take().filter(|l| now - l.0 <= FRESH)?;
        self.before = Some(photo.clone());
        Some(photo.1)
    }

    /// For a new scene: no picture of the one before.
    pub fn forget(&mut self) {
        (self.last, self.before) = (None, None);
    }

    pub fn has_any(&self, now: f64) -> bool {
        let good = |p: &Option<(f64, Arc<Photo>)>, age| p.as_ref().is_some_and(|p| now - p.0 <= age);
        good(&self.last, FRESH) || good(&self.before, REUSE)
    }

    /// As `hand_out`, else the photo before it once more.
    pub fn any(&mut self, now: f64) -> Option<Arc<Photo>> {
        let again = self.before.as_ref().filter(|b| now - b.0 <= REUSE).map(|b| b.1.clone());
        self.hand_out(now).or(again)
    }

    pub fn stop(&mut self, scene: &mut impl Scene) {
        if let Some(shot) = self.shot.take() {
            scene.leave();
            if let Some(job) = shot.job {
                let _ = job.join();
            }
        }
    }
}

/// The crosshair and the colours of the special ability fade out after use.
const CALM_AFTER: f64 = 1.5;

/// Whether the picture has been free of aiming for a moment.
#[derive(Default)]
pub struct Calm {
    busy_at: Option<f64>,
}

impl Calm {
    pub fn update(&mut self, now: f64, busy: bool) -> bool {
        if busy {
            self.busy_at = Some(now);
        }
        self.busy_at.is_none_or(|b| now - b >= CALM_AFTER)
    }
}

const WATCH: f64 = 10.0;

/// A file that exists only while a new photo is being tried out. Still there
/// at the next start, it says that the game did not survive that.
pub struct Fuse {
    path: PathBuf,
    until: Option<f64>,
}

impl Fuse {
    /// Also says whether the last run ended while a photo was being tried out.
    pub fn new(path: PathBuf) -> (Self, bool) {
        let blown = std::fs::remove_file(&path).is_ok();
        (Self { path, until: None }, blown)
    }

    pub fn light(&mut self, now: f64) {
        if self.until.is_none() {
            let _ = std::fs::write(&self.path, "trying out photos\n");
        }
        self.until = Some(now + WATCH);
    }

    pub fn update(&mut self, now: f64) {
        if self.until.is_some_and(|u| now >= u) {
            self.put_out();
        }
    }

    pub fn put_out(&mut self) {
        if self.until.take().is_some() {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Fake {
        entered: u32,
        on: bool,
        stuck: bool,
    }

    impl Scene for Fake {
        fn enter(&mut self) -> bool {
            self.entered += 1;
            self.on = true;
            true
        }
        fn leave(&mut self) {
            self.on = false;
        }
        fn note(&self, _: &str) {}
        fn shoot(&self) -> JoinHandle<Option<Photo>> {
            let stuck = self.stuck;
            let job = std::thread::spawn(move || {
                if stuck {
                    std::thread::sleep(std::time::Duration::from_millis(300));
                }
                Some(vec![1])
            });
            while !stuck && !job.is_finished() {
                std::thread::yield_now();
            }
            job
        }
    }

    fn run(c: &mut Camera, s: &mut Fake, from: f64, to: f64, action: bool) {
        for i in 0..((to - from) / 0.04) as u32 {
            c.update(from + i as f64 * 0.04, action, s);
        }
    }

    #[test]
    fn one_change_of_view_per_article() {
        let (mut c, mut s) = (Camera::default(), Fake::default());
        run(&mut c, &mut s, 0.0, 20.0, true);
        assert_eq!((s.entered, s.on), (1, false));
        assert!(c.hand_out(20.0).is_some() && c.hand_out(20.0).is_none());
        assert!(c.has_any(20.0) && c.any(20.0).is_some());
        run(&mut c, &mut s, 20.0, 30.0, true);
        assert_eq!((s.entered, s.on), (2, false));
        assert!(c.hand_out(2000.0).is_none() && !c.has_any(2000.0) && c.any(2000.0).is_none());
    }

    #[test]
    fn aiming_spoils_a_photo_and_the_moment_after() {
        let mut calm = Calm::default();
        assert!(calm.update(0.0, false));
        assert!(!calm.update(1.0, true) && !calm.update(2.0, false));
        assert!(calm.update(2.6, false));

        let (mut c, mut s) = (Camera::default(), Fake::default());
        for i in 0..SETTLE_TICKS {
            c.update(i as f64 * 0.04, true, &mut s);
        }
        c.update(0.3, false, &mut s);
        assert!(!s.on && !c.has_any(0.3));
        run(&mut c, &mut s, 2.0, 5.0, true);
        assert!(c.has_any(5.0));
    }

    #[test]
    fn the_player_always_gets_the_view_back() {
        let (mut c, mut s) = (Camera::default(), Fake { stuck: true, ..Default::default() });
        run(&mut c, &mut s, 0.0, 9.0, true);
        assert_eq!((s.entered, s.on), (1, false));
        let (mut c, mut s) = (Camera::default(), Fake::default());
        c.update(0.0, true, &mut s);
        assert!(s.on);
        c.update(0.04, false, &mut s);
        assert!(!s.on);
        c.update(2.0, true, &mut s);
        assert!(s.on);
        c.stop(&mut s);
        assert!(!s.on);
    }

    #[test]
    fn the_fuse_tells_the_next_start_about_a_crash_only() {
        let path = std::env::temp_dir().join(format!("news-fuse-{}", std::process::id()));
        let (mut f, blown) = Fuse::new(path.clone());
        assert!(!blown);
        f.light(0.0);
        f.update(5.0);
        assert!(path.exists());
        assert!(Fuse::new(path.clone()).1);
        f.light(6.0);
        f.update(30.0);
        assert!(!Fuse::new(path).1);
    }
}
