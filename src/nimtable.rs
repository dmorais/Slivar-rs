//! Iteration order of a Nim `Table[string, T]`.
//!
//! Upstream slivar iterates Nim hash tables in several places (families in
//! `expr`, genes in `compound-hets`), and the order shows in its output: the
//! order of sample ids inside an INFO value, and the ids given to compound-het
//! pairs. To produce the same bytes, this module reproduces that order for
//! the Nim version the upstream binary was built with (1.6): strings are
//! hashed with 32-bit MurmurHash3, and the table uses open addressing with
//! linear probing, starts with 64 slots and doubles when two thirds full.

fn murmur3_32(bytes: &[u8]) -> u32 {
    const C1: u32 = 0xcc9e_2d51;
    const C2: u32 = 0x1b87_3593;
    let mut h: u32 = 0;
    let mut chunks = bytes.chunks_exact(4);
    for chunk in &mut chunks {
        let k = u32::from_le_bytes(chunk.try_into().expect("4 bytes")).wrapping_mul(C1).rotate_left(15).wrapping_mul(C2);
        h = (h ^ k).rotate_left(13).wrapping_mul(5).wrapping_add(0xe654_6b64);
    }
    let tail = chunks.remainder();
    if !tail.is_empty() {
        let mut k: u32 = 0;
        for &b in tail.iter().rev() {
            k = (k << 8) | u32::from(b);
        }
        h ^= k.wrapping_mul(C1).rotate_left(15).wrapping_mul(C2);
    }
    h ^= bytes.len() as u32;
    h ^= h >> 16;
    h = h.wrapping_mul(0x85eb_ca6b);
    h ^= h >> 13;
    h = h.wrapping_mul(0xc2b2_ae35);
    h ^ (h >> 16)
}

/// Nim's hash of a string as stored in a table slot (zero is reserved).
fn nim_hash(key: &str) -> u64 {
    match u64::from(murmur3_32(key.as_bytes())) {
        0 => 314_159_265,
        h => h,
    }
}

/// Positions of `keys` in the order a Nim table would yield them, when the
/// keys were inserted in the given order. Keys must be distinct.
pub fn iteration_order<S: AsRef<str>>(keys: &[S]) -> Vec<usize> {
    // Each slot holds (hash, index into `keys`).
    let mut slots: Vec<Option<(u64, usize)>> = vec![None; 64];
    let place = |slots: &mut Vec<Option<(u64, usize)>>, hash: u64, index: usize| {
        let mask = slots.len() - 1;
        let mut at = (hash as usize) & mask;
        while slots[at].is_some() {
            at = (at + 1) & mask;
        }
        slots[at] = Some((hash, index));
    };
    for (count, key) in keys.iter().enumerate() {
        // Nim grows before inserting when the table is two thirds full or
        // has fewer than four free slots.
        if slots.len() * 2 < count * 3 || slots.len() - count < 4 {
            let old = std::mem::replace(&mut slots, vec![None; 0]);
            slots = vec![None; old.len() * 2];
            for (hash, index) in old.into_iter().flatten() {
                place(&mut slots, hash, index);
            }
        }
        place(&mut slots, nim_hash(key.as_ref()), count);
    }
    slots.into_iter().flatten().map(|(_, index)| index).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn murmur3_reference_vectors() {
        // Published MurmurHash3_x86_32 test vectors with seed 0.
        assert_eq!(murmur3_32(b""), 0);
        assert_eq!(murmur3_32(b"a"), 0x3c25_69b2);
        assert_eq!(murmur3_32(b"abc"), 0xb3dd_93fa);
        assert_eq!(murmur3_32(b"Hello, world!"), 0xc036_3e43);
        assert_eq!(murmur3_32(b"The quick brown fox jumps over the lazy dog"), 0x2e4f_f723);
    }

    #[test]
    fn order_observed_from_upstream() {
        // Golden case two_families: upstream lists fam2's samples before fam1's.
        assert_eq!(iteration_order(&["fam1", "fam2"]), vec![1, 0]);
    }

    #[test]
    fn every_key_appears_once_after_growth() {
        let keys: Vec<String> = (0..1000).map(|i| format!("GENE{i}")).collect();
        let mut order = iteration_order(&keys);
        assert_eq!(order.len(), 1000);
        order.sort_unstable();
        assert_eq!(order, (0..1000).collect::<Vec<_>>());
        assert!(iteration_order::<&str>(&[]).is_empty());
    }
}
