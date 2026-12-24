//! People near the player, from the list the game keeps for the player's own
//! figure. Searching the world instead also finds things that are just being
//! deleted, and the game does not survive that.
use crate::phone::{Mem, Own};
use audacity6_sdk::natives::{entity, ped};
use audacity6_sdk::prelude::*;

const MAX: u64 = 1024;
const COUNT: usize = 0x10;
const FIRST: usize = 0x28;
const EACH: usize = 16;
/// Everyone, whatever they are doing.
const NO_FILTER: i32 = -1;

fn parse(m: &impl Mem, list: usize) -> Vec<(u64, u64)> {
    let mut count = [0u8; 8];
    if list == 0 || !m.read(list + COUNT, &mut count) {
        return Vec::new();
    }
    let count = u64::from_le_bytes(count);
    if count == 0 || count > MAX {
        return Vec::new();
    }
    let mut raw = vec![0u8; count as usize * EACH];
    if !m.read(list + FIRST, &mut raw) {
        return Vec::new();
    }
    let word = |b: &[u8]| b.iter().rev().fold(0u64, |n, &x| n << 8 | x as u64);
    raw.chunks_exact(EACH).map(|c| (word(&c[..8]), word(&c[8..]))).filter(|&h| h != (0, 0)).collect()
}

pub fn exists(p: Ped) -> bool {
    p.is_valid() && entity::does_entity_exist(p)
}

/// Everyone but `me` within `radius` of `centre`.
pub fn near(me: Ped, centre: Vector3, radius: f32, dead: bool) -> Vec<Ped> {
    if !exists(me) {
        return Vec::new();
    }
    #[repr(C, align(16))]
    struct Out([u64; 8]);
    let mut out = Out([0; 8]);
    ped::get_ped_nearby_peds(me, Any::from(&raw mut out.0 as u64), NO_FILTER);
    // SAFETY: a live local; volatile because the native writes it through the raw address.
    let list = unsafe { std::ptr::read_volatile(&out.0) }[0];
    let mut found: Vec<Ped> = Vec::new();
    for (a, b) in parse(&Own, list as usize) {
        let p = Ped::from_cells(a, b);
        if p != me
            && exists(p)
            && entity::is_entity_a_ped(p)
            && entity::get_entity_coords(p, true).distance_to(centre) <= radius
            && (dead || !ped::is_ped_dead_or_dying(p, true))
            && !found.contains(&p)
        {
            found.push(p);
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fake(Vec<u8>);

    impl Mem for Fake {
        fn read(&self, addr: usize, buf: &mut [u8]) -> bool {
            let from = self.0.get(addr - 0x1000..addr - 0x1000 + buf.len());
            from.map(|b| buf.copy_from_slice(b)).is_some()
        }
        fn write(&self, _: usize, _: u64) -> bool {
            false
        }
        fn region(&self, _: usize) -> Option<(usize, bool)> {
            None
        }
    }

    fn list(count: u64, handles: &[(u64, u64)]) -> Fake {
        let mut words = vec![0, 0, count, 0, 0];
        words.extend(handles.iter().flat_map(|h| [h.0, h.1]));
        Fake(words.iter().flat_map(|w: &u64| w.to_le_bytes()).collect())
    }

    #[test]
    fn the_list_is_read_and_empty_places_are_skipped() {
        assert_eq!(parse(&list(3, &[(1, 2), (0, 0), (0x0102_0304_0506_0708, 9)]), 0x1000), [(1, 2), (0x0102_0304_0506_0708, 9)]);
    }

    #[test]
    fn a_broken_list_is_nobody() {
        assert!(parse(&list(3, &[(1, 2)]), 0x1000).is_empty());
        assert!(parse(&list(u64::MAX, &[(1, 2)]), 0x1000).is_empty());
        assert!(parse(&list(0, &[]), 0x1000).is_empty() && parse(&list(1, &[(1, 2)]), 0).is_empty());
    }
}
