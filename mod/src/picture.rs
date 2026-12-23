use crate::phone::{Mem, Own};
use crate::photo::{Photo, SIDE};
use std::ffi::c_void;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

const CREATE_TEXTURE: usize = 0x34_BEB0;
/// (context, data, picture key, rectangle) -> image, null while not loaded.
const FIND_IMAGE: usize = 0x403_7A10;
/// Its end: the texture is loaded and about to be wrapped.
const WRAP_CALL: usize = 0x403_7A83;
/// (renderer, texture, 0, flags, slot, key, rectangle) -> image that holds `key`.
const WRAP_TEXTURE: usize = 0x403_6F20;
const CREATE_CODE: [u8; 16] = [0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53, 0x48, 0x83, 0xEC, 0x68];
const FIND_CODE: [u8; 15] = [0x41, 0x56, 0x56, 0x57, 0x53, 0x48, 0x83, 0xEC, 0x58, 0x48, 0x89, 0xCF, 0x4C, 0x89, 0xC1];
/// mov dword [rsp+20h], 3FFFFFh; call WRAP_TEXTURE
const CALL_CODE: [u8; 13] = [0xC7, 0x44, 0x24, 0x20, 0xFF, 0xFF, 0x3F, 0, 0xE8, 0x90, 0xF4, 0xFF, 0xFF];
const WRAP_CODE: [u8; 14] = [0x41, 0x57, 0x41, 0x56, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53, 0x48, 0x83, 0xEC, 0x60];

/// The call instruction within `CALL_CODE`; its aligned eight bytes hold it whole.
const CALL: usize = 8;
const HITS: usize = 0x1F0;
const TABLE: usize = 0x200;
const SLOTS: usize = 16;
/// Textures stay with the game for good (1 MB each), so not without end.
const MAX_TEXTURES: usize = 60;

#[repr(C)]
struct TextureDesc {
    width: u16,
    height: u16,
    mips: u16,
    kind: u8,
    format: u8,
    more: [u8; 8],
}

#[repr(C)]
struct Source {
    pixels: *const u8,
    size: u64,
    rest: [u64; 3],
}

type Create = unsafe extern "system" fn(u64, *const TextureDesc, u32, u32, *const Source, u32, u8, *mut c_void, u64, *mut c_void) -> u64;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn VirtualAlloc(at: usize, size: usize, kind: u32, protect: u32) -> *mut u8;
    fn VirtualProtect(at: usize, size: usize, protect: u32, before: *mut u32) -> i32;
    fn FlushInstructionCache(process: isize, at: usize, size: usize) -> i32;
}

const RESERVE_COMMIT: u32 = 0x3000;
const EXECUTE_READ_WRITE: u32 = 0x40;

/// Stands in for the call that wraps a loaded texture: for our picture keys it
/// swaps the texture, nothing else, so loading and holding stay the game's
/// business. Lives in memory of its own that outlasts this DLL, so a thread
/// inside it survives a reload.
fn stub(wrap: usize) -> Vec<u8> {
    let mut c: Vec<u8> = Vec::new();
    let rel = |from: usize, to: usize| (to.wrapping_sub(from) as u32).to_le_bytes();
    c.extend([0x4C, 0x8D, 0x15]); // lea r10, [table]
    c.extend(rel(7, TABLE));
    c.extend([0x41, 0xBB, SLOTS as u8, 0, 0, 0]); // mov r11d, SLOTS
    c.extend([0x48, 0x8B, 0x44, 0x24, 0x30]); // mov rax, [rsp+30h] (key)
    let next = c.len();
    c.extend([0x49, 0x3B, 0x02]); // cmp rax, [r10]
    c.extend([0x74, 0]); // je hit
    let to_hit = c.len();
    c.extend([0x49, 0x83, 0xC2, 0x10]); // add r10, 16
    c.extend([0x41, 0xFF, 0xCB]); // dec r11d
    c.extend([0x75, (next as i32 - (c.len() + 2) as i32) as u8]); // jne next
    let go = c.len();
    c.extend([0x49, 0xBB]); // mov r11, wrap
    c.extend((wrap as u64).to_le_bytes());
    c.extend([0x41, 0xFF, 0xE3]); // jmp r11
    c[to_hit - 1] = (c.len() - to_hit) as u8;
    let back = |c: &Vec<u8>| (go as i32 - (c.len() + 2) as i32) as u8;
    c.extend([0x49, 0x8B, 0x42, 0x08, 0x48, 0x85, 0xC0]); // mov rax, [r10+8]; test rax, rax
    c.extend([0x74, back(&c)]); // je go
    c.extend([0x48, 0x89, 0xC2]); // mov rdx, rax
    c.extend([0xF0, 0xFF, 0x05]); // lock inc [hits]
    c.extend(rel(c.len() + 4, HITS));
    c.extend([0xEB, back(&c)]); // jmp go
    debug_assert!(c.len() <= HITS);
    c
}

/// A page the target can reach with a 32-bit jump.
fn page_near(target: usize) -> Option<usize> {
    let top = target & !0xFFFF;
    (1..1800)
        .flat_map(|mb| [top.checked_sub(mb << 20), top.checked_add(mb << 20)])
        .flatten()
        // SAFETY: only reserves free address space; null if taken.
        .map(|at| unsafe { VirtualAlloc(at, 0x1000, RESERVE_COMMIT, EXECUTE_READ_WRITE) } as usize)
        .find(|&p| p != 0)
}

struct Hook {
    target: usize,
    page: usize,
    before: u64,
}

impl Hook {
    /// `site` holds `CALL_CODE`, its call within eight aligned bytes.
    fn install(site: usize, wrap: usize) -> Option<Self> {
        let call = site + CALL;
        let target = call & !7;
        let at = call - target;
        let page = page_near(target)?;
        let code = stub(wrap);
        // SAFETY: a fresh page of our own, larger than the code.
        unsafe { std::ptr::copy_nonoverlapping(code.as_ptr(), page as *mut u8, code.len()) };
        let mut b = [0; 8];
        if at + 5 > 8 || !Own.read(target, &mut b) || b[at] != 0xE8 {
            return None;
        }
        let before = u64::from_le_bytes(b);
        b[at + 1..at + 5].copy_from_slice(&(page.wrapping_sub(call + 5) as u32).to_le_bytes());
        let hook = Self { target, page, before };
        hook.write(u64::from_le_bytes(b)).then_some(hook)
    }

    /// In one step, so that no thread sees half a jump.
    fn write(&self, code: u64) -> bool {
        let mut protect = 0;
        // SAFETY: eight aligned bytes of game code, made writable for the store.
        unsafe {
            if VirtualProtect(self.target, 8, EXECUTE_READ_WRITE, &mut protect) == 0 {
                return false;
            }
            AtomicU64::from_ptr(self.target as *mut u64).store(code, Ordering::SeqCst);
            VirtualProtect(self.target, 8, protect, &mut protect);
            FlushInstructionCache(-1, self.target, 8);
        }
        true
    }

    fn cell(&self, slot: usize, word: usize) -> &AtomicU64 {
        // SAFETY: inside our page, which is never freed.
        unsafe { AtomicU64::from_ptr((self.page + TABLE + slot * 16 + word * 8) as *mut u64) }
    }

    fn hits(&self) -> u32 {
        // SAFETY: inside our page, which is never freed.
        unsafe { AtomicU32::from_ptr((self.page + HITS) as *mut u32) }.load(Ordering::Relaxed)
    }

    fn set(&self, slot: usize, key: u64, texture: u64) {
        self.cell(slot, 0).store(0, Ordering::Release);
        self.cell(slot, 1).store(texture, Ordering::Release);
        self.cell(slot, 0).store(key, Ordering::Release);
    }
}

impl Drop for Hook {
    fn drop(&mut self) {
        self.write(self.before);
    }
}

pub struct Pictures {
    base: usize,
    hook: Option<Hook>,
    made: usize,
}

impl Pictures {
    pub fn new(base: usize) -> Self {
        Self { base, hook: None, made: 0 }
    }

    fn known_code(&self) -> bool {
        let same = |at: usize, code: &[u8]| {
            let mut b = vec![0; code.len()];
            Own.read(self.base + at, &mut b) && b == code
        };
        same(CREATE_TEXTURE, &CREATE_CODE) && same(WRAP_TEXTURE, &WRAP_CODE) && same(FIND_IMAGE, &FIND_CODE) && (self.hook.is_some() || same(WRAP_CALL, &CALL_CODE))
    }

    /// Shows `photo` wherever the game draws picture `key`. Only on the game's
    /// script thread. Keys not in `keep` make room.
    pub fn add(&mut self, key: u64, photo: &Photo, keep: &[u64]) -> Result<(), &'static str> {
        if photo.len() != SIDE * SIDE * 4 || self.made >= MAX_TEXTURES {
            return Err("no room for more photos, using the police picture");
        }
        if !self.known_code() {
            return Err("the game's picture functions look different, using the police picture");
        }
        if self.hook.is_none() {
            self.hook = Hook::install(self.base + WRAP_CALL, self.base + WRAP_TEXTURE);
        }
        let hook = self.hook.as_ref().ok_or("picture function cannot be redirected, using the police picture")?;
        let free = |s: &usize| !keep.contains(&hook.cell(*s, 0).load(Ordering::Relaxed));
        let slot = (0..SLOTS).find(free).ok_or("all photo slots taken")?;
        let side = SIDE as u16;
        // RGBA8, one level; the bytes after the format are the game's own defaults.
        let desc = TextureDesc { width: side, height: side, mips: 1, kind: 1, format: 0x1C, more: [0xFF, 0, 1, 0, 0, 0, 0, 0] };
        let source = Source { pixels: photo.as_ptr(), size: photo.len() as u64, rest: [0; 3] };
        let mut extra = [0u64; 6];
        // SAFETY: the function's first bytes were just compared; all structures are alive.
        let texture = unsafe {
            let create: Create = std::mem::transmute(self.base + CREATE_TEXTURE);
            create(0, &desc, 0, 2, &source, 8, 0, extra.as_mut_ptr().cast(), 0, null_mut())
        };
        if texture == 0 {
            return Err("the game refused the photo, using the police picture");
        }
        self.made += 1;
        hook.set(slot, key, texture);
        Ok(())
    }

    /// Gives the other picture keys back to the game.
    pub fn retain(&self, keep: &[u64]) {
        let Some(hook) = &self.hook else { return };
        for slot in 0..SLOTS {
            if !keep.contains(&hook.cell(slot, 0).load(Ordering::Relaxed)) {
                hook.set(slot, 0, 0);
            }
        }
    }

    /// How often the game has drawn one of our photos.
    pub fn drawn(&self) -> u32 {
        self.hook.as_ref().map_or(0, Hook::hits)
    }

    pub fn remove_hook(&mut self) {
        self.hook = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type Find = unsafe extern "system" fn(*const u64, *const u32, u64, *const [f32; 4]) -> usize;

    #[derive(Debug, PartialEq, Clone, Copy)]
    struct Call(u64, u64, u64, u32, u32, u64, [f32; 4]);
    static SEEN: std::sync::Mutex<Option<Call>> = std::sync::Mutex::new(None);

    unsafe extern "system" fn wrap(renderer: u64, texture: u64, zero: u64, flags: u32, slot: u32, key: u64, rect: *const [f32; 4]) -> usize {
        *SEEN.lock().unwrap() = Some(Call(renderer, texture, zero, flags, slot, key, unsafe { *rect }));
        0x77
    }

    #[test]
    fn the_hook_swaps_the_texture_of_our_key_and_nothing_else() {
        // The end of the game's function as it is, before it a stand-in that
        // finds the texture 0x1111 for every key.
        let page = page_near(wrap as *const () as usize).unwrap();
        let far = page + 0x800;
        let mut code = FIND_CODE.to_vec();
        code.extend([0x4D, 0x89, 0xCE, 0x4C, 0x89, 0xC6, 0x48, 0x89, 0xD3]); // r14 = rect, rsi = key, rbx = data
        code.extend([0xBA, 0x11, 0x11, 0, 0]); // mov edx, 1111h
        code.extend([0x4C, 0x89, 0x74, 0x24, 0x30, 0x48, 0x89, 0x74, 0x24, 0x28]); // rect, key
        code.extend([0x44, 0x8B, 0x4B, 0x10, 0x45, 0x31, 0xC0, 0x48, 0x8B, 0x4F, 0x18]); // flags, 0, renderer
        while code.len() % 8 != 3 {
            code.push(0x90);
        }
        let site = page + code.len();
        code.extend(&CALL_CODE[..9]);
        code.extend((far.wrapping_sub(site + 13) as u32).to_le_bytes());
        code.extend([0x48, 0x83, 0xC4, 0x58, 0x5B, 0x5F, 0x5E, 0x41, 0x5E, 0xC3]);
        let mut to_wrap = vec![0x49, 0xBB];
        to_wrap.extend((wrap as *const () as u64).to_le_bytes());
        to_wrap.extend([0x41, 0xFF, 0xE3]);
        unsafe {
            std::ptr::copy_nonoverlapping(code.as_ptr(), page as *mut u8, code.len());
            std::ptr::copy_nonoverlapping(to_wrap.as_ptr(), far as *mut u8, to_wrap.len());
        }
        let find: Find = unsafe { std::mem::transmute(page) };
        let context = [0u64, 0, 0, 0xAAAA];
        let data = [0u32, 0, 0, 0, 0x5];
        let rect = [0.0, 0.0, 512.0, 512.0];
        const OURS: u64 = 0xC740_5C20_0FE2_6333;
        let texture = |key| {
            assert_eq!(unsafe { find(context.as_ptr(), data.as_ptr(), key, &rect) }, 0x77);
            let c = SEEN.lock().unwrap().take().unwrap();
            assert_eq!(c, Call(0xAAAA, c.1, 0, 5, 0x3F_FFFF, key, rect));
            c.1
        };
        assert_eq!(texture(OURS), 0x1111);

        let hook = Hook::install(site, wrap as *const () as usize).unwrap();
        assert_eq!([texture(9), texture(0), texture(OURS)], [0x1111; 3]);
        hook.set(3, OURS, 0xBBBB);
        assert_eq!([texture(9), texture(OURS)], [0x1111, 0xBBBB]);
        assert_eq!(hook.hits(), 1);

        let pictures = Pictures { base: 0, hook: Some(hook), made: 1 };
        pictures.retain(&[OURS]);
        assert_eq!(texture(OURS), 0xBBBB);
        pictures.retain(&[]);
        assert_eq!(texture(OURS), 0x1111);

        drop(pictures);
        let mut b = vec![0; code.len()];
        assert!(Own.read(page, &mut b) && b == code);
        assert_eq!(texture(OURS), 0x1111);
    }
}
