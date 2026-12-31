//! Reads every object header of a guest pack and inflates each stream, counting bytes only, before
//! Git resolves anything. Declared sizes, delta result sizes, and the total inflated size are
//! capped here, so a small pack cannot make `index-pack` allocate without bound.

use crate::error::{CruiseError, Result};
use flate2::{Decompress, FlushDecompress, Status};

const MAX_PACK_OBJECTS: u32 = 1_000_000;
/// Largest inflated size of any one object, and of any one delta result.
pub(super) const MAX_OBJECT_BYTES: u64 = 256 << 20;
/// Largest inflated size summed over every object and delta result in one pack.
const MAX_INFLATED_BYTES: u64 = 2 << 30;
const CHUNK_BYTES: usize = 64 << 10;
const DELTA_HEADER_BYTES: usize = 32;

const OFS_DELTA: u8 = 6;
const REF_DELTA: u8 = 7;

fn invalid(message: &str) -> CruiseError {
    CruiseError::Other(format!("microVM pack: {message}"))
}

fn byte(pack: &[u8], at: usize) -> Result<u8> {
    pack.get(at)
        .copied()
        .ok_or_else(|| invalid("pack is truncated"))
}

/// Scan a pack whose object names are `hash_len` bytes long.
pub(super) fn scan(pack: &[u8], hash_len: usize) -> Result<()> {
    let word = |at: usize| {
        pack.get(at..at + 4)
            .map(|bytes| u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    };
    if pack.get(..4) != Some(b"PACK".as_slice()) {
        return Err(invalid("pack header is malformed"));
    }
    let version = word(4).ok_or_else(|| invalid("pack header is malformed"))?;
    if version != 2 && version != 3 {
        return Err(invalid("pack version is unsupported"));
    }
    let count = word(8).ok_or_else(|| invalid("pack header is malformed"))?;
    if count > MAX_PACK_OBJECTS {
        return Err(invalid("pack declares too many objects"));
    }

    let mut inflater = Decompress::new(true);
    let mut out = vec![0u8; CHUNK_BYTES];
    let mut at = 12usize;
    let mut total = 0u64;
    for _ in 0..count {
        let (kind, size, mut body) = object_header(pack, at)?;
        if size > MAX_OBJECT_BYTES {
            return Err(invalid("pack object declares a size above the limit"));
        }
        match kind {
            1..=4 => {}
            OFS_DELTA => body = skip_offset(pack, body)?,
            REF_DELTA => {
                body = body
                    .checked_add(hash_len)
                    .filter(|end| *end <= pack.len())
                    .ok_or_else(|| invalid("pack is truncated"))?;
            }
            _ => return Err(invalid("pack object type is unsupported")),
        }
        let delta = kind == OFS_DELTA || kind == REF_DELTA;

        inflater.reset(true);
        let mut produced = 0u64;
        let mut head = Vec::new();
        loop {
            let input = pack
                .get(body..)
                .ok_or_else(|| invalid("pack is truncated"))?;
            let (in_before, out_before) = (inflater.total_in(), inflater.total_out());
            let status = inflater
                .decompress(input, &mut out, FlushDecompress::None)
                .map_err(|_| invalid("pack object is corrupt"))?;
            let consumed = usize::try_from(inflater.total_in() - in_before)
                .map_err(|_| invalid("pack object is corrupt"))?;
            let written = usize::try_from(inflater.total_out() - out_before)
                .map_err(|_| invalid("pack object is corrupt"))?;
            body += consumed;
            produced += written as u64;
            if produced > size {
                return Err(invalid("pack object inflates beyond its declared size"));
            }
            if delta && head.len() < DELTA_HEADER_BYTES {
                let take = written.min(DELTA_HEADER_BYTES - head.len());
                head.extend_from_slice(&out[..take]);
            }
            match status {
                Status::StreamEnd => break,
                Status::Ok | Status::BufError if consumed == 0 && written == 0 => {
                    return Err(invalid("pack object is truncated"));
                }
                Status::Ok | Status::BufError => {}
            }
        }
        if produced != size {
            return Err(invalid("pack object size does not match its header"));
        }
        total += produced;
        if delta {
            let (_base_size, after_base) = varint(&head, 0)?;
            let (result, _) = varint(&head, after_base)?;
            if result > MAX_OBJECT_BYTES {
                return Err(invalid("delta result size exceeds the limit"));
            }
            total += result;
        }
        if total > MAX_INFLATED_BYTES {
            return Err(invalid("pack inflates beyond the total size limit"));
        }
        at = body;
    }
    Ok(())
}

/// Type, size and the offset just past the header of the object at `at`.
fn object_header(pack: &[u8], at: usize) -> Result<(u8, u64, usize)> {
    let first = byte(pack, at)?;
    let kind = (first >> 4) & 7;
    let mut size = u64::from(first & 0x0f);
    let mut shift = 4u32;
    let mut current = first;
    let mut next = at + 1;
    while current & 0x80 != 0 {
        if shift > 57 {
            return Err(invalid("pack object size is too large"));
        }
        current = byte(pack, next)?;
        next += 1;
        size |= u64::from(current & 0x7f) << shift;
        shift += 7;
    }
    Ok((kind, size, next))
}

fn skip_offset(pack: &[u8], mut at: usize) -> Result<usize> {
    loop {
        let current = byte(pack, at)?;
        at += 1;
        if current & 0x80 == 0 {
            return Ok(at);
        }
    }
}

/// Little-endian base-128 integer as used in delta headers. Returns the value and the next offset.
fn varint(bytes: &[u8], mut at: usize) -> Result<(u64, usize)> {
    let mut value = 0u64;
    let mut shift = 0u32;
    loop {
        let current = *bytes
            .get(at)
            .ok_or_else(|| invalid("delta header is malformed"))?;
        at += 1;
        if shift > 56 {
            return Err(invalid("delta header is malformed"));
        }
        value |= u64::from(current & 0x7f) << shift;
        shift += 7;
        if current & 0x80 == 0 {
            return Ok((value, at));
        }
    }
}
