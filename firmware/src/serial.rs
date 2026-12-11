use esp_hal::Blocking;
use esp_hal::time::Duration;
use esp_hal::usb::usb_serial_jtag::{Config, TxConfig, UsbSerialJtag};
use mirui_live_protocol::{
    MAX_DECODED_FRAME, MAX_ENCODED_FRAME, cobs_decode_frame, cobs_encode_frame,
};

pub struct LiveSerial<'d> {
    usj: UsbSerialJtag<'d, Blocking>,
    rx_raw: [u8; MAX_ENCODED_FRAME],
    rx_len: usize,
    rx_overflow: bool,
    scratch: [u8; 64],
    scratch_pos: usize,
    scratch_len: usize,
}

impl<'d> LiveSerial<'d> {
    pub fn new(
        usb_device: esp_hal::peripherals::USB_DEVICE<'d>,
        dp: esp_hal::peripherals::GPIO19<'d>,
        dm: esp_hal::peripherals::GPIO18<'d>,
    ) -> Self {
        let cfg =
            Config::default().with_tx(TxConfig::default().with_timeout(Duration::from_millis(12)));
        let usj = UsbSerialJtag::new(usb_device, dp, dm, cfg).expect("init usb_serial_jtag");
        Self {
            usj,
            rx_raw: [0u8; MAX_ENCODED_FRAME],
            rx_len: 0,
            rx_overflow: false,
            scratch: [0u8; 64],
            scratch_pos: 0,
            scratch_len: 0,
        }
    }

    /// Non-blocking poll for one complete COBS+CRC16 frame.
    pub fn poll_frame<'a>(
        &mut self,
        decoded_buf: &'a mut [u8; MAX_DECODED_FRAME],
    ) -> Option<(u8, &'a [u8])> {
        loop {
            if self.scratch_pos >= self.scratch_len {
                self.scratch_pos = 0;
                self.scratch_len = self.usj.read_buffered(&mut self.scratch).unwrap_or(0);
                if self.scratch_len == 0 {
                    return None;
                }
            }

            while self.scratch_pos < self.scratch_len {
                let b = self.scratch[self.scratch_pos];
                self.scratch_pos += 1;

                if b == 0x00 {
                    let len = self.rx_len;
                    let overflow = self.rx_overflow;
                    self.rx_len = 0;
                    self.rx_overflow = false;
                    if !overflow && len > 0 {
                        if let Some((msg_type, payload)) =
                            cobs_decode_frame(&self.rx_raw[..len], decoded_buf)
                        {
                            // Re-borrow slice with 'a via index length
                            let payload_len = payload.len();
                            return Some((msg_type, &decoded_buf[1..1 + payload_len]));
                        }
                    }
                } else if !self.rx_overflow {
                    if self.rx_len < MAX_ENCODED_FRAME {
                        self.rx_raw[self.rx_len] = b;
                        self.rx_len += 1;
                    } else {
                        self.rx_overflow = true;
                    }
                }
            }
        }
    }

    /// Encode and transmit one COBS+CRC16 frame with bounded timeout so the
    /// UI loop never stalls when no host reader is attached.
    pub fn send_frame(&mut self, msg_type: u8, payload: &[u8]) {
        let mut encoded = [0u8; MAX_ENCODED_FRAME];
        let Some(n) = cobs_encode_frame(msg_type, payload, &mut encoded) else {
            return;
        };
        let mut off = 0;
        while off < n {
            match self.usj.write(&encoded[off..n]) {
                Ok(0) | Err(_) => return,
                Ok(written) => off += written,
            }
        }
        let _ = self.usj.flush();
    }
}
