use crate::events::{Event, Kind, HIT_MIN, SHOTS_MIN};
use crate::photo::Photo;
use std::collections::HashMap;
use std::sync::Arc;

const MAX_ARTICLES: usize = 12;
const UNKNOWN_PLACE: &str = "Leonida";

pub struct Config {
    pub delay: (f64, f64),
    pub photos: bool,
    pub flash: bool,
    /// Percent of the articles that are plain absurd.
    weird: f64,
    templates: HashMap<String, Vec<(String, String)>>,
    /// Single sentences, `outcome.*`, `also.*` and `extra`, and the words of `pool.*`.
    lines: HashMap<String, Vec<String>>,
}

impl Config {
    pub fn parse(text: &str) -> Self {
        let mut c = Self { delay: (60.0, 180.0), photos: true, flash: true, weird: 40.0, templates: HashMap::new(), lines: HashMap::new() };
        let mut section = String::new();
        for line in text.trim_start_matches('\u{feff}').lines().map(str::trim) {
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
                section = name.trim().to_lowercase();
            } else if section.is_empty() {
                let Some((k, v)) = line.split_once('=') else { continue };
                let v = v.trim().to_lowercase();
                match (k.trim(), v.parse::<f64>().ok().filter(|s| s.is_finite() && *s >= 0.0)) {
                    ("photos", _) => c.photos = v != "off",
                    ("flash", _) => c.flash = v != "off",
                    ("weird", Some(s)) => c.weird = s,
                    ("delay_min", Some(s)) => c.delay.0 = s,
                    ("delay_max", Some(s)) => c.delay.1 = s,
                    _ => {}
                }
            } else if section.contains('.') || section == "extra" {
                c.lines.entry(section.clone()).or_default().push(line.to_string());
            } else if let Some((title, body)) = line.split_once('|') {
                let entry = (title.trim().to_string(), body.trim().to_string());
                c.templates.entry(section.clone()).or_default().push(entry);
            }
        }
        c.delay.1 = c.delay.1.max(c.delay.0);
        c
    }
}

/// Percent of the articles with an odd detail more.
const EXTRA: f64 = 60.0;
const MPH: f32 = 2.237;

/// What the chase was about, most striking first. The names are sections of
/// the news file; the last one always fits.
fn scenarios(e: &Event) -> Vec<&'static str> {
    let f = &e.facts;
    let over = e.kind != Kind::Escaped;
    let all = [
        ("drunk_rampage", f.drunk && f.hit >= HIT_MIN),
        ("rampage", f.hit >= 8),
        ("officers_down", f.officers >= 3),
        ("drunk", f.drunk),
        ("on_fire", f.burning),
        ("parachute", f.parachute),
        ("aircraft", f.flying),
        ("emergency_vehicle", f.siren),
        ("run_over", f.hit >= HIT_MIN),
        ("massacre", f.bystanders >= 3),
        ("swimming", f.swimming),
        ("speeding", f.top_speed * MPH >= 110.0),
        ("car_hopping", f.cars.len() >= 4),
        ("marathon", f.seconds >= 480.0),
        ("short", over && f.seconds < 45.0),
        ("motorbike", f.riding > f.seconds / 2.0),
        ("on_foot", f.cars.is_empty() && f.seconds >= 60.0),
        ("five_stars", e.stars >= 5),
        ("shooting", f.shots >= SHOTS_MIN),
        ("night", e.clock.0 < 5),
        ("chase", true),
    ];
    all.into_iter().filter(|s| s.1).map(|s| s.0).collect()
}

pub fn parse_streets(text: &str) -> HashMap<u32, String> {
    text.trim_start_matches('\u{feff}')
        .lines()
        .filter_map(|l| {
            let (hash, name) = l.trim().split_once('\t')?;
            let hash = hash.trim().trim_start_matches("0x").trim_start_matches("0X");
            Some((u32::from_str_radix(hash, 16).ok()?, name.trim().to_string()))
        })
        .collect()
}

#[derive(Clone, Debug)]
pub struct Article {
    pub title: String,
    pub body: String,
    pub at: f64,
    pub photo: Option<Arc<Photo>>,
}

pub struct Newsroom {
    config: Config,
    streets: HashMap<u32, String>,
    pending: Vec<Article>,
    pub articles: Vec<Article>,
    /// What was used last, per section.
    used: HashMap<String, Vec<usize>>,
    /// The scenarios of the last two articles.
    told: [&'static str; 2],
    seed: u64,
}

impl Newsroom {
    pub fn new(config: Config, streets: HashMap<u32, String>, seed: u64) -> Self {
        Self { config, streets, pending: Vec::new(), articles: Vec::new(), used: HashMap::new(), told: [""; 2], seed: seed | 1 }
    }

    pub fn knows(&self, street: u32) -> bool {
        self.streets.contains_key(&street)
    }

    fn random(&mut self) -> u64 {
        self.seed ^= self.seed << 13;
        self.seed ^= self.seed >> 7;
        self.seed ^= self.seed << 17;
        self.seed
    }

    pub fn is_empty(&self) -> bool {
        self.config.templates.is_empty()
    }

    fn chance(&mut self, percent: f64) -> bool {
        ((self.random() >> 20) % 100) as f64 + 0.5 < percent
    }

    /// Any of `count`, but none of those used last.
    fn pick(&mut self, name: &str, count: usize) -> usize {
        let random = (self.random() >> 20) as usize;
        let used = self.used.entry(name.to_string()).or_default();
        used.drain(..used.len().saturating_sub(count * 2 / 3));
        let fresh: Vec<usize> = (0..count).filter(|i| !used.contains(i)).collect();
        let i = fresh[random % fresh.len()];
        used.push(i);
        i
    }

    /// A random word for every `{name}` that has a pool; `{name2}` is another one.
    fn words(&mut self, text: &str) -> HashMap<String, String> {
        let mut out = HashMap::new();
        for name in text.split('{').skip(1).filter_map(|t| t.split_once('}')).map(|t| t.0) {
            let pool = format!("pool.{}", name.trim_end_matches(|c: char| c.is_ascii_digit()));
            if !out.contains_key(name) {
                if let Some(word) = self.line(&pool) {
                    out.insert(name.to_string(), word);
                }
            }
        }
        out
    }

    fn line(&mut self, name: &str) -> Option<String> {
        let lines = self.config.lines.get(name).filter(|l| !l.is_empty())?.clone();
        Some(lines[self.pick(name, lines.len())].clone())
    }

    pub fn report(&mut self, e: Event, now: f64, photo: Option<Arc<Photo>>) {
        let mut fit = scenarios(&e);
        fit.retain(|s| self.config.templates.contains_key(*s));
        let Some(&first) = fit.first() else { return };
        let story = fit.iter().copied().find(|s| !self.told.contains(s)).unwrap_or(first);
        let weird = self.config.templates.contains_key("weird") && self.chance(self.config.weird);
        if !weird {
            self.told = [self.told[1], story];
        }
        let story = if weird { "weird" } else { story };
        let entries = self.config.templates[story].clone();
        let (title, mut body) = entries[self.pick(story, entries.len())].clone();
        // Not what the story itself already says.
        let said = |s: &str| s == story || story == "drunk_rampage" && matches!(s, "drunk" | "rampage" | "run_over") || story == "rampage" && s == "run_over";
        let also = fit.iter().filter(|s| !said(s)).find_map(|s| self.line(&format!("also.{s}")));
        let outcome = self.line(match e.kind {
            Kind::Escaped => "outcome.escaped",
            Kind::Arrested => "outcome.arrested",
            Kind::Died => "outcome.died",
        });
        let extra = if self.chance(EXTRA) { self.line("extra") } else { None };
        for more in also.into_iter().chain(extra).chain(outcome) {
            body.push_str("~n~~n~");
            body.push_str(&more);
        }
        let words = self.words(&format!("{title}{body}"));
        let (min, max) = self.config.delay;
        let at = now + min + (max - min) * (self.random() % 1000) as f64 / 1000.0;
        let place = self.streets.get(&e.street).map_or(UNKNOWN_PLACE, String::as_str);
        let f = &e.facts;
        let word = |name: &str| match name {
            "place" => place.to_string(),
            "stars" => e.stars.to_string(),
            "shots" => about(f.shots),
            "hit" => number(f.hit),
            "officers" => number(f.officers),
            "bystanders" => number(f.bystanders),
            "cars" => number(f.cars.len() as u32),
            "mph" => (((f.top_speed * MPH) / 5.0).floor() * 5.0).to_string(),
            "minutes" => number(((f.seconds / 60.0).round() as u32).max(1)),
            "seconds" => ((f.seconds / 5.0).ceil() * 5.0).max(5.0).to_string(),
            "Units" => force(e.stars).to_string(),
            "units" => lower(force(e.stars)),
            "time" => time(e.clock),
            _ => words.get(name).cloned().unwrap_or_else(|| format!("{{{name}}}")),
        };
        let (title, body) = (fill(&title, true, word), fill(&body, false, word));
        self.pending.push(Article { title, body, at, photo });
    }

    pub fn needs_photo(&self) -> bool {
        self.pending.iter().any(|a| a.photo.is_none())
    }

    pub fn is_due(&self, now: f64) -> bool {
        self.pending.iter().any(|a| a.at <= now)
    }

    pub fn publish_due(&mut self, now: f64) -> Option<&Article> {
        let i = (0..self.pending.len())
            .filter(|&i| self.pending[i].at <= now)
            .min_by(|&a, &b| self.pending[a].at.total_cmp(&self.pending[b].at))?;
        let mut a = self.pending.remove(i);
        a.at = now;
        self.articles.insert(0, a);
        self.articles.truncate(MAX_ARTICLES);
        self.articles.first()
    }
}

/// Puts words in for `{names}`, with a capital in titles and where a sentence starts.
fn fill(text: &str, title: bool, word: impl Fn(&str) -> String) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some((before, (name, after))) = rest.split_once('{').and_then(|(b, r)| Some((b, r.split_once('}')?))) {
        out.push_str(before);
        let starts = text.len() == rest.len() && before.is_empty() || ["~n~", ". ", "– "].iter().any(|s| before.ends_with(s));
        let w = word(name);
        out.push_str(&if title { headline(&w, out.is_empty() || out.ends_with(": ")) } else if starts { upper(&w) } else { w });
        rest = after;
    }
    // A sentence that ends with "p.m." needs no second dot.
    (out + rest).replace("m..", "m.")
}

/// Every word with a capital but the small ones.
fn headline(t: &str, starts: bool) -> String {
    const SMALL: [&str; 12] = ["a", "an", "the", "of", "in", "with", "and", "for", "to", "on", "from", "at"];
    let words = t.split(' ').enumerate();
    words.map(|(i, w)| if (i > 0 || !starts) && SMALL.contains(&w) { w.to_string() } else { upper(w) }).collect::<Vec<_>>().join(" ")
}

fn upper(t: &str) -> String {
    let mut c = t.chars();
    c.next().map_or_else(String::new, |f| f.to_uppercase().chain(c).collect())
}

fn about(n: u32) -> String {
    match n {
        0..10 => "several".into(),
        _ => format!("around {}", (n + 5) / 10 * 10),
    }
}

/// Papers write small numbers as words.
fn number(n: u32) -> String {
    let words = ["no", "one", "two", "three", "four", "five", "six", "seven", "eight", "nine"];
    words.get(n as usize).map_or_else(|| n.to_string(), |w| w.to_string())
}

fn time((hour, minute): (i32, i32)) -> String {
    let half = if hour < 12 { "a.m." } else { "p.m." };
    format!("{}:{minute:02} {half}", (hour + 11) % 12 + 1)
}

fn lower(t: &str) -> String {
    t[..1].to_lowercase() + &t[1..]
}

fn force(stars: i32) -> &'static str {
    match stars {
        ..=2 => "Several patrol cars",
        3 => "Dozens of patrol cars and a helicopter",
        _ => "Tactical units and several helicopters",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::Facts;

    const DEFAULTS: &str = include_str!("../data/news.txt");

    fn event(kind: Kind, facts: Facts) -> Event {
        Event { kind, street: 0xAB, stars: 3, facts, clock: (21, 5) }
    }

    /// Everything at once, so that every scenario fits.
    fn wild() -> Event {
        let facts = Facts {
            shots: 38,
            hit: 12,
            officers: 4,
            bystanders: 5,
            top_speed: 62.0,
            cars: vec![(1, 0), (2, 0), (3, 0), (4, 0)],
            seconds: 600.0,
            driving: 500.0,
            riding: 400.0,
            drunk: true,
            siren: true,
            flying: true,
            swimming: true,
            parachute: true,
            burning: true,
        };
        Event { stars: 5, clock: (3, 7), ..event(Kind::Escaped, facts) }
    }

    #[test]
    fn every_scenario_has_texts_and_no_placeholder_is_left() {
        let mut all = scenarios(&wild());
        all.extend(["short", "on_foot"]);
        assert_eq!(all.len(), 21);
        let shipped = Config::parse(DEFAULTS);
        assert_eq!(shipped.templates.len(), all.len() + 1);
        all.push("weird");
        assert!(shipped.lines.keys().filter_map(|k| k.strip_prefix("also.")).all(|k| all.contains(&k)));
        for name in all {
            for i in 0..shipped.templates.get(name).unwrap_or_else(|| panic!("{name}")).len() {
                let mut c = Config::parse(DEFAULTS);
                c.templates = HashMap::from([(name.to_string(), vec![shipped.templates[name][i].clone()])]);
                for kind in [Kind::Escaped, Kind::Arrested, Kind::Died] {
                    let mut e = Event { kind, ..wild() };
                    if name == "short" {
                        e.facts.seconds = 32.0;
                    } else if name == "on_foot" {
                        e.facts.cars.clear();
                    }
                    if name == "short" && kind == Kind::Escaped {
                        continue;
                    }
                    let streets = parse_streets("# x\n0x000000AB\tOcean Drive\n");
                    let mut room = Newsroom::new(Config { templates: c.templates.clone(), ..Config::parse(DEFAULTS) }, streets, 5);
                    room.report(e, 0.0, None);
                    if name == "weird" {
                        room.pending.clear();
                        room.config.templates.insert("chase".into(), room.config.templates["weird"].clone());
                        room.report(event(kind, Facts::default()), 0.0, None);
                    }
                    let a = &room.pending[0];
                    assert!(!a.title.contains('{') && !a.body.contains('{'), "{a:?}");
                    assert!(a.body.starts_with("Ocean Drive – ") && a.title.chars().count() <= 70, "{a:?}");
                    assert!((15.0..=30.0).contains(&a.at));
                }
            }
        }
    }

    #[test]
    fn the_most_striking_scenario_wins_but_not_three_times_in_a_row() {
        let drunk = || event(Kind::Arrested, Facts { drunk: true, shots: 9, seconds: 100.0, driving: 90.0, cars: vec![(1, 0)], ..Facts::default() });
        assert_eq!(scenarios(&drunk()), ["drunk", "shooting", "chase"]);
        let mut room = Newsroom::new(Config { weird: 0.0, ..Config::parse(DEFAULTS) }, HashMap::new(), 9);
        let mut told = Vec::new();
        for _ in 0..4 {
            room.report(drunk(), 0.0, None);
            told.push(room.told[1]);
        }
        assert_eq!(told, ["drunk", "shooting", "chase", "drunk"]);
    }

    #[test]
    fn a_hundred_chases_hardly_ever_make_the_same_article_twice() {
        let mut room = Newsroom::new(Config::parse(DEFAULTS), HashMap::new(), 77);
        for _ in 0..100 {
            room.report(event(Kind::Escaped, Facts { shots: 9, seconds: 100.0, cars: vec![(1, 0)], ..Facts::default() }), 0.0, None);
        }
        let bodies: std::collections::HashSet<_> = room.pending.iter().map(|a| &a.body).collect();
        assert!(bodies.len() >= 95, "{}", bodies.len());
        for a in &room.pending {
            assert!(!a.title.contains('{') && !a.body.contains('{') && a.title.chars().count() <= 70, "{a:?}");
        }
        let titles: std::collections::HashSet<_> = room.pending.iter().map(|a| &a.title).collect();
        assert!(titles.len() >= 40, "{}", titles.len());
    }

    #[test]
    fn a_pool_word_stays_the_same_within_an_article() {
        let news = "weird=100\n[chase]\nx|x\n[weird]\nThe {animal}|{animal} and {animal2}\n[pool.animal]\na cat\na dog\n";
        let mut room = Newsroom::new(Config::parse(news), HashMap::new(), 3);
        room.report(event(Kind::Escaped, Facts::default()), 0.0, None);
        let a = &room.pending[0];
        let cat = a.title == "The a Cat";
        assert!(cat || a.title == "The a Dog", "{a:?}");
        assert_eq!(a.body, if cat { "A cat and a dog" } else { "A dog and a cat" });
    }

    #[test]
    fn an_article_mentions_one_more_thing_and_how_it_ended() {
        let news = "[drunk]\nT|{place} drunk.\n[also.speeding]\n{mph} mph.\n[also.drunk]\nAlso drunk.\n[outcome.died]\nDead at {time}.\n";
        let mut room = Newsroom::new(Config::parse(news), HashMap::new(), 1);
        room.report(event(Kind::Died, Facts { drunk: true, top_speed: 51.0, seconds: 90.0, cars: vec![(1, 0)], ..Facts::default() }), 0.0, None);
        // Only scenarios with a story of their own count.
        assert_eq!(room.pending[0].body, "Leonida drunk.~n~~n~Dead at 9:05 p.m.");
        let mut room = Newsroom::new(Config::parse(&(news.to_string() + "[speeding]\nS|s\n")), HashMap::new(), 1);
        room.report(event(Kind::Died, Facts { drunk: true, top_speed: 51.0, seconds: 90.0, cars: vec![(1, 0)], ..Facts::default() }), 0.0, None);
        assert_eq!(room.pending[0].body, "Leonida drunk.~n~~n~110 mph.~n~~n~Dead at 9:05 p.m.");
    }

    #[test]
    fn number_words_get_a_capital_in_titles_and_sentence_starts() {
        let word = |n: &str| if n == "hit" { "four".to_string() } else { "9 p.m.".to_string() };
        assert_eq!(fill("Rampage: {hit} Hit", true, word), "Rampage: Four Hit");
        let body = fill("X – {hit} people. {hit} more, {hit} at {time} and {hit}.~n~~n~{hit}", false, word);
        assert_eq!(fill("Hit by {hit}: {hit}", true, |_| "a wet dog".into()), "Hit by a Wet Dog: A Wet Dog");
        assert_eq!(fill("At {time}.", false, word), "At 9 p.m.");
        assert_eq!(body, "X – Four people. Four more, four at 9 p.m. and four.~n~~n~Four");
    }

    #[test]
    fn numbers_and_times_read_like_in_a_paper() {
        assert_eq!([5, 12, 38].map(about), ["several", "around 10", "around 40"]);
        assert_eq!([3, 12].map(number), ["three", "12"]);
        assert_eq!([(0, 5), (12, 0), (21, 5)].map(time), ["12:05 a.m.", "12:00 p.m.", "9:05 p.m."]);
    }

    #[test]
    fn articles_appear_only_after_their_delay_newest_first() {
        let mut room = Newsroom::new(Config::parse("delay_min=10\ndelay_max=10\n[chase]\nA {place}|b\n"), HashMap::new(), 1);
        room.report(event(Kind::Escaped, Facts::default()), 0.0, None);
        room.report(event(Kind::Escaped, Facts::default()), 5.0, None);
        assert!(!room.is_due(9.0) && room.is_due(11.0));
        assert!(room.publish_due(9.0).is_none());
        assert_eq!(room.publish_due(11.0).unwrap().title, "A Leonida");
        assert!(room.publish_due(11.0).is_none());
        assert!(room.publish_due(16.0).is_some());
        assert_eq!(room.articles.iter().map(|a| a.at).collect::<Vec<_>>(), [16.0, 11.0]);
    }

    #[test]
    fn a_broken_file_falls_back_and_reports_nothing() {
        let c = Config::parse("key\ndelay_min = abc\ndelay_max = -3\nflash = OFF\nphotos = On\n[chase]\nno separator\n");
        assert!(!c.flash && c.photos);
        assert_eq!(c.delay, (60.0, 180.0));
        let mut room = Newsroom::new(c, HashMap::new(), 1);
        assert!(room.is_empty());
        room.report(event(Kind::Escaped, Facts::default()), 0.0, None);
        assert!(room.pending.is_empty());
    }
}
