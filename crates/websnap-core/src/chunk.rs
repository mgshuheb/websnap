//! Versioned chunking profiles.
//!
//! A profile fixes every parameter that influences chunk boundaries. Changing
//! any of them requires a new profile id so that boundaries never shift
//! silently between releases. Golden vectors in `spec/test-vectors` pin the
//! boundaries produced by each profile.

use fastcdc::v2020::{FastCDC, Normalization};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Profile {
    pub id: u64,
    /// Files no larger than this are stored as one blob without chunking.
    pub whole_file_threshold: u32,
    pub min_size: u32,
    pub avg_size: u32,
    pub max_size: u32,
}

/// Profile 1: FastCDC 2020 (gear seed 0, normalization level 1) with
/// 16/64/256 KiB bounds; files up to 64 KiB are stored whole.
pub const PROFILE_1: Profile = Profile {
    id: 1,
    whole_file_threshold: 64 * 1024,
    min_size: 16 * 1024,
    avg_size: 64 * 1024,
    max_size: 256 * 1024,
};

impl Profile {
    pub fn from_id(id: u64) -> Option<Profile> {
        match id {
            1 => Some(PROFILE_1),
            _ => None,
        }
    }

    /// Largest file that may be represented by a single blob.
    pub fn whole_file_max(&self) -> u32 {
        self.max_size
    }

    /// Returns chunk boundaries as `(offset, length)` pairs. A single pair
    /// means the data is stored as one blob.
    pub fn cut(&self, data: &[u8]) -> Vec<(usize, usize)> {
        if data.len() <= self.whole_file_threshold as usize {
            return vec![(0, data.len())];
        }
        FastCDC::with_level(
            data,
            self.min_size as usize,
            self.avg_size as usize,
            self.max_size as usize,
            Normalization::Level1,
        )
        .map(|c| (c.offset, c.length))
        .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pseudo_random(len: usize, seed: u64) -> Vec<u8> {
        let mut x = seed;
        (0..len)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            })
            .collect()
    }

    #[test]
    fn small_files_are_whole() {
        assert_eq!(PROFILE_1.cut(&[1; 1000]), vec![(0, 1000)]);
        assert_eq!(PROFILE_1.cut(&[]), vec![(0, 0)]);
    }

    #[test]
    fn chunks_cover_input_within_bounds() {
        let data = pseudo_random(3 << 20, 7);
        let cuts = PROFILE_1.cut(&data);
        let mut pos = 0;
        for (i, &(off, len)) in cuts.iter().enumerate() {
            assert_eq!(off, pos);
            assert!(len <= PROFILE_1.max_size as usize);
            if i + 1 < cuts.len() {
                assert!(len >= PROFILE_1.min_size as usize);
            }
            pos += len;
        }
        assert_eq!(pos, data.len());
    }

    #[test]
    fn insertion_only_disturbs_nearby_chunks() {
        let a = pseudo_random(4 << 20, 9);
        let mut b = a.clone();
        b.splice(2_000_000..2_000_000, [1, 2, 3, 4, 5]);
        let ids = |d: &[u8]| {
            PROFILE_1
                .cut(d)
                .into_iter()
                .map(|(o, l)| blake3::hash(&d[o..o + l]))
                .collect::<std::collections::HashSet<_>>()
        };
        let (ia, ib) = (ids(&a), ids(&b));
        let changed = ib.difference(&ia).count();
        assert!(changed <= 3, "{changed} chunks changed");
    }
}
