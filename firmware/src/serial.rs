use esp_hal::Blocking;
use esp_hal::time::Duration;
use esp_hal::usb::usb_serial_jtag::{Config, TxConfig, UsbSerialJtag};
use mirui_live::wire::ByteStream;

/// Non-blocking [`ByteStream`] adapter over the ESP32-C3 built-in USB-Serial-JTAG CDC.
///
/// Swap this 35-line adapter for UART, BLE NUS, TCP, or SPI without touching any
/// protocol or UI code.
pub struct UsbSerialStream<'d> {
    usj: UsbSerialJtag<'d, Blocking>,
}

impl<'d> UsbSerialStream<'d> {
    pub fn new(
        usb_device: esp_hal::peripherals::USB_DEVICE<'d>,
        dp: esp_hal::peripherals::GPIO19<'d>,
        dm: esp_hal::peripherals::GPIO18<'d>,
    ) -> Self {
        let cfg =
            Config::default().with_tx(TxConfig::default().with_timeout(Duration::from_millis(12)));
        let usj = UsbSerialJtag::new(usb_device, dp, dm, cfg).expect("init usb_serial_jtag");
        Self { usj }
    }
}

impl ByteStream for UsbSerialStream<'_> {
    type Error = ();

    fn read_nonblocking(&mut self, buf: &mut [u8]) -> Result<usize, ()> {
        Ok(self.usj.read_buffered(buf).unwrap_or(0))
    }

    fn write_nonblocking(&mut self, data: &[u8]) -> Result<usize, ()> {
        match self.usj.write(data) {
            Ok(n) => Ok(n),
            Err(_) => Ok(0),
        }
    }

    fn flush(&mut self) -> Result<(), ()> {
        let _ = self.usj.flush();
        Ok(())
    }
}
