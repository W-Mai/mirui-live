//! USB and BLE keep independent frame decoders. Only a complete Hello
//! transfers the session, including the destination of asynchronous replies.

use mirui_live::wire::{
    ByteStream, CobsLink, DEFAULT_MAX_ENCODED_FRAME, Hello, LinkError, LiveLink, decode_message,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Port {
    Usb,
    Ble,
}

type Link<S> = CobsLink<S, DEFAULT_MAX_ENCODED_FRAME>;

pub struct DualLink<U, B> {
    usb: Link<U>,
    ble: Link<B>,
    owner: Option<Port>,
    ble_connection: u32,
}

impl<U, B> DualLink<U, B> {
    pub fn new(usb: U, ble: B) -> Self {
        Self {
            usb: Link::new(usb),
            ble: Link::new(ble),
            // Startup diagnostics go to the serial console.
            owner: Some(Port::Usb),
            ble_connection: 0,
        }
    }

    pub fn set_ble_connection(&mut self, connection: u32) {
        if self.ble_connection != connection {
            self.ble_connection = connection;
            self.ble.reset_rx();
            if self.owner == Some(Port::Ble) {
                self.owner = None;
            }
        }
    }
}

impl<U: ByteStream<Error = ()>, B: ByteStream<Error = ()>> LiveLink for DualLink<U, B> {
    type Error = ();

    fn poll_frame<'a>(&mut self, buf: &'a mut [u8]) -> Result<Option<&'a [u8]>, LinkError<()>> {
        // Give the other port a chance to connect even during a long upload.
        let order = if self.owner == Some(Port::Ble) {
            [Port::Usb, Port::Ble]
        } else {
            [Port::Ble, Port::Usb]
        };
        for port in order {
            let frame = match port {
                Port::Ble if self.ble_connection == 0 => continue,
                Port::Ble => self.ble.poll_frame(buf)?,
                Port::Usb => self.usb.poll_frame(buf)?,
            };
            let Some(frame) = frame else { continue };
            if self.owner != Some(port) {
                if decode_message::<Hello>(frame).is_none() {
                    continue;
                }
                self.owner = Some(port);
            }
            let len = frame.len();
            return Ok(Some(&buf[..len]));
        }
        Ok(None)
    }

    fn send_frame(&mut self, frame: &[u8]) -> Result<(), LinkError<()>> {
        match self.owner {
            Some(Port::Usb) => self.usb.send_frame(frame),
            Some(Port::Ble) => self.ble.send_frame(frame),
            None => Ok(()),
        }
    }

    fn max_frame_bytes(&self) -> usize {
        self.usb.max_frame_bytes()
    }
}
