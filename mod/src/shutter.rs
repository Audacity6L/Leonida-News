use audacity6_sdk::extras::Audio;
use audacity6_sdk::prelude::*;
use std::path::PathBuf;
use std::thread::JoinHandle;

const FLASH: f64 = 0.35;
const RATE: u32 = 44_100;

/// The click and the flash the player gets for a photo.
pub struct Shutter {
    sound: PathBuf,
    since: Option<f64>,
    job: Option<JoinHandle<()>>,
}

/// How white the screen is, 0 to 255; `None` when it is over.
fn white(age: f64) -> Option<u32> {
    (0.0..FLASH).contains(&age).then(|| (230.0 * (1.0 - age / FLASH).powi(2)) as u32)
}

/// A mirror going up and a shutter closing: two short bursts of noise.
fn click() -> Vec<u8> {
    let mut noise = 0x2545_F491u32;
    let samples = (0..RATE * 16 / 100).flat_map(|i| {
        noise ^= noise << 13;
        noise ^= noise >> 17;
        noise ^= noise << 5;
        let t = i as f64 / RATE as f64;
        let burst = |from: f64, fade: f64, loud: f64| if t < from { 0.0 } else { loud * (-(t - from) / fade).exp() };
        let level = burst(0.0, 0.006, 0.5) + burst(0.07, 0.011, 0.7);
        let hiss = noise as f64 / u32::MAX as f64 * 2.0 - 1.0;
        let body = (t * 1900.0 * std::f64::consts::TAU).sin();
        ((((hiss * 0.7 + body * 0.3) * level).clamp(-1.0, 1.0) * 0.6 * i16::MAX as f64) as i16).to_le_bytes()
    });
    let data: Vec<u8> = samples.collect();
    let mut wav = Vec::with_capacity(44 + data.len());
    wav.extend(b"RIFF");
    wav.extend((36 + data.len() as u32).to_le_bytes());
    wav.extend(b"WAVEfmt ");
    wav.extend(16u32.to_le_bytes());
    wav.extend([1, 0, 1, 0]); // PCM, one channel
    wav.extend(RATE.to_le_bytes());
    wav.extend((RATE * 2).to_le_bytes());
    wav.extend([2, 0, 16, 0]);
    wav.extend(b"data");
    wav.extend((data.len() as u32).to_le_bytes());
    wav.extend(data);
    wav
}

impl Shutter {
    /// The sound file is the player's to replace.
    pub fn new(sound: PathBuf) -> Self {
        if !sound.exists() {
            let _ = std::fs::write(&sound, click());
        }
        Self { sound, since: None, job: None }
    }

    pub fn fire(&mut self, now: f64) {
        self.since = Some(now);
        self.stop();
        let sound = self.sound.display().to_string();
        // Opening the sound device may take a moment.
        self.job = Some(std::thread::spawn(move || {
            Audio::play_sfx(&sound);
        }));
    }

    pub fn draw(&mut self, now: f64) {
        let Some(since) = self.since else { return };
        match white(now - since) {
            Some(alpha) => Ui::draw_box(0.0, 0.0, 1.0, 1.0, 0xFFFF_FF00 | alpha),
            None => self.since = None,
        }
    }

    pub fn stop(&mut self) {
        if let Some(job) = self.job.take() {
            let _ = job.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_flash_fades_and_ends() {
        assert_eq!(white(0.0), Some(230));
        assert!(white(0.1) > white(0.2));
        assert_eq!(white(FLASH), None);
    }

    #[test]
    fn the_click_is_a_short_wav_that_ends_quietly() {
        let wav = click();
        assert_eq!((&wav[..4], &wav[8..12]), (&b"RIFF"[..], &b"WAVE"[..]));
        assert_eq!(u32::from_le_bytes(wav[40..44].try_into().unwrap()) as usize, wav.len() - 44);
        let at = |i: usize| i16::from_le_bytes([wav[i], wav[i + 1]]).unsigned_abs();
        assert!((44..444).step_by(2).map(at).max().unwrap() > 3000);
        assert!((wav.len() - 200..wav.len()).step_by(2).map(at).max().unwrap() < 100);
    }
}
