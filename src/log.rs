//! SSD-side write-back journal.
//!
//! # On-disk layout (all little endian)
//!
//! ```text
//! sector 0      : header (512 bytes used, CRC of the area covered)
//! sector 1..    : log area, a ring of records
//!
//! record        : fixed 64 byte header + payload (payload_len is 512 aligned)
//!                 u64 blk       origin LBA (in 4 KiB units)
//!                 u32 payload_len   bytes of data following the header
//!                 u32 version       higher wins for a given blk
//!                 u32 crc32     over payload
//!                 u32 flags     1 = committed
//! ```

use std::fs::{File, OpenOptions};

use std::os::unix::fs::FileExt;
use std::path::Path;

pub const SECTOR: u64 = 512;
pub const BLOCK: u64 = 4096;
pub const REC_HDR: usize = 64;
pub const MAGIC: u64 = 0x5243_4143_4845_3031; // "RCACHE01"
pub const VERSION: u32 = 1;
/// Round `v` up to the next multiple of `unit`.
#[inline]
fn round_up(v: u64, unit: u64) -> u64 {
    v.div_ceil(unit) * unit
}

/// Appends per durable header update. Larger batches mean fewer fsyncs but
/// more writes that can be lost if the machine loses power.
pub const BATCH_APPENDS: u32 = 64;

/// Smallest cache file we will accept (1 MiB, block aligned).
pub const MIN_CACHE_SIZE: u64 = 1024 * 1024;

/// A journal record header as found on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecHdr {
    pub blk: u64,
    pub len: u32,
    pub version: u32,
    pub crc: u32,
    pub flags: u32,
}

impl RecHdr {
    pub fn total_len(&self) -> u64 {
        REC_HDR as u64 + self.len as u64
    }

    fn encode(&self, buf: &mut [u8; REC_HDR]) {
        buf[0..8].copy_from_slice(&self.blk.to_le_bytes());
        buf[8..12].copy_from_slice(&self.len.to_le_bytes());
        buf[12..16].copy_from_slice(&self.version.to_le_bytes());
        buf[16..20].copy_from_slice(&self.crc.to_le_bytes());
        buf[20..24].copy_from_slice(&self.flags.to_le_bytes());
    }

    fn decode(buf: &[u8; REC_HDR]) -> Self {
        RecHdr {
            blk: u64::from_le_bytes(buf[0..8].try_into().unwrap()),
            len: u32::from_le_bytes(buf[8..12].try_into().unwrap()),
            version: u32::from_le_bytes(buf[12..16].try_into().unwrap()),
            crc: u32::from_le_bytes(buf[16..20].try_into().unwrap()),
            flags: u32::from_le_bytes(buf[20..24].try_into().unwrap()),
        }
    }
}

/// Header stored at sector 0 of the cache device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    pub origin_size: u64,
    pub block_size: u32,
    pub log_off: u64,
    pub log_len: u64,
    pub head: u64,
    pub tail: u64,
    pub next_version: u32,
}

const HDR_SIZE: usize = 64;

impl Header {
    pub fn new(origin_size: u64, block_size: u32, log_off: u64, log_len: u64) -> Self {
        Header {
            origin_size,
            block_size,
            log_off,
            log_len,
            head: 0,
            tail: 0,
            next_version: 1,
        }
    }

    fn encode(&self) -> [u8; HDR_SIZE] {
        let mut b = [0u8; HDR_SIZE];
        b[0..8].copy_from_slice(&MAGIC.to_le_bytes());
        b[8..12].copy_from_slice(&VERSION.to_le_bytes());
        b[12..16].copy_from_slice(&self.block_size.to_le_bytes());
        b[16..24].copy_from_slice(&self.origin_size.to_le_bytes());
        b[24..32].copy_from_slice(&self.log_off.to_le_bytes());
        b[32..40].copy_from_slice(&self.log_len.to_le_bytes());
        b[40..48].copy_from_slice(&self.head.to_le_bytes());
        b[48..56].copy_from_slice(&self.tail.to_le_bytes());
        b[56..60].copy_from_slice(&self.next_version.to_le_bytes());
        let crc = crc32fast::hash(&b[0..60]);
        b[60..64].copy_from_slice(&crc.to_le_bytes());
        b
    }

    fn decode(b: &[u8; SECTOR as usize]) -> Option<(Self, bool)> {
        if u64::from_le_bytes(b[0..8].try_into().unwrap()) != MAGIC {
            return None;
        }
        let stored = u32::from_le_bytes(b[60..64].try_into().unwrap());
        let ok = crc32fast::hash(&b[0..60]) == stored;
        Some((
            Header {
                block_size: u32::from_le_bytes(b[12..16].try_into().unwrap()),
                origin_size: u64::from_le_bytes(b[16..24].try_into().unwrap()),
                log_off: u64::from_le_bytes(b[24..32].try_into().unwrap()),
                log_len: u64::from_le_bytes(b[32..40].try_into().unwrap()),
                head: u64::from_le_bytes(b[40..48].try_into().unwrap()),
                tail: u64::from_le_bytes(b[48..56].try_into().unwrap()),
                next_version: u32::from_le_bytes(b[56..60].try_into().unwrap()),
            },
            ok,
        ))
    }
}

/// The SSD log device.
pub struct Log {
    file: File,
    pub hdr: Header,
    /// Header bytes are on disk but not yet fsynced.
    header_dirty: bool,
    /// Appends since the last fsync of the header/data.
    appended_since_sync: u32,
    /// Name tag of the origin device, only for diagnostics.
    #[allow(dead_code)]
    pub origin: String,
}

impl Log {
    /// Open an existing cache file, or format a fresh one of `size` bytes.
    pub fn open(path: &Path, origin: &str, origin_size: u64) -> anyhow::Result<Log> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        let size = file.metadata()?.len();

        if size == 0 {
            // Brand new file: allocate the minimum ring, then format below.
            file.set_len(MIN_CACHE_SIZE)?;
        } else {
            let mut first = [0u8; SECTOR as usize];
            file.read_exact_at(&mut first, 0)?;
            if let Some((hdr, crc_ok)) = Header::decode(&first) {
                if !crc_ok {
                    anyhow::bail!("cache header CRC mismatch: refusing to use a damaged journal");
                }
                if hdr.origin_size != origin_size {
                    anyhow::bail!(
                        "cache is bound to an origin of {} bytes, but this origin is {} bytes \
                         (refusing to attach a cache to the wrong device)",
                        hdr.origin_size,
                        origin_size
                    );
                }
                if size < hdr.log_off + hdr.log_len {
                    anyhow::bail!("cache file too small for its own journal layout");
                }
                // Pointer sanity: an out-of-range or inverted head/tail means
                // the ring was written by a buggy run (or is corrupt). Refuse
                // rather than serve wrong data from it.
                if hdr.head >= hdr.log_len || hdr.tail >= hdr.log_len {
                    anyhow::bail!(
                        "journal pointers out of range (head {} tail {} ring {})",
                        hdr.head,
                        hdr.tail,
                        hdr.log_len
                    );
                }
                return Ok(Log {
                    file,
                    hdr,
                    origin: origin.to_string(),
                    header_dirty: false,
                    appended_since_sync: 0,
                });
            }
            if size < MIN_CACHE_SIZE {
                anyhow::bail!(
                    "{} exists but is too small ({} bytes); create a larger file or delete it",
                    path.display(),
                    size
                );
            }
            // No decodable header. The only safe case left is a freshly
            // allocated file (e.g. `fallocate -l 64G ...`), whose first
            // sector is all zeros. Anything else is a journal this build
            // cannot read -- from another tool, or with a damaged header --
            // and formatting would silently orphan every record in it, so
            // refuse instead.
            if !first.iter().all(|&b| b == 0) {
                anyhow::bail!(
                    "{} has no valid rcache header and is not an empty file; refusing to \
                     reformat (that would orphan the journal contents). If this really is a \
                     fresh cache, delete it or zero the first sector.",
                    path.display()
                );
            }
        }

        // Fresh format: the whole file minus one sector is the log ring.
        let size = file.metadata()?.len();
        if size < MIN_CACHE_SIZE {
            anyhow::bail!(
                "{} is too small ({} bytes); at least {} bytes are needed",
                path.display(),
                size,
                MIN_CACHE_SIZE
            );
        }
        let log_len = (size - SECTOR) / BLOCK * BLOCK;
        let hdr = Header::new(origin_size, BLOCK as u32, SECTOR, log_len);
        let mut log = Log {
            file,
            hdr,
            origin: origin.to_string(),
            header_dirty: false,
            appended_since_sync: 0,
        };
        log.sync_header()?;
        Ok(log)
    }

    /// Persist the header. `durable = false` only writes the sector (the OS
    /// may still cache it); `flush_header()` makes it durable later.
    fn sync_header(&mut self) -> anyhow::Result<()> {
        let b = self.hdr.encode();
        self.file.write_all_at(&b, 0)?;
        self.header_dirty = true;
        self.file.sync_data()?;
        self.header_dirty = false;
        // Everything appended so far is now durable, so the batch counter
        // starts again. Without this the counter stays above the threshold
        // and *every* subsequent append pays for a full fsync.
        self.appended_since_sync = 0;
        Ok(())
    }

    /// Write the header without forcing it to disk.
    fn write_header(&mut self) -> anyhow::Result<()> {
        let b = self.hdr.encode();
        self.file.write_all_at(&b, 0)?;
        self.header_dirty = true;
        Ok(())
    }

    /// Force everything written so far (records + header) to stable storage.
    ///
    /// Calls are cheap when nothing changed.
    pub fn flush_header(&mut self) -> anyhow::Result<()> {
        if !self.header_dirty && self.appended_since_sync == 0 {
            return Ok(());
        }
        self.file.sync_data()?;
        self.header_dirty = false;
        self.appended_since_sync = 0;
        Ok(())
    }

    /// Publish the in-memory head/tail/version so a reader (and a crash
    /// replay) sees the records appended since the last header write.
    /// Cheap enough to call once per command.
    pub fn deferred_header_write(&mut self) -> anyhow::Result<()> {
        if self.header_dirty {
            self.write_header()?;
        }
        Ok(())
    }

    /// Number of appends since the last durable sync.
    pub fn pending_appends(&self) -> u32 {
        self.appended_since_sync
    }

    /// Live bytes in the ring. The ring is a true circular buffer, so the
    /// tail may sit below the head (a record wrapped past the ring end);
    /// the distance is measured forward from head to tail.
    pub fn used(&self) -> u64 {
        let ring = self.hdr.log_len.max(1);
        if self.hdr.tail >= self.hdr.head {
            self.hdr.tail - self.hdr.head
        } else {
            ring - self.hdr.head + self.hdr.tail
        }
    }

    /// Will a record of `data_len` payload bytes fit?
    ///
    /// Strictly below the ring length: a record that ended the ring exactly
    /// at the head would leave `tail == head`, a state the ring cannot tell
    /// apart from empty, and every record would become invisible.
    pub fn can_fit(&self, data_len: u64) -> bool {
        let need = REC_HDR as u64 + round_up(data_len, SECTOR);
        need + self.used() < self.hdr.log_len
    }

    /// Read `buf` from ring offset `pos`. A buffer that crosses the ring end
    /// is served as two reads: records are allowed to straddle the wrap
    /// point, which is what makes the ring a true circular buffer.
    fn read_ring(&self, buf: &mut [u8], pos: u64) -> std::io::Result<()> {
        let ring = self.hdr.log_len;
        if pos + buf.len() as u64 <= ring {
            self.file.read_exact_at(buf, self.hdr.log_off + pos)
        } else {
            let first = (ring - pos) as usize;
            self.file
                .read_exact_at(&mut buf[..first], self.hdr.log_off + pos)?;
            self.file
                .read_exact_at(&mut buf[first..], self.hdr.log_off)?;
            Ok(())
        }
    }

    /// Write `buf` at ring offset `pos`, splitting at the ring end.
    fn write_ring(&mut self, buf: &[u8], pos: u64) -> std::io::Result<()> {
        let ring = self.hdr.log_len;
        if pos + buf.len() as u64 <= ring {
            self.file.write_all_at(buf, self.hdr.log_off + pos)
        } else {
            let first = (ring - pos) as usize;
            self.file
                .write_all_at(&buf[..first], self.hdr.log_off + pos)?;
            self.file.write_all_at(&buf[first..], self.hdr.log_off)?;
            Ok(())
        }
    }

    /// Append one record and return its version and ring offset.
    pub fn append(&mut self, blk: u64, data: &[u8]) -> anyhow::Result<(u32, u64)> {
        let padded = round_up(data.len() as u64, SECTOR);
        if !self.can_fit(data.len() as u64) {
            anyhow::bail!(
                "journal full (used {} of {} ring)",
                self.used(),
                self.hdr.log_len
            );
        }
        let version = self.hdr.next_version;
        let hdr = RecHdr {
            blk,
            len: padded as u32,
            version,
            crc: crc32fast::hash(data),
            flags: 1,
        };
        let mut rec = vec![0u8; REC_HDR + padded as usize];
        let mut h = [0u8; REC_HDR];
        hdr.encode(&mut h);
        rec[..REC_HDR].copy_from_slice(&h);
        rec[REC_HDR..REC_HDR + data.len()].copy_from_slice(data);

        // The ring is circular: a record that does not fit before the ring
        // end simply straddles it (write_ring splits the IO in two). Older
        // versions skipped the tail to the ring start instead, which moved
        // `head` and made live records behind it invisible to scan() -- they
        // were then dropped by the next flush without reaching the origin.
        let pos = self.hdr.tail;
        self.write_ring(&rec, pos)?;
        self.hdr.tail = (pos + rec.len() as u64) % self.hdr.log_len;
        self.hdr.next_version += 1;
        self.appended_since_sync += 1;

        // Batch the durability cost. The record is already in the page cache,
        // so a reader (including our own read path) sees it immediately; an
        // fsync is only needed before we may *forget* it -- i.e. before a
        // write-back or a flush reports success. Dropping the last batch on
        // a hard power loss costs at most `BATCH_APPENDS` recent writes.
        if self.appended_since_sync >= BATCH_APPENDS {
            self.sync_header()?;
        } else {
            // The header update is deferred to `deferred_header_write()` so a
            // batch of appends costs one small write, not one per block.
            self.header_dirty = true;
        }
        Ok((version, pos))
    }

    /// Read the payload of a record found at `pos` (0 <= pos < log_len).
    /// The record may straddle the ring end; the reads split there.
    pub fn read_record(&self, pos: u64) -> anyhow::Result<Option<(RecHdr, Vec<u8>)>> {
        let mut h = [0u8; REC_HDR];
        self.read_ring(&mut h, pos)?;
        let hdr = RecHdr::decode(&h);
        if hdr.len == 0 || hdr.len as u64 > self.hdr.log_len {
            return Ok(None);
        }
        let mut data = vec![0u8; hdr.len as usize];
        self.read_ring(&mut data, (pos + REC_HDR as u64) % self.hdr.log_len)?;
        if crc32fast::hash(&data) != hdr.crc {
            return Ok(None);
        }
        Ok(Some((hdr, data)))
    }

    /// Iterate all live records, returning their log offset and header.
    ///
    /// The walk is circular: it starts at `head`, follows records forward
    /// (wrapping past the ring end when one straddles it) and stops at
    /// `tail`. Records that straddle the end are reported at their start
    /// offset; readers split them there.
    pub fn scan(&self) -> anyhow::Result<Vec<(u64, RecHdr)>> {
        let mut out = Vec::new();
        let mut pos = self.hdr.head;
        let mut walked = 0u64;
        while pos != self.hdr.tail && walked < self.hdr.log_len {
            let mut h = [0u8; REC_HDR];
            self.read_ring(&mut h, pos)?;
            let hdr = RecHdr::decode(&h);
            if hdr.len == 0 || hdr.flags != 1 {
                break;
            }
            let total = hdr.total_len();
            if walked + total > self.hdr.log_len {
                // Accounting divergence: stop rather than walk forever.
                break;
            }
            out.push((pos, hdr));
            walked += total;
            pos = (pos + total) % self.hdr.log_len;
        }
        Ok(out)
    }

    /// Reclaim records at the front of the ring: the head advances to `pos`,
    /// which must be a record boundary that `scan()` reported.
    ///
    /// The records being reclaimed must already have been written to the
    /// origin; after this returns the ring may overwrite them.
    /// Reclaim the first `n_records` records of the ring (as reported by
    /// `scan()`), advancing the head past exactly their bytes.
    ///
    /// Walking the records here rather than trusting a caller-computed offset
    /// keeps `(tail - head) mod log_len` equal to the real live byte count,
    /// which is what `used()` and `can_fit()` rely on.
    pub fn reclaim_records(&mut self, n_records: usize) -> anyhow::Result<()> {
        if n_records == 0 {
            return Ok(());
        }
        // Snapshot the live length first: `used()` changes as we advance the
        // head, and using it as the loop bound lets the walk run past the tail.
        let live = self.used();
        let mut pos = self.hdr.head;
        let mut walked = 0u64;
        let mut taken = 0usize;
        while taken < n_records && walked < live {
            let mut h = [0u8; REC_HDR];
            self.read_ring(&mut h, pos)?;
            let hdr = RecHdr::decode(&h);
            if hdr.len == 0 || hdr.flags != 1 {
                break;
            }
            let total = hdr.total_len();
            if walked + total > live {
                break;
            }
            pos = (pos + total) % self.hdr.log_len;
            walked += total;
            taken += 1;
        }
        if taken == 0 {
            return Ok(());
        }
        // Advance the head only. Rewinding the ring on "now empty" would move
        // the tail while a writer may be mid-append; `used()` is already 0
        // when head == tail, so no rewind is needed. `reset()` handles the
        // rewind for a full flush.
        //
        // No fsync here: the records were already written to the origin, so a
        // lost head update only means they get replayed again on the next
        // start -- idempotent, just extra IO.
        self.hdr.head = pos;
        self.write_header()
    }

    /// Reset the ring after a complete write-back. This discards journal
    /// contents, so it must be durable before new records overwrite them.
    pub fn reset(&mut self) -> anyhow::Result<()> {
        self.hdr.head = 0;
        self.hdr.tail = 0;
        self.sync_header()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn tmp(name: &str, size: u64) -> PathBuf {
        let size = size.max(MIN_CACHE_SIZE);
        let p = std::env::temp_dir().join(format!("rcache-test-{}-{}", std::process::id(), name));
        let f = std::fs::File::create(&p).unwrap();
        f.set_len(size).unwrap();
        p
    }

    #[test]
    fn format_reopen() {
        let p = tmp("fmt", 64 * 1024);
        {
            let l = Log::open(&p, "/dev/null", 1 << 20).unwrap();
            assert_eq!(l.hdr.origin_size, 1 << 20);
            assert_eq!(l.hdr.log_off, SECTOR);
        }
        let l = Log::open(&p, "/dev/null", 1 << 20).unwrap();
        assert_eq!(l.hdr.head, 0);
        assert_eq!(l.hdr.tail, 0);
        // A different origin size must be rejected.
        assert!(Log::open(&p, "/dev/null", 2 << 20).is_err());
        std::fs::remove_file(&p).ok();
    }

    /// A non-empty file whose first sector is neither a valid header nor
    /// empty is a journal this build cannot read -- formatting it would
    /// silently orphan every record inside. Only a fresh (zeroed) first
    /// sector, e.g. from `fallocate`, may be formatted.
    #[test]
    fn open_refuses_to_reformat_unknown_content() {
        let p = tmp("refuse", MIN_CACHE_SIZE);
        {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new().write(true).open(&p).unwrap();
            f.write_all(&[0xA5; SECTOR as usize]).unwrap();
            f.flush().unwrap();
        }
        let err = match Log::open(&p, "/dev/null", 1 << 20) {
            Ok(_) => panic!("open succeeded on an unreadable journal"),
            Err(e) => e,
        };
        assert!(
            err.to_string().contains("refusing to reformat"),
            "unexpected error: {err}"
        );

        // Zeroing the first sector makes it a fresh cache again.
        {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new().write(true).open(&p).unwrap();
            f.write_all(&[0u8; SECTOR as usize]).unwrap();
            f.flush().unwrap();
        }
        let l = Log::open(&p, "/dev/null", 1 << 20).unwrap();
        assert_eq!(l.hdr.head, 0);
        assert_eq!(l.hdr.tail, 0);
        std::fs::remove_file(&p).ok();
    }

    #[test]
    fn append_scan() {
        let p = tmp("append", 64 * 1024);
        let mut l = Log::open(&p, "/dev/null", 1 << 20).unwrap();
        l.append(100, &[1u8; 4096]).unwrap();
        l.append(101, &[2u8; 8192]).unwrap();
        let recs = l.scan().unwrap();
        assert_eq!(recs.len(), 2);
        assert_eq!(recs[0].1.blk, 100);
        assert_eq!(recs[1].1.blk, 101);
        assert_eq!(recs[0].1.version, 1);
        assert_eq!(recs[1].1.version, 2);
        let (h, d) = l.read_record(recs[1].0).unwrap().unwrap();
        assert_eq!(h.blk, 101);
        assert_eq!(d.len(), 8192);
        std::fs::remove_file(&p).ok();
    }

    #[test]
    fn full_and_reset() {
        let p = tmp("full", MIN_CACHE_SIZE);
        let mut l = Log::open(&p, "/dev/null", 1 << 20).unwrap();
        let cap = l.hdr.log_len;
        let per_rec = REC_HDR as u64 + 4096;
        let fits = cap / per_rec;
        assert!(fits >= 2, "ring too small for this test");
        for i in 0..fits {
            l.append(i, &[0u8; 4096]).unwrap();
        }
        // The ring is now full: one more record must be refused.
        assert!(l.append(999, &[0u8; 4096]).is_err());
        l.reset().unwrap();
        assert_eq!(l.used(), 0);
        l.append(0, &[7u8; 4096]).unwrap();
        let recs = l.scan().unwrap();
        assert_eq!(recs.len(), 1);
        std::fs::remove_file(&p).ok();
    }

    /// A record that straddles the ring end must be fully visible to scan()
    /// and readable via read_record(), before and after a reopen.
    #[test]
    fn straddling_record_survives_scan_and_reopen() {
        let p = tmp("straddle", MIN_CACHE_SIZE);
        let mut l = Log::open(&p, "/dev/null", 1 << 20).unwrap();
        let per = REC_HDR as u64 + 4096;

        // Two records, then reclaim them so there is dead space behind head.
        l.append(1, &[0x11; 4096]).unwrap();
        l.append(2, &[0x22; 4096]).unwrap();
        l.reclaim_records(2).unwrap();
        assert_eq!(l.hdr.head, 2 * per);

        // Append until a record has to straddle the ring end.
        let mut blk = 10u64;
        let straddle_pos = loop {
            assert!(l.can_fit(4096), "ring filled before straddling");
            let tail = l.hdr.tail;
            l.append(blk, &[0x30u8.wrapping_add(blk as u8); 4096])
                .unwrap();
            if l.hdr.tail < tail {
                break tail; // wrapped: the record straddles the end
            }
            blk += 1;
            assert!(blk < 1000, "straddle never happened");
        };

        // scan() must see every live record including the straddling one.
        let recs = l.scan().unwrap();
        let last = recs.last().unwrap();
        assert_eq!(last.0, straddle_pos);
        let (h, d) = l.read_record(straddle_pos).unwrap().unwrap();
        assert_eq!(h.blk, blk);
        assert!(d.iter().all(|&b| b == 0x30u8.wrapping_add(blk as u8)));

        // A reopen sees the same ring. Production publishes the header
        // sector after every command (Cache::publish); do the same here --
        // without it the on-disk header legitimately lags by one batch.
        l.deferred_header_write().unwrap();
        let l2 = Log::open(&p, "/dev/null", 1 << 20).unwrap();
        let recs2 = l2.scan().unwrap();
        assert_eq!(recs2.len(), recs.len(), "reopen scan differs");
        assert_eq!(recs2.last().unwrap().0, straddle_pos);

        // Reclaim everything; the ring must end up truly empty.
        l.reclaim_records(recs.len()).unwrap();
        assert_eq!(l.used(), 0);
        assert!(l.scan().unwrap().is_empty());
        std::fs::remove_file(&p).ok();
    }

    /// A ring that is as full as it can get must never look empty: `tail`
    /// landing exactly on `head` is the ambiguous full/empty state the ring
    /// must not enter.
    #[test]
    fn full_ring_is_not_reported_as_empty() {
        let p = tmp("fullring", MIN_CACHE_SIZE);
        let mut l = Log::open(&p, "/dev/null", 1 << 20).unwrap();
        let mut n = 0u64;
        while l.can_fit(4096) {
            l.append(n, &[0xEE; 4096]).unwrap();
            n += 1;
        }
        assert!(n > 0);
        assert!(l.used() > 0, "full ring reported as empty");
        assert_eq!(l.scan().unwrap().len(), n as usize);
        assert!(
            l.append(999, &[0x00; 4096]).is_err(),
            "append into full ring"
        );
        std::fs::remove_file(&p).ok();
    }

    #[test]
    fn bad_crc_is_ignored() {
        let p = tmp("crc", 64 * 1024);
        let mut l = Log::open(&p, "/dev/null", 1 << 20).unwrap();
        l.append(5, &[3u8; 4096]).unwrap();
        // Corrupt one payload byte on disk.
        let pos = l.hdr.log_off + REC_HDR as u64;
        l.file.write_all_at(&[0xFF], pos).unwrap();
        let recs = l.scan().unwrap();
        let (pos, h) = recs[0];
        assert!(l.read_record(pos).unwrap().is_none(), "hdr {:?}", h);
        std::fs::remove_file(&p).ok();
    }
}
