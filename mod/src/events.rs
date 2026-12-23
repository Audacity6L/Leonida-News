/// From here on the shots are part of the news.
pub const SHOTS_MIN: u32 = 5;
pub const HIT_MIN: u32 = 3;
const SHOTS_QUIET: f64 = 15.0;
const CHASE_STARS: i32 = 2;
const CLEAR_HOLD: f64 = 5.0;
const GAP_RESET: f64 = 5.0;
/// On the run again after this long: the arrest or death did not hold.
const UP_AGAIN: f64 = 10.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    Escaped,
    Arrested,
    Died,
}

/// What `crime` saw in one tick; the counts are new ones.
#[derive(Clone, Copy, Debug, Default)]
pub struct Seen {
    pub hit: u32,
    pub officers: u32,
    pub bystanders: u32,
    pub speed: f32,
    pub car: Option<(u64, u64)>,
    pub drunk: bool,
    pub siren: bool,
    pub bike: bool,
    pub flying: bool,
    pub swimming: bool,
    pub parachute: bool,
    pub burning: bool,
}

/// A whole chase, with the shots and victims that led to it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Facts {
    pub shots: u32,
    pub hit: u32,
    pub officers: u32,
    pub bystanders: u32,
    /// Metres per second, on the ground.
    pub top_speed: f32,
    pub cars: Vec<(u64, u64)>,
    pub seconds: f64,
    pub driving: f64,
    pub riding: f64,
    pub drunk: bool,
    pub siren: bool,
    pub flying: bool,
    /// At the end of the chase.
    pub swimming: bool,
    pub parachute: bool,
    pub burning: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct Sample {
    pub now: f64,
    pub shooting: bool,
    pub wanted: i32,
    pub dead: bool,
    pub arrested: bool,
    pub street: u32,
    pub clock: (i32, i32),
    pub seen: Seen,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Event {
    pub kind: Kind,
    pub street: u32,
    pub stars: i32,
    pub facts: Facts,
    /// When the chase ended, not when the player woke up in hospital.
    pub clock: (i32, i32),
}

struct Chase {
    street: u32,
    clock: (i32, i32),
    peak: i32,
    end: Option<(Kind, f64)>,
    clear_since: Option<f64>,
}

/// One event per chase, once it is over.
#[derive(Default)]
pub struct Detector {
    last: Option<f64>,
    facts: Facts,
    act_at: f64,
    chase: Option<Chase>,
}

impl Detector {
    pub fn update(&mut self, s: Sample) -> Option<Event> {
        let step = self.last.map_or(0.0, |l| (s.now - l).min(1.0));
        let gap = self.last.is_some_and(|l| s.now - l > GAP_RESET);
        self.last = Some(s.now);
        // Loading a save skips ticks and clears the wanted level: only a chase that
        // ended in death or arrest is still news after such a gap.
        if gap {
            let event = self.chase.take().filter(|c| c.end.is_some()).and_then(|c| self.event(c));
            self.facts = Facts::default();
            if event.is_some() {
                return event;
            }
        }
        let (f, seen) = (&mut self.facts, s.seen);
        f.shots += s.shooting as u32;
        f.hit += seen.hit;
        f.officers += seen.officers;
        f.bystanders += seen.bystanders;
        if s.shooting || seen.hit + seen.officers + seen.bystanders > 0 {
            self.act_at = s.now;
        } else if self.chase.is_none() && s.now - self.act_at >= SHOTS_QUIET {
            *f = Facts::default();
        }
        if s.wanted > 0 {
            f.note(seen, step);
        }
        if s.wanted > 0 {
            let c = self.chase.get_or_insert(Chase { street: 0, clock: s.clock, peak: 0, end: None, clear_since: None });
            c.peak = c.peak.max(s.wanted);
            c.clear_since = None;
            if c.end.is_none() {
                (c.street, c.clock) = (s.street, s.clock);
            }
        }
        let c = self.chase.as_mut()?;
        if s.dead || s.arrested {
            let kind = c.end.map_or(if s.dead { Kind::Died } else { Kind::Arrested }, |e| e.0);
            c.end = Some((kind, s.now));
        }
        if s.wanted > 0 {
            c.end = c.end.filter(|e| s.now - e.1 < UP_AGAIN);
            return None;
        }
        if s.now - *c.clear_since.get_or_insert(s.now) < CLEAR_HOLD {
            return None;
        }
        let c = self.chase.take()?;
        let event = self.event(c);
        self.facts = Facts::default();
        event
    }

    fn event(&self, c: Chase) -> Option<Event> {
        (c.peak >= CHASE_STARS || self.facts.shots >= SHOTS_MIN || self.facts.hit >= HIT_MIN || self.facts.officers > 0).then(|| Event {
            kind: c.end.map_or(Kind::Escaped, |e| e.0),
            street: c.street,
            stars: c.peak,
            facts: self.facts.clone(),
            clock: c.clock,
        })
    }
}

impl Facts {
    fn note(&mut self, s: Seen, step: f64) {
        self.seconds += step;
        self.top_speed = self.top_speed.max(s.speed);
        if let Some(car) = s.car {
            self.driving += step;
            if !self.cars.contains(&car) {
                self.cars.push(car);
            }
        }
        if s.bike {
            self.riding += step;
        }
        self.drunk |= s.drunk;
        self.siren |= s.siren;
        self.flying |= s.flying;
        self.parachute |= s.parachute;
        self.burning |= s.burning;
        self.swimming = s.swimming;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CALM: Sample = Sample { now: 0.0, shooting: false, wanted: 0, dead: false, arrested: false, street: 7, clock: (21, 5), seen: QUIET };
    const QUIET: Seen = Seen {
        hit: 0,
        officers: 0,
        bystanders: 0,
        speed: 0.0,
        car: None,
        drunk: false,
        siren: false,
        bike: false,
        flying: false,
        swimming: false,
        parachute: false,
        burning: false,
    };

    fn run(d: &mut Detector, from: f64, to: f64, s: Sample) -> Vec<Event> {
        (0..((to - from) * 2.0) as u32).filter_map(|i| d.update(Sample { now: from + i as f64 * 0.5, ..s })).collect()
    }

    fn wanted(stars: i32) -> Sample {
        Sample { wanted: stars, ..CALM }
    }

    fn kinds(e: &[Event]) -> Vec<Kind> {
        e.iter().map(|e| e.kind).collect()
    }

    #[test]
    fn a_long_chase_with_several_shootouts_is_one_article_after_the_escape() {
        let mut d = Detector::default();
        let fight = Sample { shooting: true, ..wanted(5) };
        for i in 0..5 {
            let t = i as f64 * 60.0;
            assert!(run(&mut d, t, t + 5.0, fight).is_empty());
            assert!(run(&mut d, t + 5.0, t + 60.0, wanted(4)).is_empty());
        }
        let e = run(&mut d, 300.0, 400.0, Sample { clock: (23, 0), ..CALM });
        assert_eq!(e.len(), 1);
        assert_eq!((e[0].kind, e[0].street, e[0].stars, e[0].facts.shots, e[0].clock), (Kind::Escaped, 7, 5, 50, (21, 5)));
        assert!((e[0].facts.seconds - 299.5).abs() < 0.01);
    }

    #[test]
    fn one_star_is_news_only_with_shots() {
        let mut d = Detector::default();
        run(&mut d, 0.0, 10.0, wanted(1));
        assert!(run(&mut d, 10.0, 30.0, CALM).is_empty());
        // The shots that brought the police count too.
        run(&mut d, 30.0, 35.0, Sample { shooting: true, ..CALM });
        run(&mut d, 35.0, 45.0, wanted(1));
        assert_eq!(run(&mut d, 45.0, 60.0, CALM)[0].facts.shots, 10);
    }

    #[test]
    fn shots_without_police_are_not_news() {
        let mut d = Detector::default();
        run(&mut d, 0.0, 10.0, Sample { shooting: true, ..CALM });
        assert!(run(&mut d, 10.0, 40.0, CALM).is_empty());
        run(&mut d, 40.0, 50.0, wanted(2));
        assert_eq!(run(&mut d, 50.0, 60.0, CALM)[0].facts.shots, 0);
    }

    #[test]
    fn a_short_drop_to_zero_does_not_end_the_chase() {
        let mut d = Detector::default();
        run(&mut d, 0.0, 10.0, wanted(2));
        assert!(run(&mut d, 10.0, 12.0, CALM).is_empty());
        assert!(run(&mut d, 12.0, 20.0, wanted(2)).is_empty());
        assert_eq!(kinds(&run(&mut d, 20.0, 40.0, CALM)), [Kind::Escaped]);
    }

    #[test]
    fn death_and_arrest_are_told_apart_with_and_without_a_gap() {
        for (down, kind) in [(Sample { dead: true, ..wanted(2) }, Kind::Died), (Sample { arrested: true, ..wanted(2) }, Kind::Arrested)] {
            for next in [12.0, 40.0] {
                let mut d = Detector::default();
                run(&mut d, 0.0, 10.0, wanted(2));
                assert!(run(&mut d, 10.0, 12.0, down).is_empty());
                let e = run(&mut d, next, next + 20.0, Sample { clock: (3, 0), street: 9, ..CALM });
                assert_eq!((kinds(&e), e[0].clock, e[0].street), (vec![kind], (21, 5), 7));
            }
        }
    }

    #[test]
    fn a_chase_remembers_what_was_seen_and_the_next_one_starts_clean() {
        let mut d = Detector::default();
        // Three run over before any police came: news even with one star.
        for i in 0..3 {
            d.update(Sample { now: i as f64, seen: Seen { hit: 1, ..QUIET }, ..CALM });
        }
        let car = |n| Seen { car: Some((n, 0)), drunk: n == 1, speed: 40.0 + n as f32, ..QUIET };
        run(&mut d, 3.0, 10.0, Sample { seen: car(1), ..wanted(1) });
        run(&mut d, 10.0, 20.0, Sample { seen: car(2), ..wanted(1) });
        run(&mut d, 20.0, 21.0, Sample { seen: Seen { swimming: true, ..QUIET }, ..wanted(1) });
        let f = run(&mut d, 21.0, 30.0, CALM).remove(0).facts;
        assert_eq!((f.hit, f.cars.len(), f.top_speed, f.drunk, f.swimming, f.siren), (3, 2, 42.0, true, true, false));
        assert!(f.driving < f.seconds);
        run(&mut d, 30.0, 40.0, wanted(2));
        let f = run(&mut d, 40.0, 50.0, CALM).remove(0).facts;
        assert!(f.hit == 0 && !f.drunk && f.cars.is_empty());
    }

    #[test]
    fn breaking_free_from_an_arrest_is_an_escape_in_the_end() {
        let mut d = Detector::default();
        run(&mut d, 0.0, 5.0, Sample { arrested: true, ..wanted(2) });
        run(&mut d, 5.0, 30.0, wanted(3));
        assert_eq!(kinds(&run(&mut d, 30.0, 40.0, CALM)), [Kind::Escaped]);
    }

    #[test]
    fn loading_a_save_mid_chase_is_not_an_escape() {
        let mut d = Detector::default();
        run(&mut d, 0.0, 10.0, Sample { shooting: true, ..wanted(2) });
        assert!(run(&mut d, 60.0, 100.0, CALM).is_empty());
    }
}
