//! NTFS fast path (Windows): read the volume's Master File Table directly instead of
//! listing every directory, as WizTree does.
//!
//! The MFT holds one record per file with its names, parent directories and sizes, so a
//! sequential read of it replaces millions of directory listings. Opening the raw volume
//! needs administrator rights; any failure here makes [`crate::scan::scan`] fall back to
//! the directory walk.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::fs::{FileExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::sync::atomic::Ordering::Relaxed;
use std::time::Instant;

use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY, FILE_FLAG_BACKUP_SEMANTICS, FILE_READ_ATTRIBUTES,
    GetFileInformationByHandle, GetFinalPathNameByHandleW, VOLUME_NAME_GUID,
};

use crate::listing::filetime_to_unix;
use crate::scan::Progress;
use crate::tree::{Entry, NO_TIME, NodeId, ROOT, Tree, TreeBuilder};

/// File references are a 48-bit record number plus a 16-bit sequence number.
const RECORD_MASK: u64 = (1 << 48) - 1;
/// Records 0..16 are NTFS metadata ($MFT, $Bitmap, $Extend, …) that directory listings hide.
const FIRST_USER_RECORD: usize = 16;
/// Fixups protect each 512-byte stride of a record, whatever the sector size.
const FIXUP_STRIDE: usize = 512;
/// Read granularity and buffer alignment; a multiple of every sector size NTFS supports.
const ALIGN: usize = 4096;
const CHUNK: usize = 4 << 20;

const ATTR_STANDARD_INFORMATION: u32 = 0x10;
const ATTR_FILE_NAME: u32 = 0x30;
const ATTR_DATA: u32 = 0x80;
const ATTR_REPARSE_POINT: u32 = 0xC0;
const ATTR_END: u32 = 0xFFFF_FFFF;
/// Attribute flags under which a non-resident header carries the compressed (allocated) size.
const ATTR_COMPRESSED_OR_SPARSE: u16 = 0x0001 | 0x8000;
const NAMESPACE_DOS: u8 = 2;
/// Reparse tags with this bit redirect to another name: symlinks, junctions, mount points.
const NAME_SURROGATE: u32 = 0x2000_0000;
/// Named stream holding a WOF-compressed file's data (CompactOS); its unnamed stream is sparse.
const WOF_STREAM: &str = "WofCompressedData";

const IN_USE: u8 = 1;
const DIR: u8 = 2;
const LINK: u8 = 4;

/// Scans `root` from the MFT of the NTFS volume holding it. `Ok(None)` if cancelled.
/// Errors when the volume cannot be opened (not elevated) or is not readable NTFS.
pub fn scan(root: &Path, progress: &Progress, started: Instant) -> io::Result<Option<Tree>> {
    let dir = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(root)?;
    let (record, serial) = file_id(&dir)?;
    let volume = File::open(volume_of(&dir)?)?;
    drop(dir);

    let geometry = Geometry::read(&volume)?;
    if geometry.serial as u32 != serial {
        return Err(io::Error::other("volume serial mismatch"));
    }
    let label = root.display().to_string();
    let Some(mft) = Mft::read(&volume, &geometry, progress, &label)? else { return Ok(None) };
    let mut tree = mft.build(record as usize, &label, root, progress.errors.load(Relaxed), started)?;
    tree.from_mft = true;
    Ok(Some(tree))
}

/// MFT record number of an open directory and the serial number of its volume.
/// Errors for a non-directory, before any of the MFT is read.
fn file_id(file: &File) -> io::Result<(u64, u32)> {
    // SAFETY: plain-data struct; all-zero is a valid value.
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: the handle is open for the duration of the call; `info` is a valid out pointer.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    if info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY == 0 {
        return Err(io::Error::other("scan root is not a directory"));
    }
    let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
    Ok((index & RECORD_MASK, info.dwVolumeSerialNumber))
}

/// `\\?\Volume{GUID}` device path of the volume holding an open file. Taken from the handle
/// rather than the path, so a scan root reached through a junction maps to the right volume.
fn volume_of(file: &File) -> io::Result<String> {
    let mut buf = vec![0u16; 512];
    loop {
        // SAFETY: `buf` is writable for `buf.len()` units; the handle is open.
        let len = unsafe {
            GetFinalPathNameByHandleW(file.as_raw_handle(), buf.as_mut_ptr(), buf.len() as u32, VOLUME_NAME_GUID)
        } as usize;
        if len == 0 {
            return Err(io::Error::last_os_error());
        }
        if len < buf.len() {
            let path = String::from_utf16_lossy(&buf[..len]);
            // The device path is everything before the backslash that follows the GUID.
            return match path.find("}\\") {
                Some(end) if path.starts_with(r"\\?\Volume{") => Ok(path[..=end].to_owned()),
                _ => Err(io::Error::other("no volume GUID path")),
            };
        }
        buf.resize(len, 0); // too small: `len` is the size needed
    }
}

struct Geometry {
    cluster: u64,
    record: usize,
    mft_offset: u64,
    serial: u64,
}

impl Geometry {
    /// Parses the NTFS boot sector.
    fn read(volume: &File) -> io::Result<Self> {
        let mut storage = AlignedBuf::new(ALIGN);
        let boot = storage.get(ALIGN);
        read_exact_at(volume, 0, boot)?;
        if &boot[3..11] != b"NTFS    " {
            return Err(io::Error::other("not an NTFS volume"));
        }
        let bytes_per_sector = u64::from(u16_at(boot, 0x0B).unwrap_or(0));
        // Values above 0x80 encode 2^-n sectors (clusters of 64 KB and more).
        let sectors_per_cluster = match boot[0x0D] {
            n @ 0..=0x80 => u64::from(n),
            n => 1u64.checked_shl(256 - u32::from(n)).unwrap_or(0),
        };
        let cluster = bytes_per_sector * sectors_per_cluster;
        // Positive: clusters per record; negative: 2^-n bytes.
        let record = match boot[0x40] as i8 {
            n @ 1.. => cluster * n as u64,
            n => 1u64.checked_shl(u32::from(n.unsigned_abs())).unwrap_or(0),
        };
        let valid = (512..=4096).contains(&bytes_per_sector)
            && bytes_per_sector.is_power_of_two()
            && cluster.is_power_of_two()
            && (FIXUP_STRIDE as u64..=1 << 16).contains(&record)
            && record.is_power_of_two();
        let mft_offset = u64_at(boot, 0x30).and_then(|lcn| lcn.checked_mul(cluster));
        match mft_offset {
            Some(mft_offset) if valid => Ok(Self {
                cluster,
                record: record as usize,
                mft_offset,
                serial: u64_at(boot, 0x48).unwrap_or(0),
            }),
            _ => Err(io::Error::other("unsupported NTFS geometry")),
        }
    }
}

/// Per-record facts, indexed by record number.
#[derive(Clone, Copy)]
struct Rec {
    size: u64,
    allocated: u64,
    /// [`NO_TIME`] until a `$STANDARD_INFORMATION` attribute is parsed.
    mtime: i64,
    seq: u16,
    flags: u8,
}

impl Default for Rec {
    fn default() -> Self {
        Self { size: 0, allocated: 0, mtime: NO_TIME, seq: 0, flags: 0 }
    }
}

/// One name of a file in a directory; a hard-linked file has several.
struct Link {
    parent: u32,
    child: u32,
    name_start: u32,
    name_len: u16,
    /// Sequence number the parent had when the name was written; stale if it differs now.
    parent_seq: u16,
}

#[derive(Default)]
struct Counts {
    files: u64,
    dirs: u64,
    bytes: u64,
}

struct Mft {
    recs: Vec<Rec>,
    links: Vec<Link>,
    names: String,
}

impl Mft {
    /// Reads and parses every record. `Ok(None)` if cancelled.
    fn read(volume: &File, geo: &Geometry, progress: &Progress, label: &str) -> io::Result<Option<Self>> {
        let rs = geo.record;
        let invalid = |what: &str| io::Error::other(format!("unreadable MFT: {what}"));

        // Record 0 is $MFT itself; its $DATA runs locate the rest of the table.
        let mut storage = AlignedBuf::new(rs.next_multiple_of(ALIGN));
        let first = storage.get(rs.next_multiple_of(ALIGN));
        read_exact_at(volume, geo.mft_offset, first)?;
        let first = &mut first[..rs];
        if &first[..4] != b"FILE" || !apply_fixup(first) {
            return Err(invalid("record 0"));
        }
        let (data_size, runs) = mft_extents(first).ok_or_else(|| invalid("$MFT data"))?;
        let mapped =
            runs.iter().fold(0u64, |sum, &(_, clusters)| sum.saturating_add(clusters.saturating_mul(geo.cluster)));
        if mapped < data_size {
            // The rest is listed in an $ATTRIBUTE_LIST: extremely fragmented, rare.
            return Err(invalid("$MFT extents in an attribute list"));
        }
        let count = usize::try_from(data_size / rs as u64).map_err(|_| invalid("size"))?;
        if count >= NodeId::MAX as usize {
            return Err(invalid("too many records"));
        }

        let mut mft = Self { recs: vec![Rec::default(); count], links: Vec::new(), names: String::new() };
        let chunk = (CHUNK as u64 / geo.cluster).max(1) * geo.cluster;
        let mut storage = AlignedBuf::new(chunk as usize);
        let mut carry: Vec<u8> = Vec::with_capacity(rs);
        let mut index = 0usize;
        for (lcn, clusters) in runs {
            let Some(lcn) = lcn else { return Err(invalid("sparse $MFT")) };
            let mut pos = lcn.checked_mul(geo.cluster).ok_or_else(|| invalid("extent"))?;
            let end = clusters
                .checked_mul(geo.cluster)
                .and_then(|len| pos.checked_add(len))
                .ok_or_else(|| invalid("extent"))?;
            while pos < end && index < count {
                if progress.is_cancelled() {
                    return Ok(None);
                }
                let needed = ((count - index) * rs - carry.len()) as u64;
                let n = (end - pos).min(chunk).min(needed.next_multiple_of(geo.cluster)) as usize;
                let buf = storage.get(n);
                read_exact_at(volume, pos, buf)?;
                pos += n as u64;

                let mut counts = Counts::default();
                let mut data = &mut buf[..];
                // A record split across extents (clusters smaller than records) is joined in `carry`.
                if !carry.is_empty() {
                    let take = (rs - carry.len()).min(data.len());
                    carry.extend_from_slice(&data[..take]);
                    data = &mut data[take..];
                    if carry.len() == rs {
                        mft.add(index, &mut carry, &mut counts, progress);
                        index += 1;
                        carry.clear();
                    }
                }
                let mut records = data.chunks_exact_mut(rs);
                for rec in records.by_ref() {
                    if index == count {
                        break;
                    }
                    mft.add(index, rec, &mut counts, progress);
                    index += 1;
                }
                if index < count {
                    carry.extend_from_slice(records.into_remainder());
                }

                progress.files.fetch_add(counts.files, Relaxed);
                progress.dirs.fetch_add(counts.dirs, Relaxed);
                progress.bytes.fetch_add(counts.bytes, Relaxed);
                progress.set_current(&format!("{label}: reading the MFT, {}%", index * 100 / count.max(1)));
            }
        }
        if index < count {
            return Err(invalid("shorter than its size"));
        }
        Ok(Some(mft))
    }

    /// Parses record `index`; corrupt records are counted as errors and skipped.
    fn add(&mut self, index: usize, rec: &mut [u8], counts: &mut Counts, progress: &Progress) {
        let signature: [u8; 4] = rec[..4].try_into().unwrap_or_default();
        match &signature {
            b"FILE" if apply_fixup(rec) => {
                if self.parse(index, rec, counts).is_none() {
                    progress.error();
                }
            }
            b"FILE" | b"BAAD" => progress.error(),
            _ => {} // never used
        }
    }

    /// Returns `None` if the record is malformed.
    fn parse(&mut self, index: usize, rec: &[u8], counts: &mut Counts) -> Option<()> {
        let flags = u16_at(rec, 0x16)?;
        if flags & 1 == 0 {
            return Some(()); // deleted
        }
        // Extension records hold overflow attributes of their base record.
        let base = (u64_at(rec, 0x20)? & RECORD_MASK) as usize;
        let owner = if base == 0 { index } else { base };
        let owner_rec = self.recs.get_mut(owner)?;
        if base == 0 {
            owner_rec.seq = u16_at(rec, 0x10)?;
            owner_rec.flags |= IN_USE;
            if flags & 2 != 0 {
                owner_rec.flags |= DIR;
                counts.dirs += 1;
            } else {
                counts.files += 1;
            }
        }

        let used = (u32_at(rec, 0x18)? as usize).min(rec.len());
        let mut off = usize::from(u16_at(rec, 0x14)?);
        while off + 16 <= used {
            let kind = u32_at(rec, off)?;
            if kind == ATTR_END {
                break;
            }
            let len = u32_at(rec, off + 4)? as usize;
            if len < 16 || off + len > used {
                return None;
            }
            let attr = &rec[off..off + len];
            off += len;

            let non_resident = attr[8] != 0;
            let name_len = usize::from(attr[9]);
            if !non_resident {
                let value_len = u32_at(attr, 16)? as usize;
                let value_off = usize::from(u16_at(attr, 20)?);
                let value = attr.get(value_off..value_off.checked_add(value_len)?)?;
                match kind {
                    ATTR_STANDARD_INFORMATION => self.recs[owner].mtime = filetime_to_unix(i64_at(value, 8)?),
                    ATTR_FILE_NAME => self.add_name(owner, value)?,
                    ATTR_DATA if name_len == 0 => {
                        let r = &mut self.recs[owner];
                        // Resident data lives inside the record: nothing allocated, as Windows reports it.
                        r.size = value_len as u64;
                        counts.bytes += r.size;
                    }
                    ATTR_REPARSE_POINT if u32_at(value, 0)? & NAME_SURROGATE != 0 => self.recs[owner].flags |= LINK,
                    _ => {}
                }
            } else if kind == ATTR_DATA && u64_at(attr, 16)? == 0 {
                // First extent of a non-resident stream: it carries the sizes.
                let attr_flags = u16_at(attr, 12)?;
                let runs_off = u16_at(attr, 32)?;
                let allocated = if attr_flags & ATTR_COMPRESSED_OR_SPARSE != 0 && runs_off >= 72 {
                    u64_at(attr, 64)?
                } else {
                    u64_at(attr, 40)?
                };
                let r = &mut self.recs[owner];
                if name_len == 0 {
                    r.size = u64_at(attr, 48)?;
                    r.allocated += allocated;
                    counts.bytes += r.size;
                } else if utf16_eq(attr.get(usize::from(u16_at(attr, 10)?)..)?, name_len, WOF_STREAM) {
                    r.allocated += allocated;
                }
            }
        }
        Some(())
    }

    fn add_name(&mut self, child: usize, value: &[u8]) -> Option<()> {
        let parent_ref = u64_at(value, 0)?;
        let len = usize::from(*value.get(64)?);
        if *value.get(65)? == NAMESPACE_DOS {
            return Some(()); // 8.3 alias of a long name, not a separate link
        }
        let units = value.get(66..66 + 2 * len)?.as_chunks::<2>().0.iter().map(|&u| u16::from_le_bytes(u));
        let name_start = u32::try_from(self.names.len()).ok()?;
        self.names.extend(char::decode_utf16(units).map(|c| c.unwrap_or('\u{FFFD}')));
        self.links.push(Link {
            parent: u32::try_from(parent_ref & RECORD_MASK).ok()?,
            child: child as u32,
            name_start,
            name_len: (self.names.len() - name_start as usize) as u16,
            parent_seq: (parent_ref >> 48) as u16,
        });
        Some(())
    }

    /// Builds the tree below record `root`, named `root_name`.
    fn build(self, root: usize, root_name: &str, root_path: &Path, errors: u64, started: Instant) -> io::Result<Tree> {
        let Self { recs, links, names } = self;
        if recs.get(root).is_none_or(|r| r.flags & (IN_USE | DIR) != IN_USE | DIR) {
            return Err(io::Error::other("scan root not found in the MFT"));
        }
        if links.len() >= NodeId::MAX as usize {
            return Err(io::Error::other("too many entries (over 4 billion)"));
        }
        let valid = |l: &Link| {
            let (parent, child) = (l.parent as usize, l.child as usize);
            child >= FIRST_USER_RECORD
                && child != parent
                && recs.get(child).is_some_and(|r| r.flags & (IN_USE | LINK) == IN_USE)
                && recs.get(parent).is_some_and(|r| r.flags & (IN_USE | DIR) == IN_USE | DIR && r.seq == l.parent_seq)
        };

        // Children of record r are links order[start[r]..start[r + 1]].
        let mut start = vec![0u32; recs.len() + 1];
        for l in links.iter().filter(|l| valid(l)) {
            start[l.parent as usize + 1] += 1;
        }
        for i in 1..start.len() {
            start[i] += start[i - 1];
        }
        let mut order = vec![0u32; start[recs.len()] as usize];
        {
            let mut next = start.clone();
            for (i, l) in links.iter().enumerate().filter(|(_, l)| valid(l)) {
                let slot = &mut next[l.parent as usize];
                order[*slot as usize] = i as u32;
                *slot += 1;
            }
        }

        let kids = |rec: usize| &order[start[rec] as usize..start[rec + 1] as usize];
        let entry = |link: &u32| {
            let l = &links[*link as usize];
            let r = &recs[l.child as usize];
            let is_dir = r.flags & DIR != 0;
            Entry {
                name: &names[l.name_start as usize..l.name_start as usize + usize::from(l.name_len)],
                size: if is_dir { 0 } else { r.size },
                allocated: if is_dir { 0 } else { r.allocated },
                mtime: r.mtime,
                is_dir,
                error: false,
            }
        };

        // A whole-volume scan uses (nearly) every link; a subfolder only some.
        let capacity = if root == 5 { order.len() + 1 } else { 0 };
        let root_entry =
            Entry { name: root_name, size: 0, allocated: 0, mtime: recs[root].mtime, is_dir: true, error: false };
        let mut builder = TreeBuilder::new(capacity, root_entry);
        // Guards against directory cycles in a damaged MFT.
        let mut visited = vec![false; recs.len()];
        visited[root] = true;

        struct Frame {
            id: NodeId,
            rec: usize,
            first: NodeId,
            next: usize,
        }
        let first = builder.add_children(ROOT, kids(root).iter().map(entry));
        let mut stack = vec![Frame { id: ROOT, rec: root, first, next: 0 }];
        while let Some(frame) = stack.last_mut() {
            let Some(&link) = kids(frame.rec).get(frame.next) else {
                builder.finish_dir(frame.id);
                stack.pop();
                continue;
            };
            let id = frame.first + frame.next as NodeId;
            frame.next += 1;
            let child = links[link as usize].child as usize;
            if recs[child].flags & DIR != 0 && !visited[child] {
                visited[child] = true;
                let first = builder.add_children(id, kids(child).iter().map(entry));
                stack.push(Frame { id, rec: child, first, next: 0 });
            }
        }
        Ok(builder.finish(root_path.to_path_buf(), errors, started.elapsed()))
    }
}

/// An extent of `clusters` clusters starting at cluster `lcn`; `None` for a sparse run.
type Run = (Option<u64>, u64);

/// `$MFT`'s logical size and its extents from record 0.
fn mft_extents(rec: &[u8]) -> Option<(u64, Vec<Run>)> {
    let used = (u32_at(rec, 0x18)? as usize).min(rec.len());
    let mut off = usize::from(u16_at(rec, 0x14)?);
    while off + 16 <= used {
        let kind = u32_at(rec, off)?;
        let len = u32_at(rec, off + 4)? as usize;
        if kind == ATTR_END || len < 16 || off + len > used {
            return None;
        }
        let attr = &rec[off..off + len];
        if kind == ATTR_DATA && attr[8] != 0 && attr[9] == 0 && u64_at(attr, 16)? == 0 {
            let runs = decode_runs(attr.get(usize::from(u16_at(attr, 32)?)..)?)?;
            return Some((u64_at(attr, 48)?, runs));
        }
        off += len;
    }
    None
}

/// Decodes an NTFS run list.
fn decode_runs(mut b: &[u8]) -> Option<Vec<Run>> {
    let mut runs = Vec::new();
    let mut lcn: i64 = 0;
    loop {
        let (&header, rest) = b.split_first()?;
        if header == 0 {
            return Some(runs);
        }
        let (len_size, off_size) = (usize::from(header & 0xF), usize::from(header >> 4));
        if !(1..=8).contains(&len_size) || off_size > 8 || rest.len() < len_size + off_size {
            return None;
        }
        let clusters = le_bytes(&rest[..len_size]);
        if off_size == 0 {
            runs.push((None, clusters));
        } else {
            // The offset is a signed delta from the previous run's start.
            let shift = 64 - 8 * off_size as u32;
            let delta = ((le_bytes(&rest[len_size..len_size + off_size]) << shift) as i64) >> shift;
            lcn = lcn.checked_add(delta).filter(|&l| l >= 0)?;
            runs.push((Some(lcn as u64), clusters));
        }
        b = &rest[len_size + off_size..];
    }
}

/// Undoes the update sequence: the last two bytes of each 512-byte stride were replaced
/// by a check value on write. Returns false if the record was torn or is malformed.
fn apply_fixup(rec: &mut [u8]) -> bool {
    let (Some(usa_off), Some(usa_count)) = (u16_at(rec, 4), u16_at(rec, 6)) else { return false };
    let (usa_off, usa_count) = (usize::from(usa_off), usize::from(usa_count));
    if usa_count == 0 || (usa_count - 1) * FIXUP_STRIDE != rec.len() || usa_off + 2 * usa_count > rec.len() {
        return false;
    }
    let check = [rec[usa_off], rec[usa_off + 1]];
    for i in 1..usa_count {
        let end = i * FIXUP_STRIDE;
        if rec[end - 2..end] != check {
            return false;
        }
        let saved = usa_off + 2 * i;
        rec[end - 2] = rec[saved];
        rec[end - 1] = rec[saved + 1];
    }
    true
}

/// Compares `len` UTF-16LE units at the start of `b` with ASCII `s`.
fn utf16_eq(b: &[u8], len: usize, s: &str) -> bool {
    len == s.len()
        && b.len() >= 2 * len
        && b.as_chunks::<2>().0.iter().zip(s.bytes()).all(|(&u, c)| u16::from_le_bytes(u) == u16::from(c))
}

/// Raw volume reads need sector-aligned buffers; a `Vec<u8>` only guarantees byte alignment.
struct AlignedBuf(Vec<u8>);

impl AlignedBuf {
    fn new(len: usize) -> Self {
        Self(vec![0; len + ALIGN])
    }

    fn get(&mut self, len: usize) -> &mut [u8] {
        let start = self.0.as_ptr().align_offset(ALIGN);
        &mut self.0[start..start + len]
    }
}

fn read_exact_at(file: &File, mut offset: u64, mut buf: &mut [u8]) -> io::Result<()> {
    while !buf.is_empty() {
        match file.seek_read(buf, offset)? {
            0 => return Err(io::ErrorKind::UnexpectedEof.into()),
            n => {
                buf = &mut buf[n..];
                offset += n as u64;
            }
        }
    }
    Ok(())
}

fn le_bytes(b: &[u8]) -> u64 {
    b.iter().rev().fold(0, |v, &x| (v << 8) | u64::from(x))
}

fn u16_at(b: &[u8], off: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(off..off + 2)?.try_into().ok()?))
}

fn u32_at(b: &[u8], off: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(off..off + 4)?.try_into().ok()?))
}

fn u64_at(b: &[u8], off: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(off..off + 8)?.try_into().ok()?))
}

fn i64_at(b: &[u8], off: usize) -> Option<i64> {
    u64_at(b, off).map(|v| v as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put(buf: &mut [u8], off: usize, bytes: &[u8]) {
        buf[off..off + bytes.len()].copy_from_slice(bytes);
    }

    fn utf16(s: &str) -> Vec<u8> {
        s.encode_utf16().flat_map(u16::to_le_bytes).collect()
    }

    /// A 1 KiB FILE record with attributes in the layout `Mft::parse` reads (fixups not applied).
    struct Record {
        buf: Vec<u8>,
        off: usize,
    }

    impl Record {
        /// `flags`: 1 in use, 2 directory. `base`: base record of an extension record, else 0.
        fn new(seq: u16, flags: u16, base: u64) -> Self {
            let mut buf = vec![0u8; 1024];
            put(&mut buf, 0, b"FILE");
            put(&mut buf, 0x10, &seq.to_le_bytes());
            put(&mut buf, 0x14, &0x38u16.to_le_bytes());
            put(&mut buf, 0x16, &flags.to_le_bytes());
            put(&mut buf, 0x20, &base.to_le_bytes());
            Self { buf, off: 0x38 }
        }

        fn resident(mut self, kind: u32, name: &str, value: &[u8]) -> Self {
            let name = utf16(name);
            let value_off = (24 + name.len()).next_multiple_of(8);
            let len = (value_off + value.len()).next_multiple_of(8);
            let a = &mut self.buf[self.off..self.off + len];
            put(a, 0, &kind.to_le_bytes());
            put(a, 4, &(len as u32).to_le_bytes());
            a[9] = (name.len() / 2) as u8;
            put(a, 10, &24u16.to_le_bytes());
            put(a, 16, &(value.len() as u32).to_le_bytes());
            put(a, 20, &(value_off as u16).to_le_bytes());
            put(a, 24, &name);
            put(a, value_off, value);
            self.off += len;
            self
        }

        /// Non-resident `$DATA` extent starting at `vcn`. `compressed` is the compressed
        /// (allocated) size that compressed or sparse streams carry at offset 64.
        fn data(mut self, name: &str, vcn: u64, flags: u16, size: u64, allocated: u64, compressed: Option<u64>) -> Self {
            let name = utf16(name);
            let name_off = if compressed.is_some() { 72 } else { 64 };
            let runs_off = (name_off + name.len()).next_multiple_of(8);
            let len = runs_off + 8; // empty run list
            let a = &mut self.buf[self.off..self.off + len];
            put(a, 0, &ATTR_DATA.to_le_bytes());
            put(a, 4, &(len as u32).to_le_bytes());
            a[8] = 1;
            a[9] = (name.len() / 2) as u8;
            put(a, 10, &(name_off as u16).to_le_bytes());
            put(a, 12, &flags.to_le_bytes());
            put(a, 16, &vcn.to_le_bytes());
            put(a, 32, &(runs_off as u16).to_le_bytes());
            put(a, 40, &allocated.to_le_bytes());
            put(a, 48, &size.to_le_bytes());
            if let Some(c) = compressed {
                put(a, 64, &c.to_le_bytes());
            }
            put(a, name_off, &name);
            self.off += len;
            self
        }

        fn name(self, parent: u64, parent_seq: u16, name: &str, namespace: u8) -> Self {
            let units = utf16(name);
            let mut v = vec![0u8; 66 + units.len()];
            put(&mut v, 0, &(parent | (u64::from(parent_seq) << 48)).to_le_bytes());
            v[64] = (units.len() / 2) as u8;
            v[65] = namespace;
            put(&mut v, 66, &units);
            self.resident(ATTR_FILE_NAME, "", &v)
        }

        fn mtime(self, unix: i64) -> Self {
            let mut v = vec![0u8; 48];
            put(&mut v, 8, &((unix + 11_644_473_600) * 10_000_000).to_le_bytes());
            self.resident(ATTR_STANDARD_INFORMATION, "", &v)
        }

        fn reparse(self, tag: u32) -> Self {
            self.resident(ATTR_REPARSE_POINT, "", &tag.to_le_bytes())
        }

        fn finish(mut self) -> Vec<u8> {
            put(&mut self.buf, self.off, &ATTR_END.to_le_bytes());
            let used = (self.off + 8) as u32;
            put(&mut self.buf, 0x18, &used.to_le_bytes());
            self.buf
        }
    }

    const ROOT_REC: u64 = 5;
    const WIN32: u8 = 1;
    const FILE: u16 = 1;
    const DIRECTORY: u16 = 3;

    /// A small volume covering every parse and build case; returns the MFT and its counts.
    fn volume() -> (Mft, Counts) {
        let records: Vec<(usize, Vec<u8>)> = vec![
            (5, Record::new(5, DIRECTORY, 0).name(ROOT_REC, 5, ".", WIN32).finish()),
            // Resident data: inside the record, nothing allocated.
            (16, Record::new(1, FILE, 0).mtime(1_000_000).name(ROOT_REC, 5, "small.txt", WIN32)
                .resident(ATTR_DATA, "", &[7; 100]).finish()),
            (17, Record::new(1, FILE, 0).name(ROOT_REC, 5, "big.bin", WIN32)
                .data("", 0, 0, 10_000, 12_288, None).finish()),
            // Compressed: allocated is the compressed size, not the allocated length.
            (18, Record::new(1, FILE, 0).name(ROOT_REC, 5, "comp.bin", WIN32)
                .data("", 0, 0x0001, 50_000, 65_536, Some(4_096)).finish()),
            // WOF (CompactOS): sparse unnamed stream plus the named compressed stream; other
            // named streams do not count.
            (19, Record::new(1, FILE, 0).name(ROOT_REC, 5, "wof.dll", WIN32)
                .data("", 0, 0x8000, 30_000, 32_768, Some(0))
                .data(WOF_STREAM, 0, 0, 8_000, 8_192, None)
                .data("Zone.Identifier", 0, 0, 100, 4_096, None).finish()),
            // Data in an extension record belongs to its base record; later extents carry no sizes.
            (20, Record::new(1, FILE, 0).name(ROOT_REC, 5, "ext.bin", WIN32).finish()),
            (21, Record::new(1, FILE, 20)
                .data("", 0, 0, 7_000, 8_192, None)
                .data("", 2, 0, 999, 999, None).finish()),
            (22, Record::new(1, DIRECTORY, 0).name(ROOT_REC, 5, "sub", WIN32).finish()),
            // Hard link: one name per folder, counted once per link; the 8.3 alias is not a link.
            (23, Record::new(1, FILE, 0)
                .name(ROOT_REC, 5, "linked.txt", WIN32)
                .name(ROOT_REC, 5, "LINKED~1.TXT", NAMESPACE_DOS)
                .name(22, 1, "alias.txt", WIN32)
                .resident(ATTR_DATA, "", &[1; 10]).finish()),
            // Name-surrogate reparse point (junction): skipped.
            (24, Record::new(1, DIRECTORY, 0).name(ROOT_REC, 5, "junction", WIN32).reparse(0xA000_0003).finish()),
            // Cloud placeholder: a reparse point too, but kept, with nothing allocated.
            (25, Record::new(1, FILE, 0).name(ROOT_REC, 5, "cloud.txt", WIN32).reparse(0x9000_001A)
                .data("", 0, 0x8000, 1_000_000, 1_048_576, Some(0)).finish()),
            // Name written when the parent record had another sequence number: stale.
            (26, Record::new(1, FILE, 0).name(22, 7, "stale.txt", WIN32).finish()),
            // Directory cycle: loop/inner/again points back to loop.
            (27, Record::new(1, DIRECTORY, 0).name(22, 1, "loop", WIN32).name(28, 1, "again", WIN32).finish()),
            (28, Record::new(1, DIRECTORY, 0).name(27, 1, "inner", WIN32).finish()),
            // Deleted: not in use.
            (29, Record::new(1, 0, 0).name(ROOT_REC, 5, "gone.txt", WIN32).finish()),
        ];
        let mut mft = Mft { recs: vec![Rec::default(); 32], links: Vec::new(), names: String::new() };
        let mut counts = Counts::default();
        for (index, rec) in &records {
            mft.parse(*index, rec, &mut counts).unwrap();
        }
        (mft, counts)
    }

    fn child(tree: &Tree, id: NodeId, name: &str) -> NodeId {
        *tree.children(id).iter().find(|&&c| tree.name(c) == name).unwrap_or_else(|| panic!("no {name}"))
    }

    fn names(tree: &Tree, id: NodeId) -> Vec<&str> {
        let mut names: Vec<&str> = tree.children(id).iter().map(|&c| tree.name(c)).collect();
        names.sort_unstable();
        names
    }

    #[test]
    fn parses_data_streams() {
        let (mft, counts) = volume();
        let sizes = |i: usize| (mft.recs[i].size, mft.recs[i].allocated);
        assert_eq!(sizes(16), (100, 0), "resident");
        assert_eq!(sizes(17), (10_000, 12_288), "non-resident");
        assert_eq!(sizes(18), (50_000, 4_096), "compressed");
        assert_eq!(sizes(19), (30_000, 8_192), "WOF");
        assert_eq!(sizes(20), (7_000, 8_192), "extension record");
        assert_eq!(sizes(25), (1_000_000, 0), "cloud placeholder");
        assert_eq!(mft.recs[16].mtime, 1_000_000);
        assert_eq!(mft.recs[17].mtime, NO_TIME, "no $STANDARD_INFORMATION");
        assert_eq!(mft.recs[29].flags & IN_USE, 0, "deleted");
        // Base records only: 5, 22, 24, 27, 28 are folders; the extension record is not counted.
        assert_eq!((counts.files, counts.dirs), (8, 5));
    }

    #[test]
    fn builds_tree_from_links() {
        let (mft, _) = volume();
        let tree = mft.build(5, r"C:\", Path::new(r"C:\"), 0, Instant::now()).unwrap();

        let files = ["big.bin", "cloud.txt", "comp.bin", "ext.bin", "linked.txt", "small.txt", "sub", "wof.dll"];
        assert_eq!(names(&tree, ROOT), files, "no junction, deleted file, 8.3 alias or self link");
        let sub = child(&tree, ROOT, "sub");
        assert_eq!(names(&tree, sub), ["alias.txt", "loop"], "stale name skipped");
        let inner = child(&tree, child(&tree, sub, "loop"), "inner");
        let again = child(&tree, inner, "again");
        assert!(tree.node(again).is_dir && tree.children(again).is_empty(), "cycle not followed");

        let root = tree.node(ROOT);
        assert_eq!(root.size, 100 + 10_000 + 50_000 + 30_000 + 7_000 + 10 + 10 + 1_000_000);
        assert_eq!(root.allocated, 12_288 + 4_096 + 8_192 + 8_192);
        assert_eq!((root.files, root.dirs), (8, 4));
        assert!(tree.node(child(&tree, ROOT, "small.txt")).modified().is_some());
    }

    #[test]
    fn rejects_bad_roots_and_records() {
        let build = |root| volume().0.build(root, "x", Path::new("x"), 0, Instant::now());
        assert!(build(16).is_err(), "a file");
        assert!(build(29).is_err(), "a deleted record");
        assert!(build(1_000).is_err(), "past the end");

        let mut mft = Mft { recs: vec![Rec::default(); 32], links: Vec::new(), names: String::new() };
        let mut rec = Record::new(1, FILE, 0).name(ROOT_REC, 5, "a", WIN32).finish();
        put(&mut rec, 0x38 + 4, &8u32.to_le_bytes()); // attribute shorter than its header
        assert!(mft.parse(16, &rec, &mut Counts::default()).is_none());
        let rec = Record::new(1, FILE, 99).finish();
        assert!(mft.parse(16, &rec, &mut Counts::default()).is_none(), "base record out of range");
    }

    #[test]
    fn unset_times_stay_unknown() {
        assert_eq!(Rec::default().mtime, NO_TIME);
        assert_eq!(filetime_to_unix(0), NO_TIME);
        // 1969-12-31 23:59:59 survives aggregation with an unset sibling.
        let pre_1970 = filetime_to_unix(116_444_736_000_000_000 - 10_000_000);
        assert_eq!(pre_1970, -1);
        assert_eq!(pre_1970.max(Rec::default().mtime), -1);
    }

    #[test]
    fn decodes_run_lists() {
        // 16 clusters at 0x100, 8 at 0x100 - 0x10 (negative delta), then 5 sparse.
        let runs = decode_runs(&[0x21, 0x10, 0x00, 0x01, 0x11, 0x08, 0xF0, 0x01, 0x05, 0x00]).unwrap();
        assert_eq!(runs, [(Some(0x100), 16), (Some(0xF0), 8), (None, 5)]);
        assert_eq!(decode_runs(&[0x11, 0x08]), None, "truncated run");
        assert_eq!(decode_runs(&[0x11, 0x01, 0xFF, 0x00]), None, "lcn before the volume start");
    }

    #[test]
    fn applies_fixups_and_detects_torn_records() {
        let mut rec = vec![0u8; 1024];
        rec[4..8].copy_from_slice(&[0x30, 0, 3, 0]); // array at 0x30, 3 entries
        rec[0x30..0x36].copy_from_slice(&[0xCD, 0xAB, 0x11, 0x22, 0x33, 0x44]);
        rec[510..512].copy_from_slice(&[0xCD, 0xAB]);
        rec[1022..1024].copy_from_slice(&[0xCD, 0xAB]);
        let mut torn = rec.clone();
        assert!(apply_fixup(&mut rec));
        assert_eq!((&rec[510..512], &rec[1022..1024]), (&[0x11, 0x22][..], &[0x33, 0x44][..]));
        torn[1022] = 0;
        assert!(!apply_fixup(&mut torn));
    }

    /// Needs administrator rights (raw volume access): `cargo test -- --ignored` elevated.
    #[test]
    #[ignore = "needs administrator rights"]
    fn matches_directory_walk() {
        let root = std::env::temp_dir().join(format!("heftmap-mft-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("a/b")).unwrap();
        std::fs::write(root.join("a/one.bin"), vec![1u8; 100_000]).unwrap();
        std::fs::write(root.join("a/b/tiny.txt"), b"hi").unwrap();
        std::fs::hard_link(root.join("a/one.bin"), root.join("link.bin")).unwrap();

        let fast = scan(&root, &Progress::default(), Instant::now()).unwrap().unwrap();
        let walked = crate::scan::walk(&root, &Progress::default()).unwrap().unwrap();
        std::fs::remove_dir_all(&root).unwrap();

        assert!(fast.from_mft);
        assert_eq!(fast.len(), walked.len());
        for id in 0..fast.len() as NodeId {
            let (f, w) = (fast.node(id), walked.node(id));
            assert_eq!(fast.path(id), walked.path(id));
            assert_eq!((f.size, f.allocated, f.files, f.dirs), (w.size, w.allocated, w.files, w.dirs));
        }
    }
}
