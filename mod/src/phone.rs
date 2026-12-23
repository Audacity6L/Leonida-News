use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

const NEWS_MAP: usize = 0x92D_FBE8;
const TEXT_POOL: usize = 0xAB4_4380;
const TEXT_TABLES: usize = 0xAB4_4480;
const TEXT_COUNT: usize = 0xAB4_449C;
const TEXT_ORDER: usize = 0xAB4_44A0;

const LIST_CAP: usize = 200;
const LIST_HEAD: usize = 0x20;
/// From the list to the top story, which the app shows above the list.
const TOP_STORY: usize = 0x5_3798;
const REC_WORDS: usize = 5;
const NEWS_GROUP: usize = 0x310;
const TEXT_GROUP: usize = 0x110;
const CHUNK: usize = 4 << 20;
/// The heap that holds the list gets another upper half on every start; within
/// it the list has been at the same place each time.
const LIST_LOW: usize = 0x64B6_6AD8;
const LIST_HIGH: usize = 0x1000;
const HEAP_FIRST: usize = 0x1_0000_0000;

pub trait Mem {
    fn read(&self, addr: usize, buf: &mut [u8]) -> bool;
    fn write(&self, addr: usize, value: u64) -> bool;
    fn write_all(&self, words: &[(usize, u64)]) -> bool {
        words.iter().all(|&(at, value)| self.write(at, value))
    }
    /// End of the region at `addr`, and whether it is plain private heap.
    fn region(&self, addr: usize) -> Option<(usize, bool)>;
}

#[derive(Clone, Copy)]
pub struct Live {
    pub title: usize,
    pub body: usize,
    pub template: u32,
    /// Picture key to show instead of the template's.
    pub picture: Option<u64>,
    /// How many game articles had been delivered when this one appeared.
    pub pos: usize,
}

type Record = [u64; REC_WORDS];

pub struct Phone {
    base: usize,
    list: Option<usize>,
    patches: HashMap<usize, (u64, u64)>,
    shown: Vec<u8>,
    probes: Vec<(usize, u64)>,
}

fn u32_at(m: &impl Mem, a: usize) -> Option<u32> {
    let mut b = [0; 4];
    m.read(a, &mut b).then(|| u32::from_le_bytes(b))
}

fn u64_at(m: &impl Mem, a: usize) -> Option<u64> {
    let mut b = [0; 8];
    m.read(a, &mut b).then(|| u64::from_le_bytes(b))
}

fn ptr_at(m: &impl Mem, a: usize) -> Option<usize> {
    u64_at(m, a).map(|v| v as usize).filter(|&v| v >= 0x1_0000)
}

fn word(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}

fn low(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}

/// Newest first: `Ok(hash)` is an article of the game, `Err(i)` is `ours[i]`.
fn order(list: &[u32], ours: &[Live]) -> Vec<Result<u32, usize>> {
    let floor = ours.len();
    let mut out = Vec::with_capacity(list.len() + ours.len());
    let mut next = 0;
    for n in (0..=list.len()).rev() {
        while next < ours.len() && ours[next].pos.clamp(floor, list.len()) >= n {
            out.push(Err(next));
            next += 1;
        }
        if n > 0 {
            out.push(Ok(list[n - 1]));
        }
    }
    out.truncate(list.len());
    out
}

impl Phone {
    pub fn new(base: usize) -> Self {
        Self { base, list: None, patches: HashMap::new(), shown: Vec::new(), probes: Vec::new() }
    }

    /// The two functions that use the tables point where we expect them.
    pub fn known_build(&self, m: &impl Mem) -> bool {
        let aims = |at: usize, code: [u8; 3], target: usize| {
            let mut b = [0; 7];
            m.read(self.base + at, &mut b)
                && b[..3] == code
                && at.wrapping_add(7).wrapping_add_signed(low(&b, 3) as i32 as isize) == target
        };
        aims(0x2F7_4F01, [0x48, 0x8B, 0x05], NEWS_MAP) && aims(0x4F_FEF7, [0x48, 0x8D, 0x0D], TEXT_POOL)
    }

    fn records(&self, m: &impl Mem) -> Option<HashMap<u32, (usize, Record)>> {
        let map = ptr_at(m, self.base + NEWS_MAP)?;
        let groups = u32_at(m, map + 0x18)? as usize;
        let data = ptr_at(m, map + 0x20)?;
        let mut out = HashMap::new();
        for g in 0..groups.min(1024) {
            let at = data + g * NEWS_GROUP;
            let mut b = [0; NEWS_GROUP];
            if !m.read(at, &mut b) {
                return None;
            }
            for i in (0..16).filter(|&i| b[i] & 0x80 == 0) {
                let slot = 0x10 + i * 0x30;
                let mut rec = [0; REC_WORDS];
                for (w, v) in rec.iter_mut().enumerate() {
                    let off = slot + 8 + w * 8;
                    *v = self.stock(at + off, word(&b, off));
                }
                out.insert(low(&b, slot), (at + slot + 8, rec));
            }
        }
        Some(out)
    }

    fn read_list(m: &impl Mem, at: usize, known: impl Fn(u32) -> bool) -> Option<Vec<u32>> {
        let mut b = [0; LIST_HEAD + LIST_CAP * 8];
        if !m.read(at, &mut b) || low(&b, 0) as usize != LIST_CAP || low(&b, 4) as usize != LIST_CAP || word(&b, 8) != 8 {
            return None;
        }
        let cells: Vec<u32> = (0..LIST_CAP).map(|i| low(&b, LIST_HEAD + i * 8)).collect();
        let n = cells.iter().position(|&h| h == 0).unwrap_or(LIST_CAP);
        let good = n > 0 && cells[..n].iter().all(|&h| known(h)) && cells[n..].iter().all(|&h| h == 0);
        good.then(|| cells[..n].to_vec())
    }

    pub fn found(&self) -> bool {
        self.list.is_some()
    }

    pub fn use_list(&mut self, at: usize) {
        self.list = Some(at);
    }

    /// Looks for the list in the whole process. Slow: not for the game's thread.
    pub fn find_list(&self, m: &impl Mem, stop: &AtomicBool) -> Option<usize> {
        let recs = self.records(m)?;
        let is_list = |a: &usize| Self::read_list(m, *a, |h| recs.contains_key(&h)).is_some();
        if let Some(at) = (0..LIST_HIGH).map(|high| high << 32 | LIST_LOW).find(is_list) {
            return Some(at);
        }
        let cap = LIST_CAP as u64 | (LIST_CAP as u64) << 32;
        let mut buf = Vec::new();
        let mut from = HEAP_FIRST;
        while let Some((stop_at, heap)) = m.region(from) {
            if stop.load(Ordering::Relaxed) {
                return None;
            }
            if !heap {
                from = stop_at;
                continue;
            }
            buf.resize((stop_at - from).min(CHUNK + 8), 0);
            if m.read(from, &mut buf) {
                let hit = (0..buf.len().saturating_sub(15))
                    .step_by(8)
                    .filter(|&o| word(&buf, o) == cap && word(&buf, o + 8) == 8)
                    .map(|o| from + o)
                    .find(is_list);
                if hit.is_some() {
                    return hit;
                }
            }
            from += (stop_at - from).min(CHUNK);
            std::thread::sleep(Duration::from_millis(1));
        }
        None
    }

    /// Text blocks in the order the game searches them: (groups, count).
    fn text_blocks(&self, m: &impl Mem) -> Option<Vec<(usize, usize)>> {
        let pool = self.base + TEXT_POOL;
        let first = u32_at(m, pool + 8)?;
        let items = ptr_at(m, pool + 0x38)?;
        let stride = u32_at(m, pool + 0x40)? as usize;
        let cap = u32_at(m, pool + 0x44)?;
        let tables = ptr_at(m, self.base + TEXT_TABLES)?;
        let count = u32_at(m, self.base + TEXT_COUNT)? as usize;
        let sorted = ptr_at(m, self.base + TEXT_ORDER)?;
        let mut out = Vec::new();
        for i in (0..count.min(256)).rev() {
            let Some(table) = u64_at(m, sorted + i * 8).and_then(|k| ptr_at(m, tables + (k >> 32) as usize * 8)) else {
                continue;
            };
            let (Some(n), Some(refs)) = (u32_at(m, table + 4), ptr_at(m, table + 8)) else { continue };
            for j in (0..n.min(64) as usize).rev() {
                let Some(id) = u32_at(m, refs + j * 8 + 4) else { continue };
                let id = id.wrapping_sub(first) & 0x3F_FFFF;
                if id >= cap {
                    continue;
                }
                let Some(block) = ptr_at(m, items + id as usize * stride).and_then(|p| ptr_at(m, p)) else { continue };
                if let (Some(n), Some(groups)) = (u32_at(m, block), ptr_at(m, block + 8)) {
                    if n.is_power_of_two() {
                        out.push((groups, n as usize));
                    }
                }
            }
        }
        Some(out)
    }

    /// Address of the text pointer the game shows for `hash`.
    fn text_slot(m: &impl Mem, blocks: &[(usize, usize)], hash: u32) -> Option<usize> {
        for &(groups, n) in blocks {
            let mut g = (hash >> 7) as usize & (n - 1);
            for _ in 0..n {
                let mut b = [0; TEXT_GROUP];
                if !m.read(groups + g * TEXT_GROUP, &mut b) {
                    break;
                }
                let hit = (0..16).find(|&i| b[i] == hash as u8 & 0x7F && low(&b, 0x10 + i * 16) == hash);
                if let Some(i) = hit {
                    match word(&b, 0x18 + i * 16) as usize {
                        0 => break,
                        entry => return Some(entry + 8),
                    }
                }
                if b[..16].contains(&0x80) {
                    break;
                }
                g = (g + 1) & (n - 1);
            }
        }
        None
    }

    fn stock(&self, at: usize, seen: u64) -> u64 {
        match self.patches.get(&at) {
            Some(&(old, new)) if new == seen => old,
            _ => seen,
        }
    }

    fn original(&self, m: &impl Mem, at: usize) -> Option<u64> {
        u64_at(m, at).map(|seen| self.stock(at, seen))
    }

    pub fn author(&self, m: &impl Mem, template: u32) -> Option<String> {
        let hash = (self.records(m)?.get(&template)?.1[3] >> 32) as u32;
        let at = self.original(m, Self::text_slot(m, &self.text_blocks(m)?, hash)?)? as usize;
        let mut b = Vec::new();
        while b.len() < 64 {
            let mut c = [0];
            if !m.read(at + b.len(), &mut c) {
                return None;
            }
            if c[0] == 0 {
                return String::from_utf8(b).ok().filter(|s| !s.is_empty());
            }
            b.push(c[0]);
        }
        None
    }

    /// Picture keys of articles the app does not show now.
    pub fn free_pictures(&self, m: &impl Mem) -> Option<Vec<u64>> {
        let recs = self.records(m)?;
        let at = self.list?;
        let mut shown = Self::read_list(m, at, |h| recs.contains_key(&h))?;
        shown.extend(u32_at(m, at + TOP_STORY));
        let taken: Vec<u64> = shown.iter().filter_map(|h| recs.get(h)).map(|r| r.1[0]).collect();
        let mut free: Vec<u64> = recs.values().map(|r| r.1[0]).filter(|k| *k != 0 && !taken.contains(k)).collect();
        free.sort_unstable();
        free.dedup();
        Some(free)
    }

    /// Number of articles the game itself has delivered.
    pub fn delivered(&mut self, m: &impl Mem) -> Option<usize> {
        let recs = self.records(m)?;
        let list = Self::read_list(m, self.list?, |h| recs.contains_key(&h));
        if list.is_none() {
            self.list = None;
        }
        list.map(|l| l.len())
    }

    /// What the game itself decides about the order, as raw bytes.
    fn choice(&self, m: &impl Mem) -> Option<Vec<u8>> {
        let at = self.list?;
        let mut b = vec![0; LIST_HEAD + LIST_CAP * 8 + 4];
        let (list, top) = b.split_at_mut(LIST_HEAD + LIST_CAP * 8);
        if !m.read(at, list) {
            return None;
        }
        m.read(at + TOP_STORY, top);
        Some(b)
    }

    /// Cheap check that the last `show` still holds.
    pub fn settled(&self, m: &impl Mem) -> bool {
        !self.shown.is_empty()
            && self.choice(m).as_ref() == Some(&self.shown)
            && self.probes.iter().all(|&(at, value)| u64_at(m, at) == Some(value))
    }

    /// Shows `ours` (newest first) in the app. Call again to keep it so.
    pub fn show(&mut self, m: &impl Mem, ours: &[Live]) -> Result<(), &'static str> {
        let recs = self.records(m).ok_or("news table not readable")?;
        let at = self.list.ok_or("list not found")?;
        let Some(list) = Self::read_list(m, at, |h| recs.contains_key(&h)) else {
            self.list = None;
            return Err("list is gone");
        };
        let ours = &ours[..ours.len().min(list.len() / 2)];
        let blocks = self.text_blocks(m).ok_or("text tables not readable")?;
        let mut want = HashMap::new();
        let mut probes = Vec::new();
        self.shown.clear();
        let top = u32_at(m, at + TOP_STORY).filter(|h| recs.contains_key(h) && !list.contains(h));

        // The oldest articles fall off the end; their two texts carry our words.
        let spare = |i: usize| recs[&list[ours.len() - 1 - i]].1;
        for (i, a) in ours.iter().enumerate() {
            let rec = spare(i);
            for (hash, words) in [((rec[1] >> 32) as u32, a.title), (rec[3] as u32, a.body)] {
                let slot = Self::text_slot(m, &blocks, hash).ok_or("text of an old article is missing")?;
                want.insert(slot, words as u64);
                probes.push((slot, words as u64));
            }
        }
        if !ours.is_empty() {
            let mut news = order(&list, ours);
            if let Some(top) = top {
                let lead = news.iter().take_while(|a| a.is_err()).count();
                news.insert(lead, Ok(top));
            }
            let places = top.iter().chain(list.iter().rev());
            for (place, article) in places.zip(news) {
                let rec = match article {
                    Ok(hash) => recs[&hash].1,
                    Err(i) => {
                        let (mut rec, words) = (recs.get(&ours[i].template).map_or_else(|| spare(i), |r| r.1), spare(i));
                        rec[0] = ours[i].picture.unwrap_or(rec[0]);
                        rec[1] = rec[1] as u32 as u64 | words[1] >> 32 << 32;
                        rec[3] = rec[3] >> 32 << 32 | words[3] as u32 as u64;
                        rec
                    }
                };
                let to = recs[place].0;
                for (w, v) in rec.into_iter().enumerate() {
                    want.insert(to + w * 8, v);
                }
            }
        }
        self.set(m, want)?;
        self.probes = probes;
        self.shown = self.choice(m).unwrap_or_default();
        Ok(())
    }

    fn set(&mut self, m: &impl Mem, want: HashMap<usize, u64>) -> Result<(), &'static str> {
        let stale: Vec<usize> = self.patches.keys().copied().filter(|a| !want.contains_key(a)).collect();
        let mut todo = Vec::new();
        for at in stale {
            let (old, new) = self.patches.remove(&at).unwrap();
            if u64_at(m, at) == Some(new) {
                todo.push((at, old));
            }
        }
        for (at, value) in want {
            let Some(seen) = u64_at(m, at) else {
                m.write_all(&todo);
                return Err("memory not readable");
            };
            let old = self.stock(at, seen);
            if old == value {
                self.patches.remove(&at);
            } else {
                self.patches.insert(at, (old, value));
            }
            if seen != value {
                todo.push((at, value));
            }
        }
        todo.sort_unstable();
        if m.write_all(&todo) { Ok(()) } else { Err("memory not writable") }
    }

    pub fn restore(&mut self, m: &impl Mem) {
        let _ = self.set(m, HashMap::new());
    }
}

pub struct Own;

#[repr(C)]
#[derive(Default)]
struct Info {
    base: usize,
    allocation: usize,
    allocation_protect: u32,
    partition: u32,
    size: usize,
    state: u32,
    protect: u32,
    kind: u32,
    pad: u32,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn ReadProcessMemory(process: isize, from: usize, to: *mut u8, len: usize, done: *mut usize) -> i32;
    fn WriteProcessMemory(process: isize, to: usize, from: *const u8, len: usize, done: *mut usize) -> i32;
    fn VirtualQuery(at: usize, info: *mut Info, len: usize) -> usize;
}

const SELF: isize = -1;

impl Mem for Own {
    fn read(&self, addr: usize, buf: &mut [u8]) -> bool {
        let mut done = 0;
        // SAFETY: a live buffer; the kernel checks the source and fails instead of faulting.
        unsafe { ReadProcessMemory(SELF, addr, buf.as_mut_ptr(), buf.len(), &mut done) != 0 && done == buf.len() }
    }

    fn write(&self, addr: usize, value: u64) -> bool {
        let (b, mut done) = (value.to_le_bytes(), 0);
        // SAFETY: a live buffer; the kernel checks the target and fails instead of faulting.
        unsafe { WriteProcessMemory(SELF, addr, b.as_ptr(), 8, &mut done) != 0 && done == 8 }
    }

    /// `write` takes longer the larger the block of memory is, a millisecond
    /// each in the game's heap. So this looks at a block once, then stores.
    fn write_all(&self, words: &[(usize, u64)]) -> bool {
        let mut plain = 0..0;
        let mut good = true;
        for &(at, value) in words {
            if !plain.contains(&at) || at + 8 > plain.end {
                plain = self.region(at).filter(|r| r.1).map_or(0..0, |r| at..r.0);
            }
            if at % 8 == 0 && plain.contains(&at) {
                // SAFETY: aligned, in committed memory that is open for writing.
                unsafe { AtomicU64::from_ptr(at as *mut u64) }.store(value, Ordering::Release);
            } else {
                good &= self.write(at, value);
            }
        }
        good
    }

    fn region(&self, addr: usize) -> Option<(usize, bool)> {
        let mut i = Info::default();
        // SAFETY: a live out structure of the size passed.
        let n = unsafe { VirtualQuery(addr, &mut i, size_of::<Info>()) };
        (n != 0).then(|| (i.base + i.size, i.state == 0x1000 && i.protect == 4 && i.kind == 0x2_0000))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    const HEAP: usize = 0xA_4000_0000;
    const LIST: usize = HEAP + 0x20000 - 8;
    const BASE: usize = 0x1000_0000;

    #[test]
    fn many_words_in_a_large_block_are_written_at_once() {
        let mut block = vec![1u64; 16 << 20];
        let at = block.as_mut_ptr() as usize;
        let words: Vec<(usize, u64)> = (0..1000).map(|i| (at + i * 48, i as u64 + 7)).collect();
        let start = std::time::Instant::now();
        assert!(Own.write_all(&words));
        assert!(start.elapsed() < Duration::from_millis(100), "{:?}", start.elapsed());
        assert!(words.iter().all(|&(a, v)| u64_at(&Own, a) == Some(v)));
        assert_eq!(block[1], 1);
    }

    #[test]
    fn memory_that_is_not_there_is_an_error_not_a_crash() {
        assert!(!Own.write_all(&[(0x10, 1)]));
    }

    struct Fake(RefCell<HashMap<usize, u8>>);

    impl Fake {
        fn put(&self, at: usize, b: &[u8]) {
            for (i, v) in b.iter().enumerate() {
                self.0.borrow_mut().insert(at + i, *v);
            }
        }
        fn text(&self, hash: u32) -> String {
            let p = Phone::new(BASE);
            let slot = Phone::text_slot(self, &p.text_blocks(self).unwrap(), hash).unwrap();
            format!("{:#x}", u64_at(self, slot).unwrap())
        }
        /// (picture, title) the app shows for each list entry, newest first.
        fn app(&self) -> Vec<(u32, String)> {
            let p = Phone::new(BASE);
            let recs = p.records(self).unwrap();
            let mut list = Phone::read_list(self, LIST, |_| true).unwrap();
            list.reverse();
            let top = u32_at(self, LIST + TOP_STORY).filter(|&h| h != 0);
            list.splice(0..0, top);
            list.iter().map(|h| (recs[h].1[0] as u32, self.text((recs[h].1[1] >> 32) as u32))).collect()
        }
    }

    impl Mem for Fake {
        fn read(&self, addr: usize, buf: &mut [u8]) -> bool {
            let m = self.0.borrow();
            let known = addr >= HEAP || m.contains_key(&addr);
            for (i, v) in buf.iter_mut().enumerate() {
                *v = m.get(&(addr + i)).copied().unwrap_or(0);
            }
            known
        }
        fn write(&self, addr: usize, value: u64) -> bool {
            self.put(addr, &value.to_le_bytes());
            true
        }
        fn region(&self, addr: usize) -> Option<(usize, bool)> {
            Some(if addr < HEAP { (HEAP, false) } else if addr < HEAP + 0x80000 { (HEAP + 0x80000, true) } else { return None })
        }
    }

    /// Articles 1..=n: picture i, title hash 0x100+i, body hash 0x200+i.
    fn game(n: u32) -> Fake {
        let f = Fake(RefCell::new(HashMap::new()));
        let q = |a: usize, v: u64| f.put(a, &v.to_le_bytes());
        let (map, groups) = (HEAP + 0x1000, HEAP + 0x2000);
        q(BASE + NEWS_MAP, map as u64);
        q(map + 0x18, 1);
        q(map + 0x20, groups as u64);
        let (pool, items, block, texts) = (BASE + TEXT_POOL, HEAP + 0x3000, HEAP + 0x3100, HEAP + 0x4000);
        q(pool + 8, 7);
        q(pool + 0x38, items as u64);
        q(pool + 0x40, 16 | 4 << 32);
        q(items + 16, (HEAP + 0x3080) as u64);
        q(HEAP + 0x3080, block as u64);
        q(block, 8);
        q(block + 8, texts as u64);
        q(BASE + TEXT_TABLES, (HEAP + 0x3200) as u64);
        q(BASE + TEXT_COUNT - 4, 1 << 32);
        q(BASE + TEXT_ORDER, (HEAP + 0x3300) as u64);
        q(HEAP + 0x3300, 0);
        q(HEAP + 0x3200, (HEAP + 0x3400) as u64);
        q(HEAP + 0x3400, 1 << 32);
        q(HEAP + 0x3408, (HEAP + 0x3500) as u64);
        q(HEAP + 0x3500, 8 << 32);
        for g in 0..8 {
            f.put(texts + g * TEXT_GROUP, &[0x80; 16]);
        }
        f.put(groups, &[0x80; 16]);
        q(LIST, 200 | 200 << 32);
        q(LIST + 8, 8);
        for i in 1..=n {
            let k = i as usize - 1;
            f.put(groups + k, &[i as u8]);
            let slot = groups + 0x10 + k * 0x30;
            q(slot, i as u64);
            q(slot + 8, i as u64);
            q(slot + 16, 9 | (0x100 + i as u64) << 32);
            q(slot + 32, 0x200 + i as u64 | 0x300 << 32);
            q(LIST + LIST_HEAD + k * 8, i as u64);
            for kind in [0x100u32, 0x200] {
                let h = kind + i;
                let g = texts + ((h >> 7) as usize & 7) * TEXT_GROUP;
                let entry = HEAP + 0x8000 + h as usize * 16;
                f.put(g + k, &[h as u8 & 0x7F]);
                q(g + 0x10 + k * 16, h as u64);
                q(g + 0x18 + k * 16, entry as u64);
                q(entry + 8, h as u64);
            }
        }
        f
    }

    fn ready(f: &Fake) -> Phone {
        let mut p = Phone::new(BASE);
        p.use_list(p.find_list(f, &AtomicBool::new(false)).expect("list not found"));
        p
    }

    fn live(title: usize, template: u32, pos: usize) -> Live {
        Live { title, body: title + 1, template, picture: None, pos }
    }

    #[test]
    fn ours_come_first_with_the_template_picture_and_the_rest_moves_down() {
        let f = game(6);
        let mut p = ready(&f);
        p.show(&f, &[live(0xBBB0, 2, 6), live(0xAAA0, 3, 6)]).unwrap();
        let want = [(2, "0xbbb0"), (3, "0xaaa0"), (6, "0x106"), (5, "0x105"), (4, "0x104"), (3, "0x103")];
        assert_eq!(f.app(), want.map(|(a, b)| (a, b.to_string())));
    }

    #[test]
    fn ours_go_above_the_top_story_and_restore_brings_it_back() {
        let f = game(6);
        f.put(LIST + LIST_HEAD + 5 * 8, &[0]);
        f.put(LIST + TOP_STORY, &[6, 0, 0, 0]);
        let stock = f.app();
        assert_eq!((stock.len(), stock[0].1.as_str()), (6, "0x106"));
        let mut p = ready(&f);
        p.show(&f, &[live(0xAAA0, 2, 5)]).unwrap();
        let want = [(2, "0xaaa0"), (6, "0x106"), (5, "0x105"), (4, "0x104"), (3, "0x103"), (2, "0x102")];
        assert_eq!(f.app(), want.map(|(a, b)| (a, b.to_string())));
        p.restore(&f);
        assert_eq!(f.app(), stock);
    }

    #[test]
    fn a_photo_takes_a_picture_no_shown_article_uses() {
        let f = game(6);
        f.put(LIST + LIST_HEAD + 5 * 8, &[0]);
        let mut p = ready(&f);
        assert_eq!(p.free_pictures(&f), Some(vec![6]));
        let ours = [Live { picture: Some(6), ..live(0xAAA0, 2, 5) }];
        p.show(&f, &ours).unwrap();
        assert_eq!(f.app()[0], (6, "0xaaa0".to_string()));
        assert_eq!(p.free_pictures(&f), Some(vec![6]));
        f.put(LIST + LIST_HEAD + 5 * 8, &[6]);
        assert_eq!(p.free_pictures(&f), Some(vec![]));
    }

    #[test]
    fn settled_until_the_game_or_its_texts_change() {
        let f = game(6);
        let mut p = ready(&f);
        assert!(!p.settled(&f));
        let ours = [live(0xAAA0, 2, 6)];
        p.show(&f, &ours).unwrap();
        assert!(p.settled(&f));
        f.put(LIST + TOP_STORY, &[9]);
        assert!(!p.settled(&f));
        p.show(&f, &ours).unwrap();
        assert!(p.settled(&f));
        let (slot, value) = p.probes[0];
        f.write(slot, value + 1);
        assert!(!p.settled(&f));
    }

    #[test]
    fn restore_leaves_every_byte_as_it_was() {
        let f = game(8);
        let before = f.0.borrow().clone();
        let mut p = ready(&f);
        for n in 1..=3 {
            let ours: Vec<Live> = (0..n).rev().map(|i| live(0xA000 + i * 16, 2, 8)).collect();
            p.show(&f, &ours).unwrap();
            p.show(&f, &ours).unwrap();
        }
        assert_ne!(*f.0.borrow(), before);
        p.restore(&f);
        let after = f.0.borrow();
        for (a, v) in after.iter() {
            assert_eq!(*v, before.get(a).copied().unwrap_or(0), "{a:#x}");
        }
    }

    #[test]
    fn the_list_is_found_at_its_usual_place_whatever_the_upper_half() {
        for high in [0x2, 0x12, 0x7F3] {
            let f = game(6);
            let at = high << 32 | LIST_LOW;
            let mut cells = [0; LIST_HEAD + LIST_CAP * 8];
            f.read(LIST, &mut cells);
            f.put(LIST, &[0]);
            f.put(at, &cells);
            assert_eq!(Phone::new(BASE).find_list(&f, &AtomicBool::new(false)), Some(at));
        }
    }

    #[test]
    fn a_search_can_be_stopped() {
        assert_eq!(Phone::new(BASE).find_list(&game(6), &AtomicBool::new(true)), None);
    }

    #[test]
    fn a_newer_game_article_goes_above_ours() {
        let f = game(6);
        let mut p = ready(&f);
        f.put(LIST + LIST_HEAD + 5 * 8, &[0]);
        assert_eq!(p.delivered(&f), Some(5));
        let ours = [live(0xAAA0, 2, 5)];
        p.show(&f, &ours).unwrap();
        assert_eq!(f.app()[0].1, "0xaaa0");
        f.put(LIST + LIST_HEAD + 5 * 8, &[6]);
        p.show(&f, &ours).unwrap();
        let titles: Vec<String> = f.app().into_iter().map(|a| a.1).collect();
        assert_eq!(titles, ["0x106", "0xaaa0", "0x105", "0x104", "0x103", "0x102"]);
    }

    #[test]
    fn a_vanished_list_is_reported_and_found_again() {
        let f = game(4);
        let mut p = ready(&f);
        f.put(LIST, &[0]);
        assert!(p.show(&f, &[live(0xAAA0, 2, 4)]).is_err());
        assert!(!p.found());
        f.put(LIST, &[200]);
        p.use_list(p.find_list(&f, &AtomicBool::new(false)).unwrap());
        assert!(p.show(&f, &[live(0xAAA0, 2, 4)]).is_ok());
    }
}
