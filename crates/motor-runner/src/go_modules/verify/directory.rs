//! Preflight the central directory before `zip` allocates its entry table.

use std::io::{Read, Seek, SeekFrom};

use super::VerifyError;

const END_BYTES: usize = 22;
const COMMENT_MAX: usize = u16::MAX as usize;
const CENTRAL_HEADER_BYTES: usize = 46;

pub(super) struct Directory {
    pub(super) start: u64,
    pub(super) count: usize,
    pub(super) footer_end: u64,
}

pub(super) fn check(
    reader: &mut (impl Read + Seek),
    length: u64,
    max_entries: usize,
) -> Result<Directory, VerifyError> {
    let tail_bytes = length.min((END_BYTES + COMMENT_MAX) as u64) as usize;
    let tail_start = length - tail_bytes as u64;
    let mut tail = vec![0; tail_bytes];
    read_at(reader, tail_start, &mut tail)?;
    let footer_offset = tail
        .windows(END_BYTES)
        .enumerate()
        .rev()
        .find_map(|(offset, footer)| {
            (footer.starts_with(b"PK\x05\x06")
                && offset + END_BYTES + usize::from(le16(footer, 20)) == tail_bytes)
                .then_some(offset)
        })
        .ok_or(VerifyError::Structure)?;
    let end = tail_start + footer_offset as u64;
    let footer_end = end + END_BYTES as u64;
    let footer = &tail[footer_offset..][..END_BYTES];
    if le16(footer, 4) != 0 || le16(footer, 6) != 0 || le16(footer, 8) != le16(footer, 10) {
        return Err(VerifyError::Structure);
    }
    let (start, size, count) = (
        u64::from(le32(footer, 16)),
        u64::from(le32(footer, 12)),
        u64::from(le16(footer, 10)),
    );
    let (start, size, count, end) = if start + size == end {
        (start, size, count, end)
    } else {
        zip64_bounds(reader, end)?
    };
    if count > max_entries as u64 {
        return Err(VerifyError::ArtifactLimit);
    }
    if start.checked_add(size) != Some(end) || count * CENTRAL_HEADER_BYTES as u64 > size {
        return Err(VerifyError::Structure);
    }
    // Lengths in each central header delimit records. Check the directory
    // actually ends after the declared count, rather than letting an
    // undercount hide additional entries from the library.
    let mut next = start;
    let mut header = [0; CENTRAL_HEADER_BYTES];
    for _ in 0..count {
        if next + CENTRAL_HEADER_BYTES as u64 > end {
            return Err(VerifyError::Structure);
        }
        read_at(reader, next, &mut header)?;
        if !header.starts_with(b"PK\x01\x02") || le16(&header, 34) != 0 {
            return Err(VerifyError::Structure);
        }
        next += CENTRAL_HEADER_BYTES as u64
            + u64::from(le16(&header, 28))
            + u64::from(le16(&header, 30))
            + u64::from(le16(&header, 32));
    }
    if next != end {
        return Err(VerifyError::Structure);
    }
    Ok(Directory {
        start,
        count: count as usize,
        footer_end,
    })
}

fn zip64_bounds(
    reader: &mut (impl Read + Seek),
    end: u64,
) -> Result<(u64, u64, u64, u64), VerifyError> {
    let mut locator = [0; 20];
    let locator_start = end
        .checked_sub(locator.len() as u64)
        .ok_or(VerifyError::Structure)?;
    read_at(reader, locator_start, &mut locator)?;
    if !locator.starts_with(b"PK\x06\x07") || le32(&locator, 4) != 0 || le32(&locator, 16) != 1 {
        return Err(VerifyError::Structure);
    }
    let start = le64(&locator, 8);
    let mut footer = [0; 56];
    if start
        .checked_add(footer.len() as u64)
        .is_none_or(|end| end > locator_start)
    {
        return Err(VerifyError::Structure);
    }
    read_at(reader, start, &mut footer)?;
    if !footer.starts_with(b"PK\x06\x06")
        || start
            .checked_add(12)
            .and_then(|offset| offset.checked_add(le64(&footer, 4)))
            != Some(locator_start)
        || le32(&footer, 16) != 0
        || le32(&footer, 20) != 0
        || le64(&footer, 24) != le64(&footer, 32)
    {
        return Err(VerifyError::Structure);
    }
    Ok((
        le64(&footer, 48),
        le64(&footer, 40),
        le64(&footer, 32),
        start,
    ))
}

fn read_at(
    reader: &mut (impl Read + Seek),
    offset: u64,
    buffer: &mut [u8],
) -> Result<(), VerifyError> {
    reader
        .seek(SeekFrom::Start(offset))
        .and_then(|_| reader.read_exact(buffer))
        .map_err(|_| VerifyError::Structure)
}

fn le16(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes(bytes[offset..][..2].try_into().unwrap())
}

fn le32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..][..4].try_into().unwrap())
}

fn le64(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(bytes[offset..][..8].try_into().unwrap())
}
