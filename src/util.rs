//! Small helpers shared by every module.

use crate::Result;
use std::{
    fs,
    path::Path,
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

pub fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or_default()
}

pub fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git").arg("-C").arg(dir).args(args).output()?;
    if !out.status.success() {
        return Err(format!("git {:?}: {}", args, String::from_utf8_lossy(&out.stderr).trim()).into());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The first max bytes of s (at a character boundary), with a note of how much was cut.
pub fn clip(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_owned();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n[... {} more bytes cut ...]", &s[..end], s.len() - end)
}

/// The first max characters of one line, with an ellipsis when cut: for tables.
pub fn short(s: &str, max: usize) -> String {
    let mut out: String = s.chars().take(max).collect();
    if s.chars().count() > max {
        out.push('…');
    }
    out
}

/// The last max bytes of s, for agent replies whose conclusion comes last.
pub fn tail(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_owned();
    }
    let mut start = s.len() - max;
    while !s.is_char_boundary(start) {
        start += 1;
    }
    s[start..].to_owned()
}

/// xorshift64: deterministic selection from a seed, so runs replay.
pub struct Rng(pub u64);
impl Rng {
    pub fn seeded(seed: u64) -> Self {
        let mut r = Rng(seed | 1);
        r.next_u64();
        r
    }
    pub fn next_u64(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    pub fn unit(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }
    pub fn below(&mut self, n: usize) -> usize {
        (self.next_u64() % n.max(1) as u64) as usize
    }
}

/// A new random salt for held-out inputs: never shown to agents and different on every call.
pub fn fresh_salt() -> u64 {
    let t = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(1);
    let mut r = Rng((t ^ (std::process::id() as u64).rotate_left(32)) | 1);
    r.next_u64();
    r.next_u64() | 1
}

/// An exclusive advisory lock held until the returned file is dropped.
pub fn lock_file(path: &Path) -> Result<fs::File> {
    let f = fs::OpenOptions::new().create(true).truncate(false).write(true).open(path)?;
    f.lock()?;
    Ok(f)
}

pub fn mean_sd(xs: &[f64]) -> (f64, f64) {
    let n = xs.len() as f64;
    let m = xs.iter().sum::<f64>() / n.max(1.0);
    let sd = if xs.len() > 1 { (xs.iter().map(|x| (x - m).powi(2)).sum::<f64>() / (n - 1.0)).sqrt() } else { 0.0 };
    (m, sd)
}

pub fn relative_sd(mean: f64, sd: f64) -> Option<f64> {
    (mean.is_finite() && mean != 0.0 && sd.is_finite() && sd >= 0.0).then(|| sd / mean.abs()).filter(|x| x.is_finite())
}

/// Quotes a string for a POSIX shell.
pub fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calibration_is_independent_of_score_units() {
        assert_eq!(relative_sd(1.0, 0.125), Some(0.125));
        assert_eq!(relative_sd(32.0, 4.0), Some(0.125));
        assert_eq!(relative_sd(-32.0, 4.0), Some(0.125));
        assert_eq!(relative_sd(1.0, 0.0), Some(0.0));
        for (mean, sd) in [(0.0, 1.0), (f64::NAN, 1.0), (1.0, -1.0), (1.0, f64::INFINITY)] {
            assert_eq!(relative_sd(mean, sd), None);
        }
    }

    #[test]
    fn clip_and_tail_respect_char_boundaries() {
        assert_eq!(tail("héllo", 4), "llo");
        assert!(clip("héllo", 2).starts_with('h'));
        assert_eq!(sh_quote("it's"), "'it'\\''s'");
    }
}
