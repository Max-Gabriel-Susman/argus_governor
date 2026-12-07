use std::collections::VecDeque;

use governor_dnp3::app::{self, Iin, function};
use governor_dnp3::link::{self, Header, MAX_FRAME, MAX_USER_DATA, Parser, primary};
use governor_dnp3::transport::{Reassembler, Segmenter};
use tokio::io::{DuplexStream, duplex};
use tokio::sync::watch;

use super::*;
use crate::health::ControlHealth;
use crate::store::Store;
use crate::telemetry::{Backlog, Behind};

/// A read of class 0, the current value of every point.
const CLASS_0: [u8; 3] = [60, 1, 0x06];
/// A read of the events in classes 1, 2 and 3.
const CLASSES_123: [u8; 9] = [60, 2, 0x06, 60, 3, 0x06, 60, 4, 0x06];

fn sample(time_ms: u64, output_w: i32, lease_w: Option<i32>) -> Sample {
    Sample {
        time_ms,
        output_w,
        output_var: -output_w,
        soc_permille: 500,
        lease_w,
        lease_var: lease_w.map(|_| 0),
    }
}

/// An uplink on tokio's clock, its telemetry over a store in RAM, the
/// sender of its samples and the control loop's end of the lease channel,
/// which the test keeps so neither closes.
fn uplink(
    endpoint: Endpoint,
    capacity: usize,
) -> (
    Uplink,
    Telemetry,
    Behind,
    mpsc::Sender<Sample>,
    mpsc::Receiver<Received>,
) {
    let (leases, leases_rx) = mpsc::channel(16);
    let (samples_tx, samples) = mpsc::channel(16);
    let health = Meter::new(watch::channel(ControlHealth::default()).1, Clock::tokio());
    let uplink = Uplink::new(
        endpoint,
        ADDRESS,
        MASTER,
        Clock::tokio(),
        samples,
        leases,
        health,
    );
    let (backlog, _) = watch::channel(Backlog::default());
    let behind = Behind::default();
    let telemetry = Telemetry::new(Store::in_memory(capacity, 9), backlog, behind.clone());
    (uplink, telemetry, behind, samples_tx, leases_rx)
}

fn endpoint() -> Endpoint {
    Endpoint::Listen("127.0.0.1:20000".parse().unwrap())
}

/// One object from a response.
#[derive(Debug)]
struct Obj {
    group: u8,
    variation: u8,
    index: u16,
    data: Vec<u8>,
}

impl Obj {
    fn analog(&self) -> f32 {
        f32::from_le_bytes(self.data[1..5].try_into().unwrap())
    }

    fn counter(&self) -> u32 {
        u32::from_le_bytes(self.data[1..5].try_into().unwrap())
    }

    fn state(&self) -> bool {
        self.data[0] & flags::STATE != 0
    }

    fn flags(&self) -> u8 {
        self.data[0]
    }
}

#[derive(Debug)]
struct Response {
    control: app::Control,
    function: u8,
    iin: Iin,
    objects: Vec<Obj>,
}

impl Response {
    fn of(&self, group: u8, variation: u8) -> impl Iterator<Item = &Obj> {
        self.objects
            .iter()
            .filter(move |o| (o.group, o.variation) == (group, variation))
    }
}

fn object_size(group: u8, variation: u8) -> usize {
    match (group, variation) {
        (1, 2) => 1,
        (30, 5) | (20, 1) => 5,
        (2, 2) => 7,
        (32, 7) | (22, 5) => 11,
        other => panic!("object {other:?}"),
    }
}

fn decode(bytes: &[u8]) -> Response {
    let mut objects = Vec::new();
    let mut at = 4;
    while at < bytes.len() {
        let (group, variation, q) = (bytes[at], bytes[at + 1], bytes[at + 2]);
        at += 3;
        let size = object_size(group, variation);
        let u16_at = |at: usize| u16::from_le_bytes([bytes[at], bytes[at + 1]]);
        match q {
            0x00 | 0x01 => {
                let (start, stop) = if q == 0x00 {
                    at += 2;
                    (u16::from(bytes[at - 2]), u16::from(bytes[at - 1]))
                } else {
                    at += 4;
                    (u16_at(at - 4), u16_at(at - 2))
                };
                for index in start..=stop {
                    let data = bytes[at..at + size].to_vec();
                    objects.push(Obj {
                        group,
                        variation,
                        index,
                        data,
                    });
                    at += size;
                }
            }
            0x28 => {
                let count = u16_at(at);
                at += 2;
                for _ in 0..count {
                    let index = u16_at(at);
                    at += 2;
                    let data = bytes[at..at + size].to_vec();
                    objects.push(Obj {
                        group,
                        variation,
                        index,
                        data,
                    });
                    at += size;
                }
            }
            other => panic!("qualifier {other:#04x}"),
        }
    }
    assert_eq!(at, bytes.len());
    Response {
        control: app::Control::from_byte(bytes[0]),
        function: bytes[1],
        iin: Iin(u16::from_le_bytes([bytes[2], bytes[3]])),
        objects,
    }
}

/// The master's side of a connection, for the tests.
struct Master<S> {
    io: S,
    segmenter: Segmenter,
    parser: Parser,
    reassembler: Reassembler,
    seq: u8,
    fragments: VecDeque<Vec<u8>>,
}

impl<S: AsyncRead + AsyncWrite + Unpin> Master<S> {
    fn new(io: S) -> Self {
        Self {
            io,
            segmenter: Segmenter::new(),
            parser: Parser::new(),
            reassembler: Reassembler::new(),
            seq: 0,
            fragments: VecDeque::new(),
        }
    }

    async fn send(&mut self, fragment: &[u8]) {
        let header = Header {
            control: link::Control {
                dir: true,
                prm: true,
                fcb: false,
                fcv: false,
                function: primary::UNCONFIRMED_USER_DATA,
            },
            destination: ADDRESS,
            source: MASTER,
        };
        let mut bytes = Vec::new();
        let mut segment = [0u8; MAX_USER_DATA];
        let mut frame = [0u8; MAX_FRAME];
        for s in self.segmenter.segments(fragment) {
            let n = s.write(&mut segment);
            let len = link::encode(header, &segment[..n], &mut frame).unwrap();
            bytes.extend_from_slice(&frame[..len]);
        }
        self.io.write_all(&bytes).await.unwrap();
    }

    async fn request(&mut self, function: u8, objects: &[u8]) {
        let control = app::Control {
            fir: true,
            fin: true,
            con: false,
            uns: false,
            seq: self.seq,
        };
        self.seq = (self.seq + 1) & 0x0F;
        let mut fragment = vec![control.to_byte(), function];
        fragment.extend_from_slice(objects);
        self.send(&fragment).await;
    }

    async fn confirm(&mut self, response: &Response) {
        let control = app::Control {
            fir: true,
            fin: true,
            con: false,
            uns: response.control.uns,
            seq: response.control.seq,
        };
        self.send(&[control.to_byte(), function::CONFIRM]).await;
    }

    /// The next fragment from the outstation with this function code,
    /// skipping any other.
    async fn next(&mut self, wanted: u8) -> Response {
        loop {
            while let Some(fragment) = self.fragments.pop_front() {
                let response = decode(&fragment);
                if response.function == wanted {
                    return response;
                }
            }
            let mut buf = [0u8; 1024];
            let n = self.io.read(&mut buf).await.unwrap();
            assert!(n > 0, "the outstation closed the connection");
            for &b in &buf[..n] {
                if let Some(Ok(header)) = self.parser.push(b)
                    && header.control.prm
                    && let Ok(Some(fragment)) = self.reassembler.push(self.parser.user_data())
                {
                    self.fragments.push_back(fragment.to_vec());
                }
            }
        }
    }

    async fn read(&mut self, objects: &[u8]) -> Response {
        self.request(function::READ, objects).await;
        self.next(function::RESPONSE).await
    }
}

/// The site's end of an in-memory connection, and the master on the other.
fn connection() -> (DuplexStream, Master<DuplexStream>) {
    let (site, master) = duplex(64 * 1024);
    (site, Master::new(master))
}

#[tokio::test(start_paused = true)]
async fn records_go_out_unsolicited_and_a_confirmation_deletes_them() {
    let (mut uplink, mut telemetry, _behind, _samples, _leases) = uplink(endpoint(), 16);
    for w in 1..=3 {
        telemetry.record(sample(1_000 * w as u64, w, None));
    }
    let (site, mut master) = connection();
    let master = async move {
        let null = master.next(function::UNSOLICITED_RESPONSE).await;
        assert!(null.objects.is_empty() && null.control.con);
        assert!(null.iin.contains(Iin::RESTART));
        master.confirm(&null).await;
        master
            .request(function::ENABLE_UNSOLICITED, &CLASSES_123[3..])
            .await;
        let enabled = master.next(function::RESPONSE).await;
        assert!(!enabled.iin.contains(Iin::NO_FUNCTION));
        // The three records' output, in order, as unsolicited class 2
        // events, each confirmed.
        let mut output = Vec::new();
        while output.len() < 3 {
            let response = master.next(function::UNSOLICITED_RESPONSE).await;
            assert!(response.control.con);
            for o in response.of(32, 7) {
                match o.index {
                    analog::OUTPUT_W => output.push(o.analog()),
                    analog::LEASE_W => assert_eq!(o.flags() & flags::ONLINE, 0),
                    _ => {}
                }
            }
            master.confirm(&response).await;
        }
        assert_eq!(output, [1.0, 2.0, 3.0]);
        // Then the master hangs up, once the last confirmation is out.
    };
    let (ended, ()) = tokio::join!(uplink.session(site, None, &mut telemetry), master);
    assert!(matches!(ended, Ended::Closed));
    assert_eq!(telemetry.pending(), 0);
    assert_eq!(telemetry.acked(), Some(3));
}

#[tokio::test(start_paused = true)]
async fn unconfirmed_events_wait_for_the_next_connection_and_stay_stored() {
    let (mut uplink, mut telemetry, _behind, _samples, _leases) = uplink(endpoint(), 16);
    telemetry.record(sample(1_000, 7, None));
    telemetry.record(sample(2_000, 8, None));
    let outputs = |response: &Response| {
        response
            .of(32, 7)
            .filter(|o| o.index == analog::OUTPUT_W)
            .map(Obj::analog)
            .collect::<Vec<_>>()
    };

    // The master reads the events, and the connection drops before it
    // confirms them.
    let (site, mut master) = connection();
    let first = async move {
        let response = master.read(&CLASSES_123).await;
        assert!(response.control.con);
        assert_eq!(outputs(&response), [7.0, 8.0]);
    };
    let (ended, ()) = tokio::join!(uplink.session(site, None, &mut telemetry), first);
    assert!(matches!(ended, Ended::Closed));
    assert_eq!(telemetry.pending(), 2, "unconfirmed records stay stored");

    // The next connection's master gets them again, and confirms them.
    let (site, mut master) = connection();
    let second = async move {
        let response = master.read(&CLASSES_123).await;
        assert_eq!(outputs(&response), [7.0, 8.0]);
        master.confirm(&response).await;
    };
    let (ended, ()) = tokio::join!(uplink.session(site, None, &mut telemetry), second);
    assert!(matches!(ended, Ended::Closed));
    assert_eq!(telemetry.pending(), 0);
}

#[tokio::test(start_paused = true)]
async fn a_backlog_bigger_than_the_buffer_goes_out_whole_and_in_order() {
    const RECORDS: i32 = 600;
    let (mut uplink, mut telemetry, _behind, _samples, _leases) = uplink(endpoint(), 1_000);
    for w in 1..=RECORDS {
        telemetry.record(sample(u64::try_from(w).unwrap(), w, None));
    }
    let (site, mut master) = connection();
    let master = async move {
        let mut output = Vec::new();
        let mut reads = 0;
        while output.len() < RECORDS as usize {
            // About 30 records fit in a response, so 600 take about 20
            // reads; many more means records went missing.
            reads += 1;
            assert!(reads < 100, "{} records after {reads} reads", output.len());
            let response = master.read(&CLASSES_123[3..6]).await;
            output.extend(
                response
                    .of(32, 7)
                    .filter(|o| o.index == analog::OUTPUT_W)
                    .map(Obj::analog),
            );
            master.confirm(&response).await;
        }
        let expected: Vec<f32> = (1..=RECORDS).map(|w| w as f32).collect();
        assert_eq!(output, expected);
    };
    let (ended, ()) = tokio::join!(uplink.session(site, None, &mut telemetry), master);
    assert!(matches!(ended, Ended::Closed));
    assert_eq!(telemetry.pending(), 0);
    assert_eq!(telemetry.acked(), Some(RECORDS as u64));
}

#[tokio::test(start_paused = true)]
async fn a_record_leaves_the_store_only_once_the_master_has_confirmed_it() {
    let (mut uplink, mut telemetry, _behind, _samples, _leases) = uplink(endpoint(), 16);
    for w in 1..=3 {
        telemetry.record(sample(1_000 * w as u64, w, None));
    }
    let (site, mut master) = connection();
    let master = async move {
        // A count of five events: one record, since a read takes whole
        // records only.
        let response = master.read(&[60, 3, 0x07, 5]).await;
        let output: Vec<f32> = response
            .of(32, 7)
            .filter(|o| o.index == analog::OUTPUT_W)
            .map(Obj::analog)
            .collect();
        assert_eq!(output, [1.0]);
        master.confirm(&response).await;
        // One more request, so the confirmation has been taken before the
        // master hangs up.
        master.read(&CLASS_0).await;
    };
    let (ended, ()) = tokio::join!(uplink.session(site, None, &mut telemetry), master);
    assert!(matches!(ended, Ended::Closed));
    assert_eq!(
        telemetry.pending(),
        2,
        "the two records not confirmed stay stored"
    );
    assert_eq!(telemetry.acked(), Some(1));
}

#[tokio::test(start_paused = true)]
async fn the_lease_s_state_is_class_1_and_the_loss_count_class_3() {
    let (mut uplink, mut telemetry, behind, _samples, _leases) = uplink(endpoint(), 16);
    telemetry.record(sample(1_000, 5, Some(5)));
    telemetry.record(sample(2_000, 5, Some(5)));
    telemetry.record(sample(3_000, 0, None));
    behind.count();
    behind.count();
    let (site, mut master) = connection();
    let master = async move {
        let response = master.read(&CLASSES_123[..3]).await;
        let lease: Vec<(u16, bool)> = response.of(2, 2).map(|o| (o.index, o.state())).collect();
        assert_eq!(
            lease,
            [
                (binary::LEASE_IN_FORCE, true),
                (binary::LEASE_IN_FORCE, false)
            ],
            "one event per change of the lease's state"
        );
        assert_eq!(response.of(32, 7).count(), 0, "records aren't class 1");
        master.confirm(&response).await;
        assert!(
            response.iin.contains(Iin::EVENT_BUFFER_OVERFLOW),
            "a loss sets IIN2.3"
        );
        let response = master.read(&CLASSES_123[6..]).await;
        let lost: Vec<u32> = response.of(22, 5).map(Obj::counter).collect();
        assert_eq!(lost, [2]);
        master.confirm(&response).await;
        let response = master.read(&CLASSES_123[6..]).await;
        assert!(
            !response.iin.contains(Iin::EVENT_BUFFER_OVERFLOW),
            "the confirmation of the response that reported it clears IIN2.3"
        );
    };
    let (ended, ()) = tokio::join!(uplink.session(site, None, &mut telemetry), master);
    assert!(matches!(ended, Ended::Closed));
    assert_eq!(
        telemetry.pending(),
        3,
        "no record is confirmed by class 1 or 3"
    );
}

#[tokio::test(start_paused = true)]
async fn an_integrity_poll_gives_the_latest_values_and_the_backlog() {
    let (mut uplink, mut telemetry, _behind, _samples, _leases) = uplink(endpoint(), 16);
    telemetry.record(sample(1_000, 40, Some(40)));
    telemetry.record(sample(2_000, 50, None));
    let (site, mut master) = connection();
    let master = async move {
        let response = master.read(&CLASS_0).await;
        let analog: Vec<(u16, f32, bool)> = response
            .of(30, 5)
            .map(|o| (o.index, o.analog(), o.flags() & flags::ONLINE != 0))
            .collect();
        assert_eq!(
            analog,
            [
                (analog::OUTPUT_W, 50.0, true),
                (analog::OUTPUT_VAR, -50.0, true),
                (analog::SOC_PERMILLE, 500.0, true),
                (analog::LEASE_W, 0.0, false),
                (analog::LEASE_VAR, 0.0, false),
                (analog::BACKLOG, 2.0, true),
            ]
        );
        let binary: Vec<bool> = response.of(1, 2).map(Obj::state).collect();
        assert_eq!(binary, [false]);
        assert_eq!(response.of(20, 1).count(), 1);
    };
    let (ended, ()) = tokio::join!(uplink.session(site, None, &mut telemetry), master);
    assert!(matches!(ended, Ended::Closed));
}

#[tokio::test(start_paused = true)]
async fn samples_are_stored_and_handed_over_while_a_connection_is_up() {
    let (mut uplink, mut telemetry, _behind, samples, _leases) = uplink(endpoint(), 16);
    let (site, mut master) = connection();
    let master = async move {
        samples.send(sample(1_000, 11, None)).await.unwrap();
        loop {
            let response = master.read(&CLASSES_123[3..6]).await;
            let output: Vec<f32> = response
                .of(32, 7)
                .filter(|o| o.index == analog::OUTPUT_W)
                .map(Obj::analog)
                .collect();
            if !output.is_empty() {
                assert_eq!(output, [11.0]);
                master.confirm(&response).await;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        // The control loop stops: so does the uplink.
        drop(samples);
        std::future::pending::<()>().await;
    };
    let ended = tokio::select! {
        ended = uplink.session(site, None, &mut telemetry) => ended,
        () = master => unreachable!(),
    };
    assert!(matches!(ended, Ended::Stopped));
    assert_eq!(telemetry.pending(), 0);
}

/// With real sockets and real time, as the gateway runs it.
#[tokio::test]
async fn a_new_connection_to_the_listener_takes_the_old_one_s_place() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (mut uplink, mut telemetry, _behind, samples, _leases) =
        uplink(Endpoint::Listen(address), 16);
    telemetry.record(sample(1_000, 3, None));
    let served = tokio::spawn(async move {
        uplink.serve(listener, &mut telemetry).await;
        telemetry
    });
    let check = async {
        let mut first = Master::new(TcpStream::connect(address).await.unwrap());
        let response = first.read(&CLASS_0).await;
        assert_eq!(response.of(30, 5).next().unwrap().analog(), 3.0);
        let mut second = Master::new(TcpStream::connect(address).await.unwrap());
        let response = second.read(&CLASS_0).await;
        assert_eq!(response.of(30, 5).next().unwrap().analog(), 3.0);
        // The first connection is closed.
        let mut buf = [0u8; 64];
        loop {
            match first.io.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
        }
        drop(samples);
    };
    timeout(Duration::from_secs(10), check).await.unwrap();
    let telemetry = timeout(Duration::from_secs(10), served)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(telemetry.pending(), 1);
}

/// With real sockets and real time, as the gateway runs it.
#[tokio::test]
async fn the_outstation_dials_the_master_and_dials_again_after_a_drop() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (uplink, mut telemetry, _behind, samples, _leases) = uplink(Endpoint::Dial(address), 16);
    telemetry.record(sample(1_000, 9, None));
    let running = tokio::spawn(uplink.run(telemetry));
    let check = async {
        for _ in 0..2 {
            let (stream, _) = listener.accept().await.unwrap();
            let mut master = Master::new(stream);
            let response = master.read(&CLASS_0).await;
            assert_eq!(response.of(30, 5).next().unwrap().analog(), 9.0);
        }
        drop(samples);
    };
    timeout(Duration::from_secs(10), check).await.unwrap();
    timeout(Duration::from_secs(10), running)
        .await
        .unwrap()
        .unwrap();
}

#[test]
fn the_serial_endpoint_says_its_line_settings() {
    let endpoint = Endpoint::Serial {
        path: "/dev/ttyUSB0".into(),
        format: SERIAL,
    };
    assert_eq!(endpoint.to_string(), "on /dev/ttyUSB0 at 19200 baud, 8N1");
}
