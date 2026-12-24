use std::ffi::c_void;

pub const SIDE: usize = 512;
/// The square out of the middle, as a share of the window's height: the
/// minimap, stars and messages lie outside it.
const CROP: f64 = 0.80;
const DARKEST: u64 = 6;
/// The brightest twentieth of a photo is at least this bright, as with the
/// night mode of a phone.
const BRIGHT: f32 = 170.0;
const MOST_GAIN: f32 = 6.0;

/// `SIDE` x `SIDE` RGBA, rows top to bottom.
pub type Photo = Vec<u8>;

/// Cuts the square out of a BGRA picture and scales it down by averaging.
fn develop(bgra: &[u8], w: usize, h: usize) -> Option<Photo> {
    let side = ((h as f64 * CROP) as usize).min(w);
    if side < SIDE / 2 || bgra.len() < w * h * 4 {
        return None;
    }
    let (left, top) = ((w - side) / 2, (h - side) / 2);
    let mut out = Vec::with_capacity(SIDE * SIDE);
    let mut light = 0u64;
    let mut levels = [0usize; 256];
    let span = |i: usize| (i * side / SIDE, ((i + 1) * side / SIDE).max(i * side / SIDE + 1));
    for y in 0..SIDE {
        let (y0, y1) = span(y);
        for x in 0..SIDE {
            let (x0, x1) = span(x);
            let mut sum = [0u32; 3];
            for sy in y0..y1 {
                for sx in x0..x1 {
                    let at = ((top + sy) * w + left + sx) * 4;
                    for (s, v) in sum.iter_mut().zip(&bgra[at..at + 3]) {
                        *s += *v as u32;
                    }
                }
            }
            let n = ((y1 - y0) * (x1 - x0)) as f32;
            let [b, g, r] = sum.map(|s| s as f32 / n);
            let level = r.max(g).max(b) as usize;
            light += level as u64;
            levels[level] += 1;
            out.push([r, g, b]);
        }
    }
    if light / ((SIDE * SIDE) as u64) < DARKEST {
        return None;
    }
    let mut brighter = SIDE * SIDE / 20;
    let top = (0..256).rev().find(|&l| {
        brighter = brighter.saturating_sub(levels[l]);
        brighter == 0
    })?;
    let gain = (BRIGHT / top.max(1) as f32).clamp(1.0, MOST_GAIN);
    Some(out.into_iter().flat_map(|p| {
        let [r, g, b] = p.map(|v| (v * gain).min(255.0) as u8);
        [r, g, b, 255]
    }).collect())
}

#[repr(C)]
#[derive(Default)]
struct Rect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

#[repr(C)]
struct BitmapInfo {
    size: u32,
    width: i32,
    height: i32,
    planes: u16,
    bits: u16,
    rest: [u32; 7],
}

#[link(name = "user32")]
unsafe extern "system" {
    fn EnumWindows(each: unsafe extern "system" fn(isize, isize) -> i32, arg: isize) -> i32;
    fn GetWindowThreadProcessId(window: isize, process: *mut u32) -> u32;
    fn IsWindowVisible(window: isize) -> i32;
    fn IsIconic(window: isize) -> i32;
    fn GetWindowLongW(window: isize, index: i32) -> i32;
    fn GetClientRect(window: isize, rect: *mut Rect) -> i32;
    fn PrintWindow(window: isize, dc: isize, flags: u32) -> i32;
}

#[link(name = "gdi32")]
unsafe extern "system" {
    fn CreateCompatibleDC(dc: isize) -> isize;
    fn DeleteDC(dc: isize) -> i32;
    fn CreateDIBSection(dc: isize, info: *const BitmapInfo, usage: u32, bits: *mut *mut c_void, section: isize, offset: u32) -> isize;
    fn SelectObject(dc: isize, object: isize) -> isize;
    fn DeleteObject(object: isize) -> i32;
    fn GdiFlush() -> i32;
}

const EX_STYLE: i32 = -20;
/// Transparent to clicks, tool window, layered: an overlay on the game.
const OVERLAY: i32 = 0x20 | 0x80 | 0x8_0000;
const CLIENT_AS_SHOWN: u32 = 1 | 2;

fn client(window: isize) -> (i32, i32) {
    let mut r = Rect::default();
    // SAFETY: a live out structure.
    unsafe { GetClientRect(window, &mut r) };
    (r.right, r.bottom)
}

/// The largest visible window of a process that is no overlay.
pub fn window_of(process: u32) -> Option<isize> {
    unsafe extern "system" fn each(window: isize, arg: isize) -> i32 {
        // SAFETY: `arg` is the tuple below, alive for the whole enumeration.
        let (process, best) = unsafe { &mut *(arg as *mut (u32, Option<(i64, isize)>)) };
        let mut owner = 0;
        // SAFETY: a window handle from the enumeration, a live out value.
        let ours = unsafe {
            GetWindowThreadProcessId(window, &mut owner) != 0
                && IsWindowVisible(window) != 0
                && IsIconic(window) == 0
                && GetWindowLongW(window, EX_STYLE) & OVERLAY == 0
        };
        if ours && owner == *process {
            let (w, h) = client(window);
            let area = w as i64 * h as i64;
            if area > best.map_or(0, |b| b.0) {
                *best = Some((area, window));
            }
        }
        1
    }
    let mut found: (u32, Option<(i64, isize)>) = (process, None);
    // SAFETY: `found` outlives the call.
    unsafe { EnumWindows(each, &mut found as *mut _ as isize) };
    found.1.map(|f| f.1)
}

/// What the window shows, other windows in front of it left out. Takes some
/// milliseconds: not for the game's thread.
pub fn take(window: isize) -> Option<Photo> {
    let (w, h) = client(window);
    if w < 64 || h < 64 {
        return None;
    }
    let info = BitmapInfo { size: 40, width: w, height: -h, planes: 1, bits: 32, rest: [0; 7] };
    let mut bits = std::ptr::null_mut();
    // SAFETY: the bitmap is w x h with 32 bits; it is read before it is freed.
    unsafe {
        let dc = CreateCompatibleDC(0);
        let bitmap = CreateDIBSection(dc, &info, 0, &mut bits, 0, 0);
        let mut photo = None;
        if bitmap != 0 && !bits.is_null() {
            let before = SelectObject(dc, bitmap);
            if PrintWindow(window, dc, CLIENT_AS_SHOWN) != 0 {
                GdiFlush();
                let (w, h) = (w as usize, h as usize);
                photo = develop(std::slice::from_raw_parts(bits as *const u8, w * h * 4), w, h);
            }
            SelectObject(dc, before);
            DeleteObject(bitmap);
        }
        DeleteDC(dc);
        photo
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_middle_square_becomes_rgba() {
        let (w, h) = (1920, 1080);
        let side = (h as f64 * CROP) as usize;
        let inside = |x: usize, y: usize| x.abs_diff(w / 2) < side / 2 && y.abs_diff(h / 2) < side / 2;
        let bgra: Vec<u8> = (0..w * h).flat_map(|i| if inside(i % w, i / w) { [10, 20, 200, 0] } else { [255, 0, 0, 0] }).collect();
        let p = develop(&bgra, w, h).unwrap();
        assert_eq!(p.len(), SIDE * SIDE * 4);
        let middle = (SIDE / 2 * SIDE + SIDE / 2) * 4;
        assert_eq!(p[middle..middle + 4], [200, 20, 10, 255]);
        let corner = (2 * SIDE + 2) * 4;
        assert_eq!(p[corner..corner + 4], [200, 20, 10, 255]);
    }

    #[test]
    fn a_photo_at_night_is_brightened_but_not_one_with_lights() {
        let night = |lamp: u8| -> Vec<u8> { (0..1000 * 1000).flat_map(|i| if i % 1000 < 300 { [lamp, lamp, lamp, 0] } else { [20, 24, 28, 0] }).collect() };
        let last = |p: Photo| p[p.len() - 4..].to_vec();
        assert_eq!(last(develop(&night(20), 1000, 1000).unwrap()), [168, 144, 120, 255]);
        assert_eq!(last(develop(&night(230), 1000, 1000).unwrap()), [28, 24, 20, 255]);
    }

    #[test]
    fn black_or_tiny_pictures_are_no_photos() {
        assert!(develop(&vec![0; 1920 * 1080 * 4], 1920, 1080).is_none());
        assert!(develop(&vec![90; 200 * 100 * 4], 200, 100).is_none());
    }
}
