//! Exercise the board's transport routing on a host without loading the HAL.
#[path = "../../firmware/esp32c3/src/dual.rs"]
mod dual;

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;

use dual::DualLink;
use mirui_live::wire::{
    ByteStream, Caps, Hello, LiveLink, PROTOCOL_VERSION, Ping, RuntimeMode, Welcome,
    WireColorFormat, WireMessage, decode_message, encode_cobs_crc16, encode_message,
};

#[derive(Default, Clone)]
struct Port {
    rx: Rc<RefCell<VecDeque<u8>>>,
    tx: Rc<RefCell<Vec<u8>>>,
    fail: Rc<std::cell::Cell<bool>>,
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
        if self.fail.get() {
            return Err(());
        }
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

fn welcome() -> Vec<u8> {
    let mut frame = [0; 128];
    let n = encode_message(
        1,
        &Welcome {
            session: 123,
            proto_version: PROTOCOL_VERSION,
            viewport_w: 128,
            viewport_h: 128,
            max_frame: 244,
            max_chunk: 224,
            max_module_bytes: 131072,
            window_size: 4,
            caps: Caps::empty(),
            free_heap: 0,
            device_name: "board",
            scale_q8: 256,
            color_format: WireColorFormat::Rgb565Swapped,
            rotation: 0,
            safe_insets: [0; 4],
            screen_radius: 0,
            screen_insets: [0; 4],
            shell: None,
            active_mirx_len: 0,
            active_mirx_crc32: 0,
            runtime_mode: RuntimeMode::Mrvm,
            fw_version: "0.66.0",
            fw_build: "test",
        },
        &mut frame,
    )
    .unwrap();
    frame[..n].to_vec()
}

#[test]
fn incompatible_or_unanswered_hello_cannot_steal_usb() {
    let (usb, ble) = (Port::default(), Port::default());
    let mut link = DualLink::new(usb.clone(), ble.clone());
    let mut buf = [0; 300];
    link.set_ble_connection(1);
    ble.rx.borrow_mut().extend(encode(&Hello {
        proto_version: PROTOCOL_VERSION + 1,
        max_frame: 244,
        window_size: 1,
    }));
    assert!(link.poll_frame(&mut buf).unwrap().is_none());
    ble.rx.borrow_mut().extend(hello());
    assert!(link.poll_frame(&mut buf).unwrap().is_some());
    ble.fail.set(true);
    assert!(link.send_frame(&welcome()).is_err());
    link.send_frame(&[2, 3, 4]).unwrap();
    assert!(!usb.tx.borrow().is_empty());
    assert!(ble.tx.borrow().is_empty());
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
    link.send_frame(&welcome()).unwrap();
    ble.tx.borrow_mut().clear();
    usb.rx.borrow_mut().extend(&frame);
    ble.rx.borrow_mut().extend(&frame);
    let msg = link.poll_frame(&mut buf).unwrap().unwrap();
    link.send_frame(msg).unwrap();
    assert_eq!(*ble.tx.borrow(), frame);
    assert!(link.poll_frame(&mut buf).unwrap().is_none());

    usb.rx.borrow_mut().extend(&connect);
    let msg = link.poll_frame(&mut buf).unwrap().unwrap();
    assert!(decode_message::<Hello>(msg).is_some());
    usb.tx.borrow_mut().clear();
    link.send_frame(&welcome()).unwrap();
    assert!(!usb.tx.borrow().is_empty());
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
    link.send_frame(&welcome()).unwrap();
    ble.tx.borrow_mut().clear();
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
