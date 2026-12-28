//! Board-specific NOR access. The only writable addresses are in the
//! validated Live partitions. A mapping owns its MMU entries until drop.

use crate::slots::{CAPACITY, HEADER, Medium, PAGE, SECTOR, Slots};
use esp_bootloader_esp_idf::partitions::{FlashStorage, read_partition_table};
use esp_hal::{
    flash::{Config, flash_mmu_drom_entries, flash_mmu_entry_offset},
    peripherals::FLASH,
};
use mirui::core::storage::{Storage, StorageError as Error, StreamingStorage};

const META: u32 = 0x3b0000;
const A: u32 = 0x3c0000;
const B: u32 = A + CAPACITY as u32;
const END: u32 = B + CAPACITY as u32;
const MMU_PAGE: u32 = 0x10000;
const DROM: u32 = 0x3c00_0000;
const SLOTS: [u32; 2] = [A, B];

type Result<T> = core::result::Result<T, Error>;

/// Open the two slots only on a board flashed with the matching partition
/// table. Missing, encrypted or already mapped partitions disable storage.
pub fn open(
    peripheral: FLASH<'static>,
) -> Result<impl Storage + StreamingStorage<Snapshot: AsRef<[u8]>>> {
    let mut flash =
        FlashStorage::new(peripheral, Config::default()).map_err(|_| Error::Unavailable)?;
    if flash.capacity() < END as usize || esp_hal::efuse::flash_encryption() {
        return Err(Error::Unavailable);
    }
    let expected = [
        ("nvs", 1, 2, 0x9000, 0x6000),
        ("phy_init", 1, 1, 0xf000, 0x1000),
        ("factory", 0, 0, 0x10000, META - 0x10000),
        ("live_meta", 0x40, 0x10, META, A - META),
        ("live_a", 0x40, 0x11, A, CAPACITY as u32),
        ("live_b", 0x40, 0x12, B, CAPACITY as u32),
    ];
    // Six entries plus the checksum. The bootloader crate validates the MD5.
    let mut buf = [0; 7 * 32];
    let table = read_partition_table(&mut flash, &mut buf).map_err(|_| Error::InvalidData)?;
    if table.len() != expected.len() {
        return Err(Error::InvalidData);
    }
    for (entry, (name, ty, sub, addr, len)) in table.iter().zip(expected) {
        if !entry.label().starts_with(name.as_bytes())
            || entry.label()[name.len()] != 0
            || (
                entry.raw_type(),
                entry.raw_subtype(),
                entry.offset(),
                entry.len(),
                entry.flags(),
            ) != (ty, sub, addr, len, 0)
        {
            return Err(Error::InvalidData);
        }
    }
    // Reserve the same virtual page numbers as the four physical data pages.
    // The C3 shares its IROM and DROM page table. Never displace another user.
    let entries = flash_mmu_drom_entries();
    if entries
        .clone()
        .any(|i| flash_mmu_entry_offset(i).is_some_and(|n| n >= META))
        || (A / MMU_PAGE..END / MMU_PAGE)
            .any(|i| !entries.contains(&i) || flash_mmu_entry_offset(i).is_some())
    {
        return Err(Error::Unavailable);
    }
    Slots::open(Board(flash))
}

struct Board(FlashStorage<'static>);

impl Board {
    fn read_word(&mut self, addr: u32) -> Result<u32> {
        let mut word = [0];
        self.0.read(addr, &mut word).map_err(|_| Error::Io)?;
        Ok(word[0])
    }

    fn erase(&mut self, addr: u32) -> Result<()> {
        if !(META..END).contains(&addr) || !addr.is_multiple_of(SECTOR as u32) || mapped(addr) {
            return Err(Error::Unavailable);
        }
        // SAFETY: the checked sector belongs to this driver, is outside
        // the running image, and has no mapped readers.
        unsafe { self.0.erase(addr, addr + SECTOR as u32) }.map_err(|_| Error::Io)
    }

    fn write(&mut self, addr: u32, bytes: &[u8]) -> Result<()> {
        if !(META..END).contains(&addr)
            || !addr.is_multiple_of(4)
            || bytes.len() > PAGE - (addr as usize % PAGE)
            || !bytes.len().is_multiple_of(4)
            || mapped(addr)
        {
            return Err(Error::Unavailable);
        }
        let mut words = [0u32; PAGE / 4];
        let data = &mut words[..bytes.len() / 4];
        for (dest, chunk) in data.iter_mut().zip(bytes.as_chunks::<4>().0) {
            *dest = u32::from_le_bytes(*chunk);
        }
        // SAFETY: one aligned program page in a validated, unmapped private
        // sector. The words are in DRAM even if the source was in flash.
        unsafe { self.0.write(addr, data) }.map_err(|_| Error::Io)?;
        self.0.read(addr, data).map_err(|_| Error::Io)?;
        if data
            .iter()
            .zip(bytes.as_chunks::<4>().0)
            .any(|(v, b)| v.to_le_bytes() != *b)
        {
            return Err(Error::Io);
        }
        Ok(())
    }
}

fn mapped(addr: u32) -> bool {
    let page = addr / MMU_PAGE * MMU_PAGE;
    flash_mmu_drom_entries().any(|i| flash_mmu_entry_offset(i) == Some(page))
}

fn metadata(slot: usize) -> u32 {
    META + slot as u32 * (2 * SECTOR as u32)
}

impl Medium for Board {
    type Mapping = Window;

    fn header(&mut self, slot: usize) -> Result<[u8; HEADER]> {
        let mut words = [0u32; HEADER / 4];
        self.0
            .read(metadata(slot), &mut words)
            .map_err(|_| Error::Io)?;
        let mut bytes = [0; HEADER];
        for (b, w) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(words) {
            *b = w.to_le_bytes();
        }
        Ok(bytes)
    }
    fn retired(&mut self, slot: usize) -> Result<bool> {
        Ok(self.read_word(metadata(slot) + SECTOR as u32)? != u32::MAX)
    }
    fn retire(&mut self, slot: usize) -> Result<()> {
        self.write(metadata(slot) + SECTOR as u32, &[0; 4])
    }
    fn reset_header(&mut self, slot: usize) -> Result<()> {
        self.erase(metadata(slot))?;
        if self.header(slot)? != [0xff; HEADER] {
            return Err(Error::Io);
        }
        if self.retired(slot)? {
            self.erase(metadata(slot) + SECTOR as u32)?;
            if self.retired(slot)? {
                return Err(Error::Io);
            }
        }
        Ok(())
    }
    fn program_header(&mut self, slot: usize, offset: usize, bytes: &[u8]) -> Result<()> {
        self.write(metadata(slot) + offset as u32, bytes)
    }
    fn erase_sector(&mut self, slot: usize, offset: usize) -> Result<()> {
        if offset >= CAPACITY {
            return Err(Error::Capacity);
        }
        self.erase(SLOTS[slot] + offset as u32)
    }
    fn program(&mut self, slot: usize, offset: usize, bytes: &[u8]) -> Result<()> {
        if offset >= CAPACITY {
            return Err(Error::Capacity);
        }
        self.write(SLOTS[slot] + offset as u32, bytes)
    }
    fn map(&mut self, slot: usize, len: usize) -> Result<Window> {
        if len > CAPACITY {
            return Err(Error::Capacity);
        }
        let start = SLOTS[slot] / MMU_PAGE;
        let entries = start..start + (len as u32).div_ceil(MMU_PAGE);
        critical_section::with(|_| {
            if entries.clone().any(|i| flash_mmu_entry_offset(i).is_some()) {
                return Err(Error::Unavailable);
            }
            for i in entries.clone() {
                entry(i).write(|w| {
                    // SAFETY: only pages 60..64 can be selected. The boot
                    // check and the check above both require vacant entries.
                    unsafe { w.paddr().bits(i as u8) };
                    w.invalid().clear_bit()
                });
                invalidate(i);
            }
            Ok(Window { entries, len })
        })
    }
}

fn entry(i: u32) -> &'static esp32c3::mmu_table::ENTRY {
    // SAFETY: only the four reserved DROM entries are accessed, serialized
    // with the HAL's other temporary mappings on this single-core target.
    unsafe { (&*esp32c3::MMU_TABLE::ptr()).entry(i as usize) }
}

fn invalidate(i: u32) {
    unsafe extern "C" {
        fn Cache_Invalidate_Addr(addr: u32, size: u32);
    }
    // SAFETY: aligned range in the C3 data window. As in esp-hal's C3
    // mapping guard, invalidate after mapping and before clearing the entry.
    unsafe {
        Cache_Invalidate_Addr(DROM + i * MMU_PAGE, MMU_PAGE);
    }
}

struct Window {
    entries: core::ops::Range<u32>,
    len: usize,
}

impl AsRef<[u8]> for Window {
    fn as_ref(&self) -> &[u8] {
        if self.len == 0 {
            return &[];
        }
        // SAFETY: the mapping owns these contiguous pages. The slot
        // allocator refuses to erase or reprogram them until its last
        // snapshot has dropped. No reference can outlive this guard.
        unsafe {
            core::slice::from_raw_parts(
                (DROM + self.entries.start * MMU_PAGE) as *const u8,
                self.len,
            )
        }
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        critical_section::with(|_| {
            for i in self.entries.clone() {
                invalidate(i);
                entry(i).write(|w| w.invalid().set_bit());
            }
        });
    }
}
