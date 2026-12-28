pub(super) struct Ring<const N: usize> {
    buf: [u8; N],
    head: usize,
    tail: usize,
    len: usize,
}

impl<const N: usize> Ring<N> {
    pub(super) const fn new() -> Self {
        Self {
            buf: [0; N],
            head: 0,
            tail: 0,
            len: 0,
        }
    }

    pub(super) fn clear(&mut self) {
        self.head = 0;
        self.tail = 0;
        self.len = 0;
    }

    pub(super) fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// A short write would leave an unterminated fragment in the COBS stream.
    pub(super) fn push_slice(&mut self, data: &[u8]) -> usize {
        if data.len() > N - self.len {
            return 0;
        }
        for &byte in data {
            self.buf[self.tail] = byte;
            self.tail = (self.tail + 1) % N;
        }
        self.len += data.len();
        data.len()
    }

    pub(super) fn pop_slice(&mut self, out: &mut [u8]) -> usize {
        let mut read = 0;
        for slot in out.iter_mut() {
            if self.len == 0 {
                break;
            }
            *slot = self.buf[self.head];
            self.head = (self.head + 1) % N;
            self.len -= 1;
            read += 1;
        }
        read
    }
}
