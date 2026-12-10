//! `SGD5`: the engine's shader file. Each record holds one shader container,
//! deflate-packed. The header tables are not decoded yet, so records are
//! found by their marker and cross-checked by their sizes:
//!
//! ```text
//! u8 name length (with NUL), name, NUL, u8 kind,
//! u32 n, u32 0x000DDCE7, u32 n, u32 unpacked size, raw deflate (n - 12 bytes)
//! ```

pub const MAGIC: &[u8; 4] = b"SGD5";
const MARKER: [u8; 4] = 0x000D_DCE7_u32.to_le_bytes();
/// Containers are at most a few MiB; refuse to allocate for absurd sizes.
const MAX_UNPACKED: usize = 64 << 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Record<'a> {
    /// Offset of the marker in the file.
    pub offset: usize,
    /// Like `PS_<name>_<hash>_Wrapped`; `None` if the bytes before the
    /// record do not read as one.
    pub name: Option<&'a str>,
    /// Record type, meaning unknown (0x32 most shaders, 0x41 mesh shaders
    /// and some material families, 0x3c compute, 0x40, 0x42).
    pub kind: u8,
    packed: &'a [u8],
    unpacked_size: usize,
}

impl Record<'_> {
    /// The container, or `None` if the stream is corrupt.
    pub fn unpack(&self) -> Option<Vec<u8>> {
        // libdeflate decodes the raw deflate stream whole, into a buffer as
        // long as the stream. The record states that length, but a corrupt
        // one must not cost the allocation it claims: start from a small
        // buffer and grow eightfold only while decompression fills it, so a
        // bad `MAX_UNPACKED` claim is refused after `first_try` bytes.
        let mut decompressor = libdeflater::Decompressor::new();
        let mut len = first_try(self.packed.len(), self.unpacked_size);
        loop {
            let mut out = vec![0u8; len];
            match decompressor.deflate_decompress(self.packed, &mut out) {
                // The stream ended: it is the record's iff it produced the
                // size the record states.
                Ok(written) => return (written == self.unpacked_size).then_some(out),
                // The buffer filled, so the stream is longer: grow, never
                // past the stated size.
                Err(libdeflater::DecompressionError::InsufficientSpace)
                    if len < self.unpacked_size =>
                {
                    len = len.saturating_mul(8).min(self.unpacked_size);
                }
                Err(_) => return None,
            }
        }
    }
}

/// The first output buffer for a record: the compressed size times eight
/// (containers compress well past 8:1, so most records decode in one pass),
/// at least 64 KiB, and never over the stated size.
fn first_try(packed: usize, unpacked: usize) -> usize {
    packed.saturating_mul(8).max(64 << 10).min(unpacked)
}

/// An SGD5 file, or a file holding one (an archive: records are found by
/// their marker, so no index is needed).
pub fn is_sgd5(file: &[u8]) -> bool {
    memchr::memmem::find(file, MAGIC).is_some()
}

/// Every record in an SGD5 file, in file order.
pub fn records(file: &[u8]) -> impl Iterator<Item = Record<'_>> {
    memchr::memmem::find_iter(file, &MARKER).filter_map(|at| record(file, at))
}

fn record(file: &[u8], at: usize) -> Option<Record<'_>> {
    let u32_at = |o: usize| {
        file.get(o..o + 4)
            .map(|b| u32::from_le_bytes(b.try_into().expect("4 bytes")) as usize)
    };
    let n = u32_at(at.checked_sub(4)?)?;
    let unpacked_size = u32_at(at + 8)?;
    if u32_at(at + 4)? != n || n < 12 || unpacked_size > MAX_UNPACKED {
        return None;
    }
    let nul = at.checked_sub(6)?;
    Some(Record {
        offset: at,
        name: (file[nul] == 0).then(|| name_before(file, nul)).flatten(),
        kind: file[at - 5],
        packed: file.get(at + 12..at + n)?,
        unpacked_size,
    })
}

/// The printable name that ends at `nul` and follows its length byte.
fn name_before(file: &[u8], nul: usize) -> Option<&str> {
    let run = file[..nul]
        .iter()
        .rposition(|b| !b.is_ascii_graphic())
        .map_or(0, |p| p + 1);
    // From 32 characters on, the length byte is printable too.
    (run.saturating_sub(1)..nul)
        .find(|&l| usize::from(file[l]) == nul - l)
        .and_then(|l| std::str::from_utf8(&file[l + 1..nul]).ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A file holding one record: its header as the engine writes it, then
    /// the raw deflate stream.
    fn one_record(name: &str, unpacked: usize, packed: &[u8]) -> Vec<u8> {
        let n = u32::try_from(12 + packed.len()).expect("record fits");
        let mut file = vec![u8::try_from(name.len() + 1).expect("short name")];
        file.extend_from_slice(name.as_bytes());
        file.push(0);
        file.push(0x32);
        file.extend_from_slice(&n.to_le_bytes());
        file.extend_from_slice(&MARKER);
        file.extend_from_slice(&n.to_le_bytes());
        file.extend_from_slice(&u32::try_from(unpacked).expect("size fits").to_le_bytes());
        file.extend_from_slice(packed);
        file
    }

    fn pattern(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i.wrapping_mul(31) % 251) as u8).collect()
    }

    fn deflate(data: &[u8]) -> Vec<u8> {
        let mut compressor = libdeflater::Compressor::new(libdeflater::CompressionLvl::default());
        let mut packed = vec![0u8; compressor.deflate_compress_bound(data.len())];
        let n = compressor
            .deflate_compress(data, &mut packed)
            .expect("compress");
        packed.truncate(n);
        packed
    }

    #[test]
    fn a_record_unpacks_to_its_stated_size() {
        let data = pattern(4096);
        let file = one_record("PS_Test", data.len(), &deflate(&data));
        let record = records(&file).next().expect("one record");
        assert_eq!(record.unpack().as_deref(), Some(data.as_slice()));
    }

    /// Past the first buffer (the compressed size times eight, at least 64
    /// KiB), the output grows to the size the record states.
    #[test]
    fn a_record_larger_than_the_first_buffer_grows_to_its_size() {
        let data = pattern(200 << 10);
        let packed = deflate(&data);
        assert!(
            packed.len() * 8 < data.len(),
            "{} packed bytes for {} unpacked",
            packed.len(),
            data.len()
        );
        let file = one_record("PS_Large", data.len(), &packed);
        let record = records(&file).next().expect("one record");
        assert_eq!(record.unpack().as_deref(), Some(data.as_slice()));
    }

    /// A stream whose length is not the record's is refused, not returned
    /// short or long.
    #[test]
    fn a_record_off_its_stated_size_is_refused() {
        let data = pattern(4096);
        for stated in [data.len() - 1, data.len() + 1] {
            let file = one_record("PS_Test", stated, &deflate(&data));
            assert!(
                records(&file)
                    .next()
                    .expect("one record")
                    .unpack()
                    .is_none()
            );
        }
    }

    /// A record claiming the largest size the parser allows over 64 bytes
    /// of garbage is refused after the first buffer, not after allocating
    /// the 64 MiB it claims.
    #[test]
    fn a_malformed_maximum_size_record_is_refused_before_its_size_is_allocated() {
        let garbage = [0xde; 64];
        assert_eq!(first_try(garbage.len(), MAX_UNPACKED), 64 << 10);
        let file = one_record("PS_Bad", MAX_UNPACKED, &garbage);
        assert!(
            records(&file)
                .next()
                .expect("one record")
                .unpack()
                .is_none()
        );
    }
}
