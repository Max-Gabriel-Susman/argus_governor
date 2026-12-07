//! The field network: Modbus TCP from the node's field master, on the
//! second Ethernet port, through embassy-net's TCP/IP stack (smoltcp).
//!
//! - The stack has the node's static IPv4 address from its configuration,
//!   no router, no DHCP and no DNS. Its runner task moves frames between
//!   the port and the stack.
//! - A connection task for each slave there, the PLC and the battery's
//!   controller, keeps a TCP connection to it, made again whenever it
//!   breaks. It sends what the field task leaves in its outbox, puts the
//!   bytes it reads back into frames (governor_modbus::tcp::Stream), and
//!   hands each to the runtime, which counts only the reply its master is
//!   waiting for (governor_node::field).
//! - The field task asks the master what to do, as the serial one does:
//!   a request goes in its slave's outbox, or is dropped when that slave's
//!   connection is down, so it times out as a silent slave's does.
//!
//! What the tasks share is in the node's state, under the same rule as the
//! rest: touched only with interrupts masked, and only briefly.

use core::future::{Future, poll_fn};
use core::pin::{Pin, pin};
use core::task::{Context, Poll, Waker};
use core::time::Duration;

use embassy_net::tcp::TcpSocket;
use embassy_net::{IpAddress, IpEndpoint, Ipv4Address, Ipv4Cidr, Runner, Stack, StackResources};
use embassy_time::{Timer, with_timeout};
use governor_modbus::tcp;
use governor_node::config::{Endpoint, Network};
use governor_node::field::{Action, MAX_FRAME, Who};
use static_cell::StaticCell;

use super::{instant, nanos, with_node};
use crate::nic::Port;
use crate::time;

/// The stack's sockets: one for each slave.
const SOCKETS: usize = 2;

/// Each connection's buffers: room for several of the longest frame.
const BUFFER: usize = 1024;

/// How long a connection may take to be made.
const CONNECT_WITHIN: Duration = Duration::from_millis(1000);

/// How long to wait before making a broken connection again: short, as a
/// slave back from a blip should be polled again soon, and long enough
/// that a dead one costs little.
const AGAIN_AFTER: Duration = Duration::from_millis(250);

static RESOURCES: StaticCell<StackResources<SOCKETS>> = StaticCell::new();

/// What the field task and the connection tasks share.
pub(super) struct Net {
    slots: [Slot; 2],
    /// The field task has something to look at.
    news: bool,
    waker: Option<Waker>,
}

/// One slave's connection.
struct Slot {
    up: bool,
    /// A request waiting to go: its length in `frame`.
    outbox: Option<usize>,
    frame: [u8; MAX_FRAME],
    waker: Option<Waker>,
    /// Connections made, and requests dropped while it was down.
    connects: u32,
    dropped: u32,
}

impl Net {
    pub(super) const fn new() -> Self {
        Self {
            slots: [const {
                Slot {
                    up: false,
                    outbox: None,
                    frame: [0; MAX_FRAME],
                    waker: None,
                    connects: 0,
                    dropped: 0,
                }
            }; 2],
            news: false,
            waker: None,
        }
    }

    /// Connections up now, connections made in all, and requests dropped
    /// while their slave's was down, for the status line.
    pub(super) fn counts(&self) -> (u32, u32, u32) {
        self.slots.iter().fold((0, 0, 0), |(up, made, dropped), s| {
            (up + u32::from(s.up), made + s.connects, dropped + s.dropped)
        })
    }

    fn tell_field(&mut self) {
        self.news = true;
        if let Some(waker) = self.waker.take() {
            waker.wake();
        }
    }
}

fn index(who: Who) -> usize {
    match who {
        Who::Plc => 0,
        Who::Battery => 1,
    }
}

fn with_net<R>(f: impl FnOnce(&mut Net) -> R) -> R {
    with_node(|n| f(n.net.as_mut().expect("the field network")))
}

fn address(a: [u8; 4]) -> Ipv4Address {
    Ipv4Address::new(a[0], a[1], a[2], a[3])
}

/// The stack on `port`, at the node's address, and its runner.
pub fn stack(port: Port, network: &Network, seed: u64) -> (Stack<'static>, Runner<'static, Port>) {
    let config = embassy_net::Config::ipv4_static(embassy_net::StaticConfigV4 {
        address: Ipv4Cidr::new(address(network.address), network.prefix),
        gateway: None,
        dns_servers: Default::default(),
    });
    embassy_net::new(port, config, RESOURCES.init(StackResources::new()), seed)
}

/// The stack's runner: frames between the port and the stack, for good.
#[embassy_executor::task]
pub async fn runner(mut runner: Runner<'static, Port>) -> ! {
    runner.run().await
}

/// What woke a connection task.
enum Woke {
    /// A request in the outbox.
    Send(usize),
    /// Bytes read into the buffer, or None when the connection ended.
    Read(Option<usize>),
}

/// The connection to slave `who` at `at`, for good.
#[embassy_executor::task(pool_size = 2)]
pub async fn connection(stack: Stack<'static>, who: Who, at: Endpoint) {
    let slot = index(who);
    let remote = IpEndpoint::new(IpAddress::Ipv4(address(at.address)), at.port);
    let mut rx = [0u8; BUFFER];
    let mut tx = [0u8; BUFFER];
    let mut read = [0u8; BUFFER];
    stack.wait_config_up().await;
    loop {
        let mut socket = TcpSocket::new(stack, &mut rx, &mut tx);
        // A request is one small segment; waiting to batch it with more
        // would only delay it.
        socket.set_nagle_enabled(false);
        if let Ok(Ok(())) = with_timeout(
            embassy_time::Duration::from_micros(CONNECT_WITHIN.as_micros() as u64),
            socket.connect(remote),
        )
        .await
        {
            with_net(|net| {
                let s = &mut net.slots[slot];
                s.up = true;
                s.connects = s.connects.wrapping_add(1);
                s.outbox = None;
            });
            serve(&mut socket, who, &mut read).await;
            with_net(|net| {
                net.slots[slot].up = false;
                net.slots[slot].outbox = None;
            });
        }
        socket.abort();
        // Let the reset go out before the socket goes.
        let _ = with_timeout(embassy_time::Duration::from_millis(20), socket.flush()).await;
        drop(socket);
        Timer::after_micros(AGAIN_AFTER.as_micros() as u64).await;
    }
}

/// Serves a connection that's up until it breaks, or until the slave sends
/// something that isn't Modbus TCP.
async fn serve(socket: &mut TcpSocket<'_>, who: Who, read: &mut [u8; BUFFER]) {
    let slot = index(who);
    let mut stream = tcp::Stream::new();
    loop {
        let woke = poll_fn(|cx: &mut Context<'_>| {
            let waiting = with_net(|net| {
                let s = &mut net.slots[slot];
                match s.outbox {
                    Some(len) => Some(len),
                    None => {
                        s.waker = Some(cx.waker().clone());
                        None
                    }
                }
            });
            if let Some(len) = waiting {
                return Poll::Ready(Woke::Send(len));
            }
            // The read future registers the socket's waker when there's
            // nothing to read, so either wakes this task.
            match pin!(socket.read(read)).poll(cx) {
                Poll::Ready(Ok(0) | Err(_)) => Poll::Ready(Woke::Read(None)),
                Poll::Ready(Ok(n)) => Poll::Ready(Woke::Read(Some(n))),
                Poll::Pending => Poll::Pending,
            }
        })
        .await;
        match woke {
            Woke::Send(len) => {
                let mut frame = [0u8; MAX_FRAME];
                with_net(|net| {
                    let s = &mut net.slots[slot];
                    frame[..len].copy_from_slice(&s.frame[..len]);
                    s.outbox = None;
                });
                // A slave that stops taking bytes mustn't hold the task: with
                // no room for a whole request, the connection is made again.
                let room = socket.send_capacity() - socket.send_queue();
                if room < len || !socket.may_send() {
                    return;
                }
                let mut sent = 0;
                while sent < len {
                    match socket.write(&frame[sent..len]).await {
                        Ok(n) if n > 0 => sent += n,
                        _ => return,
                    }
                }
            }
            Woke::Read(None) => return,
            Woke::Read(Some(n)) => {
                let mut bytes = &read[..n];
                while !bytes.is_empty() {
                    let taken = stream.push(bytes);
                    bytes = &bytes[taken..];
                    match stream.frame() {
                        Some(Ok((header, pdu))) => {
                            let now = time::now_ns();
                            with_node(|n| {
                                n.runtime.field_tcp(who, header, pdu, instant(now));
                                if let Some(net) = &mut n.net {
                                    net.tell_field();
                                }
                            });
                        }
                        // Not Modbus TCP: no telling where its next frame
                        // starts, so the connection is made again.
                        Some(Err(_)) => return,
                        None => {}
                    }
                }
            }
        }
    }
}

/// Until a connection task has news for the field task, or until `ns`.
struct News {
    timer: Timer,
}

impl Future for News {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let news = with_net(|net| {
            if net.news {
                net.news = false;
                true
            } else {
                net.waker = Some(cx.waker().clone());
                false
            }
        });
        if news {
            return Poll::Ready(());
        }
        Pin::new(&mut self.timer).poll(cx)
    }
}

/// The field's master over the network, a request at a time.
#[embassy_executor::task]
pub async fn field() {
    let mut out = [0u8; MAX_FRAME];
    loop {
        let now = time::now_ns();
        let action = with_node(|n| {
            let action = n.runtime.field_poll(instant(now), &mut out);
            if let Some(Action::Send(len)) = action {
                let to = n.runtime.field().and_then(|f| f.sending_to());
                if let (Some(net), Some(who)) = (&mut n.net, to) {
                    let s = &mut net.slots[index(who)];
                    if s.up {
                        s.frame[..len].copy_from_slice(&out[..len]);
                        s.outbox = Some(len);
                        if let Some(waker) = s.waker.take() {
                            waker.wake();
                        }
                    } else {
                        s.dropped = s.dropped.wrapping_add(1);
                    }
                }
            }
            action
        });
        match action {
            // Handed over: the master waits for the reply from here.
            Some(Action::Send(_)) => {}
            Some(Action::Wait(at)) => {
                let at = nanos(at);
                News {
                    timer: Timer::at(embassy_time::Instant::from_micros(at.div_ceil(1000))),
                }
                .await;
            }
            None => return,
        }
    }
}
