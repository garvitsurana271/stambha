//! Transparent file compression (decmpfs), as APFS stores it for files
//! with `UF_COMPRESSED`: a `com.apple.decmpfs` attribute holding a header
//! (`fpmc`, the compression type, the uncompressed size) and either the
//! compressed data itself or, for the resource-fork types, a
//! `com.apple.ResourceFork` attribute holding it in 64 KiB chunks.
//!
//! Types, after Apple's open-source `decmpfs.h` and the `hfs` and `apfs`
//! readers that implement them:
//!
//! | type | data | codec |
//! | --- | --- | --- |
//! | 1 | attribute | none |
//! | 3, 4 | attribute, resource fork | zlib |
//! | 7, 8 | attribute, resource fork | LZVN |
//! | 11, 12 | attribute, resource fork | LZFSE |
//!
//! A zlib resource fork is a classic resource fork whose one `cmpf`
//! resource lists each chunk's offset and size; LZVN and LZFSE forks start
//! with a table of chunk offsets. A chunk whose first byte is the codec's
//! stored marker (`0x0f` in a zlib header's low nibble, `0x06` for LZVN,
//! `0xff` for LZFSE) holds its bytes after that byte. Every chunk but the
//! last decodes to exactly 64 KiB, and the whole to exactly the header's
//! size. Other types are refused by number.
use super::{ApfsError, Result};
use alloc::{vec, vec::Vec};
use stela_contracts::bytes::{get_be32, get_le32};

/// The attribute holding the header.
pub const ATTRIBUTE: &str = "com.apple.decmpfs";
/// The attribute holding a resource-fork type's data.
pub const RESOURCE_FORK: &str = "com.apple.ResourceFork";
const MAGIC: &[u8; 4] = b"fpmc";
const HEADER_BYTES: usize = 16;
const CHUNK_BYTES: usize = 64 * 1024;
/// The largest file this reader inflates.
pub const MAX_BYTES: u64 = 1 << 32;

use core::fmt;

const ZBM_MAGIC: &[u8; 4] = b"ZBM\x09";
const MAX_DECMP_CHUNK_SIZE: usize = 0x8000;
const CHUNK_HDR: usize = 6;
const CMP_CHUNK_HDR: usize = 15;

/// Indices 0-2 and 0xf are not real bitmap indices.
const BITMAP_COUNT: usize = 16 - 1 - 3;
const BITMAP_BASE: u8 = 3;
const BITMAP_BYTECNT: usize = 17;
const MAX_PERIOD_BYTECNT: u8 = 2;

/// Errors returned by [`decompress`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ZbmError {
    /// The compressed input is malformed (libzbitmap's `ZBM_INVAL`).
    Invalid(&'static str),
    /// The output would exceed the requested limit (libzbitmap's `ZBM_RANGE`).
    Range,
}

impl fmt::Display for ZbmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ZbmError::Invalid(why) => write!(f, "invalid LZBITMAP data: {why}"),
            ZbmError::Range => write!(f, "LZBITMAP output exceeds the expected size"),
        }
    }
}

fn u24(b: &[u8]) -> usize {
    b[0] as usize | (b[1] as usize) << 8 | (b[2] as usize) << 16
}

/// Decompresses an LZBITMAP buffer, appending the result to `out`.
///
/// Fails with [`ZbmError::Range`] if more than `limit` bytes would be produced.
/// Back-references never reach into data that was already in `out` before the
/// call. Returns the number of bytes appended.
///
/// ```
/// // "hello" stored as one uncompressed chunk, followed by the end chunk.
/// let src = b"ZBM\x09\x0b\x00\x00\x05\x00\x00hello\x06\x00\x00\x00\x00\x00";
/// let mut out = Vec::new();
/// assert_eq!(zbitmap::decompress(src, &mut out, 5), Ok(5));
/// assert_eq!(out, b"hello");
/// ```
pub fn decompress(
    src: &[u8],
    out: &mut Vec<u8>,
    limit: usize,
) -> core::result::Result<usize, ZbmError> {
    if src.len() < ZBM_MAGIC.len() || &src[..ZBM_MAGIC.len()] != ZBM_MAGIC {
        return Err(ZbmError::Invalid("bad magic"));
    }
    let base = out.len();
    let mut pos = ZBM_MAGIC.len();

    loop {
        let rest = &src[pos..];
        if rest.len() < CHUNK_HDR {
            return Err(ZbmError::Invalid("truncated chunk header"));
        }
        let len = u24(&rest[0..3]);
        if len > rest.len() {
            return Err(ZbmError::Invalid("chunk longer than input"));
        }
        let decmp_len = u24(&rest[3..6]);
        if decmp_len > MAX_DECMP_CHUNK_SIZE {
            return Err(ZbmError::Invalid("decompressed chunk larger than 0x8000"));
        }
        if out.len() - base + decmp_len > limit {
            return Err(ZbmError::Range);
        }

        let chunk = &rest[..len];
        if len == decmp_len + CHUNK_HDR {
            out.extend_from_slice(&chunk[CHUNK_HDR..]);
        } else {
            ChunkDecoder::new(chunk, decmp_len, out, base)?.run()?;
        }

        pos += len;
        if decmp_len == 0 {
            break;
        }
    }
    Ok(out.len() - base)
}

#[derive(Clone, Copy, Default)]
struct Bitmap {
    bitmap: u8,
    period_bytecnt: u8,
}

struct ChunkDecoder<'a, 'o> {
    c: &'a [u8],
    out: &'o mut Vec<u8>,
    base: usize,
    decmp_len: usize,
    written: usize,
    period: usize,
    data: usize,
    meta_1: usize,
    meta_2: usize,
    /// Nibble pointer into metadata area 3: byte index and whether the high
    /// nibble is next.
    meta_3: usize,
    meta_3_high: bool,
    bitmaps: [Bitmap; BITMAP_COUNT],
}

impl<'a, 'o> ChunkDecoder<'a, 'o> {
    fn new(
        c: &'a [u8],
        decmp_len: usize,
        out: &'o mut Vec<u8>,
        base: usize,
    ) -> core::result::Result<Self, ZbmError> {
        let len = c.len();
        if len < CMP_CHUNK_HDR {
            return Err(ZbmError::Invalid("truncated compressed chunk"));
        }
        let off1 = u24(&c[6..9]);
        let off2 = u24(&c[9..12]);
        let off3 = u24(&c[12..15]);
        if off1 >= len || off2 >= len || off3 >= len {
            return Err(ZbmError::Invalid("metadata offset outside chunk"));
        }
        let mut d = Self {
            c,
            out,
            base,
            decmp_len,
            written: 0,
            period: 8,
            data: CMP_CHUNK_HDR,
            meta_1: off1,
            meta_2: off2,
            meta_3: off3,
            meta_3_high: false,
            bitmaps: [Bitmap::default(); BITMAP_COUNT],
        };
        d.read_bitmaps()?;
        Ok(d)
    }

    fn run(mut self) -> core::result::Result<(), ZbmError> {
        while self.written < self.decmp_len {
            self.decompress_single_bitmap()?;
        }
        Ok(())
    }

    /// The twelve 8-bit bitmaps, each followed by 2 bits of `period_bytecnt`,
    /// live in the last 17 bytes of the chunk.
    fn read_bitmaps(&mut self) -> core::result::Result<(), ZbmError> {
        let len = self.c.len();
        if len < BITMAP_BYTECNT {
            return Err(ZbmError::Invalid("chunk too short for bitmaps"));
        }
        let mut addr = len - BITMAP_BYTECNT;
        let mut bit = 0u32;
        let mut read_bit = |c: &[u8]| -> core::result::Result<u8, ZbmError> {
            if addr >= len {
                return Err(ZbmError::Invalid("truncated bitmaps"));
            }
            let r = c[addr] >> bit & 1;
            bit += 1;
            if bit == 8 {
                bit = 0;
                addr += 1;
            }
            Ok(r)
        };
        for slot in self.bitmaps.iter_mut() {
            let mut bm = Bitmap::default();
            for j in 0..8 {
                bm.bitmap |= read_bit(self.c)? << j;
            }
            for j in 0..2 {
                bm.period_bytecnt |= read_bit(self.c)? << j;
            }
            if bm.period_bytecnt > MAX_PERIOD_BYTECNT {
                return Err(ZbmError::Invalid("period byte count larger than 2"));
            }
            *slot = bm;
        }
        Ok(())
    }

    fn read_nibble(&mut self) -> core::result::Result<u8, ZbmError> {
        if self.meta_3 >= self.c.len() {
            return Err(ZbmError::Invalid("ran out of nibbles"));
        }
        let b = self.c[self.meta_3];
        if !self.meta_3_high {
            self.meta_3_high = true;
            Ok(b & 0xf)
        } else {
            self.meta_3_high = false;
            self.meta_3 += 1;
            Ok(b >> 4)
        }
    }

    fn rewind_nibble(&mut self) {
        if !self.meta_3_high {
            self.meta_3_high = true;
            self.meta_3 -= 1;
        } else {
            self.meta_3_high = false;
        }
    }

    fn apply_bitmap(&mut self, bm: Bitmap) -> core::result::Result<(), ZbmError> {
        let len = self.c.len();
        // New repetition periods come from metadata area 1.
        if bm.period_bytecnt != 0 {
            self.period = 0;
            for i in 0..bm.period_bytecnt as usize {
                if self.meta_1 >= len {
                    return Err(ZbmError::Invalid("ran out of periods"));
                }
                self.period |= (self.c[self.meta_1] as usize) << (i * 8);
                self.meta_1 += 1;
            }
        }
        if self.period == 0 {
            return Err(ZbmError::Invalid("zero period"));
        }

        for i in 0..8 {
            if self.written == self.decmp_len {
                break;
            }
            if bm.bitmap & (1 << i) != 0 {
                if self.data >= len {
                    return Err(ZbmError::Invalid("ran out of literals"));
                }
                self.out.push(self.c[self.data]);
                self.data += 1;
            } else {
                if self.out.len() - self.base < self.period {
                    return Err(ZbmError::Invalid("back-reference before start of output"));
                }
                let b = self.out[self.out.len() - self.period];
                self.out.push(b);
            }
            self.written += 1;
        }
        Ok(())
    }

    fn apply_bitmap_number(&mut self, n: u8) -> core::result::Result<(), ZbmError> {
        if n == 0xf {
            return Err(ZbmError::Invalid("bitmap number 0xf"));
        }
        if n > MAX_PERIOD_BYTECNT {
            let bm = self.bitmaps[(n - BITMAP_BASE) as usize];
            return self.apply_bitmap(bm);
        }
        // 0..=2: the bitmap is stored explicitly in area 2 and `n` is its
        // period byte count.
        if self.meta_2 >= self.c.len() {
            return Err(ZbmError::Invalid("ran out of explicit bitmaps"));
        }
        let bm = Bitmap {
            bitmap: self.c[self.meta_2],
            period_bytecnt: n,
        };
        self.meta_2 += 1;
        self.apply_bitmap(bm)
    }

    fn read_repetition_count(&mut self) -> core::result::Result<u16, ZbmError> {
        // Don't mistake the trailing bitmaps for a repetition count.
        if self.decmp_len - self.written <= 8 {
            return Ok(1);
        }
        let mut nibble = self.read_nibble()?;
        if nibble != 0xf {
            self.rewind_nibble();
            return Ok(1);
        }
        // Repeating 3 times would save no space, so counts start at 4.
        let mut total: u16 = 4;
        while nibble == 0xf {
            nibble = self.read_nibble()?;
            total = total
                .checked_add(nibble as u16)
                .ok_or(ZbmError::Invalid("repetition count overflow"))?;
        }
        Ok(total)
    }

    fn decompress_single_bitmap(&mut self) -> core::result::Result<(), ZbmError> {
        let n = self.read_nibble()?;
        let repeat = self.read_repetition_count()?;
        for _ in 0..repeat {
            self.apply_bitmap_number(n)?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Codec {
    None,
    Zlib,
    Lzvn,
    Lzfse,
    Lzbitmap,
}

/// The codec and whether the data is in the resource fork.
fn kind(header: &[u8]) -> Result<(Codec, bool, usize)> {
    if header.len() < HEADER_BYTES || &header[..4] != MAGIC {
        return Err(ApfsError::Malformed("decmpfs header"));
    }
    let kind = u32::from_le_bytes(header[4..8].try_into().expect("4 bytes"));
    let size = u64::from_le_bytes(header[8..16].try_into().expect("8 bytes"));
    if size > MAX_BYTES {
        return Err(ApfsError::Unsupported("decmpfs files above 4 GiB"));
    }
    let (codec, fork) = match kind {
        1 => (Codec::None, false),
        3 => (Codec::Zlib, false),
        4 => (Codec::Zlib, true),
        7 => (Codec::Lzvn, false),
        8 => (Codec::Lzvn, true),
        11 => (Codec::Lzfse, false),
        12 => (Codec::Lzfse, true),
        13 => (Codec::Lzbitmap, false),
        14 => (Codec::Lzbitmap, true),
        _ => return Err(ApfsError::Unsupported("this decmpfs compression type")),
    };
    Ok((codec, fork, size as usize))
}

/// Whether the header's data is in the resource fork.
pub fn in_resource_fork(header: &[u8]) -> Result<bool> {
    kind(header).map(|(_, fork, _)| fork)
}

fn stored(codec: Codec, data: &[u8]) -> Option<&[u8]> {
    match codec {
        Codec::None => Some(data),
        Codec::Zlib => (data.first().is_some_and(|b| b & 0x0f == 0x0f)).then(|| &data[1..]),
        Codec::Lzvn => (data.first() == Some(&0x06)).then(|| &data[1..]),
        Codec::Lzfse => (data.first() == Some(&0xff)).then(|| &data[1..]),
        Codec::Lzbitmap => (data.first().is_some_and(|b| b & 0x0f == 0x0f)).then(|| &data[1..]),
    }
}

const CHUNK_SIZE_MISMATCH: ApfsError =
    ApfsError::Malformed("decmpfs chunk does not decode to its size");

/// One inline chunk. Let compressed output grow as needed instead of
/// allocating its untrusted declared size up front.
fn chunk(codec: Codec, data: &[u8], bytes: usize) -> Result<Vec<u8>> {
    let decoded = match (stored(codec, data), codec) {
        (Some(stored), _) => stored.get(..bytes).map(<[u8]>::to_vec),
        (None, Codec::Zlib) => {
            miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(data, bytes).ok()
        }
        (None, Codec::Lzvn) => crate::lzfse::decode_lzvn(data, bytes).ok(),
        (None, Codec::Lzfse) => crate::lzfse::decode(data, bytes).ok(),
        (None, Codec::Lzbitmap) => {
            let mut out = Vec::new();
            decompress(data, &mut out, bytes).ok().map(|_| out)
        }
        (None, Codec::None) => unreachable!("stored above"),
    };
    match decoded {
        Some(decoded) if decoded.len() == bytes => Ok(decoded),
        _ => Err(CHUNK_SIZE_MISMATCH),
    }
}

/// Decode into the final file allocation. Each compressed chunk starts
/// with empty match history even when earlier chunks share the allocation.
fn append_chunk(
    codec: Codec,
    data: &[u8],
    bytes: usize,
    output: &mut Vec<u8>,
    decoder: &mut crate::lzfse::Decoder,
) -> Result<()> {
    if let Some(stored) = stored(codec, data) {
        output.extend_from_slice(stored.get(..bytes).ok_or(CHUNK_SIZE_MISMATCH)?);
        return Ok(());
    }
    let start = output.len();
    match codec {
        Codec::Zlib => {
            output.resize(start + bytes, 0);
            let written = miniz_oxide::inflate::decompress_slice_iter_to_slice(
                &mut output[start..],
                core::iter::once(data),
                true,
                false,
            )
            .map_err(|_| CHUNK_SIZE_MISMATCH)?;
            if written != bytes {
                return Err(CHUNK_SIZE_MISMATCH);
            }
        }
        Codec::Lzvn => {
            crate::lzfse::append_lzvn(data, bytes, output).map_err(|_| CHUNK_SIZE_MISMATCH)?
        }
        Codec::Lzfse => decoder
            .append(data, bytes, output)
            .map_err(|_| CHUNK_SIZE_MISMATCH)?,
        Codec::Lzbitmap => {
            decompress(data, output, output.len() + bytes).map_err(|_| CHUNK_SIZE_MISMATCH)?;
        }
        Codec::None => unreachable!("stored above"),
    }
    if output.len() - start != bytes {
        return Err(CHUNK_SIZE_MISMATCH);
    }
    Ok(())
}

const MALFORMED: ApfsError = ApfsError::Malformed("decmpfs resource fork");

fn u32_le(bytes: &[u8], at: usize) -> Result<u32> {
    get_le32(bytes, at).ok_or(MALFORMED)
}

fn u32_be(bytes: &[u8], at: usize) -> Result<u32> {
    get_be32(bytes, at).ok_or(MALFORMED)
}

/// The resource fork's chunks, as byte ranges of `fork`.
fn chunks(codec: Codec, fork: &[u8], count: usize) -> Result<Vec<(usize, usize)>> {
    let mut ranges = Vec::with_capacity(count);
    if codec == Codec::Zlib {
        // A resource fork header (big-endian data offset), the resource's
        // length, then the `cmpf` block table, little-endian, its offsets
        // from the table's start.
        let table = (u32_be(fork, 0)? as usize)
            .checked_add(4)
            .ok_or(ApfsError::Malformed("decmpfs resource fork"))?;
        if u32_le(fork, table)? as usize != count {
            return Err(ApfsError::Malformed("decmpfs chunk count"));
        }
        for i in 0..count {
            let offset = u32_le(fork, table + 4 + 8 * i)? as usize;
            let size = u32_le(fork, table + 8 + 8 * i)? as usize;
            ranges.push((table + offset, table + offset + size));
        }
    } else {
        // `count + 1` little-endian offsets from the fork's start.
        if u32_le(fork, 0)? as usize != (count + 1) * 4 {
            return Err(ApfsError::Malformed("decmpfs chunk count"));
        }
        for i in 0..count {
            ranges.push((
                u32_le(fork, 4 * i)? as usize,
                u32_le(fork, 4 * (i + 1))? as usize,
            ));
        }
    }
    if ranges
        .iter()
        .any(|&(start, end)| start > end || end > fork.len())
    {
        return Err(ApfsError::Malformed(
            "decmpfs chunk outside the resource fork",
        ));
    }
    Ok(ranges)
}

/// The file's bytes from its decmpfs `header` and, for a resource-fork
/// type, its resource `fork`.
pub fn decode(header: &[u8], fork: Option<&[u8]>) -> Result<Vec<u8>> {
    let (codec, in_fork, size) = kind(header)?;
    if !in_fork {
        if size == 0 {
            return Ok(Vec::new());
        }
        return chunk(codec, &header[HEADER_BYTES..], size);
    }
    let fork = fork.ok_or(ApfsError::Malformed("decmpfs resource fork missing"))?;
    let count = size.div_ceil(CHUNK_BYTES);
    let mut bytes = vec![];
    bytes
        .try_reserve_exact(size)
        .map_err(|_| ApfsError::Unsupported("decmpfs file larger than memory"))?;
    let mut decoder = crate::lzfse::Decoder::default();
    for (i, (start, end)) in chunks(codec, fork, count)?.into_iter().enumerate() {
        let want = (size - i * CHUNK_BYTES).min(CHUNK_BYTES);
        append_chunk(codec, &fork[start..end], want, &mut bytes, &mut decoder)?;
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(kind: u32, size: u64) -> Vec<u8> {
        [MAGIC.as_slice(), &kind.to_le_bytes(), &size.to_le_bytes()].concat()
    }

    /// A stored LZVN chunk of `bytes`.
    fn lzvn_stored(bytes: &[u8]) -> Vec<u8> {
        [&[0x06][..], bytes].concat()
    }

    #[test]
    fn attribute_types_inflate_to_their_size() {
        let text = b"stela decmpfs".repeat(50);
        let zlib = miniz_oxide::deflate::compress_to_vec_zlib(&text, 6);
        let mut attribute = header(3, text.len() as u64);
        attribute.extend(&zlib);
        assert!(!in_resource_fork(&attribute).unwrap());
        assert_eq!(decode(&attribute, None).unwrap(), text);
        // Stored zlib: the low nibble marker, then the bytes.
        let attribute = [header(3, 5), vec![0xff], b"stela".to_vec()].concat();
        assert_eq!(decode(&attribute, None).unwrap(), b"stela");
        let attribute = [header(1, 5), b"stela".to_vec()].concat();
        assert_eq!(decode(&attribute, None).unwrap(), b"stela");
        // A size the data does not reach, or an unknown type, is refused.
        let attribute = [header(1, 6), b"stela".to_vec()].concat();
        assert!(decode(&attribute, None).is_err());
        let error = decode(&header(5, 1), None).unwrap_err();
        assert_eq!(
            error,
            ApfsError::Unsupported("this decmpfs compression type")
        );
        assert!(decode(b"fpmx\0\0\0\0\0\0\0\0\0\0\0\0", None).is_err());
    }

    #[test]
    fn resource_forks_inflate_chunk_by_chunk() {
        let data: Vec<u8> = (0..CHUNK_BYTES + 100).map(|i| (i % 251) as u8).collect();
        let (first, second) = data.split_at(CHUNK_BYTES);

        // LZVN: an offset table from the fork's start.
        let chunks = [lzvn_stored(first), lzvn_stored(second)];
        let table = 12u32;
        let fork = [
            &table.to_le_bytes()[..],
            &(table + chunks[0].len() as u32).to_le_bytes(),
            &(table + (chunks[0].len() + chunks[1].len()) as u32).to_le_bytes(),
            &chunks[0],
            &chunks[1],
        ]
        .concat();
        let attribute = header(8, data.len() as u64);
        assert!(in_resource_fork(&attribute).unwrap());
        assert_eq!(decode(&attribute, Some(&fork)).unwrap(), data);
        assert!(decode(&attribute, None).is_err());
        assert!(decode(&attribute, Some(&fork[..fork.len() - 1])).is_err());

        // zlib: a resource fork header, then the `cmpf` table.
        let compressed = [
            miniz_oxide::deflate::compress_to_vec_zlib(first, 6),
            miniz_oxide::deflate::compress_to_vec_zlib(second, 6),
        ];
        let data_offset = 0x100usize;
        let table_bytes = 4 + 8 * 2;
        let mut fork = vec![0u8; data_offset];
        fork[..4].copy_from_slice(&(data_offset as u32).to_be_bytes());
        let length = table_bytes + compressed[0].len() + compressed[1].len();
        fork.extend((length as u32).to_be_bytes());
        fork.extend(2u32.to_le_bytes());
        fork.extend((table_bytes as u32).to_le_bytes());
        fork.extend((compressed[0].len() as u32).to_le_bytes());
        fork.extend(((table_bytes + compressed[0].len()) as u32).to_le_bytes());
        fork.extend((compressed[1].len() as u32).to_le_bytes());
        fork.extend(&compressed[0]);
        fork.extend(&compressed[1]);
        let attribute = header(4, data.len() as u64);
        assert_eq!(decode(&attribute, Some(&fork)).unwrap(), data);
        // A short chunk and a broken Adler-32 are both refused.
        let oversized = header(4, data.len() as u64 + 1);
        assert_eq!(decode(&oversized, Some(&fork)), Err(CHUNK_SIZE_MISMATCH));
        *fork.last_mut().unwrap() ^= 1;
        assert_eq!(decode(&attribute, Some(&fork)), Err(CHUNK_SIZE_MISMATCH));
    }
}
