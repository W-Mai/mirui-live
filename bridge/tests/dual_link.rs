//! Exercise the board's transport routing on a host without loading the HAL.
#[path = "../../firmware/src/dual.rs"]
mod dual;

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;

use dual::DualLink;
use mirui_live::wire::{
    ByteStream, Hello, LiveLink, PROTOCOL_VERSION, Ping, WireMessage, decode_message,
    encode_cobs_crc16, encode_message,
};

#[derive(Default, Clone)]
struct Port {
    rx: Rc<RefCell<VecDeque<u8>>>,
    tx: Rc<RefCell<Vec<u8>>>,
}

impl ByteStream for Port {
    type Error = ();

    fn read_nonblocking(&mut self, buf: &mut [u8]) -> Result<usize, ()> {
        let mut rx = self.rx.borrow_mut();
        let n = rx.len().min(buf.len());
        for slot in &mut buf[..n] {
            *slot = rx.pop_front().unwrap();
        }
        Ok(n)
    }

    fn write_nonblocking(&mut self, data: &[u8]) -> Result<usize, ()> {
        self.tx.borrow_mut().extend_from_slice(data);
        Ok(data.len())
    }
}

fn encode<'a>(message: &impl WireMessage<'a>) -> Vec<u8> {
    let mut frame = [0; 32];
    let len = encode_message(1, message, &mut frame).unwrap();
    let mut out = [0; 40];
    let n = encode_cobs_crc16(&frame[..len], &mut out).unwrap();
    out[..n].to_vec()
}

fn hello() -> Vec<u8> {
    encode(&Hello {
        proto_version: PROTOCOL_VERSION,
        max_frame: 244,
        window_size: 4,
    })
}

#[test]
fn interleaved_fragments_use_independent_decoders_and_reply_routes() {
    let (usb, ble) = (Port::default(), Port::default());
    let mut link = DualLink::new(usb.clone(), ble.clone());
    let mut buf = [0; 300];
    link.set_ble_connection(1);
    let ping = Ping { timestamp_ms: 23 };
    let frame = encode(&ping);
    let connect = hello();
    ble.rx.borrow_mut().extend(&connect[..3]);
    usb.rx.borrow_mut().extend(&frame);
    let msg = link.poll_frame(&mut buf).unwrap().unwrap();
    assert_eq!(decode_message::<Ping>(msg), Some((1, ping)));
    link.send_frame(msg).unwrap();
    assert_eq!(*usb.tx.borrow(), frame);
    assert!(ble.tx.borrow().is_empty());

    ble.rx.borrow_mut().extend(&connect[3..]);
    let msg = link.poll_frame(&mut buf).unwrap().unwrap();
    assert!(decode_message::<Hello>(msg).is_some());
    usb.rx.borrow_mut().extend(&frame);
    ble.rx.borrow_mut().extend(&frame);
    let msg = link.poll_frame(&mut buf).unwrap().unwrap();
    link.send_frame(msg).unwrap();
    assert_eq!(*ble.tx.borrow(), frame);
    assert!(link.poll_frame(&mut buf).unwrap().is_none());

    usb.rx.borrow_mut().extend(&connect);
    let msg = link.poll_frame(&mut buf).unwrap().unwrap();
    assert!(decode_message::<Hello>(msg).is_some());
    link.send_frame(msg).unwrap();
    assert!(usb.tx.borrow().ends_with(&connect));
}

#[test]
fn a_new_central_cannot_inherit_buffered_frames_or_receive_old_notifications() {
    let (usb, ble) = (Port::default(), Port::default());
    let mut link = DualLink::new(usb.clone(), ble.clone());
    let mut buf = [0; 300];
    link.set_ble_connection(1);
    let ping = encode(&Ping { timestamp_ms: 1 });
    ble.rx.borrow_mut().extend(hello());
    ble.rx.borrow_mut().extend(&ping);
    assert!(link.poll_frame(&mut buf).unwrap().is_some());
    // Both connection changes can happen between two UI ticks.
    link.set_ble_connection(2);
    assert!(link.poll_frame(&mut buf).unwrap().is_none());
    link.send_frame(&[1, 2, 3]).unwrap();
    assert!(usb.tx.borrow().is_empty());
    assert!(ble.tx.borrow().is_empty());

    ble.rx.borrow_mut().extend(ping);
    assert!(link.poll_frame(&mut buf).unwrap().is_none());
    ble.rx.borrow_mut().extend(hello());
    assert!(link.poll_frame(&mut buf).unwrap().is_some());
    link.set_ble_connection(0);
    link.send_frame(&[4, 5, 6]).unwrap();
    assert!(usb.tx.borrow().is_empty());
    assert!(ble.tx.borrow().is_empty());
}
