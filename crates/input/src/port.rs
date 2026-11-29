//! Sending a command to the host's command port (see `governor_upstream`'s
//! `commands`): one connection per command, one line out and one line back.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

/// How long a send waits to connect, to write, and then for the reply.
pub const TIMEOUT: Duration = Duration::from_secs(2);

/// The longest reply taken. The host's are under 200 bytes.
const MAX_REPLY: usize = 512;

/// The address of the host's command port, if it's a loopback one. The host
/// only listens on one, and commands never leave the machine.
pub fn loopback(address: &str) -> Result<SocketAddr, String> {
    let parsed: SocketAddr = address
        .parse()
        .map_err(|_| format!("{address} isn't an IP address and port, such as 127.0.0.1:7422"))?;
    if !parsed.ip().is_loopback() {
        return Err(format!(
            "{address} isn't a loopback address; the host's command port is on this \
             machine, such as 127.0.0.1:7422"
        ));
    }
    Ok(parsed)
}

/// Connects to the command port at `to`, sends `command` and returns the
/// host's reply, without its newline. Gives up after `TIMEOUT` at each stage.
pub fn send(to: SocketAddr, command: &str) -> io::Result<String> {
    let stream = TcpStream::connect_timeout(&to, TIMEOUT)?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    stream.set_read_timeout(Some(TIMEOUT))?;
    (&stream).write_all(format!("{command}\n").as_bytes())?;
    let mut reply = Vec::new();
    BufReader::new(&stream)
        .take(MAX_REPLY as u64)
        .read_until(b'\n', &mut reply)?;
    if reply.last() != Some(&b'\n') {
        let why = if reply.len() >= MAX_REPLY {
            "the host's reply ran past 512 bytes"
        } else {
            "the host closed the connection without a reply"
        };
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, why));
    }
    let reply = String::from_utf8_lossy(&reply);
    Ok(reply.trim_end().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::thread;

    #[test]
    fn the_command_port_must_be_loopback() {
        assert!(loopback("127.0.0.1:7422").is_ok());
        assert!(loopback("[::1]:7422").is_ok());
        assert!(loopback("0.0.0.0:7422").is_err());
        assert!(loopback("192.168.1.20:7422").is_err());
        assert!(
            loopback("localhost:7422").is_err(),
            "a name, not an address"
        );
        assert!(loopback("127.0.0.1").is_err(), "no port");
    }

    /// A one-connection stand-in for the host's command port: it reads one
    /// line, answers with `reply` as it is, and hangs up. Returns its address
    /// and what it read.
    fn stand_in(reply: &'static [u8]) -> (SocketAddr, thread::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let host = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let mut line = String::new();
            BufReader::new(&stream).read_line(&mut line).unwrap();
            (&stream).write_all(reply).unwrap();
            line
        });
        (address, host)
    }

    #[test]
    fn a_command_goes_as_one_line_and_the_reply_comes_back() {
        let (address, host) = stand_in(b"held 3500 W, 0 var\r\n");
        assert_eq!(send(address, "real-up").unwrap(), "held 3500 W, 0 var");
        assert_eq!(host.join().unwrap(), "real-up\n");
    }

    #[test]
    fn a_host_that_hangs_up_without_a_reply_is_an_error() {
        let (address, host) = stand_in(b"");
        let error = send(address, "real-down").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
        assert_eq!(
            error.to_string(),
            "the host closed the connection without a reply"
        );
        host.join().unwrap();
    }

    #[test]
    fn a_reply_with_no_newline_is_an_error() {
        let (address, host) = stand_in(b"held 3500 W");
        assert!(send(address, "real-up").is_err());
        host.join().unwrap();
    }

    #[test]
    fn a_reply_over_the_limit_is_an_error() {
        static LONG: [u8; 600] = [b'x'; 600];
        let (address, host) = stand_in(&LONG);
        let error = send(address, "real-up").unwrap_err();
        assert_eq!(error.to_string(), "the host's reply ran past 512 bytes");
        host.join().unwrap();
    }

    #[test]
    fn a_closed_port_is_an_error_at_once() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let error = send(address, "real-up").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::ConnectionRefused);
    }
}
