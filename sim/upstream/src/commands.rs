//! The command port: operator commands to the host, one per line, each
//! answered with one line.
//!
//! It's off unless `--commands ADDRESS` is given, and it only listens on a
//! loopback address, so only programs on the host's own machine can send
//! commands. A command steps the setpoints the host holds (see
//! [`crate::setpoints`]), and every site gets a fresh lease with them at once.
//!
//! The reply is `held <W> W, <var> var` when the command changed the
//! setpoints, and `refused: <why>; held <W> W, <var> var` when it didn't, so
//! every reply says what the host holds now.

use std::io;
use std::net::SocketAddr;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader,
};
use tokio::net::TcpStream;
use tokio::sync::watch;
use tracing::{info, warn};

use crate::Offer;
use crate::setpoints::{Command, Held};

/// The longest command line taken, newline included. The longest command is
/// 14 bytes; anything much longer isn't a command, and the connection ends.
pub const MAX_LINE: usize = 64;

/// How long `send` waits to connect, and then for the reply.
const SEND_TIMEOUT: Duration = Duration::from_secs(2);

/// The address for the command port, if it's a loopback one.
pub fn loopback(address: &str) -> Result<SocketAddr, String> {
    let parsed: SocketAddr = address
        .parse()
        .map_err(|_| format!("{address} isn't an IP address and port, such as 127.0.0.1:7422"))?;
    if !parsed.ip().is_loopback() {
        return Err(format!(
            "{address} isn't a loopback address; the command port only listens on one, \
             such as 127.0.0.1:7422"
        ));
    }
    Ok(parsed)
}

/// What the commands step: the held setpoints, and the channel that hands
/// each change to every site's connection.
pub struct Desk {
    held: Mutex<Held>,
    changes: watch::Sender<Offer>,
}

impl Desk {
    pub fn new(held: Held) -> Self {
        Self {
            held: Mutex::new(held),
            changes: watch::Sender::new(held.into()),
        }
    }

    /// The setpoints now, and every change from here on.
    pub fn watch(&self) -> watch::Receiver<Offer> {
        self.changes.subscribe()
    }

    /// Carries out one command line, and returns the reply, without its
    /// newline.
    pub fn apply(&self, line: &str) -> String {
        let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(command) = Command::from_name(line) else {
            warn!(line, "refused a line that isn't a command");
            return format!(
                "refused: {line:?} isn't a command; the commands are real-up, real-down, \
                 reactive-up and reactive-down; held {held}"
            );
        };
        match held.step(command) {
            Ok(next) => {
                *held = next;
                // Still under the lock, so the sites see the changes in the
                // order they were made.
                self.changes.send_replace(next.into());
                info!(
                    %command,
                    setpoint_w = next.setpoint_w(),
                    setpoint_var = next.setpoint_var(),
                    "command"
                );
                format!("held {next}")
            }
            Err(why) => {
                info!(%command, "refused a command: {why}");
                format!("refused: {why}; held {held}")
            }
        }
    }
}

/// Answers the commands on one connection, a line at a time, until the
/// sender closes it. A line over [`MAX_LINE`] gets a refusal and ends it.
pub async fn serve<S>(stream: S, desk: &Desk) -> io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (read, mut write) = tokio::io::split(stream);
    let mut read = BufReader::new(read);
    loop {
        let line = match read_line(&mut read).await? {
            Line::Command(line) => line,
            Line::TooLong => {
                warn!("ended a command connection: a line over {MAX_LINE} bytes");
                let reply = format!("refused: a line over {MAX_LINE} bytes\n");
                write.write_all(reply.as_bytes()).await?;
                return Ok(());
            }
            Line::End => return Ok(()),
        };
        let mut reply = desk.apply(&line);
        reply.push('\n');
        write.write_all(reply.as_bytes()).await?;
    }
}

enum Line {
    /// A line, without its newline or surrounding spaces.
    Command(String),
    TooLong,
    End,
}

/// The next line. A last line without a newline counts too.
async fn read_line<R: AsyncBufRead + Unpin>(read: &mut R) -> io::Result<Line> {
    let mut bytes = Vec::new();
    let taken = (&mut *read)
        .take(MAX_LINE as u64)
        .read_until(b'\n', &mut bytes)
        .await?;
    if taken == 0 {
        return Ok(Line::End);
    }
    if bytes.last() != Some(&b'\n') && taken == MAX_LINE {
        return Ok(Line::TooLong);
    }
    Ok(Line::Command(
        String::from_utf8_lossy(&bytes).trim().to_owned(),
    ))
}

/// Sends one command over `stream` and returns the host's reply, without its
/// newline.
pub async fn send_over<S>(stream: S, command: Command) -> io::Result<String>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (read, mut write) = tokio::io::split(stream);
    write.write_all(format!("{command}\n").as_bytes()).await?;
    let mut read = BufReader::new(read);
    let mut reply = String::new();
    read.read_line(&mut reply).await?;
    if !reply.ends_with('\n') {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "the host closed the connection without a reply",
        ));
    }
    reply.pop();
    Ok(reply)
}

/// Connects to the command port at `to`, sends one command and returns the
/// reply, giving up after 2 s at each stage.
pub async fn send(to: &str, command: Command) -> io::Result<String> {
    let timed_out =
        |what: &str| io::Error::new(io::ErrorKind::TimedOut, format!("{what} timed out"));
    let stream = tokio::time::timeout(SEND_TIMEOUT, TcpStream::connect(to))
        .await
        .map_err(|_| timed_out("connecting"))??;
    tokio::time::timeout(SEND_TIMEOUT, send_over(stream, command))
        .await
        .map_err(|_| timed_out("waiting for the reply"))?
}

#[cfg(test)]
mod tests {
    use super::*;

    fn desk(setpoint_w: i32, setpoint_var: i32) -> Desk {
        Desk::new(Held::new(setpoint_w, setpoint_var).unwrap())
    }

    #[test]
    fn the_command_port_is_loopback_only() {
        assert!(loopback("127.0.0.1:7422").is_ok());
        assert!(
            loopback("127.0.0.2:7422").is_ok(),
            "all of 127/8 is loopback"
        );
        assert!(loopback("[::1]:7422").is_ok());
        assert!(loopback("0.0.0.0:7422").is_err(), "every interface");
        assert!(loopback("[::]:7422").is_err(), "every interface");
        assert!(loopback("192.168.1.20:7422").is_err());
        assert!(
            loopback("localhost:7422").is_err(),
            "a name, not an address"
        );
        assert!(loopback("127.0.0.1").is_err(), "no port");
    }

    #[test]
    fn a_command_changes_the_held_setpoints_and_tells_the_sites() {
        let desk = desk(3000, 0);
        let mut sites = desk.watch();
        assert_eq!(desk.apply("real-up"), "held 3500 W, 0 var");
        assert!(sites.has_changed().unwrap());
        assert_eq!(
            *sites.borrow_and_update(),
            Offer {
                setpoint_w: 3500,
                setpoint_var: 0
            }
        );
        assert_eq!(desk.apply("reactive-down"), "held 3500 W, -550 var");
        assert_eq!(
            *sites.borrow_and_update(),
            Offer {
                setpoint_w: 3500,
                setpoint_var: -550
            }
        );
    }

    #[test]
    fn a_refused_command_or_a_stray_line_changes_nothing() {
        let desk = desk(5000, 0);
        let sites = desk.watch();
        assert_eq!(
            desk.apply("real-up"),
            "refused: real power is at its limit, 5000 W; held 5000 W, 0 var"
        );
        assert_eq!(
            desk.apply("up"),
            "refused: \"up\" isn't a command; the commands are real-up, real-down, \
             reactive-up and reactive-down; held 5000 W, 0 var"
        );
        assert!(!sites.has_changed().unwrap(), "no fresh lease");
    }

    #[tokio::test]
    async fn each_command_line_gets_one_reply() {
        let desk = desk(3000, 1500);
        let (host, mut sender) = tokio::io::duplex(1024);
        let (served, replies) = tokio::join!(serve(host, &desk), async move {
            sender
                .write_all(b"real-down\r\n  reactive-up \n\nreactive-up\nreal-up")
                .await
                .unwrap();
            sender.shutdown().await.unwrap();
            let mut replies = String::new();
            sender.read_to_string(&mut replies).await.unwrap();
            replies
        });
        served.unwrap();
        let replies: Vec<&str> = replies.lines().collect();
        assert_eq!(
            replies,
            [
                "held 2500 W, 1500 var",
                "held 2500 W, 2050 var",
                "refused: \"\" isn't a command; the commands are real-up, real-down, \
                 reactive-up and reactive-down; held 2500 W, 2050 var",
                "held 2500 W, 2200 var",
                "held 3000 W, 2200 var",
            ]
        );
    }

    #[tokio::test]
    async fn a_line_over_the_limit_ends_the_connection() {
        let desk = desk(3000, 0);
        let (host, mut sender) = tokio::io::duplex(1024);
        let (served, replies) = tokio::join!(serve(host, &desk), async move {
            let long = format!("real-up\n{}\nreal-up\n", "x".repeat(MAX_LINE));
            sender.write_all(long.as_bytes()).await.unwrap();
            let mut replies = String::new();
            sender.read_to_string(&mut replies).await.unwrap();
            replies
        });
        served.unwrap();
        assert_eq!(
            replies,
            format!("held 3500 W, 0 var\nrefused: a line over {MAX_LINE} bytes\n")
        );
        assert_eq!(
            *desk.watch().borrow(),
            Offer {
                setpoint_w: 3500,
                setpoint_var: 0
            }
        );
    }

    #[tokio::test]
    async fn a_line_just_under_the_limit_is_still_read() {
        let desk = desk(3000, 0);
        let (host, mut sender) = tokio::io::duplex(1024);
        let (served, replies) = tokio::join!(serve(host, &desk), async move {
            // MAX_LINE bytes with the newline.
            let line = format!("{}real-up\n", " ".repeat(MAX_LINE - 8));
            sender.write_all(line.as_bytes()).await.unwrap();
            sender.shutdown().await.unwrap();
            let mut replies = String::new();
            sender.read_to_string(&mut replies).await.unwrap();
            replies
        });
        served.unwrap();
        assert_eq!(replies, "held 3500 W, 0 var\n");
    }

    #[tokio::test]
    async fn send_writes_the_command_and_returns_the_reply() {
        let desk = desk(0, 0);
        let (host, sender) = tokio::io::duplex(1024);
        let (served, reply) =
            tokio::join!(serve(host, &desk), send_over(sender, Command::ReactiveUp));
        served.unwrap();
        assert_eq!(reply.unwrap(), "held 0 W, 550 var");
    }

    #[tokio::test]
    async fn send_fails_if_the_host_hangs_up_without_a_reply() {
        let (host, sender) = tokio::io::duplex(1024);
        drop(host);
        let error = send_over(sender, Command::RealUp).await.unwrap_err();
        assert!(
            matches!(
                error.kind(),
                io::ErrorKind::UnexpectedEof | io::ErrorKind::BrokenPipe
            ),
            "{error}"
        );
    }
}
