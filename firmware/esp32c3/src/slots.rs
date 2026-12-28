//! Two atomic NOR slots. The directory is reconstructed from the two
//! checksummed headers. No allocation, lookup by name or new mapping occurs
//! while accepting a chunk.

use alloc::{
    rc::{Rc, Weak},
    vec::Vec,
};
use core::cell::RefCell;
use mirui::core::storage::{
    Reader, Storage, StorageError as Error, StreamingStorage, WriteOutcome, Writer,
};
use mirui_live::wire::cobs::crc32;

pub const CAPACITY: usize = 128 * 1024;
pub(crate) const SECTOR: usize = 4096;
pub(crate) const PAGE: usize = 256;
const KEY_LEN: usize = 32;
const SEAL: usize = 56;
pub(crate) const HEADER: usize = SEAL + 4;

type Result<T> = core::result::Result<T, Error>;

/// Owns both data slots and their two disjoint metadata sectors. All offsets
/// are byte offsets within a slot. The driver checks writes by reading back.
pub(crate) trait Medium {
    type Mapping: AsRef<[u8]>;
    fn header(&mut self, slot: usize) -> Result<[u8; HEADER]>;
    // The deletion marker is in a different erase sector. Reuse erases the
    // header before the marker, so a torn erase cannot undo an unlink.
    fn retired(&mut self, slot: usize) -> Result<bool>;
    fn retire(&mut self, slot: usize) -> Result<()>;
    fn reset_header(&mut self, slot: usize) -> Result<()>;
    fn program_header(&mut self, slot: usize, offset: usize, bytes: &[u8]) -> Result<()>;
    fn erase_sector(&mut self, slot: usize, offset: usize) -> Result<()>;
    fn program(&mut self, slot: usize, offset: usize, bytes: &[u8]) -> Result<()>;
    fn map(&mut self, slot: usize, len: usize) -> Result<Self::Mapping>;
}

#[derive(Clone, Copy)]
struct Key {
    bytes: [u8; KEY_LEN],
    len: u8,
}

impl Key {
    fn new(name: &str) -> Result<Self> {
        let mut bytes = [0; KEY_LEN];
        bytes
            .get_mut(..name.len())
            .ok_or(Error::Capacity)?
            .copy_from_slice(name.as_bytes());
        Ok(Self {
            bytes,
            len: name.len() as u8,
        })
    }

    fn matches(&self, name: &[u8]) -> bool {
        self.as_bytes() == name
    }

    fn as_bytes(&self) -> &[u8] {
        &self.bytes[..usize::from(self.len)]
    }
}

#[derive(Clone, Copy)]
struct Record {
    key: Key,
    generation: u32,
    len: usize,
    crc: u32,
}

impl Record {
    fn encode(&self) -> [u8; SEAL] {
        let mut header = [0; SEAL];
        header[..4].copy_from_slice(b"MRST");
        header[4..8].copy_from_slice(&self.generation.to_le_bytes());
        header[8..12].copy_from_slice(&(self.len as u32).to_le_bytes());
        header[12..16].copy_from_slice(&self.crc.to_le_bytes());
        header[16] = self.key.len;
        header[20..52].copy_from_slice(&self.key.bytes);
        let checksum = crc32(&header[..52]);
        header[52..].copy_from_slice(&checksum.to_le_bytes());
        header
    }

    fn decode(header: &[u8; HEADER]) -> Option<Self> {
        let word = |i: usize| u32::from_le_bytes(header[i..i + 4].try_into().unwrap());
        let len = word(8) as usize;
        if &header[..4] != b"MRST"
            || word(SEAL) != 0
            || len > CAPACITY
            || word(52) != crc32(&header[..52])
        {
            return None;
        }
        let name = header[20..52].get(..usize::from(header[16]))?;
        Some(Self {
            key: Key::new(core::str::from_utf8(name).ok()?).ok()?,
            generation: word(4),
            len,
            crc: word(12),
        })
    }
}

struct Directory<M: Medium> {
    medium: M,
    records: [Option<Record>; 2],
    readers: [Weak<M::Mapping>; 2],
    writing: bool,
    next: usize,
}

impl<M: Medium> Directory<M> {
    fn lookup(&self, key: &[u8]) -> Option<usize> {
        (0..2)
            .filter(|&i| self.records[i].is_some_and(|r| r.key.matches(key)))
            .max_by_key(|&i| self.records[i].unwrap().generation)
    }

    fn spare(&self) -> Result<usize> {
        [self.next, 1 - self.next]
            .into_iter()
            .find(|&i| {
                self.readers[i].strong_count() == 0
                    && self.records[i].is_none_or(|r| self.lookup(r.key.as_bytes()) != Some(i))
            })
            .ok_or(Error::Unavailable)
    }

    fn snapshot(&mut self, slot: usize, len: usize) -> Result<Rc<M::Mapping>> {
        if let Some(mapping) = self.readers[slot].upgrade() {
            return Ok(mapping);
        }
        let mapping = Rc::new(self.medium.map(slot, len)?);
        self.readers[slot] = Rc::downgrade(&mapping);
        Ok(mapping)
    }
}

pub(crate) struct Slots<M: Medium>(Rc<RefCell<Directory<M>>>);

impl<M: Medium> Slots<M> {
    pub(crate) fn open(mut medium: M) -> Result<Self> {
        let mut records = [None, None];
        for (slot, record) in records.iter_mut().enumerate() {
            if !medium.retired(slot)?
                && let Some(value) = Record::decode(&medium.header(slot)?)
            {
                let bytes = medium.map(slot, value.len)?;
                if bytes.as_ref().len() == value.len && crc32(bytes.as_ref()) == value.crc {
                    *record = Some(value);
                }
            }
        }
        Ok(Self(Rc::new(RefCell::new(Directory {
            medium,
            records,
            readers: [Weak::new(), Weak::new()],
            writing: false,
            next: 0,
        }))))
    }
}

pub(crate) struct Snapshot<T> {
    mapping: Rc<T>,
    position: usize,
}

impl<T: AsRef<[u8]>> AsRef<[u8]> for Snapshot<T> {
    fn as_ref(&self) -> &[u8] {
        self.mapping.as_ref().as_ref()
    }
}

pub(crate) struct Pending<M: Medium> {
    dir: Rc<RefCell<Directory<M>>>,
    key: Key,
    slot: usize,
    offset: usize,
    page: [u8; PAGE],
    used: usize,
}

impl<M: Medium> Drop for Pending<M> {
    fn drop(&mut self) {
        self.dir.borrow_mut().writing = false;
    }
}

impl<M: Medium> Pending<M> {
    // A partial word is kept until the next write or the final 0xff pad.
    // Each physical word is programmed once between erases.
    fn drain(&mut self, last: bool) -> Result<()> {
        let mut dir = self.dir.borrow_mut();
        let medium = &mut dir.medium;
        let mut remaining = if last {
            self.used.next_multiple_of(4)
        } else {
            self.used & !3
        };
        let mut start = 0;
        while remaining > 0 {
            if self.offset.is_multiple_of(SECTOR) {
                medium.erase_sector(self.slot, self.offset)?;
            }
            let n = remaining.min(PAGE - self.offset % PAGE);
            medium.program(self.slot, self.offset, &self.page[start..start + n])?;
            self.offset += n;
            remaining -= n;
            start += n;
        }
        if start < self.used {
            self.page.copy_within(start..self.used, 0);
        }
        self.used = self.used.saturating_sub(start);
        self.page[self.used..].fill(0xff);
        Ok(())
    }
}

impl<M: Medium> StreamingStorage for Slots<M> {
    type Snapshot = Snapshot<M::Mapping>;
    type Pending = Pending<M>;

    fn reader(&self, key: &str) -> Result<Option<Reader<Self>>> {
        let mut dir = self.0.borrow_mut();
        let Some(i) = dir.lookup(key.as_bytes()) else {
            return Ok(None);
        };
        let len = dir.records[i].unwrap().len;
        Ok(Some(Reader::new(Snapshot {
            mapping: dir.snapshot(i, len)?,
            position: 0,
        })))
    }

    fn read_chunk(snapshot: &mut Self::Snapshot, dst: &mut [u8]) -> Result<usize> {
        let bytes = &snapshot.as_ref()[snapshot.position..];
        let n = bytes.len().min(dst.len());
        dst[..n].copy_from_slice(&bytes[..n]);
        snapshot.position += n;
        Ok(n)
    }

    fn writer(&mut self, key: &str) -> Result<Writer<Self>> {
        let key = Key::new(key)?;
        let mut dir = self.0.borrow_mut();
        if dir.writing {
            return Err(Error::Unavailable);
        }
        let slot = dir.spare()?;
        if dir.records[slot].is_some() {
            dir.medium.retire(slot)?;
        }
        dir.records[slot] = None;
        dir.medium.reset_header(slot)?;
        dir.writing = true;
        Ok(Writer::new(Pending {
            dir: self.0.clone(),
            key,
            slot,
            offset: 0,
            page: [0xff; PAGE],
            used: 0,
        }))
    }

    fn write_chunk(p: &mut Self::Pending, src: &[u8]) -> Result<usize> {
        if src.len() > CAPACITY - p.offset - p.used {
            return Err(Error::Capacity);
        }
        let n = (PAGE - p.used).min(src.len());
        p.page[p.used..p.used + n].copy_from_slice(&src[..n]);
        p.used += n;
        if p.used == PAGE {
            p.drain(false)?;
        }
        Ok(n)
    }

    fn flush(p: &mut Self::Pending) -> Result<()> {
        p.drain(false)
    }

    fn commit(mut p: Self::Pending) -> Result<WriteOutcome> {
        let len = p.offset + p.used;
        p.drain(true)?;
        let mut dir = p.dir.borrow_mut();
        let generation = dir
            .records
            .iter()
            .flatten()
            .map(|r| r.generation)
            .max()
            .unwrap_or(0)
            .checked_add(1)
            .ok_or(Error::Capacity)?;
        let crc = {
            let data = dir.medium.map(p.slot, len)?;
            if data.as_ref().len() != len {
                return Err(Error::InvalidData);
            }
            crc32(data.as_ref())
        };
        let record = Record {
            key: p.key,
            generation,
            len,
            crc,
        };
        dir.medium.program_header(p.slot, 0, &record.encode())?;
        // The seal is written last. A reset at any earlier word leaves the
        // previous generation as the only visible version of this key.
        dir.medium.program_header(p.slot, SEAL, &[0; 4])?;
        dir.records[p.slot] = Some(record);
        dir.next = 1 - p.slot;
        Ok(WriteOutcome::Written)
    }
}

impl<M: Medium> Storage for Slots<M> {
    fn read(&self, key: &str) -> Result<Option<Vec<u8>>> {
        let Some(reader) = self.reader(key)? else {
            return Ok(None);
        };
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(reader.as_ref().len())
            .map_err(|_| Error::Capacity)?;
        bytes.extend_from_slice(reader.as_ref());
        Ok(Some(bytes))
    }
    fn write(&mut self, key: &str, value: &[u8]) -> Result<WriteOutcome> {
        if self.0.borrow().writing {
            return Err(Error::Unavailable);
        }
        if self.reader(key)?.is_some_and(|r| r.as_ref() == value) {
            return Ok(WriteOutcome::Unchanged);
        }
        let mut w = self.writer(key)?;
        w.write_all(value)?;
        w.commit()
    }
    fn remove(&mut self, key: &str) -> Result<()> {
        let mut dir = self.0.borrow_mut();
        if dir.writing {
            return Err(Error::Unavailable);
        }
        let Some(current) = dir.lookup(key.as_bytes()) else {
            return Ok(());
        };
        // Retire any old generation first, so the current version can never
        // disappear only to reveal its predecessor after reboot.
        for i in [1 - current, current] {
            if dir.records[i].is_some_and(|r| r.key.matches(key.as_bytes())) {
                dir.medium.retire(i)?;
                dir.records[i] = None;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
