const FILE: &str = include_str!("../data/places.tsv");
/// Farther from every point of a city than this is the country around it.
const CITY_METRES: f32 = 700.0;
const COUNTY_METRES: f32 = 3000.0;

struct Spot {
    name: &'static str,
    x: f32,
    y: f32,
}

/// Cities and counties, from points of the game's own map.
pub struct Places {
    cities: Vec<Spot>,
    counties: Vec<Spot>,
}

impl Places {
    pub fn new() -> Self {
        Self { cities: spots("city"), counties: spots("county") }
    }

    /// The city, else the county, else nothing.
    pub fn at(&self, x: f32, y: f32) -> &'static str {
        nearest(&self.cities, x, y, CITY_METRES).or_else(|| nearest(&self.counties, x, y, COUNTY_METRES)).unwrap_or("")
    }
}

fn spots(kind: &str) -> Vec<Spot> {
    let mut out = Vec::new();
    for line in FILE.lines() {
        let mut parts = line.split('\t');
        if parts.next() != Some(kind) {
            continue;
        }
        let (Some(name), Some(points)) = (parts.next(), parts.next()) else { continue };
        let points = points.split(' ').filter_map(|p| p.split_once(','));
        out.extend(points.filter_map(|(x, y)| Some(Spot { name, x: x.parse().ok()?, y: y.trim().parse().ok()? })));
    }
    out
}

fn nearest(spots: &[Spot], x: f32, y: f32, within: f32) -> Option<&'static str> {
    let far = |s: &Spot| (s.x - x).hypot(s.y - y);
    spots.iter().map(|s| (far(s), s.name)).filter(|s| s.0 <= within).min_by(|a, b| a.0.total_cmp(&b.0)).map(|s| s.1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_place_is_its_city_then_its_county() {
        let p = Places::new();
        assert_eq!((p.cities.len() > 90, p.counties.len() > 70), (true, true));
        // Where the news of 23 December happened.
        assert_eq!(p.at(-1339.0, -698.0), "Vice City");
        assert_eq!(p.at(-459.0, -548.0), "Vice City");
        assert_eq!(p.at(1600.0, 1100.0), "Vice Beach");
        assert_eq!(p.at(-6300.0, 3400.0), "Port Gellhorn");
        assert_eq!(p.at(-3600.0, -2300.0), "Mariana County");
        assert_eq!(p.at(20000.0, 20000.0), "");
    }
}
