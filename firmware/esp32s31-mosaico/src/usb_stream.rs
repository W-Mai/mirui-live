//! Preemptive High-Speed USB-OTG CDC-ACM byte stream for `mirui-live` `CobsLink`
//! with built-in zero-button ROM download mode trigger (`\x00MIRUI_BOOT\x00`).

use core::cell::RefCell;

use critical_section::Mutex;
use embassy_futures::{
    join::join,
    select::{Either, select},
};
use embassy_sync::{blocking_mutex::raw::CriticalSectionRawMutex, signal::Signal};
use embassy_time::{Duration, Timer};
use embassy_usb::{
    Builder,
    class::cdc_acm::device::{CdcAcmClass, Config as CdcAcmConfig, State},
};
use esp_hal::{
    interrupt::Priority,
    peripherals::{FROM_CPU_INTR2, USB_HS},
    usb::otg::{
        Usb,
        embassy_usb_device::{Config as OtgConfig, Driver},
    },
};
use esp_rtos::embassy::InterruptExecutor;
use mirui_live::wire::ByteStream;
use static_cell::StaticCell;

const LP_SYS_SYS_CTRL_ADDR: usize = 0x2070_0008;
const FORCE_DOWNLOAD_BOOT_BIT: u32 = 1 << 2;

/// Unframed out-of-band magic sequence to reboot into ROM download mode without buttons.
/// Cannot collide with valid `mirui-live` COBS frames (delimited by `0x00` with CRC32).
const BOOT_MAGIC: &[u8] = b"\x00MIRUI_BOOT\x00";

pub fn clear_download_boot_flag() {
    let reg = LP_SYS_SYS_CTRL_ADDR as *mut u32;
    unsafe {
        let val = reg.read_volatile();
        if (val & FORCE_DOWNLOAD_BOOT_BIT) != 0 {
            reg.write_volatile(val & !FORCE_DOWNLOAD_BOOT_BIT);
        }
    }
}

pub fn reboot_to_bootloader() -> ! {
    let reg = LP_SYS_SYS_CTRL_ADDR as *mut u32;
    unsafe {
        let val = reg.read_volatile();
        reg.write_volatile(val | FORCE_DOWNLOAD_BOOT_BIT);
    }
    esp_hal::system::software_reset()
}

struct ByteRing<const N: usize> {
    buf: [u8; N],
    head: usize,
    tail: usize,
    len: usize,
}

impl<const N: usize> ByteRing<N> {
    const fn new() -> Self {
        Self {
            buf: [0; N],
            head: 0,
            tail: 0,
            len: 0,
        }
    }

    fn push_slice(&mut self, data: &[u8]) -> usize {
        let avail = N - self.len;
        let n = data.len().min(avail);
        for &b in &data[..n] {
            self.buf[self.head] = b;
            self.head = (self.head + 1) % N;
        }
        self.len += n;
        n
    }

    fn pop_slice(&mut self, out: &mut [u8]) -> usize {
        let n = out.len().min(self.len);
        for slot in &mut out[..n] {
            *slot = self.buf[self.tail];
            self.tail = (self.tail + 1) % N;
        }
        self.len -= n;
        n
    }

    fn clear(&mut self) {
        self.head = 0;
        self.tail = 0;
        self.len = 0;
    }

    fn is_empty(&self) -> bool {
        self.len == 0
    }
}

static RX_RING: Mutex<RefCell<ByteRing<16384>>> = Mutex::new(RefCell::new(ByteRing::new()));
static TX_RING: Mutex<RefCell<ByteRing<4096>>> = Mutex::new(RefCell::new(ByteRing::new()));
static USB_ONLINE: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
static TX_WAKE: Signal<CriticalSectionRawMutex, ()> = Signal::new();

pub fn is_usb_online() -> bool {
    USB_ONLINE.load(core::sync::atomic::Ordering::Acquire)
}

/// Non-blocking `ByteStream` view into the interrupt-driven High-Speed USB-OTG CDC-ACM buffers.
pub struct UsbHsStream;

impl ByteStream for UsbHsStream {
    type Error = ();

    fn read_nonblocking(&mut self, buf: &mut [u8]) -> Result<usize, ()> {
        Ok(critical_section::with(|cs| {
            RX_RING.borrow(cs).borrow_mut().pop_slice(buf)
        }))
    }

    fn write_nonblocking(&mut self, data: &[u8]) -> Result<usize, ()> {
        if data.is_empty() {
            return Ok(0);
        }
        // Drop periodic telemetry cleanly while no host is connected so reconnects
        // start with fresh state instead of replaying stale queued frames.
        if !USB_ONLINE.load(core::sync::atomic::Ordering::Relaxed) {
            return Ok(data.len());
        }
        let n = critical_section::with(|cs| TX_RING.borrow(cs).borrow_mut().push_slice(data));
        if n > 0 {
            TX_WAKE.signal(());
        }
        Ok(n)
    }

    fn flush(&mut self) -> Result<(), ()> {
        TX_WAKE.signal(());
        Ok(())
    }
}

/// Start the High-Speed USB-OTG CDC-ACM device on `FROM_CPU_INTR2` (`Priority3`) and return
/// a `ByteStream` handle for `mirui_live::wire::CobsLink`.
pub fn start_usb_live_stream(swi: FROM_CPU_INTR2<'static>, usb_hs: USB_HS<'static>) -> UsbHsStream {
    static EXECUTOR: StaticCell<InterruptExecutor<2>> = StaticCell::new();
    let executor = EXECUTOR.init(InterruptExecutor::new(swi));
    let spawner = executor.start(Priority::Priority3);
    spawner.spawn(usb_live_task(usb_hs).expect("usb_live_task spawn"));
    UsbHsStream
}

#[embassy_executor::task]
async fn usb_live_task(usb_hs: USB_HS<'static>) {
    let usb = Usb::new_hs(usb_hs);
    let mut ep_out_buffer = [0u8; 1024];
    let driver = Driver::new(usb, &mut ep_out_buffer, OtgConfig::default());

    let mut cfg = embassy_usb::Config::new(0x303A, 0x3032);
    cfg.max_packet_size_0 = 64;
    cfg.manufacturer = Some("mirui");
    cfg.product = Some("mirui-live ESP-Mosaico");
    cfg.serial_number = Some("MIRUI-LIVE-S31");

    let mut config_descriptor = [0u8; 256];
    let mut bos_descriptor = [0u8; 256];
    let mut control_buf = [0u8; 64];
    let mut state = State::new();

    let mut builder = Builder::new(
        driver,
        cfg,
        &mut config_descriptor,
        &mut bos_descriptor,
        &mut [],
        &mut control_buf,
    );

    let mut class = CdcAcmClass::new(&mut builder, &mut state, CdcAcmConfig::new());
    let mut usb_dev = builder.build();

    let usb_fut = usb_dev.run();
    let io_fut = async {
        loop {
            USB_ONLINE.store(false, core::sync::atomic::Ordering::Release);
            class.wait_connection().await;
            critical_section::with(|cs| {
                TX_RING.borrow(cs).borrow_mut().clear();
            });
            USB_ONLINE.store(true, core::sync::atomic::Ordering::Release);
            let _ = pump_stream(&mut class).await;
            USB_ONLINE.store(false, core::sync::atomic::Ordering::Release);
        }
    };

    join(usb_fut, io_fut).await;
}

async fn pump_stream<'d>(
    class: &mut CdcAcmClass<'d, Driver<'d>>,
) -> Result<(), embassy_usb::driver::EndpointError> {
    let mut rx_buf = [0u8; 512];
    let mut tx_buf = [0u8; 511];
    let mut magic_idx = 0usize;

    loop {
        // First drain any already-queued TX bytes before awaiting.
        // Strictly below the negotiated bulk MPS (511 B at HS, 63 B at FS) so every
        // transfer is a short packet (never needs a ZLP and never hits BufferOverflow
        // when connected through a Full-Speed link or hub).
        let max_tx = usize::from(class.max_packet_size())
            .saturating_sub(1)
            .clamp(1, tx_buf.len());
        loop {
            let n = critical_section::with(|cs| {
                TX_RING
                    .borrow(cs)
                    .borrow_mut()
                    .pop_slice(&mut tx_buf[..max_tx])
            });
            if n == 0 {
                break;
            }
            class.write_packet(&tx_buf[..n]).await?;
        }

        match select(class.read_packet(&mut rx_buf), TX_WAKE.wait()).await {
            Either::First(res) => {
                let n = res?;
                let slice = &rx_buf[..n];
                // Scan for zero-button ROM download mode trigger `\x00MIRUI_BOOT\x00`.
                for &b in slice {
                    if b == BOOT_MAGIC[magic_idx] {
                        magic_idx += 1;
                        if magic_idx == BOOT_MAGIC.len() {
                            Timer::after(Duration::from_millis(20)).await;
                            reboot_to_bootloader();
                        }
                    } else if b == BOOT_MAGIC[0] {
                        magic_idx = 1;
                    } else {
                        magic_idx = 0;
                    }
                }
                critical_section::with(|cs| {
                    let _ = RX_RING.borrow(cs).borrow_mut().push_slice(slice);
                });
            }
            Either::Second(()) => {
                // TX_WAKE signaled; top of loop drains TX_RING.
                let empty = critical_section::with(|cs| TX_RING.borrow(cs).borrow().is_empty());
                if empty {
                    continue;
                }
            }
        }
    }
}
