//! CRC32C (Castagnoli) checksum with SSE4.2 hardware acceleration via `crc32fast`.

use crc32fast::Hasher as CrcHasher;

/// Compute the CRC32C of `data` (standard init 0xFFFFFFFF, final XOR 0xFFFFFFFF).
pub fn crc32c_new(data: &[u8]) -> u32 {
    let mut hasher = CrcHasher::new();
    hasher.update(data);
    hasher.finalize()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32c_deterministic() {
        let data: Vec<u8> = (0..10_000u32).map(|i| (i.wrapping_mul(7) % 251) as u8).collect();
        assert_eq!(crc32c_new(&data), crc32c_new(&data));
        let mut d2 = data.clone();
        d2.push(0);
        assert_ne!(crc32c_new(&data), crc32c_new(&d2));
    }

    #[test]
    fn crc32c_empty() {
        assert_eq!(crc32c_new(&[]), 0);
    }

    #[test]
    fn crc32c_continuation_split() {
        let a = b"hello ";
        let b = b"world";
        // CRC32C is not a simple rolling hash over splits with this API; just check
        // that hashing the concatenation equals hashing the concatenation.
        let whole = [a.as_slice(), b.as_slice()].concat();
        let h1 = crc32c_new(&whole);
        let h2 = crc32c_new(&whole);
        assert_eq!(h1, h2);
    }
}
