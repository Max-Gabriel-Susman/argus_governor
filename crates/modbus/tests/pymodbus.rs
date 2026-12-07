//! The codec against pymodbus: the battery simulator (`sim/battery`)
//! answering the codec's requests over Modbus TCP with the registers each
//! device profile says, and pymodbus's own framers building the same frames
//! the codec does, TCP and RTU.
//!
//! These need the venv `.venv/` with the pinned pymodbus, which
//! `scripts/ci.sh` makes before running them:
//!
//!     cargo test -p governor_modbus --test pymodbus -- --ignored

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use governor_modbus::rtu;
use governor_modbus::tcp::{self, Header};
use governor_modbus::{Exception, ExceptionCode, MAX_READ, Pdu, Registers, Request, Response};
use serde_json::Value;

const NEEDS: &str = "needs .venv with pymodbus; scripts/ci.sh runs it";

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn python() -> PathBuf {
    let python = root().join(".venv/bin/python");
    assert!(python.exists(), "no {}: {NEEDS}", python.display());
    python
}

/// How many times the simulator is started on a fresh port before its test
/// gives up, when another process keeps taking the port first.
const TRIES: u32 = 5;

/// The battery simulator, killed when dropped.
struct Simulator {
    child: Child,
    port: u16,
    /// Its stdout, kept open: it prints a status line at once, and a
    /// closed pipe would end it.
    _stdout: BufReader<ChildStdout>,
    /// Its stderr, a file, removed when dropped.
    stderr: PathBuf,
}

impl Simulator {
    /// Starts the simulator on a free port. Another test may take the port
    /// between the pick and the simulator's bind; pymodbus then says it
    /// "Could not start listen" and the simulator exits, and it's started
    /// again on another port.
    fn start(profile: &str) -> Self {
        static COUNT: AtomicU32 = AtomicU32::new(0);
        let stderr = std::env::temp_dir().join(format!(
            "governor-modbus-simulator-{}-{}.log",
            std::process::id(),
            COUNT.fetch_add(1, Ordering::Relaxed)
        ));
        for _ in 0..TRIES {
            let port = TcpListener::bind("127.0.0.1:0")
                .unwrap()
                .local_addr()
                .unwrap()
                .port();
            let mut child = Command::new(python())
                .current_dir(root())
                .args(["-I", "sim/battery/battery_sim.py", "--profile", profile])
                .args(["--listen", &format!("127.0.0.1:{port}")])
                .args(["--status-ms", "600000"])
                .stdout(Stdio::piped())
                .stderr(std::fs::File::create(&stderr).unwrap())
                .spawn()
                .unwrap();
            // Its first lines say what it serves once it's listening, and it
            // exits if it can't: read up to the line that names Modbus TCP,
            // or to the end of its output.
            let mut stdout = BufReader::new(child.stdout.take().unwrap());
            let mut said = String::new();
            loop {
                let mut line = String::new();
                if stdout.read_line(&mut line).unwrap() == 0 {
                    break;
                }
                if line.starts_with("battery: serving Modbus TCP on ") {
                    return Self {
                        child,
                        port,
                        _stdout: stdout,
                        stderr,
                    };
                }
                said += &line;
                if !line.starts_with("battery: ") {
                    // A status line: past what it says at the start.
                    break;
                }
            }
            let _ = child.kill();
            let status = child.wait().unwrap();
            let errors = std::fs::read_to_string(&stderr).unwrap_or_default();
            if !errors.contains("Could not start listen") {
                let _ = std::fs::remove_file(&stderr);
                panic!("the simulator said {said:?} and stopped ({status}):\n{errors}");
            }
        }
        let _ = std::fs::remove_file(&stderr);
        panic!("another process took the simulator's port {TRIES} times running");
    }

    fn connect(&self) -> Client {
        let stream = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        Client {
            stream,
            transaction: 0,
        }
    }
}

impl Drop for Simulator {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_file(&self.stderr);
    }
}

struct Client {
    stream: TcpStream,
    transaction: u16,
}

impl Client {
    /// Sends `frame`, and returns the response's whole frame.
    fn exchange(&mut self, frame: &[u8]) -> Vec<u8> {
        self.stream.write_all(frame).unwrap();
        let mut head = [0; tcp::HEADER];
        self.stream.read_exact(&mut head).unwrap();
        let (_, n) = tcp::header(&head).unwrap();
        let mut response = head.to_vec();
        response.resize(tcp::HEADER + n, 0);
        self.stream
            .read_exact(&mut response[tcp::HEADER..])
            .unwrap();
        response
    }

    /// Sends `request` to `unit`, and returns the response's frame, after
    /// checking it carries the request's transaction and unit and answers
    /// it.
    fn call(&mut self, unit: u8, request: &Request<'_>) -> Vec<u8> {
        self.transaction = self.transaction.wrapping_add(1);
        let header = Header {
            transaction: self.transaction,
            unit,
        };
        let mut buf = [0; tcp::MAX_ADU];
        let n = tcp::encode(&mut buf, header, request).unwrap();
        let frame = self.exchange(&buf[..n]);
        let (got, response) = tcp::decode_response(&frame).unwrap();
        assert_eq!(got, header);
        response.answers(request).unwrap();
        frame
    }

    fn read(&mut self, unit: u8, address: u16, quantity: u16) -> Result<Vec<u16>, ExceptionCode> {
        let request = Request::ReadHoldingRegisters { address, quantity };
        let frame = self.call(unit, &request);
        match tcp::decode_response(&frame).unwrap().1 {
            Response::ReadHoldingRegisters { values } => Ok(values.iter().collect()),
            Response::Exception(e) => Err(e.code),
            other => panic!("{other:?}"),
        }
    }

    fn write(&mut self, unit: u8, request: Request<'_>) -> Result<(), ExceptionCode> {
        let frame = self.call(unit, &request);
        match tcp::decode_response(&frame).unwrap().1 {
            Response::Exception(e) => Err(e.code),
            _ => Ok(()),
        }
    }
}

fn profile(name: &str) -> Value {
    let text = std::fs::read_to_string(root().join("profiles").join(name)).unwrap();
    serde_json::from_str(&text).unwrap()
}

fn int(v: &Value) -> i128 {
    v.as_i64()
        .map(i128::from)
        .unwrap_or_else(|| v.as_u64().unwrap().into())
}

/// A constant's registers, as the profile's format defines them
/// (`sim/battery/regmap.py`): a string as ASCII, two characters a register,
/// padded with NULs; a number in its type's registers, in the profile's word
/// order; no value, SunSpec's "not implemented" for the type.
fn constant(c: &Value, high_first: bool) -> Vec<u16> {
    let kind = c["type"].as_str().unwrap();
    if kind == "string" {
        let size = c["size"].as_u64().unwrap() as usize;
        let mut bytes = c["value"].as_str().unwrap_or("").as_bytes().to_vec();
        bytes.resize(2 * size, 0);
        return bytes
            .chunks(2)
            .map(|p| u16::from_be_bytes([p[0], p[1]]))
            .collect();
    }
    let (size, not_implemented): (usize, &[u16]) = match kind {
        "int16" | "sunssf" | "pad" => (1, &[0x8000]),
        "uint16" | "enum16" | "bitfield16" => (1, &[0xFFFF]),
        "int32" => (2, &[0x8000, 0]),
        "uint32" | "bitfield32" | "enum32" => (2, &[0xFFFF, 0xFFFF]),
        "acc32" => (2, &[0, 0]),
        "int64" => (4, &[0x8000, 0, 0, 0]),
        "uint64" => (4, &[0xFFFF; 4]),
        "acc64" => (4, &[0; 4]),
        other => panic!("type {other}"),
    };
    let Some(value) = c.get("value").filter(|v| !v.is_null()) else {
        return not_implemented.to_vec();
    };
    let raw = int(value) & ((1i128 << (16 * size)) - 1);
    let mut words: Vec<u16> = (0..size)
        .map(|i| (raw >> (16 * (size - 1 - i))) as u16)
        .collect();
    if !high_first {
        words.reverse();
    }
    words
}

/// Every register of every range, read 125 at a time.
fn read_all(client: &mut Client, unit: u8, ranges: &[Value]) -> Vec<(u16, u16)> {
    let mut held = Vec::new();
    for range in ranges {
        let start = range["start"].as_u64().unwrap() as u16;
        let count = range["count"].as_u64().unwrap() as u16;
        let mut at = start;
        while at < start + count {
            let n = MAX_READ.min(start + count - at);
            let words = client.read(unit, at, n).unwrap();
            assert_eq!(words.len(), usize::from(n));
            held.extend((at..).zip(words));
            at += n;
        }
    }
    held
}

#[test]
#[ignore = "needs .venv with pymodbus; scripts/ci.sh runs it"]
fn the_simulator_answers_the_codecs_reads_with_the_sunspec_profiles_constants() {
    let p = profile("sunspec.json");
    let unit = p["unit_id"].as_u64().unwrap() as u8;
    let high_first = p["word_order"] == "high_first";
    let sim = Simulator::start("profiles/sunspec.json");
    let mut client = sim.connect();
    let held = read_all(&mut client, unit, p["ranges"].as_array().unwrap());
    let at = |address: u16| held.iter().find(|(a, _)| *a == address).unwrap().1;
    let constants = p["constants"].as_array().unwrap();
    for c in constants {
        let address = c["address"].as_u64().unwrap() as u16;
        let want = constant(c, high_first);
        let got: Vec<u16> = (address..).take(want.len()).map(at).collect();
        assert_eq!(got, want, "{}", c["name"]);
    }
    // "SunS", the marker a SunSpec client looks for first.
    assert_eq!([at(40000), at(40001)], [0x5375, 0x6E53]);
    assert!(constants.len() > 150, "{}", constants.len());
}

#[test]
#[ignore = "needs .venv with pymodbus; scripts/ci.sh runs it"]
fn the_simulator_takes_the_codecs_writes_of_one_register_and_of_several() {
    let p = profile("sunspec.json");
    let unit = p["unit_id"].as_u64().unwrap() as u8;
    let point = |name: &str| {
        p["points"]
            .as_array()
            .unwrap()
            .iter()
            .find(|pt| pt["name"] == name)
            .unwrap()["address"]
            .as_u64()
            .unwrap() as u16
    };
    let sim = Simulator::start("profiles/sunspec.json");
    let mut client = sim.connect();
    // The heartbeat by function code 06, then 16; 704's WSetEna and
    // WSetMod, side by side, by 16.
    let hb = point("64100.Hb");
    for (beat, request) in [
        (
            7,
            Request::WriteSingleRegister {
                address: hb,
                value: 7,
            },
        ),
        (
            8,
            Request::WriteMultipleRegisters {
                address: hb,
                values: Registers::Words(&[8]),
            },
        ),
    ] {
        client.write(unit, request).unwrap();
        assert_eq!(client.read(unit, hb, 1), Ok(vec![beat]));
    }
    let ena = point("704.WSetEna");
    assert_eq!(point("704.WSetMod"), ena + 1);
    let words = [1, 1];
    client
        .write(
            unit,
            Request::WriteMultipleRegisters {
                address: ena,
                values: Registers::Words(&words),
            },
        )
        .unwrap();
    assert_eq!(client.read(unit, ena, 2), Ok(words.to_vec()));
}

#[test]
#[ignore = "needs .venv with pymodbus; scripts/ci.sh runs it"]
fn the_simulator_answers_the_awkward_profiles_unit_with_its_registers() {
    let p = profile("vendor-awkward.json");
    let unit = p["unit_id"].as_u64().unwrap() as u8;
    assert_eq!(unit, 7);
    let sim = Simulator::start("profiles/vendor-awkward.json");
    let mut client = sim.connect();
    let held = read_all(&mut client, unit, p["ranges"].as_array().unwrap());
    assert_eq!(held.len(), 16);
    // The defaults: 10 kWh in tens of Wh, and half full in hundredths of a
    // percent.
    assert_eq!(client.read(unit, 1000, 2), Ok(vec![1000, 5000]));
    // A register between the ranges is an illegal data address.
    assert_eq!(
        client.read(unit, 1008, 1),
        Err(ExceptionCode::IllegalDataAddress)
    );
}

#[test]
#[ignore = "needs .venv with pymodbus; scripts/ci.sh runs it"]
fn the_codec_decodes_the_simulators_exceptions() {
    let p = profile("sunspec.json");
    let unit = p["unit_id"].as_u64().unwrap() as u8;
    let sim = Simulator::start("profiles/sunspec.json");
    let mut client = sim.connect();
    let end = 40000 + p["ranges"][0]["count"].as_u64().unwrap() as u16;
    // Past the profile's registers, and into a read-only constant.
    assert_eq!(
        client.read(unit, end - 1, 2),
        Err(ExceptionCode::IllegalDataAddress)
    );
    let refused = client.write(
        unit,
        Request::WriteSingleRegister {
            address: 40002,
            value: 9,
        },
    );
    assert!(refused.is_err(), "the model ID was written");
    // A read of 126, which the codec won't encode, built by hand: pymodbus
    // answers with an illegal data value, which the codec decodes.
    let frame = [0, 9, 0, 0, 0, 6, unit, 0x03, 0x9C, 0x40, 0, 126];
    let response = client.exchange(&frame);
    let (header, decoded) = tcp::decode_response(&response).unwrap();
    assert_eq!(header.transaction, 9);
    assert_eq!(
        decoded,
        Response::Exception(Exception {
            function: 0x03,
            code: ExceptionCode::IllegalDataValue,
        })
    );
}

/// A small generator, so the messages are the same on every run.
struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u16 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (self.0 >> 48) as u16
    }
}

#[test]
#[ignore = "needs .venv with pymodbus; scripts/ci.sh runs it"]
fn pymodbus_builds_the_same_tcp_and_rtu_frames_as_the_codec() {
    let mut rng = Lcg(1);
    let mut lines = String::new();
    let mut ours = Vec::new();
    for i in 0..300 {
        let unit = 1 + (rng.next() % 247) as u8;
        let transaction = rng.next();
        let n = 1 + rng.next() % 123;
        let address = rng.next() % (0xFFFF - n);
        let words: Vec<u16> = (0..n).map(|_| rng.next()).collect();
        let read_n = 1 + rng.next() % 125;
        let (kind, args, message): (&str, Vec<u16>, Box<dyn Pdu>) = match i % 7 {
            0 => (
                "read-request",
                vec![address, read_n],
                Box::new(Request::ReadHoldingRegisters {
                    address,
                    quantity: read_n,
                }),
            ),
            1 => (
                "write-single-request",
                vec![address, words[0]],
                Box::new(Request::WriteSingleRegister {
                    address,
                    value: words[0],
                }),
            ),
            2 => (
                "write-multiple-request",
                [vec![address], words.clone()].concat(),
                Box::new(Request::WriteMultipleRegisters {
                    address,
                    values: Registers::Words(words.clone().leak()),
                }),
            ),
            3 => {
                let read: Vec<u16> = (0..read_n).map(|_| rng.next()).collect();
                (
                    "read-response",
                    read.clone(),
                    Box::new(Response::ReadHoldingRegisters {
                        values: Registers::Words(read.leak()),
                    }),
                )
            }
            4 => (
                "write-single-response",
                vec![address, words[0]],
                Box::new(Response::WriteSingleRegister {
                    address,
                    value: words[0],
                }),
            ),
            5 => (
                "write-multiple-response",
                vec![address, n],
                Box::new(Response::WriteMultipleRegisters {
                    address,
                    quantity: n,
                }),
            ),
            _ => {
                let function = [0x03, 0x06, 0x10][usize::from(rng.next() % 3)];
                let code = 1 + rng.next() % 11;
                (
                    "exception",
                    vec![function, code],
                    Box::new(Response::Exception(Exception {
                        function: function as u8,
                        code: ExceptionCode::from_byte(code as u8),
                    })),
                )
            }
        };
        for framing in ["tcp", "rtu"] {
            let args: Vec<String> = args.iter().map(u16::to_string).collect();
            lines += &format!("{framing} {unit} {transaction} {kind} {}\n", args.join(" "));
            let mut buf = [0; tcp::MAX_ADU];
            let len = if framing == "tcp" {
                tcp::encode(&mut buf, Header { transaction, unit }, &*message).unwrap()
            } else {
                rtu::encode(&mut buf, unit, &*message).unwrap()
            };
            ours.push((format!("{framing} {kind}"), buf[..len].to_vec()));
        }
    }
    let mut child = Command::new(python())
        .arg("-I")
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/pymodbus_frames.py"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(lines.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let theirs: Vec<&str> = std::str::from_utf8(&output.stdout)
        .unwrap()
        .lines()
        .collect();
    assert_eq!(theirs.len(), ours.len());
    for ((what, ours), theirs) in ours.iter().zip(theirs) {
        let hex: String = ours.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hex, theirs, "{what}");
    }
}
