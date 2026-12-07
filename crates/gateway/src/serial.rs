//! A serial port for Modbus RTU, and for DNP3 when it's the uplink: opened
//! raw, at the line's speed and character format, and read and written
//! through tokio without blocking.
//! The termios settings are POSIX's (`termios(3)`); nothing here is
//! specific to one adapter.

use std::ffi::CString;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use governor_modbus::rtu::line::{Format, Parity};
use tokio::io::unix::AsyncFd;

/// An open serial port.
pub struct Serial {
    fd: AsyncFd<OwnedFd>,
}

/// The termios speed for `baud`, for the speeds RTU uses.
fn speed(baud: u32) -> io::Result<libc::speed_t> {
    Ok(match baud {
        1200 => libc::B1200,
        2400 => libc::B2400,
        4800 => libc::B4800,
        9600 => libc::B9600,
        19_200 => libc::B19200,
        38_400 => libc::B38400,
        57_600 => libc::B57600,
        115_200 => libc::B115200,
        other => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{other} baud isn't one of the speeds the link takes"),
            ));
        }
    })
}

fn check(result: libc::c_int) -> io::Result<()> {
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

impl Serial {
    /// Opens `path` raw at `format`: eight data bits, no flow control, no
    /// echo and no line discipline, with anything already buffered thrown
    /// away.
    pub fn open(path: &Path, format: Format) -> io::Result<Self> {
        let speed = speed(format.baud)?;
        let name = CString::new(path.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "a NUL in the path"))?;
        // SAFETY: `name` is a NUL-terminated string that outlives the call.
        let raw = unsafe {
            libc::open(
                name.as_ptr(),
                libc::O_RDWR | libc::O_NOCTTY | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        };
        check(raw)?;
        // SAFETY: open() just returned this descriptor, and nothing else
        // owns it.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        // SAFETY: termios is plain data, and tcgetattr fills it in whole.
        let mut tio: libc::termios = unsafe { std::mem::zeroed() };
        // SAFETY: the descriptor is open, and `tio` is a valid termios.
        check(unsafe { libc::tcgetattr(fd.as_raw_fd(), &mut tio) })?;
        // SAFETY: `tio` is a valid termios.
        unsafe { libc::cfmakeraw(&mut tio) };
        tio.c_cflag &= !(libc::CSIZE | libc::PARENB | libc::PARODD | libc::CSTOPB | libc::CRTSCTS);
        tio.c_cflag |= libc::CS8 | libc::CLOCAL | libc::CREAD;
        match format.parity {
            Parity::None => {}
            Parity::Even => tio.c_cflag |= libc::PARENB,
            Parity::Odd => tio.c_cflag |= libc::PARENB | libc::PARODD,
        }
        if format.stop_bits == 2 {
            tio.c_cflag |= libc::CSTOPB;
        }
        // Reads return what's there, at once: the frame's timing is the
        // master's to judge.
        tio.c_cc[libc::VMIN] = 0;
        tio.c_cc[libc::VTIME] = 0;
        // SAFETY: `tio` is a valid termios, and the descriptor is open.
        unsafe {
            check(libc::cfsetispeed(&mut tio, speed))?;
            check(libc::cfsetospeed(&mut tio, speed))?;
            check(libc::tcsetattr(fd.as_raw_fd(), libc::TCSANOW, &tio))?;
            check(libc::tcflush(fd.as_raw_fd(), libc::TCIOFLUSH))?;
        }
        // SAFETY: an OwnedFd always gives the same open descriptor, and it
        // moves into the AsyncFd, so nothing else can close it while the
        // AsyncFd lives.
        let fd = unsafe { AsyncFd::register(fd) }.map_err(io::Error::from)?;
        Ok(Self { fd })
    }

    /// Reads what has arrived into `buf`, waiting for at least a byte.
    /// Cancel-safe: nothing is read until the port is readable.
    pub async fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            let mut ready = self.fd.readable().await?;
            match ready.try_io(|fd| {
                // SAFETY: `buf` is valid for `buf.len()` bytes.
                let n = unsafe { libc::read(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
                if n < 0 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(n as usize)
                }
            }) {
                // Nothing to read. A port that has hung up (an adapter
                // unplugged, the far end of a pseudo-terminal closed) stays
                // readable and gives nothing for good, so that is an error;
                // otherwise the port was woken with no data, and the read
                // waits for the next change.
                Ok(Ok(0)) if ready.ready().is_read_closed() => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "the port hung up",
                    ));
                }
                Ok(Ok(0)) => ready.clear_ready(),
                Ok(result) => return result,
                Err(_would_block) => continue,
            }
        }
    }

    /// Writes all of `bytes`.
    pub async fn write_all(&self, mut bytes: &[u8]) -> io::Result<()> {
        while !bytes.is_empty() {
            let mut ready = self.fd.writable().await?;
            if let Ok(result) = ready.try_io(|fd| {
                // SAFETY: `bytes` is valid for `bytes.len()` bytes.
                let n = unsafe { libc::write(fd.as_raw_fd(), bytes.as_ptr().cast(), bytes.len()) };
                if n < 0 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(n as usize)
                }
            }) {
                bytes = &bytes[result?..];
            }
        }
        Ok(())
    }
}
