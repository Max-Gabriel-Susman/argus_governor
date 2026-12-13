use governor_core::lease::{LeaseStatus, Rejected};
use governor_core::units::{Vars, Watts};
use governor_modbus::rtu::request_length;
use governor_node::link::mailbox::Doorbell;
use governor_node::site;
use tokio::net::TcpListener;

use super::*;

const NONCE: BootNonce = BootNonce(0x0000_00AB_CDEF_0123);

fn lease(sequence: u32, watts: i32, duration_ms: u64) -> governor_core::lease::Lease {
    governor_core::lease::Lease {
        issuer: site::HOST,
        boot_nonce: NONCE,
        sequence,
        setpoint: Watts(watts),
        reactive: Vars(0),
        duration: Duration::from_millis(duration_ms),
    }
}

/// The link's events until one that `stop` picks, which it returns.
async fn until(
    events: &mut mpsc::Receiver<(Event, Instant)>,
    stop: impl Fn(&Event) -> bool,
) -> Event {
    loop {
        let (event, _) = events.recv().await.expect("the link is running");
        if stop(&event) {
            return event;
        }
    }
}

/// The first telemetry read at or after `since`: the channel may still hold
/// older readings, taken before the test moved time on.
async fn telemetry_since(
    events: &mut mpsc::Receiver<(Event, Instant)>,
    since: Instant,
) -> governor_node::link::Telemetry {
    loop {
        let (event, at) = events.recv().await.expect("the link is running");
        if let (Event::Telemetry(t), true) = (&event, at >= since) {
            return *t;
        }
    }
}

fn telemetry(event: &Event) -> Option<&governor_node::link::Telemetry> {
    match event {
        Event::Telemetry(t) => Some(t),
        _ => None,
    }
}

#[tokio::test(start_paused = true)]
async fn the_node_inside_the_gateway_takes_a_lease_through_its_own_slave_and_lets_it_lapse() {
    let clock = Clock::tokio();
    let node = internal(NONCE, clock.now());
    tokio::spawn(step(node.clone(), clock, site::PERIOD));
    let port = open(&Wire::Internal, Some(node), clock.now()).unwrap();
    let (leases, from_gateway) = mpsc::channel(4);
    let (to_gateway, mut events) = mpsc::channel(16);
    let (_restarts, restarts_rx) = mpsc::channel(4);
    tokio::spawn(run(
        port,
        config(&Wire::Internal),
        clock,
        from_gateway,
        restarts_rx,
        to_gateway,
    ));
    let first = until(&mut events, |e| telemetry(e).is_some()).await;
    assert_eq!(telemetry(&first).unwrap().boot_nonce, NONCE);
    leases
        .send(Received {
            lease: lease(1, 2000, 2000),
            at: clock.now(),
        })
        .await
        .unwrap();
    assert_eq!(
        until(&mut events, |e| !matches!(
            e,
            Event::Telemetry(_) | Event::Boot { .. }
        ))
        .await,
        Event::Accepted { sequence: 1 }
    );
    // The same sequence again is stale, and the reason comes back.
    leases
        .send(Received {
            lease: lease(1, 2000, 2000),
            at: clock.now(),
        })
        .await
        .unwrap();
    assert_eq!(
        until(&mut events, |e| !matches!(
            e,
            Event::Telemetry(_) | Event::Boot { .. }
        ))
        .await,
        Event::Refused {
            sequence: 1,
            why: Some(Rejected::StaleSequence)
        }
    );
    // A second later the output is on its way up; once the lease has run
    // out it lapses, and the output ramps back to 0.
    tokio::time::sleep(Duration::from_secs(1)).await;
    let t = telemetry_since(&mut events, clock.now()).await;
    assert!(
        matches!(t.lease, LeaseStatus::Valid { .. }),
        "{:?}",
        t.lease
    );
    assert!(t.output_w > 0);
    tokio::time::sleep(Duration::from_secs(6)).await;
    let t = telemetry_since(&mut events, clock.now()).await;
    assert!(
        matches!(t.lease, LeaseStatus::Lapsed { .. }),
        "{:?}",
        t.lease
    );
    assert_eq!(t.output_w, 0);
}

#[tokio::test(start_paused = true)]
async fn the_node_inside_the_gateway_says_how_it_started_and_takes_only_its_own_restart() {
    let clock = Clock::tokio();
    let node = internal(NONCE, clock.now());
    tokio::spawn(step(node.clone(), clock, site::PERIOD));
    let port = open(&Wire::Internal, Some(node.clone()), clock.now()).unwrap();
    let (_leases, from_gateway) = mpsc::channel(4);
    let (to_gateway, mut events) = mpsc::channel(16);
    let (restarts, restarts_rx) = mpsc::channel(4);
    tokio::spawn(run(
        port,
        config(&Wire::Internal),
        clock,
        from_gateway,
        restarts_rx,
        to_gateway,
    ));
    // The simulated node's record, under the nonce it was started with.
    assert_eq!(
        until(&mut events, |e| matches!(e, Event::Boot { .. })).await,
        Event::Boot {
            nonce: NONCE,
            record: BootRecord::SIMULATED
        }
    );
    // A request for another start of the node is refused, and nothing is
    // asked of the runtime.
    let other = BootNonce(NONCE.0 + 1);
    restarts.send(other).await.unwrap();
    assert_eq!(
        until(&mut events, |e| matches!(e, Event::Restart { .. })).await,
        Event::Restart {
            nonce: other,
            outcome: governor_node::link::master::Restart::Refused(
                governor_modbus::ExceptionCode::IllegalDataValue
            )
        }
    );
    assert!(!node.lock().unwrap().restart_requested());
    // Its own nonce is taken.
    restarts.send(NONCE).await.unwrap();
    assert_eq!(
        until(&mut events, |e| matches!(e, Event::Restart { .. })).await,
        Event::Restart {
            nonce: NONCE,
            outcome: governor_node::link::master::Restart::Taken
        }
    );
    assert!(node.lock().unwrap().restart_requested());
}

/// A node on the far end of a TCP stream, as QEMU's COM3 hands it over:
/// RTU frames, answered by a runtime of the node's own, one connection
/// after another.
async fn tcp_node(listener: TcpListener, boot_nonce: BootNonce, connections: usize) {
    let clock = Clock::tokio();
    let node = internal(boot_nonce, clock.now());
    tokio::spawn(step(node.clone(), clock, site::PERIOD));
    for _ in 0..connections {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut buf = Vec::new();
        let mut chunk = [0; 64];
        loop {
            let n = match stream.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            buf.extend_from_slice(&chunk[..n]);
            while let Ok(Length::Is(len)) = request_length(&buf) {
                if buf.len() < len {
                    break;
                }
                let frame: Vec<u8> = buf.drain(..len).collect();
                let (address, pdu) = rtu::split(&frame).unwrap();
                let mut out = [0; MAX_ADU];
                let n = node
                    .lock()
                    .unwrap()
                    .link_frame(address, pdu, clock.now(), &mut out);
                if let Some(n) = n {
                    // In two pieces, as a stream may deliver it.
                    stream.write_all(&out[..3]).await.unwrap();
                    stream.write_all(&out[3..n]).await.unwrap();
                }
            }
        }
    }
}

#[tokio::test]
async fn a_node_over_tcp_answers_and_the_link_connects_again_after_a_drop() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let wire = Wire::Tcp(address);
    let clock = Clock::tokio();
    let port = open(&wire, None, clock.now()).unwrap();
    let (leases, from_gateway) = mpsc::channel(4);
    let (to_gateway, mut events) = mpsc::channel(16);
    let (_restarts, restarts_rx) = mpsc::channel(4);
    tokio::spawn(run(
        port,
        config(&wire),
        clock,
        from_gateway,
        restarts_rx,
        to_gateway,
    ));
    // The first connection takes one lease and then drops.
    let one = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        drop(stream.read(&mut [0; 8]).await);
        drop(stream);
        listener
    });
    let listener = one.await.unwrap();
    tokio::spawn(tcp_node(listener, NONCE, 1));
    let first = tokio::time::timeout(
        Duration::from_secs(5),
        until(&mut events, |e| telemetry(e).is_some()),
    )
    .await
    .expect("telemetry once the link connects again");
    assert_eq!(telemetry(&first).unwrap().boot_nonce, NONCE);
    leases
        .send(Received {
            lease: lease(4, 1500, 6000),
            at: clock.now(),
        })
        .await
        .unwrap();
    let got = tokio::time::timeout(
        Duration::from_secs(5),
        until(&mut events, |e| {
            !matches!(e, Event::Telemetry(_) | Event::Boot { .. })
        }),
    )
    .await
    .unwrap();
    assert_eq!(got, Event::Accepted { sequence: 4 });
}

/// A line around a buffer, for the framing alone.
fn line() -> Line {
    let clock = Clock::tokio();
    let LinkPort(line) = open(
        &Wire::Tcp("127.0.0.1:9".parse().unwrap()),
        None,
        clock.now(),
    )
    .unwrap();
    line
}

#[tokio::test]
async fn frames_are_cut_by_their_length_and_bad_ones_are_dropped_and_counted() {
    let mut line = line();
    let mut frame = [0; MAX_ADU];
    let response = governor_modbus::Response::WriteMultipleRegisters {
        address: 0,
        quantity: 13,
    };
    let len = rtu::encode(&mut frame, 1, &response).unwrap();
    // Half a frame is nothing yet; the rest makes it whole.
    line.buf.extend_from_slice(&frame[..4]);
    assert_eq!(line.take(), None);
    line.buf.extend_from_slice(&frame[4..len]);
    assert_eq!(line.take(), Some((1, frame[1..len - 2].to_vec())));
    assert!(line.buf.is_empty());
    // A bad CRC.
    let mut bad = frame;
    bad[len - 1] ^= 0xFF;
    line.buf.extend_from_slice(&bad[..len]);
    assert_eq!(line.take(), None);
    assert_eq!(line.dropped, 1);
    // A function code no response has.
    line.buf.extend_from_slice(&[1, 0x2B, 0, 0]);
    assert_eq!(line.take(), None);
    assert_eq!(line.dropped, 2);
    assert!(line.buf.is_empty());
}

/// A pseudo-terminal: the far end, where a test plays the node, and the
/// path of the near end, which the link opens as its serial port.
fn pty() -> (std::fs::File, PathBuf) {
    use std::os::fd::FromRawFd;
    // SAFETY: plain calls on a descriptor that posix_openpt returned and
    // that nothing else owns; ptsname_r writes at most `name.len()` bytes.
    unsafe {
        let fd = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY);
        assert!(fd >= 0, "{}", io::Error::last_os_error());
        assert_eq!(libc::grantpt(fd), 0);
        assert_eq!(libc::unlockpt(fd), 0);
        let mut name = [0 as libc::c_char; 128];
        assert_eq!(libc::ptsname_r(fd, name.as_mut_ptr(), name.len()), 0);
        let path = std::ffi::CStr::from_ptr(name.as_ptr()).to_str().unwrap();
        (std::fs::File::from_raw_fd(fd), PathBuf::from(path))
    }
}

/// Reads requests off the far end of a pseudo-terminal, each with when its
/// first byte came, answering each with `answer`.
fn serial_node(
    mut far: std::fs::File,
    answer: impl Fn(u8, &[u8], &mut [u8; MAX_ADU]) -> Option<usize> + Send + 'static,
) -> std::sync::mpsc::Receiver<std::time::Instant> {
    use std::io::{Read, Write};
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let mut chunk = [0; 64];
        let mut first = None;
        loop {
            let n = match far.read(&mut chunk) {
                Ok(0) | Err(_) => return,
                Ok(n) => n,
            };
            first.get_or_insert_with(std::time::Instant::now);
            buf.extend_from_slice(&chunk[..n]);
            while let Ok(Length::Is(len)) = request_length(&buf) {
                if buf.len() < len {
                    break;
                }
                let frame: Vec<u8> = buf.drain(..len).collect();
                if tx.send(first.take().unwrap()).is_err() {
                    return;
                }
                let (address, pdu) = rtu::split(&frame).unwrap();
                let mut out = [0; MAX_ADU];
                if let Some(n) = answer(address, pdu, &mut out) {
                    far.write_all(&out[..n]).unwrap();
                }
                if !buf.is_empty() {
                    first = Some(std::time::Instant::now());
                }
            }
        }
    });
    rx
}

/// 8N1: this sandbox's kernel refuses parity on a pseudo-terminal, so the
/// even parity the link defaults to is a check on real ports.
fn format(baud: u32) -> Format {
    Format {
        parity: governor_modbus::rtu::line::Parity::None,
        stop_bits: 1,
        ..Format::rtu(baud)
    }
}

#[tokio::test]
async fn a_node_on_a_serial_port_answers_and_takes_a_lease() {
    let (far, path) = pty();
    let clock = Clock::tokio();
    let node = internal(NONCE, clock.now());
    tokio::spawn(step(node.clone(), clock, site::PERIOD));
    let wire = Wire::Serial {
        path,
        format: format(19_200),
    };
    // The near end opens first: a pseudo-terminal's far end reads an error
    // until something has.
    let port = open(&wire, None, clock.now()).unwrap();
    let _requests = serial_node(far, move |address, pdu, out| {
        node.lock()
            .unwrap()
            .link_frame(address, pdu, clock.now(), out)
    });
    let (leases, from_gateway) = mpsc::channel(4);
    let (to_gateway, mut events) = mpsc::channel(16);
    let (_restarts, restarts_rx) = mpsc::channel(4);
    tokio::spawn(run(
        port,
        config(&wire),
        clock,
        from_gateway,
        restarts_rx,
        to_gateway,
    ));
    let first = tokio::time::timeout(
        Duration::from_secs(5),
        until(&mut events, |e| telemetry(e).is_some()),
    )
    .await
    .expect("telemetry over the serial port");
    assert_eq!(telemetry(&first).unwrap().boot_nonce, NONCE);
    leases
        .send(Received {
            lease: lease(7, 1000, 4000),
            at: clock.now(),
        })
        .await
        .unwrap();
    let got = tokio::time::timeout(
        Duration::from_secs(5),
        until(&mut events, |e| {
            !matches!(e, Event::Telemetry(_) | Event::Boot { .. })
        }),
    )
    .await
    .unwrap();
    assert_eq!(got, Event::Accepted { sequence: 7 });
}

#[tokio::test]
async fn requests_on_a_serial_line_keep_the_silence_rtu_needs_between_them() {
    let (far, path) = pty();
    let clock = Clock::tokio();
    // A slow line, so the silence is long enough to measure: at 1200 baud a
    // character is about 9 ms.
    let format = format(1200);
    let timing = Timing::new(format);
    let LinkPort(mut line) = open(&Wire::Serial { path, format }, None, clock.now()).unwrap();
    let requests = serial_node(far, |_, _, _| None);
    let mut frame = [0; MAX_ADU];
    let request = governor_modbus::Request::ReadHoldingRegisters {
        address: 100,
        quantity: 36,
    };
    let len = rtu::encode(&mut frame, 1, &request).unwrap();
    line.send(&frame[..len], &clock).await;
    line.send(&frame[..len], &clock).await;
    let one = requests.recv_timeout(Duration::from_secs(5)).unwrap();
    let two = requests.recv_timeout(Duration::from_secs(5)).unwrap();
    // The second may start only once the first is on the wire and the line
    // has been quiet for three and a half characters after it.
    let least = Duration::from_nanos(len as u64 * timing.char_ns + timing.inter_frame_ns);
    assert!(
        two - one >= least,
        "{:?} apart, at least {least:?}",
        two - one
    );
}

#[test]
fn a_serial_port_whose_far_end_hangs_up_says_so_instead_of_spinning() {
    let (far, path) = pty();
    let (done, finished) = std::sync::mpsc::channel();
    // Its own thread and runtime: a read that spun would never yield, and
    // would take whatever thread ran it.
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let serial = Serial::open(&path, format(19_200)).unwrap();
            drop(far);
            let mut buf = [0; 16];
            let read = tokio::time::timeout(Duration::from_secs(1), serial.read(&mut buf));
            done.send(read.await.map(|r| r.map_err(|e| e.kind())))
                .unwrap();
        });
    });
    let read = finished
        .recv_timeout(Duration::from_secs(5))
        .expect("the read gave the runtime back");
    assert_eq!(read, Ok(Err(io::ErrorKind::UnexpectedEof)));
}

#[tokio::test]
async fn a_request_throws_away_what_was_left_of_an_earlier_reply() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let clock = Clock::tokio();
    let LinkPort(mut line) = open(&Wire::Tcp(address), None, clock.now()).unwrap();
    let mut reply = [0; MAX_ADU];
    let response = governor_modbus::Response::WriteMultipleRegisters {
        address: 0,
        quantity: 13,
    };
    let len = rtu::encode(&mut reply, 1, &response).unwrap();
    // The far end answers the request whole.
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = [0; 8];
        stream.read_exact(&mut request).await.unwrap();
        stream.write_all(&reply[..len]).await.unwrap();
        // Held open until the test is done with it.
        drop(stream.read(&mut [0; 1]).await);
    });
    // The start of a reply that came too late, to a request timed out.
    line.buf.extend_from_slice(&[1, 0x03, 72]);
    line.send(&[1, 0x03, 0, 100, 0, 36, 0x44, 0x0B], &clock)
        .await;
    let frame = tokio::time::timeout(Duration::from_secs(5), line.frame(&clock))
        .await
        .expect("the reply to this request");
    assert_eq!(frame, (1, reply[1..len - 2].to_vec()));
    assert_eq!(line.dropped, 0);
}

/// The PSE's side of the mailbox, played by a runtime of the node's own:
/// a register block that answers each request as the doorbell rings for
/// it, with knobs for the troubles the gateway has to ride out.
#[derive(Default)]
struct Block {
    registers: std::collections::HashMap<u64, u32>,
    /// The PSE stops reading requests.
    stuck: bool,
    /// The next reply goes out as another protocol's message.
    foreign: bool,
    /// The next reply's last byte is changed after the PSE wrote it.
    tear: bool,
    /// Every register reads as all ones.
    gone: bool,
    /// Writes the gateway made to the PSE-to-host doorbell.
    cleared: u32,
}

#[derive(Clone)]
struct FakeMailbox {
    block: Arc<Mutex<Block>>,
    node: Internal,
    clock: Clock,
}

impl vfio::Registers for FakeMailbox {
    fn read(&mut self, offset: u64) -> io::Result<u32> {
        let block = self.block.lock().unwrap();
        if block.gone {
            return Ok(u32::MAX);
        }
        Ok(block.registers.get(&offset).copied().unwrap_or(0))
    }

    fn write(&mut self, offset: u64, value: u32) -> io::Result<()> {
        use governor_node::link::mailbox::{self as wire, Doorbell, Message, offset as at};
        let mut block = self.block.lock().unwrap();
        block.registers.insert(offset, value);
        if offset == at::TO_HOST_DOORBELL {
            block.cleared += 1;
        }
        if offset != at::TO_PSE_DOORBELL || block.stuck {
            return Ok(());
        }
        let Some(Message::Frame(len)) = Doorbell(value).message() else {
            return Ok(());
        };
        // The PSE reads the request and clears its doorbell.
        let words: Vec<u32> = (0..wire::words_for(len) as u64)
            .map(|i| block.registers[&(at::TO_PSE_MESSAGE + 4 * i)])
            .collect();
        let mut request = [0; wire::MAX_LEN];
        wire::bytes(&words, &mut request[..len]);
        block.registers.insert(at::TO_PSE_DOORBELL, 0);
        let Ok((address, pdu)) = rtu::split(&request[..len]) else {
            return Ok(());
        };
        let mut reply = [0; MAX_ADU];
        let Some(n) =
            self.node
                .lock()
                .unwrap()
                .link_frame(address, pdu, self.clock.now(), &mut reply)
        else {
            return Ok(());
        };
        if std::mem::take(&mut block.tear) {
            reply[n - 1] ^= 0xFF;
        }
        let (words, count) = wire::words(&reply[..n]).expect("every reply fits");
        for (i, word) in words[..count].iter().enumerate() {
            block
                .registers
                .insert(at::TO_HOST_MESSAGE + 4 * i as u64, *word);
        }
        let mut bell = Doorbell::ring(n).0;
        if std::mem::take(&mut block.foreign) {
            // Protocol 3, as Linux's ISH driver numbers its management
            // messages.
            bell = (bell & !(0xF << 10)) | (3 << 10);
        }
        block.registers.insert(at::TO_HOST_DOORBELL, bell);
        Ok(())
    }
}

/// What a test holds of the link over a fake mailbox: the block, the lease
/// sender and the events.
type MailboxLink = (
    Arc<Mutex<Block>>,
    mpsc::Sender<Received>,
    mpsc::Receiver<(Event, Instant)>,
);

/// The link over a fake mailbox, with a node behind it.
fn mailbox_link(clock: Clock) -> MailboxLink {
    let node = internal(NONCE, clock.now());
    tokio::spawn(step(node.clone(), clock, site::PERIOD));
    let block = Arc::new(Mutex::new(Block::default()));
    let fake = FakeMailbox {
        block: block.clone(),
        node,
        clock,
    };
    let wire = Wire::Mailbox {
        device: "0000:00:1d.0".into(),
    };
    let port = LinkPort(Line {
        port: Port::Mailbox(Mailbox::new(Box::new(fake), "0000:00:1d.0".into())),
        buf: Vec::new(),
        timing: Timing::new(Format::rtu(19_200)),
        busy: clock.now(),
        dropped: 0,
    });
    let (leases, from_gateway) = mpsc::channel(4);
    let (to_gateway, events) = mpsc::channel(16);
    let (restarts, restarts_rx) = mpsc::channel(4);
    // The restart channel stays open for as long as the test runs.
    std::mem::forget(restarts);
    tokio::spawn(run(
        port,
        config(&wire),
        clock,
        from_gateway,
        restarts_rx,
        to_gateway,
    ));
    (block, leases, events)
}

#[tokio::test(start_paused = true)]
async fn a_node_behind_the_mailbox_answers_and_takes_a_lease() {
    let clock = Clock::tokio();
    let (block, leases, mut events) = mailbox_link(clock);
    let first = until(&mut events, |e| telemetry(e).is_some()).await;
    assert_eq!(telemetry(&first).unwrap().boot_nonce, NONCE);
    leases
        .send(Received {
            lease: lease(1, 2000, 2000),
            at: clock.now(),
        })
        .await
        .unwrap();
    assert_eq!(
        until(&mut events, |e| !matches!(
            e,
            Event::Telemetry(_) | Event::Boot { .. }
        ))
        .await,
        Event::Accepted { sequence: 1 }
    );
    tokio::time::sleep(Duration::from_secs(1)).await;
    let t = telemetry_since(&mut events, clock.now()).await;
    assert!(t.output_w > 0);
    // Every reply's doorbell was cleared once it was read.
    let block = block.lock().unwrap();
    assert!(block.cleared > 0);
    assert_eq!(
        block.registers[&governor_node::link::mailbox::offset::TO_HOST_DOORBELL],
        0
    );
}

#[tokio::test(start_paused = true)]
async fn a_foreign_message_and_a_torn_reply_are_dropped_and_the_link_goes_on() {
    let clock = Clock::tokio();
    let (block, _leases, mut events) = mailbox_link(clock);
    until(&mut events, |e| telemetry(e).is_some()).await;
    {
        let mut block = block.lock().unwrap();
        block.foreign = true;
    }
    tokio::time::sleep(Duration::from_secs(2)).await;
    let cleared = block.lock().unwrap().cleared;
    assert!(
        !block.lock().unwrap().foreign,
        "the foreign message went out"
    );
    block.lock().unwrap().tear = true;
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(!block.lock().unwrap().tear, "the torn reply went out");
    // Both were cleared, and telemetry still comes after them.
    assert!(block.lock().unwrap().cleared > cleared);
    let t = telemetry_since(&mut events, clock.now()).await;
    assert_eq!(t.boot_nonce, NONCE);
}

#[tokio::test(start_paused = true)]
async fn a_pse_that_stops_reading_or_a_block_that_reads_as_all_ones_gets_no_writes() {
    let clock = Clock::tokio();
    let (block, _leases, mut events) = mailbox_link(clock);
    until(&mut events, |e| telemetry(e).is_some()).await;
    // The PSE stops reading: the request it holds stays as it was, and the
    // next ones aren't written over it.
    block.lock().unwrap().stuck = true;
    tokio::time::sleep(Duration::from_secs(1)).await;
    let after = block.lock().unwrap().registers.clone();
    use governor_node::link::mailbox::offset as at;
    let request = |r: &std::collections::HashMap<u64, u32>| {
        (0..32u64)
            .map(|i| r.get(&(at::TO_PSE_MESSAGE + 4 * i)).copied())
            .collect::<Vec<_>>()
    };
    // One request may have gone out as the knob was set; after it, none.
    tokio::time::sleep(Duration::from_secs(2)).await;
    let later = block.lock().unwrap().registers.clone();
    assert_eq!(request(&after), request(&later));
    assert!(Doorbell(later[&at::TO_PSE_DOORBELL]).busy());
    // All ones: nothing is written at all.
    {
        let mut block = block.lock().unwrap();
        block.stuck = false;
        block.gone = true;
        block.registers.clear();
    }
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(block.lock().unwrap().registers.is_empty());
}
