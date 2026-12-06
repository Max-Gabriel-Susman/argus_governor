//! governor_access against the real ssh-keygen: the certificates it signs
//! say what the grant says, and the revocation list it writes is one this
//! crate's reader and ssh-keygen agree on. Without ssh-keygen the tests say
//! so and pass, unless ACCESS_DRILL_STRICT=1 (as in CI).

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use governor_access::grant::KeyId;
use governor_access::krl::{Certificate, Krl, fingerprint};

const ACCESS: &str = env!("CARGO_BIN_EXE_governor_access");

fn have_keygen() -> bool {
    let found = Command::new("ssh-keygen").arg("-?").output().is_ok();
    if !found {
        assert!(
            std::env::var("ACCESS_DRILL_STRICT").as_deref() != Ok("1"),
            "ssh-keygen is missing and ACCESS_DRILL_STRICT=1"
        );
        eprintln!("SKIP: no ssh-keygen (apt install openssh-client)");
    }
    found
}

struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Dir {
        let path = std::env::temp_dir().join(format!("access-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Dir(path)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn run(program: &str, args: &[&str]) -> Output {
    Command::new(program)
        .args(args)
        .env("TZ", "UTC")
        .output()
        .unwrap()
}

fn ok(program: &str, args: &[&str]) -> String {
    let out = run(program, args);
    assert!(
        out.status.success(),
        "{program} {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

fn s(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn operator_key(dir: &Path, name: &str) -> PathBuf {
    let key = dir.join(name);
    ok(
        "ssh-keygen",
        &["-q", "-t", "ed25519", "-N", "", "-C", name, "-f", &s(&key)],
    );
    key.with_extension("pub")
}

/// The base64 blob of a public key or certificate line.
fn blob(path: &Path) -> Vec<u8> {
    let text = std::fs::read_to_string(path).unwrap();
    let data = text.split_whitespace().nth(1).unwrap();
    decode(data)
}

fn decode(text: &str) -> Vec<u8> {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut bits = 0u32;
    let mut n = 0;
    let mut out = Vec::new();
    for c in text.bytes().filter(|&c| c != b'=') {
        let v = ALPHABET.iter().position(|&a| a == c).unwrap() as u32;
        bits = (bits << 6) | v;
        n += 6;
        if n >= 8 {
            n -= 8;
            out.push((bits >> n) as u8);
        }
    }
    out
}

#[test]
fn a_grant_signs_a_certificate_for_its_site_role_and_time() {
    if !have_keygen() {
        return;
    }
    let tmp = Dir::new("grant");
    let service = tmp.0.join("service");
    ok(ACCESS, &["init", &s(&service)]);
    let key = operator_key(&tmp.0, "operator");
    let serial = ok(
        ACCESS,
        &[
            "request",
            &s(&service),
            "--site",
            "bench-1",
            "--role",
            "plc",
            "--key",
            &s(&key),
            "--requester",
            "gabe",
            "--reason",
            "test",
            "--length",
            "30m",
        ],
    );
    assert_eq!(serial.trim(), "1");
    let cert = tmp.0.join("operator-cert.pub");
    ok(
        ACCESS,
        &[
            "approve",
            &s(&service),
            "1",
            "--approver",
            "ops",
            "--out",
            &s(&cert),
        ],
    );
    let shown = ok("ssh-keygen", &["-L", "-f", &s(&cert)]);
    assert!(shown.contains("Serial: 1"), "{shown}");
    assert!(shown.contains("bench-1.plc"), "{shown}");
    assert!(shown.contains("permit-port-forwarding"), "{shown}");
    assert!(!shown.contains("permit-pty"), "{shown}");
    let id = shown
        .lines()
        .find_map(|l| l.trim().strip_prefix("Key ID: \""))
        .and_then(|l| l.strip_suffix('"'))
        .expect("a key ID");
    let id = KeyId::parse(id).expect("the key ID is a grant");
    assert_eq!((id.serial, id.site.as_str()), (1, "bench-1"));
    // Valid to exactly the end the key ID names (ssh-keygen shows it in TZ).
    let end = governor_access::grant::basic_time(id.end);
    let to = format!(
        "to {}-{}-{}T{}:{}:{}",
        &end[0..4],
        &end[4..6],
        &end[6..8],
        &end[9..11],
        &end[11..13],
        &end[13..15]
    );
    assert!(shown.contains(&to), "{shown}\n{to}");

    // Approved once only.
    assert!(
        !run(ACCESS, &["approve", &s(&service), "1", "--approver", "ops"])
            .status
            .success()
    );
    // A shell grant gets a terminal and no forwarding.
    ok(
        ACCESS,
        &[
            "request",
            &s(&service),
            "--site",
            "bench-1",
            "--role",
            "shell",
            "--key",
            &s(&key),
            "--requester",
            "gabe",
            "--reason",
            "test",
        ],
    );
    let shell = tmp.0.join("shell-cert.pub");
    ok(
        ACCESS,
        &[
            "approve",
            &s(&service),
            "2",
            "--approver",
            "ops",
            "--out",
            &s(&shell),
        ],
    );
    let shown = ok("ssh-keygen", &["-L", "-f", &s(&shell)]);
    // The shell role reaches the gateway through the relay with a jump,
    // which is a forward on the relay, so it carries forwarding too. The
    // gateway's principals line still allows it no forward there.
    assert!(
        shown.contains("permit-pty") && shown.contains("permit-port-forwarding"),
        "{shown}"
    );
    for gone in [
        "permit-agent-forwarding",
        "permit-X11-forwarding",
        "permit-user-rc",
    ] {
        assert!(!shown.contains(gone), "{gone}: {shown}");
    }
}

#[test]
fn a_revoked_grant_is_in_a_list_both_readers_agree_on() {
    if !have_keygen() {
        return;
    }
    let tmp = Dir::new("revoke");
    let service = tmp.0.join("service");
    ok(ACCESS, &["init", &s(&service)]);
    let empty = Krl::parse(&std::fs::read(service.join("revoked.krl")).unwrap()).unwrap();
    assert!(empty.certificates.is_empty() && empty.keys.is_empty());

    let key = operator_key(&tmp.0, "operator");
    let lost = operator_key(&tmp.0, "lost");
    for (role, k) in [("plc", &key), ("shell", &key), ("plc", &lost)] {
        ok(
            ACCESS,
            &[
                "request",
                &s(&service),
                "--site",
                "bench-1",
                "--role",
                role,
                "--key",
                &s(k),
                "--requester",
                "gabe",
                "--reason",
                "test",
            ],
        );
    }
    for serial in ["1", "2", "3"] {
        ok(
            ACCESS,
            &["approve", &s(&service), serial, "--approver", "ops"],
        );
    }
    ok(
        ACCESS,
        &[
            "revoke",
            &s(&service),
            "2",
            "--by",
            "ops",
            "--reason",
            "test",
        ],
    );
    ok(
        ACCESS,
        &[
            "revoke-key",
            &s(&service),
            "--key",
            &s(&lost),
            "--by",
            "ops",
            "--reason",
            "lost",
        ],
    );

    let list = service.join("revoked.krl");
    let krl = Krl::parse(&std::fs::read(&list).unwrap()).unwrap();
    assert_eq!(krl.version, 2);
    let ca = fingerprint(&blob(&service.join("user_ca.pub")));
    let key_fp = fingerprint(&blob(&key));
    let lost_fp = fingerprint(&blob(&lost));
    let cert = |serial| Certificate {
        key: &key_fp,
        id: "",
        serial,
        ca: &ca,
    };
    assert!(!krl.revokes(cert(1)));
    assert!(krl.revokes(cert(2)));
    assert!(krl.revokes(Certificate {
        key: &lost_fp,
        serial: 3,
        ..cert(3)
    }));

    // ssh-keygen -Q reads the same list the same way, certificate by
    // certificate. It exits 1 for a revoked one.
    for (serial, revoked) in [("1", false), ("2", true), ("3", true)] {
        let path = service.join(format!("certs/{serial}-cert.pub"));
        let out = run("ssh-keygen", &["-Q", "-f", &s(&list), &s(&path)]);
        let text = String::from_utf8_lossy(&out.stdout);
        assert_eq!(text.contains("REVOKED"), revoked, "serial {serial}: {text}");
    }
}

#[test]
fn the_record_survives_a_bad_request() {
    if !have_keygen() {
        return;
    }
    let tmp = Dir::new("bad");
    let service = tmp.0.join("service");
    ok(ACCESS, &["init", &s(&service)]);
    let rsa = tmp.0.join("rsa");
    ok(
        "ssh-keygen",
        &["-q", "-t", "rsa", "-b", "2048", "-N", "", "-f", &s(&rsa)],
    );
    let refused = run(
        ACCESS,
        &[
            "request",
            &s(&service),
            "--site",
            "bench-1",
            "--role",
            "plc",
            "--key",
            &s(&rsa.with_extension("pub")),
            "--requester",
            "gabe",
            "--reason",
            "test",
        ],
    );
    assert!(!refused.status.success());
    let key = operator_key(&tmp.0, "operator");
    for bad in [["--site", "bench.1"], ["--length", "9h"]] {
        let mut args = vec![
            "request",
            &s(&service),
            "--role",
            "plc",
            "--key",
            &s(&key),
            "--requester",
            "gabe",
            "--reason",
            "test",
        ]
        .into_iter()
        .map(String::from)
        .collect::<Vec<_>>();
        if bad[0] != "--site" {
            args.extend(["--site".into(), "bench-1".into()]);
        }
        args.extend(bad.iter().map(|a| a.to_string()));
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        assert!(!run(ACCESS, &args).status.success(), "{bad:?}");
    }
    assert_eq!(
        std::fs::read_to_string(service.join("grants.jsonl")).unwrap(),
        ""
    );
}
