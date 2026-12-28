//! USB and BLE keep independent frame decoders. Only a successful handshake
//! transfers the session, including the destination of asynchronous replies.

use mirui_live::wire::{
    ByteStream, CobsLink, DEFAULT_MAX_ENCODED_FRAME, Hello, LinkError, LiveLink, Welcome,
    WireMessage, decode_header,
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
    handshake: Option<(Port, u16)>,
    ble_connection: u32,
}

impl<U, B> DualLink<U, B> {
    pub fn new(usb: U, ble: B) -> Self {
        Self {
            usb: Link::new(usb),
            ble: Link::new(ble),
            // Startup diagnostics go to the serial console.
            owner: Some(Port::Usb),
            handshake: None,
            ble_connection: 0,
        }
    }

    pub fn set_ble_connection(&mut self, connection: u32) {
        if self.ble_connection != connection {
            self.ble_connection = connection;
            self.ble.reset_rx();
            self.handshake = None;
            if self.owner == Some(Port::Ble) {
                self.owner = None;
            }
        }
    }
}

impl<U: ByteStream<Error = ()>, B: ByteStream<Error = ()>> LiveLink for DualLink<U, B> {
    type Error = ();

    fn poll_frame<'a>(&mut self, buf: &'a mut [u8]) -> Result<Option<&'a [u8]>, LinkError<()>> {
        self.handshake = None;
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
                if !Hello::accepts(frame) {
                    continue;
                }
                self.handshake = decode_header(frame).map(|hdr| (port, hdr.seq));
            }
            let len = frame.len();
            return Ok(Some(&buf[..len]));
        }
        Ok(None)
    }

    fn send_frame(&mut self, frame: &[u8]) -> Result<(), LinkError<()>> {
        if let Some((port, seq)) = self.handshake.take()
            && decode_header(frame).is_some_and(|h| h.msg_id == Welcome::ID && h.seq == seq)
        {
            match port {
                Port::Usb => self.usb.send_frame(frame)?,
                Port::Ble => self.ble.send_frame(frame)?,
            }
            self.owner = Some(port);
            return Ok(());
        }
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
