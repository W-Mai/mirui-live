//! Onboard 128 MB SPI NAND flash driver on `SPI2` implementing
//! [`mirui_live::device::ModulePinStore`] for standalone `.mirx` boot persistence.
//!
//! Hardware wiring verified against `esp-mosaico/esp-mosaico-bsp` (`esp_mosaico.h`):
//! - `SPI2` (Mode 0, 20 MHz)
//! - `CLK`  = `GPIO20`
//! - `D`    = `GPIO21` (MOSI / SIO0)
//! - `Q`    = `GPIO22` (MISO / SIO1)
//! - `CS`   = `GPIO23` (software chip-select)
//! - `HOLD` = `GPIO24` (pulled high)
//! - `WP`   = `GPIO25` (pulled high)

use alloc::collections::BTreeMap;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::cell::RefCell;

use esp_hal::{
    Blocking,
    delay::Delay,
    gpio::{Level, Output, OutputConfig},
    peripherals::{GPIO20, GPIO21, GPIO22, GPIO23, GPIO24, GPIO25, SPI2},
    spi::{
        Mode as SpiMode,
        master::{Config as SpiConfig, Spi},
    },
    time::Rate,
};
use mirui::core::storage::{Storage, StorageError, WriteOutcome};
use mirui_live::device::ModulePinStore;
use mirui_live::wire::{StatusCode, crc32};

const PAGE_BYTES: usize = 2048;
const PAGES_PER_BLOCK: u32 = 64;
const PIN_START_BLOCK: u32 = 16;
const PIN_END_BLOCK: u32 = 48; // 32 blocks (4 MiB reserved for <= 1 MiB pinned module + bad-block spares)
const KV_START_BLOCK: u32 = 48;
const KV_END_BLOCK: u32 = 80; // 32 blocks (two good blocks used for atomic A/B ping-pong KV persistence)
const MAX_PINNED_BYTES: usize = 1024 * 1024;
const MAX_KV_BLOB_BYTES: usize = (PAGES_PER_BLOCK as usize * PAGE_BYTES) - KV_HEADER_LEN;
const HEADER_MAGIC: [u8; 4] = *b"MRPN";
const KV_MAGIC: [u8; 4] = *b"MRKV";
const HEADER_VERSION: u32 = 1;
const HEADER_LEN: usize = 16;
const KV_HEADER_LEN: usize = 20;

// Standard SPI NAND opcodes (Winbond W25N01GV / GigaDevice GD5F1GQ5 / Micron / Dosilicon).
const CMD_RESET: u8 = 0xFF;
const CMD_READ_ID: u8 = 0x9F;
const CMD_GET_FEATURE: u8 = 0x0F;
const CMD_SET_FEATURE: u8 = 0x1F;
const CMD_WRITE_ENABLE: u8 = 0x06;
const CMD_BLOCK_ERASE: u8 = 0xD8;
const CMD_PROGRAM_LOAD: u8 = 0x02;
const CMD_PROGRAM_EXECUTE: u8 = 0x10;
const CMD_PAGE_READ: u8 = 0x13;
const CMD_READ_CACHE: u8 = 0x03;

const FEAT_PROTECTION: u8 = 0xA0;
const FEAT_CONFIG: u8 = 0xB0;
const FEAT_STATUS: u8 = 0xC0;

const STAT_OIP: u8 = 1 << 0;
const STAT_E_FAIL: u8 = 1 << 2;
const STAT_P_FAIL: u8 = 1 << 3;

pub struct Spi2Nand {
    spi: Spi<'static, Blocking>,
    cs: Output<'static>,
    _hold: Output<'static>,
    _wp: Output<'static>,
    jedec_id: u32,
    ready: bool,
}

impl Spi2Nand {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        spi2: SPI2<'static>,
        clk: GPIO20<'static>,
        d_mosi: GPIO21<'static>,
        q_miso: GPIO22<'static>,
        cs_pin: GPIO23<'static>,
        hold_pin: GPIO24<'static>,
        wp_pin: GPIO25<'static>,
    ) -> Self {
        let cs = Output::new(cs_pin, Level::High, OutputConfig::default());
        let hold = Output::new(hold_pin, Level::High, OutputConfig::default());
        let wp = Output::new(wp_pin, Level::High, OutputConfig::default());

        let spi = Spi::new(
            spi2,
            SpiConfig::default()
                .with_frequency(Rate::from_mhz(20))
                .with_mode(SpiMode::_0),
        )
        .expect("SPI2 NAND init")
        .with_sck(clk)
        .with_mosi(d_mosi)
        .with_miso(q_miso);

        let mut this = Self {
            spi,
            cs,
            _hold: hold,
            _wp: wp,
            jedec_id: 0,
            ready: false,
        };
        this.probe_and_init();
        this
    }

    pub fn jedec_id(&self) -> u32 {
        self.jedec_id
    }

    pub fn is_ready(&self) -> bool {
        self.ready
    }

    fn probe_and_init(&mut self) {
        let delay = Delay::new();
        self.cs.set_low();
        let _ = self.spi.write(&[CMD_RESET]);
        self.cs.set_high();
        delay.delay_millis(2);
        let _ = self.wait_ready(10_000);

        // Read JEDEC ID (cmd 0x9F + dummy byte + 3 ID bytes).
        let mut buf = [CMD_READ_ID, 0x00, 0x00, 0x00, 0x00];
        self.cs.set_low();
        let ok = self.spi.transfer(&mut buf).is_ok();
        self.cs.set_high();
        if !ok {
            return;
        }
        let id = (u32::from(buf[2]) << 16) | (u32::from(buf[3]) << 8) | u32::from(buf[4]);
        if buf[2] == 0x00 || buf[2] == 0xFF {
            return;
        }
        self.jedec_id = id;

        // Unlock all block-protection bits and enable internal ECC + continuous buffer read mode.
        let _ = self.set_feature(FEAT_PROTECTION, 0x00);
        if let Ok(cfg) = self.get_feature(FEAT_CONFIG) {
            let _ = self.set_feature(FEAT_CONFIG, cfg | 0x18); // ECC-E (bit 4) + BUF (bit 3)
        }
        self.ready = true;
    }

    fn get_feature(&mut self, addr: u8) -> Result<u8, ()> {
        let mut buf = [CMD_GET_FEATURE, addr, 0x00];
        self.cs.set_low();
        let res = self.spi.transfer(&mut buf);
        self.cs.set_high();
        res.map(|_| buf[2]).map_err(|_| ())
    }

    fn set_feature(&mut self, addr: u8, val: u8) -> Result<(), ()> {
        self.cs.set_low();
        let res = self.spi.write(&[CMD_SET_FEATURE, addr, val]);
        self.cs.set_high();
        res.map_err(|_| ())
    }

    fn wait_ready(&mut self, timeout_us: u32) -> Result<u8, ()> {
        let delay = Delay::new();
        let mut elapsed = 0u32;
        while elapsed <= timeout_us {
            let st = self.get_feature(FEAT_STATUS)?;
            if (st & STAT_OIP) == 0 {
                return Ok(st);
            }
            delay.delay_micros(50);
            elapsed = elapsed.saturating_add(50);
        }
        Err(())
    }

    fn write_enable(&mut self) -> Result<(), ()> {
        self.cs.set_low();
        let res = self.spi.write(&[CMD_WRITE_ENABLE]);
        self.cs.set_high();
        res.map_err(|_| ())
    }

    fn page_to_cache(&mut self, page_addr: u32) -> Result<u8, ()> {
        let cmd = [
            CMD_PAGE_READ,
            ((page_addr >> 16) & 0xFF) as u8,
            ((page_addr >> 8) & 0xFF) as u8,
            (page_addr & 0xFF) as u8,
        ];
        self.cs.set_low();
        let res = self.spi.write(&cmd);
        self.cs.set_high();
        res.map_err(|_| ())?;
        self.wait_ready(5_000)
    }

    fn read_cache(&mut self, col: u16, dst: &mut [u8]) -> Result<(), ()> {
        // Standard 0x03 Read From Cache: cmd + 16-bit column + 1 dummy byte.
        let hdr = [CMD_READ_CACHE, (col >> 8) as u8, (col & 0xFF) as u8, 0x00];
        self.cs.set_low();
        let ok = self.spi.write(&hdr).is_ok() && self.spi.read(dst).is_ok();
        self.cs.set_high();
        if ok { Ok(()) } else { Err(()) }
    }

    fn is_block_good(&mut self, block: u32) -> bool {
        let page = block * PAGES_PER_BLOCK;
        if self.page_to_cache(page).is_err() {
            return false;
        }
        let mut oob = [0u8; 2];
        if self.read_cache(PAGE_BYTES as u16, &mut oob).is_err() {
            return false;
        }
        oob[0] == 0xFF
    }

    fn erase_block(&mut self, block: u32) -> Result<(), ()> {
        let page = block * PAGES_PER_BLOCK;
        self.write_enable()?;
        let cmd = [
            CMD_BLOCK_ERASE,
            ((page >> 16) & 0xFF) as u8,
            ((page >> 8) & 0xFF) as u8,
            (page & 0xFF) as u8,
        ];
        self.cs.set_low();
        let res = self.spi.write(&cmd);
        self.cs.set_high();
        res.map_err(|_| ())?;
        let st = self.wait_ready(20_000)?;
        if (st & STAT_E_FAIL) != 0 {
            return Err(());
        }
        Ok(())
    }

    fn program_page(&mut self, page_addr: u32, data: &[u8; PAGE_BYTES]) -> Result<(), ()> {
        self.write_enable()?;
        let load_hdr = [CMD_PROGRAM_LOAD, 0x00, 0x00];
        self.cs.set_low();
        let ok = self.spi.write(&load_hdr).is_ok() && self.spi.write(data).is_ok();
        self.cs.set_high();
        if !ok {
            return Err(());
        }
        let exec = [
            CMD_PROGRAM_EXECUTE,
            ((page_addr >> 16) & 0xFF) as u8,
            ((page_addr >> 8) & 0xFF) as u8,
            (page_addr & 0xFF) as u8,
        ];
        self.cs.set_low();
        let res = self.spi.write(&exec);
        self.cs.set_high();
        res.map_err(|_| ())?;
        let st = self.wait_ready(10_000)?;
        if (st & STAT_P_FAIL) != 0 {
            return Err(());
        }
        Ok(())
    }

    fn collect_good_blocks_in(
        &mut self,
        start: u32,
        end: u32,
        needed: usize,
    ) -> Result<Vec<u32>, StatusCode> {
        let mut blocks = Vec::with_capacity(needed);
        for blk in start..end {
            if self.is_block_good(blk) {
                blocks.push(blk);
                if blocks.len() == needed {
                    return Ok(blocks);
                }
            }
        }
        Err(StatusCode::OutOfMemory)
    }

    fn collect_good_blocks(&mut self, needed: usize) -> Result<Vec<u32>, StatusCode> {
        self.collect_good_blocks_in(PIN_START_BLOCK, PIN_END_BLOCK, needed)
    }

    fn read_page(&mut self, page_addr: u32, dst: &mut [u8; PAGE_BYTES]) -> Result<(), ()> {
        self.page_to_cache(page_addr)?;
        self.read_cache(0, dst)
    }

    fn read_kv_slot(&mut self, block: u32) -> Option<(u32, Vec<u8>)> {
        let mut page_buf = [0u8; PAGE_BYTES];
        self.read_page(block * PAGES_PER_BLOCK, &mut page_buf)
            .ok()?;
        if page_buf[0..4] != KV_MAGIC {
            return None;
        }
        let version = u32::from_le_bytes([page_buf[4], page_buf[5], page_buf[6], page_buf[7]]);
        let gen_id = u32::from_le_bytes([page_buf[8], page_buf[9], page_buf[10], page_buf[11]]);
        let len =
            u32::from_le_bytes([page_buf[12], page_buf[13], page_buf[14], page_buf[15]]) as usize;
        let expected_crc =
            u32::from_le_bytes([page_buf[16], page_buf[17], page_buf[18], page_buf[19]]);
        if version != HEADER_VERSION || len > MAX_KV_BLOB_BYTES {
            return None;
        }
        let total_pages = (KV_HEADER_LEN + len).div_ceil(PAGE_BYTES);
        let mut out = vec![0u8; len];
        let mut cursor = 0usize;
        for page_idx in 0..total_pages {
            let src_off = if page_idx == 0 {
                KV_HEADER_LEN
            } else {
                self.read_page(block * PAGES_PER_BLOCK + page_idx as u32, &mut page_buf)
                    .ok()?;
                0
            };
            let take = (len - cursor).min(PAGE_BYTES - src_off);
            out[cursor..cursor + take].copy_from_slice(&page_buf[src_off..src_off + take]);
            cursor += take;
        }
        if crc32(&out) != expected_crc {
            return None;
        }
        Some((gen_id, out))
    }

    fn write_kv_slot(&mut self, block: u32, gen_id: u32, payload: &[u8]) -> Result<(), ()> {
        if payload.len() > MAX_KV_BLOB_BYTES {
            return Err(());
        }
        self.erase_block(block)?;
        let checksum = crc32(payload);
        let mut hdr = [0u8; KV_HEADER_LEN];
        hdr[0..4].copy_from_slice(&KV_MAGIC);
        hdr[4..8].copy_from_slice(&HEADER_VERSION.to_le_bytes());
        hdr[8..12].copy_from_slice(&gen_id.to_le_bytes());
        hdr[12..16].copy_from_slice(&(payload.len() as u32).to_le_bytes());
        hdr[16..20].copy_from_slice(&checksum.to_le_bytes());

        let total_pages = (KV_HEADER_LEN + payload.len()).div_ceil(PAGE_BYTES);
        let mut page_buf = [0xFFu8; PAGE_BYTES];
        let mut cursor = 0usize;
        for page_idx in 0..total_pages {
            page_buf.fill(0xFF);
            let mut dst_off = 0usize;
            if page_idx == 0 {
                page_buf[..KV_HEADER_LEN].copy_from_slice(&hdr);
                dst_off = KV_HEADER_LEN;
            }
            let take = (payload.len() - cursor).min(PAGE_BYTES - dst_off);
            if take > 0 {
                page_buf[dst_off..dst_off + take].copy_from_slice(&payload[cursor..cursor + take]);
                cursor += take;
            }
            self.program_page(block * PAGES_PER_BLOCK + page_idx as u32, &page_buf)?;
        }
        Ok(())
    }
}

/// Shared handle allowing `LiveHost`'s [`ModulePinStore`] and `mirui`'s [`PersistencePlugin`]
/// to safely partition the single onboard 128 MB SPI NAND chip without pin conflicts.
pub type SharedNand = Rc<RefCell<Spi2Nand>>;

/// [`ModulePinStore`] view over a [`SharedNand`] (blocks `16..48`).
#[derive(Clone)]
pub struct NandPinStore(pub SharedNand);

impl ModulePinStore for NandPinStore {
    fn save_pinned(&mut self, mirx_bytes: &[u8]) -> Result<(), StatusCode> {
        self.0.borrow_mut().save_pinned(mirx_bytes)
    }
    fn clear_pinned(&mut self) -> Result<(), StatusCode> {
        self.0.borrow_mut().clear_pinned()
    }
    fn load_pinned(&mut self) -> Result<Option<Vec<u8>>, StatusCode> {
        self.0.borrow_mut().load_pinned()
    }
}

struct KvState {
    nand: SharedNand,
    slots: Option<[u32; 2]>,
    active_slot: usize,
    generation: u32,
    map: BTreeMap<String, Vec<u8>>,
}

/// Power-loss-safe A/B ping-pong [`Storage`] backed by onboard 128 MB SPI NAND (blocks `48..80`)
/// with CRC32 verification and in-RAM exact write deduplication to minimize flash wear.
#[derive(Clone)]
pub struct NandKvStorage(Rc<RefCell<KvState>>);

impl NandKvStorage {
    pub fn open(nand: SharedNand) -> Self {
        let mut map = BTreeMap::new();
        let mut active_slot = 0usize;
        let mut generation = 0u32;
        let slots = {
            let mut n = nand.borrow_mut();
            if n.is_ready() {
                n.collect_good_blocks_in(KV_START_BLOCK, KV_END_BLOCK, 2)
                    .ok()
                    .map(|v| [v[0], v[1]])
            } else {
                None
            }
        };
        if let Some(pair) = slots {
            let mut n = nand.borrow_mut();
            let a = n.read_kv_slot(pair[0]);
            let b = n.read_kv_slot(pair[1]);
            let winner = match (a, b) {
                (Some((ga, ba)), Some((gb, bb))) => {
                    if gb >= ga {
                        active_slot = 1;
                        generation = gb;
                        Some(bb)
                    } else {
                        active_slot = 0;
                        generation = ga;
                        Some(ba)
                    }
                }
                (Some((ga, ba)), None) => {
                    active_slot = 0;
                    generation = ga;
                    Some(ba)
                }
                (None, Some((gb, bb))) => {
                    active_slot = 1;
                    generation = gb;
                    Some(bb)
                }
                (None, None) => None,
            };
            if let Some(blob) = winner {
                decode_kv_map(&blob, &mut map);
            }
        }
        Self(Rc::new(RefCell::new(KvState {
            nand,
            slots,
            active_slot,
            generation,
            map,
        })))
    }

    fn flush_locked(st: &mut KvState) -> Result<(), StorageError> {
        let Some(slots) = st.slots else {
            return Ok(());
        };
        let encoded = encode_kv_map(&st.map)?;
        let next_slot = 1 - st.active_slot;
        let next_gen = st.generation.wrapping_add(1).max(1);
        st.nand
            .borrow_mut()
            .write_kv_slot(slots[next_slot], next_gen, &encoded)
            .map_err(|_| StorageError::Io)?;
        st.active_slot = next_slot;
        st.generation = next_gen;
        Ok(())
    }
}

impl Storage for NandKvStorage {
    fn read(&self, key: &str) -> Result<Option<Vec<u8>>, StorageError> {
        Ok(self.0.borrow().map.get(key).cloned())
    }

    fn write(&mut self, key: &str, value: &[u8]) -> Result<WriteOutcome, StorageError> {
        let mut st = self.0.borrow_mut();
        if st.map.get(key).is_some_and(|cur| cur.as_slice() == value) {
            return Ok(WriteOutcome::Unchanged);
        }
        let prev = st.map.insert(String::from(key), value.to_vec());
        if let Err(err) = Self::flush_locked(&mut st) {
            match prev {
                Some(old) => {
                    st.map.insert(String::from(key), old);
                }
                None => {
                    st.map.remove(key);
                }
            }
            return Err(err);
        }
        Ok(WriteOutcome::Written)
    }

    fn remove(&mut self, key: &str) -> Result<(), StorageError> {
        let mut st = self.0.borrow_mut();
        let Some(prev) = st.map.remove(key) else {
            return Ok(());
        };
        if let Err(err) = Self::flush_locked(&mut st) {
            st.map.insert(String::from(key), prev);
            return Err(err);
        }
        Ok(())
    }
}

fn encode_kv_map(map: &BTreeMap<String, Vec<u8>>) -> Result<Vec<u8>, StorageError> {
    let mut out = Vec::new();
    let count = u32::try_from(map.len()).map_err(|_| StorageError::Capacity)?;
    out.extend_from_slice(&count.to_le_bytes());
    for (k, v) in map {
        let kb = k.as_bytes();
        let klen = u16::try_from(kb.len()).map_err(|_| StorageError::Capacity)?;
        let vlen = u32::try_from(v.len()).map_err(|_| StorageError::Capacity)?;
        let needed = out.len().saturating_add(2 + kb.len() + 4 + v.len());
        if needed > MAX_KV_BLOB_BYTES {
            return Err(StorageError::Capacity);
        }
        out.extend_from_slice(&klen.to_le_bytes());
        out.extend_from_slice(kb);
        out.extend_from_slice(&vlen.to_le_bytes());
        out.extend_from_slice(v);
    }
    Ok(out)
}

fn decode_kv_map(blob: &[u8], out: &mut BTreeMap<String, Vec<u8>>) {
    if blob.len() < 4 {
        return;
    }
    let count = u32::from_le_bytes([blob[0], blob[1], blob[2], blob[3]]) as usize;
    let mut pos = 4usize;
    for _ in 0..count {
        if pos + 2 > blob.len() {
            break;
        }
        let klen = u16::from_le_bytes([blob[pos], blob[pos + 1]]) as usize;
        pos += 2;
        if pos + klen + 4 > blob.len() {
            break;
        }
        let Ok(key) = core::str::from_utf8(&blob[pos..pos + klen]) else {
            break;
        };
        pos += klen;
        let vlen =
            u32::from_le_bytes([blob[pos], blob[pos + 1], blob[pos + 2], blob[pos + 3]]) as usize;
        pos += 4;
        if pos + vlen > blob.len() {
            break;
        }
        out.insert(String::from(key), blob[pos..pos + vlen].to_vec());
        pos += vlen;
    }
}

impl ModulePinStore for Spi2Nand {
    fn save_pinned(&mut self, mirx_bytes: &[u8]) -> Result<(), StatusCode> {
        if !self.ready {
            return Err(StatusCode::Unsupported);
        }
        if mirx_bytes.is_empty() || mirx_bytes.len() > MAX_PINNED_BYTES {
            return Err(StatusCode::TooLarge);
        }

        let total_bytes = HEADER_LEN + mirx_bytes.len();
        let total_pages = total_bytes.div_ceil(PAGE_BYTES);
        let needed_blocks = total_pages.div_ceil(PAGES_PER_BLOCK as usize);
        let blocks = self.collect_good_blocks(needed_blocks)?;

        for &blk in &blocks {
            self.erase_block(blk)
                .map_err(|_| StatusCode::StorageError)?;
        }

        let checksum = crc32(mirx_bytes);
        let mut header = [0u8; HEADER_LEN];
        header[0..4].copy_from_slice(&HEADER_MAGIC);
        header[4..8].copy_from_slice(&HEADER_VERSION.to_le_bytes());
        header[8..12].copy_from_slice(&(mirx_bytes.len() as u32).to_le_bytes());
        header[12..16].copy_from_slice(&checksum.to_le_bytes());

        let mut page_buf = [0xFFu8; PAGE_BYTES];
        let mut cursor = 0usize;
        for page_idx in 0..total_pages {
            page_buf.fill(0xFF);
            let mut dst_off = 0usize;
            if page_idx == 0 {
                page_buf[..HEADER_LEN].copy_from_slice(&header);
                dst_off = HEADER_LEN;
            }
            let take = (mirx_bytes.len() - cursor).min(PAGE_BYTES - dst_off);
            if take > 0 {
                page_buf[dst_off..dst_off + take]
                    .copy_from_slice(&mirx_bytes[cursor..cursor + take]);
                cursor += take;
            }
            let blk = blocks[page_idx / PAGES_PER_BLOCK as usize];
            let page_in_blk = (page_idx % PAGES_PER_BLOCK as usize) as u32;
            self.program_page(blk * PAGES_PER_BLOCK + page_in_blk, &page_buf)
                .map_err(|_| StatusCode::StorageError)?;
        }

        // Read back page 0 header to confirm persistence before acknowledging host.
        let mut verify = [0u8; PAGE_BYTES];
        self.read_page(blocks[0] * PAGES_PER_BLOCK, &mut verify)
            .map_err(|_| StatusCode::StorageError)?;
        if verify[..HEADER_LEN] != header {
            return Err(StatusCode::StorageError);
        }
        Ok(())
    }

    fn clear_pinned(&mut self) -> Result<(), StatusCode> {
        if !self.ready {
            return Err(StatusCode::Unsupported);
        }
        let blocks = self.collect_good_blocks(1)?;
        self.erase_block(blocks[0])
            .map_err(|_| StatusCode::StorageError)
    }

    fn load_pinned(&mut self) -> Result<Option<Vec<u8>>, StatusCode> {
        if !self.ready {
            return Ok(None);
        }
        let first = match self.collect_good_blocks(1) {
            Ok(b) => b[0],
            Err(_) => return Ok(None),
        };
        let mut page_buf = [0u8; PAGE_BYTES];
        if self
            .read_page(first * PAGES_PER_BLOCK, &mut page_buf)
            .is_err()
        {
            return Ok(None);
        }
        if page_buf[0..4] != HEADER_MAGIC {
            return Ok(None);
        }
        let version = u32::from_le_bytes([page_buf[4], page_buf[5], page_buf[6], page_buf[7]]);
        let len =
            u32::from_le_bytes([page_buf[8], page_buf[9], page_buf[10], page_buf[11]]) as usize;
        let expected_crc =
            u32::from_le_bytes([page_buf[12], page_buf[13], page_buf[14], page_buf[15]]);
        if version != HEADER_VERSION || len == 0 || len > MAX_PINNED_BYTES {
            return Ok(None);
        }

        let total_pages = (HEADER_LEN + len).div_ceil(PAGE_BYTES);
        let needed_blocks = total_pages.div_ceil(PAGES_PER_BLOCK as usize);
        let blocks = match self.collect_good_blocks(needed_blocks) {
            Ok(b) => b,
            Err(_) => return Ok(None),
        };

        let mut out = vec![0u8; len];
        let mut cursor = 0usize;
        for page_idx in 0..total_pages {
            let src_off = if page_idx == 0 {
                HEADER_LEN
            } else {
                let blk = blocks[page_idx / PAGES_PER_BLOCK as usize];
                let page_in_blk = (page_idx % PAGES_PER_BLOCK as usize) as u32;
                if self
                    .read_page(blk * PAGES_PER_BLOCK + page_in_blk, &mut page_buf)
                    .is_err()
                {
                    return Ok(None);
                }
                0
            };
            let take = (len - cursor).min(PAGE_BYTES - src_off);
            out[cursor..cursor + take].copy_from_slice(&page_buf[src_off..src_off + take]);
            cursor += take;
        }

        if crc32(&out) != expected_crc {
            return Ok(None);
        }
        Ok(Some(out))
    }
}
