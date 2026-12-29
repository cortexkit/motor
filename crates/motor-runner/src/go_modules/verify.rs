//! Verify the expanded names and contents, not the ZIP container bytes.

mod directory;
mod paths;

#[cfg(test)]
mod tests;

use std::{
    cell::Cell,
    io::{self, Read, Seek, SeekFrom},
    sync::Mutex,
};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use sha2::{digest::Output, Digest, Sha256};
use zip::{
    read::{ArchiveOffset, Config, ZipArchive},
    CompressionMethod,
};

use super::{
    planner::{Request, RequestKind, MAX_MOD_BYTES},
    Control, InputError,
};

pub(super) const MAX_ZIP_BYTES: u64 = 128 * 1024 * 1024;
const MAX_EXPANDED_BYTES: u64 = 256 * 1024 * 1024;
const MAX_GO_SPECIAL_BYTES: u64 = 16 * 1024 * 1024;
const MAX_TOTAL_EXPANDED_BYTES: u64 = 1024 * 1024 * 1024;
const MAX_ENTRIES: usize = 50_000;
const BUFFER_BYTES: usize = 32 * 1024;

/// Safe to report as a class: no reader error, entry name or file data escapes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum VerifyError {
    Stopped,
    StepLimit,
    TotalExpandedLimit,
    ArtifactLimit,
    Structure,
    Digest,
    Read,
    WrongKind,
}

fn check(control: &Control<'_>) -> Result<(), VerifyError> {
    match control.check() {
        Ok(()) => Ok(()),
        Err(InputError::StepLimit) => Err(VerifyError::StepLimit),
        Err(_) => Err(VerifyError::Stopped),
    }
}

/// Hash one bounded `.mod` (including a replay from staging) and return exactly
/// the bytes that matched. The downloader still bounds transport separately.
pub(super) fn verify_mod(
    control: &Control<'_>,
    request: &Request,
    mut reader: impl Read,
) -> Result<Vec<u8>, VerifyError> {
    check(control)?;
    if !matches!(request.kind, RequestKind::Mod | RequestKind::ReplayMod) {
        return Err(VerifyError::WrongKind);
    }
    let mut buffer = [0; BUFFER_BYTES];
    let mut content = Vec::new();
    let mut file_hash = Sha256::new();
    loop {
        check(control)?;
        let len = (MAX_MOD_BYTES - content.len() + 1).min(buffer.len());
        let read = reader.read(&mut buffer[..len]);
        check(control)?;
        let count = read.map_err(|_| VerifyError::Read)?;
        if count == 0 {
            break;
        }
        if count > MAX_MOD_BYTES - content.len() {
            return Err(VerifyError::ArtifactLimit);
        }
        file_hash.update(&buffer[..count]);
        content.extend_from_slice(&buffer[..count]);
    }
    let mut h1 = Sha256::new();
    hash_line(&mut h1, "go.mod", &file_hash.finalize())?;
    verify_h1(h1, &request.h1)?;
    Ok(content)
}

fn hash_line(hash: &mut Sha256, name: &str, digest: &Output<Sha256>) -> Result<(), VerifyError> {
    if name.contains('\n') {
        return Err(VerifyError::Structure);
    }
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut hex = [0; 64];
    for (out, byte) in hex.as_chunks_mut::<2>().0.iter_mut().zip(digest) {
        out[0] = HEX[usize::from(byte >> 4)];
        out[1] = HEX[usize::from(byte & 0x0f)];
    }
    hash.update(hex);
    hash.update(b"  ");
    hash.update(name.as_bytes());
    hash.update(b"\n");
    Ok(())
}

fn verify_h1(hash: Sha256, expected: &str) -> Result<(), VerifyError> {
    let encoded = STANDARD.encode(hash.finalize());
    if expected.strip_prefix("h1:") != Some(encoded.as_str()) {
        return Err(VerifyError::Digest);
    }
    Ok(())
}

/// One expanded-byte budget shared by the workers in a setup. Charge bytes from
/// rejected archives too, since the decompressor has already produced them.
pub(super) struct ExpandedBudget(Mutex<u64>);

impl Default for ExpandedBudget {
    fn default() -> Self {
        Self(Mutex::new(MAX_TOTAL_EXPANDED_BYTES))
    }
}

impl ExpandedBudget {
    fn read(
        &self,
        control: &Control<'_>,
        reader: &mut impl Read,
        buffer: &mut [u8],
        entry_remaining: u64,
    ) -> Result<usize, VerifyError> {
        // Hold the budget only for one bounded decompression read, so concurrent
        // workers cannot spend the same bytes or charge unused reservations.
        let mut budget = self.0.lock().map_err(|_| VerifyError::Read)?;
        check(control)?;
        if *budget == 0 && entry_remaining != 0 {
            return Err(VerifyError::TotalExpandedLimit);
        }
        // Probe EOF even when exactly at a limit: zip checks CRC when it sees
        // EOF, and a forged uncompressed size must not truncate the hash.
        let len = buffer
            .len()
            .min((*budget).min(entry_remaining).max(1) as usize);
        let count = reader
            .read(&mut buffer[..len])
            .map_err(|_| VerifyError::Structure)?;
        if count as u64 > *budget {
            return Err(VerifyError::TotalExpandedLimit);
        }
        *budget -= count as u64;
        Ok(count)
    }
}

/// Read from an immutable ZIP in private staging. The caller owns its file and
/// may publish it only on success. Nothing is extracted.
pub(super) fn verify_zip(
    control: &Control<'_>,
    request: &Request,
    mut reader: impl Read + Seek,
    budget: &ExpandedBudget,
) -> Result<(), VerifyError> {
    check(control)?;
    if request.kind != RequestKind::Zip {
        return Err(VerifyError::WrongKind);
    }
    let length = reader
        .seek(SeekFrom::End(0))
        .map_err(|_| VerifyError::Read)?;
    if length > MAX_ZIP_BYTES {
        return Err(VerifyError::ArtifactLimit);
    }
    let stopped = Cell::new(None);
    let checked = ZipInput {
        reader,
        length,
        position: length,
        ignore_comment: false,
        control,
        stopped: &stopped,
    };
    let result = read_zip(control, request, checked, length, budget);
    if let Some(error) = stopped.get() {
        return Err(error);
    }
    check(control)?;
    result
}

fn read_zip(
    control: &Control<'_>,
    request: &Request,
    mut reader: ZipInput<'_, '_, impl Read + Seek>,
    length: u64,
    budget: &ExpandedBudget,
) -> Result<(), VerifyError> {
    let dir = directory::check(&mut reader, length, MAX_ENTRIES)?;
    // Keep a signature inside a comment from being treated as an alternative
    // central-directory footer. The staged ZIP itself is never changed.
    if dir.footer_end < length {
        reader
            .seek(SeekFrom::Start(0))
            .map_err(|_| VerifyError::Read)?;
        reader.length = dir.footer_end;
        reader.ignore_comment = true;
    }
    let config = Config {
        archive_offset: ArchiveOffset::Known(0),
    };
    let mut zip = ZipArchive::with_config(config, reader).map_err(|_| VerifyError::Structure)?;
    if zip.has_duplicate_names()
        || zip.len() != dir.count
        || zip.central_directory_start() != dir.start
    {
        return Err(VerifyError::Structure);
    }
    let prefix = format!("{}@{}/", request.pin.path, request.pin.version);
    let mut entries = Vec::with_capacity(dir.count);
    let mut expanded = 0;
    for (index, raw_name) in zip.file_names_raw().enumerate() {
        check(control)?;
        let entry = zip
            .by_index_data(index)
            .map_err(|_| VerifyError::Structure)?;
        let name = std::str::from_utf8(raw_name).map_err(|_| VerifyError::Structure)?;
        // Reject alternate name encodings if Go would hash a different name.
        if entry.name().map_err(|_| VerifyError::Structure)? != name {
            return Err(VerifyError::Structure);
        }
        let path = name.strip_prefix(&prefix).ok_or(VerifyError::Structure)?;
        let directory = name.ends_with('/');
        check_entry(&entry, directory)?;
        if matches!(path, "go.mod" | "LICENSE") && entry.size() > MAX_GO_SPECIAL_BYTES {
            return Err(VerifyError::ArtifactLimit);
        }
        expanded = entry
            .size()
            .checked_add(expanded)
            .filter(|&size| size <= MAX_EXPANDED_BYTES)
            .ok_or(VerifyError::ArtifactLimit)?;
        entries.push(paths::Entry::new(index, name, path, directory)?);
    }
    paths::check_collisions(control, &mut entries)?;
    entries.sort_unstable_by_key(|entry| entry.name.as_bytes());
    let order: Vec<_> = entries.into_iter().map(|entry| entry.index).collect();
    zip.validate_header_consistency()
        .map_err(|_| VerifyError::Structure)?;
    let mut h1 = Sha256::new();
    let mut buffer = [0; BUFFER_BYTES];
    for index in order {
        check(control)?;
        let mut file = zip.by_index(index).map_err(|_| VerifyError::Structure)?;
        let mut remaining = file.size();
        let mut file_hash = Sha256::new();
        loop {
            let count = budget.read(control, &mut file, &mut buffer, remaining)?;
            if count == 0 {
                if remaining != 0 {
                    return Err(VerifyError::Structure);
                }
                break;
            }
            remaining = remaining
                .checked_sub(count as u64)
                .ok_or(VerifyError::Structure)?;
            file_hash.update(&buffer[..count]);
        }
        let name = std::str::from_utf8(file.name_raw()).map_err(|_| VerifyError::Structure)?;
        hash_line(&mut h1, name, &file_hash.finalize())?;
    }
    verify_h1(h1, &request.h1)
}

fn check_entry(entry: &zip::read::ZipFileEntry<'_>, directory: bool) -> Result<(), VerifyError> {
    let attributes = entry.external_attributes();
    let kind = entry.unix_mode().unwrap_or(0) & 0o170000;
    let expected = if directory { 0o040000 } else { 0o100000 };
    if (kind != 0 && kind != expected)
        || (!directory && attributes & 0x10 != 0)
        || (directory && entry.size() != 0)
        || entry.encrypted()
        || !matches!(
            entry.compression(),
            CompressionMethod::Stored | CompressionMethod::Deflated
        )
        || (entry.compression() == CompressionMethod::Stored
            && entry.size() != entry.compressed_size())
    {
        return Err(VerifyError::Structure);
    }
    Ok(())
}

/// ZIP metadata and deflate reads poll the same stop as hashing. Keep the
/// first stop reason even if zip maps or retries the I/O error internally.
struct ZipInput<'a, 'b, R> {
    reader: R,
    length: u64,
    position: u64,
    ignore_comment: bool,
    control: &'a Control<'b>,
    stopped: &'a Cell<Option<VerifyError>>,
}

impl<R> ZipInput<'_, '_, R> {
    fn check(&self) -> io::Result<()> {
        if let Some(error) = self.stopped.get().or_else(|| check(self.control).err()) {
            self.stopped.set(Some(error));
            return Err(io::Error::other("Go ZIP verification stopped"));
        }
        Ok(())
    }
}

impl<R: Read> Read for ZipInput<'_, '_, R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.check()?;
        let len = buffer.len().min((self.length - self.position) as usize);
        let count = self.reader.read(&mut buffer[..len])?;
        if self.ignore_comment && self.position + count as u64 > self.length - 2 {
            let comment_length = (self.length - 2).saturating_sub(self.position) as usize;
            buffer[comment_length..count].fill(0);
        }
        self.position += count as u64;
        Ok(count)
    }
}

impl<R: Seek> Seek for ZipInput<'_, '_, R> {
    fn seek(&mut self, seek: SeekFrom) -> io::Result<u64> {
        self.check()?;
        let position = match seek {
            SeekFrom::Start(position) => Some(position),
            SeekFrom::End(offset) => self.length.checked_add_signed(offset),
            SeekFrom::Current(offset) => self.position.checked_add_signed(offset),
        };
        let position = position
            .filter(|&position| position <= self.length)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "seek outside Go ZIP"))?;
        self.position = self.reader.seek(SeekFrom::Start(position))?;
        Ok(self.position)
    }
}
