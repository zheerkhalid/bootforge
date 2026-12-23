//! Compressed images (`.img.gz`, `.img.xz`) read as the image they hold.
//!
//! Nothing is unpacked to disk: the engine decompresses while it writes.
//! Because a damaged download must not cost the user the contents of a drive,
//! [`measure`] first reads the whole file once, which proves that it unpacks
//! completely (both formats carry checksums) and gives the exact size.

use crate::blockdev::ReadAt;
use crate::error::{Error, Result};
use crate::model::{Cancel, PackFormat, ProgressFn};
use std::io::{self, Read};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

const CHUNK: usize = 1024 * 1024;
/// Largest xz dictionary accepted, in KiB (`xz -9` uses 64 MiB).
const XZ_MEMORY_KIB: u32 = 1024 * 1024;
/// Largest xz index read to learn the unpacked size.
const MAX_INDEX: u64 = 16 * 1024 * 1024;

/// Recognises the formats BootForge can unpack from the first bytes of a file.
pub fn detect(head: &[u8]) -> Option<PackFormat> {
    if head.starts_with(&[0x1F, 0x8B]) {
        Some(PackFormat::Gzip)
    } else if head.starts_with(&[0xFD, b'7', b'z', b'X', b'Z', 0x00]) {
        Some(PackFormat::Xz)
    } else {
        None
    }
}

/// The format of an opened file, `None` for one that is not compressed.
pub fn detect_source(src: &mut dyn ReadAt) -> io::Result<Option<PackFormat>> {
    let mut head = [0u8; 6];
    let n = src.size().min(6) as usize;
    src.read_at(0, &mut head[..n])?;
    Ok(detect(&head[..n]))
}

/// A `ReadAt` source read from start to end; counts what was consumed.
struct Sequential {
    src: Box<dyn ReadAt>,
    pos: u64,
    consumed: Arc<AtomicU64>,
}

impl Read for Sequential {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = (self.src.size() - self.pos).min(buf.len() as u64) as usize;
        if n > 0 {
            self.src.read_at(self.pos, &mut buf[..n])?;
            self.pos += n as u64;
            self.consumed.store(self.pos, Ordering::Relaxed);
        }
        Ok(n)
    }
}

/// Opens the unpacked data of `src` as a stream. `consumed` receives the
/// number of compressed bytes read so far.
fn unpack(
    format: PackFormat,
    src: Box<dyn ReadAt>,
    consumed: Arc<AtomicU64>,
) -> Box<dyn Read + Send> {
    let input = io::BufReader::with_capacity(
        CHUNK,
        Sequential {
            src,
            pos: 0,
            consumed,
        },
    );
    match format {
        PackFormat::Gzip => Box::new(flate2::bufread::MultiGzDecoder::new(input)),
        PackFormat::Xz => Box::new(lzma_rust2::XzReader::new_mem_limit(
            input,
            true,
            XZ_MEMORY_KIB,
        )),
    }
}

/// Reads until `buf` is full or the stream ends.
fn fill(stream: &mut dyn Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match stream.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

fn damaged(e: io::Error) -> Error {
    Error::invalid(format!(
        "The compressed file cannot be unpacked; it is damaged or incomplete ({e}). Download it again."
    ))
}

/// The first `len` unpacked bytes (fewer when the data is shorter).
pub fn unpacked_head(format: PackFormat, src: Box<dyn ReadAt>, len: usize) -> Result<Vec<u8>> {
    let mut stream = unpack(format, src, Arc::default());
    let mut buf = vec![0u8; len];
    let n = fill(stream.as_mut(), &mut buf).map_err(damaged)?;
    buf.truncate(n);
    Ok(buf)
}

/// Unpacks everything once, keeping nothing: proves that the file is intact
/// and returns the unpacked size. Stops with `Error::Refused` as soon as
/// there is more than `limit` bytes. `progress` receives compressed bytes.
pub fn measure(
    format: PackFormat,
    src: Box<dyn ReadAt>,
    limit: u64,
    cancel: &Cancel,
    progress: ProgressFn,
) -> Result<u64> {
    let consumed = Arc::new(AtomicU64::new(0));
    let mut stream = unpack(format, src, consumed.clone());
    let mut buf = vec![0u8; CHUNK];
    let mut size = 0u64;
    loop {
        cancel.check()?;
        let n = fill(stream.as_mut(), &mut buf).map_err(damaged)?;
        size += n as u64;
        if size > limit {
            return Err(Error::Refused(format!(
                "the unpacked image is larger than the drive ({})",
                crate::util::human_size(limit)
            )));
        }
        progress(consumed.load(Ordering::Relaxed));
        if n < buf.len() {
            return Ok(size);
        }
    }
}

/// The unpacked data as a `ReadAt` source that must be read front to back,
/// which is how images are written.
pub struct Unpacked {
    stream: Box<dyn Read + Send>,
    size: u64,
    pos: u64,
}

impl Unpacked {
    /// `size` is what [`measure`] returned for the same file.
    pub fn new(format: PackFormat, src: Box<dyn ReadAt>, size: u64) -> Unpacked {
        Unpacked {
            stream: unpack(format, src, Arc::default()),
            size,
            pos: 0,
        }
    }
}

impl ReadAt for Unpacked {
    fn size(&self) -> u64 {
        self.size
    }
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        if offset != self.pos {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "a compressed image can only be read from start to end",
            ));
        }
        self.stream.read_exact(buf)?;
        self.pos += buf.len() as u64;
        Ok(())
    }
}

/// The unpacked size an xz file states in its index (one per stream), without
/// unpacking anything. `None` when the structure is not readable.
pub fn xz_size(src: &mut dyn ReadAt) -> Option<u64> {
    let mut end = src.size();
    let mut total = 0u64;
    while end > 0 {
        if end < 32 || !end.is_multiple_of(4) {
            return None;
        }
        let mut footer = [0u8; 12];
        src.read_at(end - 12, &mut footer).ok()?;
        // Streams may be followed by zero padding in units of four bytes.
        if footer[8..] == [0, 0, 0, 0] {
            end -= 4;
            continue;
        }
        if &footer[10..] != b"YZ" {
            return None;
        }
        let stored = u32::from_le_bytes([footer[4], footer[5], footer[6], footer[7]]);
        let index_len = (stored as u64 + 1) * 4;
        if index_len > MAX_INDEX || index_len + 24 > end {
            return None;
        }
        let mut index = vec![0u8; index_len as usize];
        src.read_at(end - 12 - index_len, &mut index).ok()?;
        let mut at = 1;
        let mut number = || {
            let mut v = 0u64;
            for shift in 0..9 {
                let b = *index.get(at)?;
                at += 1;
                v |= ((b & 0x7F) as u64) << (7 * shift);
                if b & 0x80 == 0 {
                    return Some(v);
                }
            }
            None
        };
        let records = number()?;
        let mut blocks = 0u64;
        for _ in 0..records {
            let packed = number()?;
            blocks = blocks.checked_add(packed.checked_add(3)? & !3)?;
            total = total.checked_add(number()?)?;
        }
        end = end.checked_sub(blocks.checked_add(index_len + 24)?)?;
    }
    Some(total)
}

/// About how large a gzip file unpacks to. The format stores the size only
/// modulo 4 GiB, so this is the smallest size that fits the file; the exact
/// one is found by [`measure`].
pub fn gzip_estimate(src: &mut dyn ReadAt) -> Option<u64> {
    let len = src.size();
    let mut tail = [0u8; 4];
    src.read_at(len.checked_sub(4)?, &mut tail).ok()?;
    let mut size = u32::from_le_bytes(tail) as u64;
    while size < at_least(len) {
        size += 1 << 32;
    }
    Some(size)
}

/// What a compressed file of `len` bytes unpacks to at the very least: data
/// that does not compress grows by far less than this allows for.
pub fn at_least(len: u64) -> u64 {
    len.saturating_sub(len / 1000 + 4096)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::blockdev::MemSource;
    use std::io::Write;

    pub(crate) fn gzip(data: &[u8]) -> Vec<u8> {
        let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        e.write_all(data).unwrap();
        e.finish().unwrap()
    }

    pub(crate) fn xz(data: &[u8]) -> Vec<u8> {
        let mut o = lzma_rust2::XzOptions::with_preset(1);
        o.set_block_size(std::num::NonZeroU64::new(300_000));
        let mut w = lzma_rust2::XzWriter::new(Vec::new(), o).unwrap();
        w.write_all(data).unwrap();
        w.finish().unwrap()
    }

    fn sample(len: usize) -> Vec<u8> {
        let mut x = 7u32;
        (0..len)
            .map(|i| {
                x = x.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                if i % 4096 < 1024 {
                    (x >> 16) as u8
                } else {
                    0
                }
            })
            .collect()
    }

    fn measured(format: PackFormat, file: &[u8], limit: u64) -> Result<u64> {
        measure(
            format,
            Box::new(MemSource(file.to_vec())),
            limit,
            &Cancel::new(),
            &mut |_| {},
        )
    }

    #[test]
    fn both_formats_unpack_to_the_original() {
        let data = sample(2_500_123);
        for (format, file) in [(PackFormat::Gzip, gzip(&data)), (PackFormat::Xz, xz(&data))] {
            assert_eq!(detect(&file), Some(format));
            assert_eq!(
                measured(format, &file, u64::MAX).unwrap(),
                data.len() as u64
            );
            let mut src = Unpacked::new(format, Box::new(MemSource(file.clone())), 2_500_123);
            let mut back = vec![0u8; data.len()];
            let (a, b) = back.split_at_mut(1_000_000);
            src.read_at(0, a).unwrap();
            src.read_at(1_000_000, b).unwrap();
            assert!(back == data);
            assert!(src.read_at(0, &mut [0u8; 4]).is_err(), "no going back");
            let head = unpacked_head(format, Box::new(MemSource(file.clone())), 5000).unwrap();
            assert!(head == data[..5000]);
            // Larger than the drive: refused, before all of it is unpacked.
            assert!(matches!(
                measured(format, &file, 2_000_000),
                Err(Error::Refused(_))
            ));
        }
    }

    #[test]
    fn damage_and_truncation_are_noticed() {
        let data = sample(1_200_000);
        for (format, file) in [(PackFormat::Gzip, gzip(&data)), (PackFormat::Xz, xz(&data))] {
            for cut in [file.len() - 1, file.len() - 9, file.len() / 2, 20] {
                assert!(
                    measured(format, &file[..cut], u64::MAX).is_err(),
                    "{format:?} cut to {cut}"
                );
            }
            let mut bad = file.clone();
            let mid = bad.len() / 2;
            bad[mid] ^= 0x40;
            assert!(measured(format, &bad, u64::MAX).is_err(), "{format:?}");
        }
    }

    #[test]
    fn sizes_are_known_without_unpacking() {
        let data = sample(1_000_001);
        let file = xz(&data);
        assert_eq!(xz_size(&mut MemSource(file.clone())), Some(1_000_001));
        // Two streams with padding between and after them.
        let mut two = file.clone();
        two.extend_from_slice(&[0; 8]);
        two.extend_from_slice(&xz(&data[..5000]));
        two.extend_from_slice(&[0; 4]);
        assert_eq!(xz_size(&mut MemSource(two.clone())), Some(1_005_001));
        assert_eq!(measured(PackFormat::Xz, &two, u64::MAX).unwrap(), 1_005_001);
        assert_eq!(
            xz_size(&mut MemSource(file[..file.len() - 4].to_vec())),
            None
        );
        assert_eq!(xz_size(&mut MemSource(vec![0; 64])), None);
        assert_eq!(gzip_estimate(&mut MemSource(gzip(&data))), Some(1_000_001));
        assert_eq!(gzip_estimate(&mut MemSource(vec![1, 2])), None);
    }

    #[test]
    fn cancel_stops_the_check() {
        let cancel = Cancel::new();
        cancel.cancel();
        let r = measure(
            PackFormat::Gzip,
            Box::new(MemSource(gzip(&sample(100_000)))),
            u64::MAX,
            &cancel,
            &mut |_| {},
        );
        assert!(matches!(r, Err(Error::Cancelled)));
    }
}
