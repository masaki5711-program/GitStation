//! The export ZIP (plan 16 §10.2, §11.3 P2): the bytes of a build's
//! download — the server's `…/export.zip` and what `gstn agent install
//! --zip` reads. Pure: bytes in, bytes out.
//!
//! **Deterministic.** The same build is the same bytes: entries sorted by
//! path (the [`crate::export_listing`] order), every entry stored (method 0,
//! no compression to vary between implementations), the fixed DOS time
//! 1980-01-01 00:00:00, the fixed Unix mode `0100644`, UTF-8 names (flag
//! bit 11), no extra field, no comment, no data descriptor, no ZIP64.
//!
//! **Strict reader.** [`read_export_zip`] accepts exactly that shape (and
//! nothing a hand-made archive could hide in): the end record at the very
//! end, stored entries whose central and local headers agree, the CRC-32
//! of every entry, every path either the lock's or an install path
//! (`check_install_path`), no two paths one file (`case_key`), at most
//! [`MAX_EXPORT_FILES`] entries and [`MAX_EXPORT_BYTES`] bytes. A refusal
//! is `FG-AGENT-0007 reason=export_invalid` with what was wrong.

use std::collections::BTreeMap;

use forge_errors::ErrorCode;

use crate::lock::LOCK_PATH;
use crate::{case_key, check_install_path, Compiled, Problem};

/// Most entries of one export (the lock included).
pub const MAX_EXPORT_FILES: usize = 2_000;
/// Most bytes of all entries' contents together.
pub const MAX_EXPORT_BYTES: usize = 32 * 1024 * 1024;

const LOCAL: u32 = 0x0403_4b50;
const CENTRAL: u32 = 0x0201_4b50;
const END: u32 = 0x0605_4b50;
/// "Version needed to extract": 2.0.
const NEEDED: u16 = 20;
/// "Version made by": Unix (3), 2.0 — the external attributes are a mode.
const MADE_BY: u16 = (3 << 8) | 20;
/// Bit 11: the name is UTF-8.
const UTF8: u16 = 0x0800;
/// 1980-01-01 in DOS date form (the earliest a ZIP can say).
const DOS_DATE: u16 = (1 << 5) | 1;
/// A regular file, `rw-r--r--`, in the high half of the external attributes.
const MODE: u32 = 0o100_644 << 16;
const LOCAL_LEN: usize = 30;
const CENTRAL_LEN: usize = 46;
const END_LEN: usize = 22;

/// The CRC-32 (IEEE 802.3, reflected, as ZIP uses) of `bytes`.
pub fn crc32(bytes: &[u8]) -> u32 {
    const fn table() -> [u32; 256] {
        let mut t = [0u32; 256];
        let mut i = 0;
        while i < 256 {
            let mut c = i as u32;
            let mut k = 0;
            while k < 8 {
                c = if c & 1 == 1 {
                    0xEDB8_8320 ^ (c >> 1)
                } else {
                    c >> 1
                };
                k += 1;
            }
            t[i] = c;
            i += 1;
        }
        t
    }
    const TABLE: [u32; 256] = table();
    let mut c = 0xFFFF_FFFFu32;
    for b in bytes {
        c = TABLE[usize::from((c as u8) ^ b)] ^ (c >> 8);
    }
    c ^ 0xFFFF_FFFF
}

fn invalid(subject: impl Into<String>) -> Problem {
    Problem::new(
        ErrorCode::AgentLockMismatch,
        "export_invalid",
        Some(subject.into()),
    )
}

fn u16_of(n: usize, what: &str) -> Result<u16, Problem> {
    u16::try_from(n).map_err(|_| invalid(format!("{what}_too_large")))
}

fn u32_of(n: usize, what: &str) -> Result<u32, Problem> {
    u32::try_from(n).map_err(|_| invalid(format!("{what}_too_large")))
}

/// The deterministic ZIP of `files` (path → bytes; module docs). Refused
/// past [`MAX_EXPORT_FILES`] / [`MAX_EXPORT_BYTES`].
pub fn write_zip(files: &BTreeMap<String, Vec<u8>>) -> Result<Vec<u8>, Problem> {
    if files.len() > MAX_EXPORT_FILES {
        return Err(invalid("too_many_files"));
    }
    let total: usize = files.values().map(Vec::len).sum();
    if total > MAX_EXPORT_BYTES {
        return Err(invalid("too_large"));
    }
    let mut out = Vec::with_capacity(total + files.len() * 128);
    let mut central = Vec::with_capacity(files.len() * 96);
    for (path, bytes) in files {
        let offset = u32_of(out.len(), "archive")?;
        let name = path.as_bytes();
        let name_len = u16_of(name.len(), "name")?;
        let size = u32_of(bytes.len(), "file")?;
        let crc = crc32(bytes);
        // The local header.
        out.extend_from_slice(&LOCAL.to_le_bytes());
        out.extend_from_slice(&NEEDED.to_le_bytes());
        out.extend_from_slice(&UTF8.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // stored
        out.extend_from_slice(&0u16.to_le_bytes()); // time 00:00:00
        out.extend_from_slice(&DOS_DATE.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&name_len.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // no extra field
        out.extend_from_slice(name);
        out.extend_from_slice(bytes);
        // Its central directory entry.
        central.extend_from_slice(&CENTRAL.to_le_bytes());
        central.extend_from_slice(&MADE_BY.to_le_bytes());
        central.extend_from_slice(&NEEDED.to_le_bytes());
        central.extend_from_slice(&UTF8.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&DOS_DATE.to_le_bytes());
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&name_len.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes()); // extra
        central.extend_from_slice(&0u16.to_le_bytes()); // comment
        central.extend_from_slice(&0u16.to_le_bytes()); // disk
        central.extend_from_slice(&0u16.to_le_bytes()); // internal attributes
        central.extend_from_slice(&MODE.to_le_bytes());
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name);
    }
    let count = u16_of(files.len(), "entries")?;
    let central_at = u32_of(out.len(), "archive")?;
    let central_len = u32_of(central.len(), "directory")?;
    out.extend_from_slice(&central);
    out.extend_from_slice(&END.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&central_len.to_le_bytes());
    out.extend_from_slice(&central_at.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // no comment
    u32_of(out.len(), "archive")?;
    Ok(out)
}

/// The export ZIP of a build: every file it writes and its lock
/// ([`Compiled::written`]), in path order.
pub fn export_zip(compiled: &Compiled) -> Result<Vec<u8>, Problem> {
    write_zip(&compiled.written())
}

/// A little-endian reader over the archive.
struct At<'a> {
    bytes: &'a [u8],
}

impl At<'_> {
    fn u16(&self, at: usize) -> Result<u16, Problem> {
        let b = self
            .bytes
            .get(at..at + 2)
            .ok_or_else(|| invalid("truncated"))?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }

    fn u32(&self, at: usize) -> Result<u32, Problem> {
        let b = self
            .bytes
            .get(at..at + 4)
            .ok_or_else(|| invalid("truncated"))?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn slice(&self, at: usize, len: usize) -> Result<&[u8], Problem> {
        let end = at.checked_add(len).ok_or_else(|| invalid("truncated"))?;
        self.bytes.get(at..end).ok_or_else(|| invalid("truncated"))
    }
}

fn usize_of(n: u32) -> usize {
    // A u32 always fits a usize on the 32- and 64-bit targets forge builds.
    usize::try_from(n).unwrap_or(usize::MAX)
}

/// The files of an export ZIP (module docs): path → bytes, the lock
/// included. Anything else than what [`write_zip`] writes is refused.
pub fn read_export_zip(bytes: &[u8]) -> Result<BTreeMap<String, Vec<u8>>, Problem> {
    let at = At { bytes };
    let end = bytes
        .len()
        .checked_sub(END_LEN)
        .ok_or_else(|| invalid("truncated"))?;
    if at.u32(end)? != END || at.u16(end + 20)? != 0 {
        return Err(invalid("end_record"));
    }
    if at.u16(end + 4)? != 0 || at.u16(end + 6)? != 0 {
        return Err(invalid("multi_disk"));
    }
    let count = usize::from(at.u16(end + 10)?);
    if usize::from(at.u16(end + 8)?) != count {
        return Err(invalid("entry_count"));
    }
    if count > MAX_EXPORT_FILES {
        return Err(invalid("too_many_files"));
    }
    let central_len = usize_of(at.u32(end + 12)?);
    let central_at = usize_of(at.u32(end + 16)?);
    if central_at.checked_add(central_len) != Some(end) {
        return Err(invalid("directory_bounds"));
    }
    let mut files = BTreeMap::new();
    let mut keys = BTreeMap::new();
    let mut total = 0usize;
    let mut cursor = central_at;
    // Where the next local entry must start: entries are contiguous, in
    // directory order, from offset 0 (nothing hidden between them).
    let mut next_local = 0usize;
    for _ in 0..count {
        if at.u32(cursor)? != CENTRAL {
            return Err(invalid("directory_entry"));
        }
        let flags = at.u16(cursor + 8)?;
        let method = at.u16(cursor + 10)?;
        let crc = at.u32(cursor + 16)?;
        let packed = usize_of(at.u32(cursor + 20)?);
        let size = usize_of(at.u32(cursor + 24)?);
        let name_len = usize::from(at.u16(cursor + 28)?);
        let extra_len = usize::from(at.u16(cursor + 30)?);
        let comment_len = usize::from(at.u16(cursor + 32)?);
        let local = usize_of(at.u32(cursor + 42)?);
        if flags & !UTF8 != 0 || method != 0 || packed != size {
            return Err(invalid("not_stored"));
        }
        if extra_len != 0 || comment_len != 0 {
            return Err(invalid("extra_field"));
        }
        let name = at.slice(cursor + CENTRAL_LEN, name_len)?;
        let path = std::str::from_utf8(name)
            .map_err(|_| invalid("name_not_utf8"))?
            .to_owned();
        cursor += CENTRAL_LEN + name_len;
        if local != next_local {
            return Err(invalid(format!("entry_offset {path}")));
        }
        // The local header must say the same.
        if at.u32(local)? != LOCAL
            || at.u16(local + 6)? != flags
            || at.u16(local + 8)? != 0
            || at.u32(local + 14)? != crc
            || usize_of(at.u32(local + 18)?) != size
            || usize_of(at.u32(local + 22)?) != size
            || usize::from(at.u16(local + 26)?) != name_len
            || at.u16(local + 28)? != 0
            || at.slice(local + LOCAL_LEN, name_len)? != name
        {
            return Err(invalid(format!("local_header {path}")));
        }
        let data_at = local + LOCAL_LEN + name_len;
        let data = at.slice(data_at, size)?;
        next_local = data_at + size;
        if next_local > central_at {
            return Err(invalid("directory_bounds"));
        }
        if crc32(data) != crc {
            return Err(invalid(format!("crc {path}")));
        }
        total = total.saturating_add(size);
        if total > MAX_EXPORT_BYTES {
            return Err(invalid("too_large"));
        }
        if path != LOCK_PATH {
            if let Err(reason) = check_install_path(&path) {
                return Err(Problem::new(
                    ErrorCode::PartManifestInvalid,
                    reason,
                    Some(path),
                ));
            }
        }
        if let Some(other) = keys.insert(case_key(&path), path.clone()) {
            // clone: the map keeps its spelling
            return Err(invalid(format!("duplicate_path {other} / {path}")));
        }
        files.insert(path, data.to_vec());
    }
    if cursor != end || next_local != central_at {
        return Err(invalid("directory_bounds"));
    }
    if !files.contains_key(LOCK_PATH) {
        return Err(invalid("lock_missing"));
    }
    Ok(files)
}
