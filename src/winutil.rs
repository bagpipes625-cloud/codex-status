//! Shared Win32 utility helpers.

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

const XORSHIFT_FALLBACK_SEED: u64 = 0xA076_1D64_78BD_642F;
static JITTER_RNG_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Encodes a string or path as a NUL-terminated UTF-16 buffer for Win32 wide APIs.
pub fn wide0(value: impl AsRef<OsStr>) -> Vec<u16> {
    value.as_ref().encode_wide().chain(std::iter::once(0)).collect()
}

/// Lightweight non-cryptographic xorshift64 RNG for humanized timing jitter.
#[derive(Debug, Clone)]
pub struct JitterRng {
    state: u64,
}

impl JitterRng {
    pub fn new() -> Self {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
        let count = JITTER_RNG_COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = u64::from(std::process::id());
        let addr = (&raw const count) as usize as u64;
        let seed = (nanos as u64)
            ^ ((nanos >> 64) as u64).rotate_left(17)
            ^ pid.rotate_left(31)
            ^ addr.rotate_left(7)
            ^ count.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        Self::from_seed(seed)
    }

    pub fn from_seed(seed: u64) -> Self {
        Self { state: if seed == 0 { XORSHIFT_FALLBACK_SEED } else { seed } }
    }

    pub fn next_u64(&mut self) -> u64 {
        let mut x = self.state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.state = if x == 0 { XORSHIFT_FALLBACK_SEED } else { x };
        self.state
    }

    pub fn next_range_inclusive(&mut self, min: u64, max: u64) -> u64 {
        let span = max.saturating_sub(min).saturating_add(1);
        min + (self.next_u64() % span)
    }
}

impl Default for JitterRng {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::path::Path;

    #[test]
    fn wide0_encodes_strings_and_paths_with_nul_terminator() {
        assert_eq!(wide0(""), vec![0]);
        assert_eq!(wide0("AB"), vec![b'A' as u16, b'B' as u16, 0]);
        assert_eq!(
            wide0(Path::new("C:\\a")),
            vec![b'C' as u16, b':' as u16, b'\\' as u16, b'a' as u16, 0]
        );
        let cjk = wide0("额度");
        assert_eq!(cjk.last(), Some(&0));
        assert_eq!(String::from_utf16(&cjk[..cjk.len() - 1]).unwrap(), "额度");
    }

    #[test]
    fn jitter_rng_stays_in_bounds_handles_zero_seed_and_varies() {
        let mut zero_rng = JitterRng::from_seed(0);
        assert_ne!(zero_rng.next_u64(), 0);

        let mut seen = HashSet::new();
        for seed in 1_u64..=32 {
            let mut rng = JitterRng::from_seed(seed);
            let value = rng.next_range_inclusive(60, 120);
            assert!((60..=120).contains(&value));
            seen.insert(value);
        }
        assert!(seen.len() > 1);
    }
}
