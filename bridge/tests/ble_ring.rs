#[path = "../../firmware/esp32c3/src/ble/ring.rs"]
mod ring;

use ring::Ring;

#[test]
fn saturation_cannot_queue_a_prefix_of_the_next_write() {
    let mut ring = Ring::<8>::new();
    assert_eq!(ring.push_slice(&[1, 2, 3, 4, 5, 0]), 6);
    assert_eq!(ring.push_slice(&[10, 11, 0]), 0);
    let mut out = [0; 8];
    assert_eq!(ring.pop_slice(&mut out[..4]), 4);
    assert_eq!(&out[..4], &[1, 2, 3, 4]);
    assert_eq!(ring.push_slice(&[6, 7, 8, 9, 10, 0]), 6);
    assert_eq!(ring.pop_slice(&mut out), 8);
    assert_eq!(out, [5, 0, 6, 7, 8, 9, 10, 0]);
    assert!(ring.is_empty());
}

#[test]
fn disconnect_discards_fragments_before_a_new_central_writes() {
    let mut ring = Ring::<8>::new();
    assert_eq!(ring.push_slice(&[1, 2, 3]), 3);
    ring.clear();
    assert!(ring.is_empty());
    assert_eq!(ring.push_slice(&[0; 9]), 0);
    assert_eq!(ring.push_slice(&[4, 5, 0]), 3);
    let mut out = [0; 3];
    assert_eq!(ring.pop_slice(&mut out), 3);
    assert_eq!(out, [4, 5, 0]);
}
