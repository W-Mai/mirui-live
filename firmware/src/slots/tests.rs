use super::*;
use alloc::vec;
use mirui::core::resource::SharedBytes;

#[derive(Clone)]
struct Nor {
    headers: [[u8; HEADER]; 2],
    retired: [[u8; 4]; 2],
    data: [Rc<Vec<u8>>; 2],
    operations: usize,
    interrupt: Option<(usize, bool)>,
}

impl Default for Nor {
    fn default() -> Self {
        Self {
            headers: [[0xff; HEADER]; 2],
            retired: [[0xff; 4]; 2],
            data: core::array::from_fn(|_| Rc::new(vec![0xff; CAPACITY])),
            operations: 0,
            interrupt: None,
        }
    }
}

impl Nor {
    fn reboot(&self) -> Self {
        Self {
            data: self.data.clone().map(|b| Rc::new((*b).clone())),
            operations: 0,
            interrupt: None,
            ..self.clone()
        }
    }
    // Interrupt immediately before a physical operation or after only part
    // of it. An interrupted erase leaves the start of the sector intact.
    fn step(&mut self) -> Result<bool> {
        self.operations += 1;
        match self.interrupt {
            Some((n, false)) if n == self.operations => Err(Error::Io),
            Some((n, true)) if n == self.operations => Ok(true),
            _ => Ok(false),
        }
    }

    fn program_words(dst: &mut [u8], bytes: &[u8], torn: bool) -> Result<()> {
        assert_eq!(bytes.len() % 4, 0);
        assert!(dst[..bytes.len()].iter().all(|v| *v == 0xff));
        let n = if torn { bytes.len() / 2 } else { bytes.len() };
        dst[..n].copy_from_slice(&bytes[..n]);
        if torn { Err(Error::Io) } else { Ok(()) }
    }

    fn erase(dst: &mut [u8], torn: bool) -> Result<()> {
        let start = if torn { dst.len() / 2 } else { 0 };
        dst[start..].fill(0xff);
        if torn { Err(Error::Io) } else { Ok(()) }
    }
}

struct Lease(Rc<Vec<u8>>, usize);
impl AsRef<[u8]> for Lease {
    fn as_ref(&self) -> &[u8] {
        &self.0[..self.1]
    }
}

impl Medium for Nor {
    type Mapping = Lease;
    fn header(&mut self, i: usize) -> Result<[u8; HEADER]> {
        Ok(self.headers[i])
    }
    fn retired(&mut self, i: usize) -> Result<bool> {
        Ok(self.retired[i] != [0xff; 4])
    }
    fn retire(&mut self, i: usize) -> Result<()> {
        let torn = self.step()?;
        Self::program_words(&mut self.retired[i], &[0; 4], torn)
    }
    fn reset_header(&mut self, i: usize) -> Result<()> {
        let torn = self.step()?;
        Self::erase(&mut self.headers[i], torn)?;
        if self.retired(i)? {
            let torn = self.step()?;
            Self::erase(&mut self.retired[i], torn)?;
        }
        Ok(())
    }
    fn program_header(&mut self, i: usize, offset: usize, bytes: &[u8]) -> Result<()> {
        let torn = self.step()?;
        Self::program_words(&mut self.headers[i][offset..], bytes, torn)
    }
    fn erase_sector(&mut self, i: usize, offset: usize) -> Result<()> {
        assert_eq!(offset % SECTOR, 0);
        let torn = self.step()?;
        let data = Rc::get_mut(&mut self.data[i]).expect("erase while mapped");
        Self::erase(&mut data[offset..offset + SECTOR], torn)
    }
    fn program(&mut self, i: usize, offset: usize, bytes: &[u8]) -> Result<()> {
        assert_eq!(offset % 4, 0);
        assert!(offset % PAGE + bytes.len() <= PAGE);
        let torn = self.step()?;
        let data = Rc::get_mut(&mut self.data[i]).expect("write while mapped");
        Self::program_words(&mut data[offset..], bytes, torn)
    }
    fn map(&mut self, i: usize, len: usize) -> Result<Lease> {
        Ok(Lease(self.data[i].clone(), len))
    }
}

fn reboot(store: &Slots<Nor>) -> Slots<Nor> {
    Slots::open(store.0.borrow().medium.reboot()).unwrap()
}

#[test]
fn arbitrary_bytes_odd_flushes_and_capacity() {
    let mut store = Slots::open(Nor::default()).unwrap();
    for len in [
        0, 1, 3, 4, 5, 255, 256, 257, 4095, 4096, 4097, 65535, 65536, 65537, CAPACITY,
    ] {
        let value: Vec<_> = (0..len).map(|i| ((i * 11) ^ (i / 47)) as u8).collect();
        let mut w = store.writer("bytes").unwrap();
        for chunk in value.chunks(223) {
            w.write_all(chunk).unwrap();
            w.flush().unwrap();
        }
        assert_eq!(w.commit(), Ok(WriteOutcome::Written));
        assert_eq!(store.write("bytes", &value), Ok(WriteOutcome::Unchanged));
        store = reboot(&store);
        let mut reader = store.reader("bytes").unwrap().unwrap();
        for chunk in value.chunks(79) {
            let mut buf = [0; 79];
            reader.read_exact(&mut buf[..chunk.len()]).unwrap();
            assert_eq!(&buf[..chunk.len()], chunk);
        }
        assert_eq!(reader.read(&mut [0]), Ok(0));
    }
    let mut w = store.writer("bytes").unwrap();
    w.write_all(&vec![1; CAPACITY]).unwrap();
    assert_eq!(w.write(&[1]), Err(Error::Capacity));
    assert_eq!(w.commit(), Err(Error::Unavailable));
    assert_eq!(store.read("bytes").unwrap().unwrap().len(), CAPACITY);
    assert!(matches!(
        store.writer(&"x".repeat(KEY_LEN + 1)),
        Err(Error::Capacity)
    ));
}

#[test]
fn old_and_rejected_programs_hold_exactly_their_own_slots() {
    let mut store = Slots::open(Nor::default()).unwrap();
    let create = |s: &mut Slots<Nor>, value: &[u8]| {
        s.write("incoming", value).unwrap();
        let reader = s.reader("incoming").unwrap().unwrap();
        s.remove("incoming").unwrap();
        SharedBytes::from_mapped(reader).unwrap()
    };
    let a = create(&mut store, b"running");
    let address = a.as_ptr();
    for i in 0..100 {
        let b = create(&mut store, &[i; 513]);
        assert_eq!(&*a, b"running");
        assert_eq!(a.as_ptr(), address);
        let part = b.slice(0..3).unwrap();
        drop(b);
        assert!(matches!(store.writer("incoming"), Err(Error::Unavailable)));
        assert_eq!(&*part, &[i; 3]);
        drop(part);
    }
    let c = create(&mut store, b"success");
    assert_eq!(&*c, b"success");
    drop(a);
    assert!(store.writer("incoming").is_ok());
    assert!(reboot(&store).reader("incoming").unwrap().is_none());
}

#[test]
fn replacing_a_live_key_and_unlinking_never_reveals_older_data() {
    let mut s = Slots::open(Nor::default()).unwrap();
    s.write("a", b"red").unwrap();
    let old = s.reader("a").unwrap().unwrap();
    let mut w = s.writer("a").unwrap();
    assert_eq!(s.remove("a"), Err(Error::Unavailable));
    assert_eq!(s.write("a", b"red"), Err(Error::Unavailable));
    w.write_all(b"blue").unwrap();
    assert_eq!(s.read("a").unwrap().unwrap(), b"red");
    w.commit().unwrap();
    assert_eq!(reboot(&s).read("a").unwrap().unwrap(), b"blue");
    assert_eq!(old.as_ref(), b"red");
    assert!(s.writer("b").is_err());
    drop(old);
    s.remove("a").unwrap();
    assert!(reboot(&s).read("a").unwrap().is_none());
    s.write("first", b"1").unwrap();
    s.write("second", b"2").unwrap();
    assert!(s.writer("third").is_err());
    s.remove("first").unwrap();
    s.write("third", b"3").unwrap();
    let boot = reboot(&s);
    assert_eq!(boot.read("second").unwrap().unwrap(), b"2");
    assert_eq!(boot.read("third").unwrap().unwrap(), b"3");
}

fn interrupt_every_operation(
    initial: &Slots<Nor>,
    action: impl Fn(&mut Slots<Nor>) -> Result<()>,
    check: impl Fn(Slots<Nor>),
) {
    let mut good = reboot(initial);
    action(&mut good).unwrap();
    for n in 1..=good.0.borrow().medium.operations {
        for torn in [false, true] {
            let mut s = reboot(initial);
            s.0.borrow_mut().medium.interrupt = Some((n, torn));
            assert_eq!(action(&mut s), Err(Error::Io));
            check(reboot(&s));
        }
    }
}

#[test]
fn reset_during_erase_payload_directory_seal_or_unlink() {
    let mut s = Slots::open(Nor::default()).unwrap();
    s.write("bin", b"old").unwrap();
    s.write("bin", b"current").unwrap();
    interrupt_every_operation(
        &s,
        |s| s.write("bin", &[42; SECTOR + 5]).map(drop),
        |s| assert_eq!(s.read("bin").unwrap().unwrap(), b"current"),
    );
    interrupt_every_operation(
        &s,
        |s| s.remove("bin"),
        |s| {
            assert!(
                s.read("bin")
                    .unwrap()
                    .is_none_or(|bytes| bytes == b"current")
            )
        },
    );
    s.remove("bin").unwrap();
    interrupt_every_operation(
        &s,
        |s| s.write("bin", b"new").map(drop),
        |s| assert!(s.read("bin").unwrap().is_none()),
    );
}

#[test]
fn corrupt_data_or_header_cannot_displace_valid_predecessor() {
    let mut s = Slots::open(Nor::default()).unwrap();
    s.write("bin", b"old").unwrap();
    s.write("bin", b"new").unwrap();
    let mut nor = s.0.borrow().medium.reboot();
    Rc::get_mut(&mut nor.data[1]).unwrap()[1] ^= 1;
    assert_eq!(
        Slots::open(nor).unwrap().read("bin").unwrap().unwrap(),
        b"old"
    );
    for offset in 0..HEADER {
        let mut nor = s.0.borrow().medium.reboot();
        nor.headers[1][offset] ^= 1;
        assert_eq!(
            Slots::open(nor).unwrap().read("bin").unwrap().unwrap(),
            b"old"
        );
    }
}
