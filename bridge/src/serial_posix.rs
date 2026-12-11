use std::ffi::CString;
use std::io;
use std::os::fd::RawFd;
use std::path::{Path, PathBuf};

/// Minimal raw POSIX serial port wrapper for macOS/Linux USB-Serial-JTAG CDC
/// devices (`/dev/cu.usbmodem*`) with zero C-library build dependencies.
pub struct SerialPort {
    fd: RawFd,
    path: PathBuf,
}

impl SerialPort {
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        let path_ref = path.as_ref();
        let cpath = CString::new(path_ref.to_string_lossy().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid path"))?;

        let fd = unsafe {
            libc::open(
                cpath.as_ptr(),
                libc::O_RDWR | libc::O_NOCTTY | libc::O_NONBLOCK,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }

        // Configure raw 8N1 115200 (USB CDC ignores baud rate, runs at full USB FS speed)
        unsafe {
            let mut tio: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(fd, &mut tio) != 0 {
                let err = io::Error::last_os_error();
                libc::close(fd);
                return Err(err);
            }
            libc::cfmakeraw(&mut tio);
            libc::cfsetspeed(&mut tio, libc::B115200);
            tio.c_cflag |= libc::CLOCAL | libc::CREAD;
            tio.c_cc[libc::VMIN] = 0;
            tio.c_cc[libc::VTIME] = 0;
            if libc::tcsetattr(fd, libc::TCSANOW, &tio) != 0 {
                let err = io::Error::last_os_error();
                libc::close(fd);
                return Err(err);
            }
            libc::tcflush(fd, libc::TCIOFLUSH);
        }

        Ok(Self {
            fd,
            path: path_ref.to_path_buf(),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn read_nonblocking(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = unsafe { libc::read(self.fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::WouldBlock {
                return Ok(0);
            }
            return Err(err);
        }
        Ok(n as usize)
    }

    pub fn write_all(&mut self, mut data: &[u8]) -> io::Result<()> {
        let mut retries = 0u32;
        while !data.is_empty() {
            let n =
                unsafe { libc::write(self.fd, data.as_ptr() as *const libc::c_void, data.len()) };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::WouldBlock {
                    retries += 1;
                    if retries > 200 {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "serial write timeout",
                        ));
                    }
                    std::thread::sleep(std::time::Duration::from_millis(1));
                    continue;
                }
                return Err(err);
            }
            retries = 0;
            data = &data[n as usize..];
        }
        Ok(())
    }
}

impl Drop for SerialPort {
    fn drop(&mut self) {
        unsafe {
            libc::close(self.fd);
        }
    }
}

/// Auto-detect an Espressif USB-Serial-JTAG device on macOS (`/dev/cu.usbmodem*`)
/// or Linux (`/dev/ttyACM*`).
pub fn find_esp_port() -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var("ESP_PORT") {
        let p = PathBuf::from(explicit);
        if p.exists() {
            return Some(p);
        }
    }
    let Ok(entries) = std::fs::read_dir("/dev") else {
        return None;
    };
    let mut candidates: Vec<PathBuf> = entries
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            name.starts_with("cu.usbmodem") || name.starts_with("ttyACM")
        })
        .collect();
    candidates.sort();
    candidates.into_iter().next()
}
