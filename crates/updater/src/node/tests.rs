use super::*;

const SEED: [u8; 32] = [7; 32];

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("governor-node-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn target(version: &str, security_version: u64) -> Target {
    Target {
        name: format!("node-{version}.tar.gz"),
        part: crate::machine::NODE.into(),
        version: version.into(),
        security_version,
        length: 0,
        sha256: String::new(),
    }
}

/// A kernel and its signature, as `xtask sign-kernel` makes them.
fn signed(version: &str, security_version: u32, kernel: &[u8]) -> Vec<u8> {
    let manifest =
        signature::Manifest::new(version, security_version, kernel.len() as u64).unwrap();
    signature::sign(&SEED, &manifest, kernel).unwrap().to_vec()
}

fn bundle_dir(name: &str, kernel: &[u8], sig: &[u8]) -> PathBuf {
    let dir = scratch(name);
    fs::write(dir.join(KERNEL), kernel).unwrap();
    fs::write(dir.join(SIGNATURE), sig).unwrap();
    dir
}

#[test]
fn a_bundle_is_taken_only_with_the_keys_signature_and_the_targets_versions() {
    let key = signature::public_key(&SEED);
    let kernel = b"a kernel, as far as the check cares".to_vec();
    let sig = signed("0.2.0", 2, &kernel);
    let dir = bundle_dir("good", &kernel, &sig);
    assert_eq!(
        check_bundle(&dir, &key, &target("0.2.0", 2)),
        Ok((kernel.clone(), sig.clone()))
    );
    // Not the version or the security version targets lists.
    let why = check_bundle(&dir, &key, &target("0.2.1", 2)).unwrap_err();
    assert!(why.contains("version 0.2.0, not 0.2.1"), "{why}");
    let why = check_bundle(&dir, &key, &target("0.2.0", 3)).unwrap_err();
    assert!(why.contains("security version 2, not 3"), "{why}");
    // Another key.
    let other = signature::public_key(&[8; 32]);
    let why = check_bundle(&dir, &other, &target("0.2.0", 2)).unwrap_err();
    assert!(why.contains("another key"), "{why}");
    // A byte of the kernel changed after signing.
    let mut altered = kernel.clone();
    altered[3] ^= 1;
    let dir = bundle_dir("altered", &altered, &sig);
    let why = check_bundle(&dir, &key, &target("0.2.0", 2)).unwrap_err();
    assert!(why.contains("doesn't match"), "{why}");
    // No signature at all.
    fs::remove_file(dir.join(SIGNATURE)).unwrap();
    assert!(check_bundle(&dir, &key, &target("0.2.0", 2)).is_err());
}

#[test]
fn installing_takes_the_mark_away_first_and_never_touches_the_try_slot() {
    let root = scratch("install");
    let slots = NodeSlots::new(&root).unwrap();
    let kernel = b"kernel one".to_vec();
    let sig = signed("0.1.0", 1, &kernel);
    slots.install(Slot::A, &kernel, &sig).unwrap();
    slots.confirm(Slot::A).unwrap();
    slots.set_try(Some(Slot::A)).unwrap();
    assert_eq!(fs::read_to_string(root.join(TRY)).unwrap(), "a\n");
    assert!(slots.confirmed(Slot::A));
    assert_eq!(slots.manifest(Slot::A).unwrap().version(), "0.1.0");
    // The slot the try file names is refused.
    assert!(slots.install(Slot::A, &kernel, &sig).is_err());
    assert!(slots.confirmed(Slot::A));
    // B, confirmed once, loses its mark when a new kernel goes in.
    fs::create_dir_all(root.join("b")).unwrap();
    fs::write(root.join("b").join(CONFIRMED), b"").unwrap();
    let two = b"kernel two".to_vec();
    let sig_two = signed("0.2.0", 2, &two);
    slots.install(Slot::B, &two, &sig_two).unwrap();
    assert!(!slots.confirmed(Slot::B));
    assert_eq!(fs::read(root.join("b").join(KERNEL)).unwrap(), two);
    assert_eq!(slots.manifest(Slot::B).unwrap().security_version, 2);
    // Nothing is left beside the files.
    let mut names: Vec<_> = fs::read_dir(root.join("b"))
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    assert_eq!(names, [KERNEL, SIGNATURE]);
    // The try file moves, and goes.
    slots.set_try(Some(Slot::B)).unwrap();
    assert_eq!(slots.try_slot(), Some(Slot::B));
    slots.set_try(None).unwrap();
    assert_eq!(slots.try_slot(), None);
    slots.set_try(None).unwrap();
}

#[test]
fn the_first_start_takes_the_confirmed_slot() {
    let root = scratch("first");
    let slots = NodeSlots::new(&root).unwrap();
    assert!(slots.confirmed_slot().is_none());
    let kernel = b"k".to_vec();
    slots
        .install(Slot::A, &kernel, &signed("0.1.0", 1, &kernel))
        .unwrap();
    slots
        .install(Slot::B, &kernel, &signed("0.3.0", 3, &kernel))
        .unwrap();
    // Neither confirmed: nothing.
    assert!(slots.confirmed_slot().is_none());
    slots.confirm(Slot::A).unwrap();
    slots.confirm(Slot::B).unwrap();
    // Both confirmed, no try file: the higher security version.
    assert_eq!(slots.confirmed_slot().unwrap().0, Slot::B);
    // The try file's slot, if it's confirmed.
    slots.set_try(Some(Slot::A)).unwrap();
    let (slot, manifest) = slots.confirmed_slot().unwrap();
    assert_eq!((slot, manifest.version()), (Slot::A, "0.1.0"));
}

#[test]
fn a_report_is_fresh_only_with_a_fresh_file_from_the_gateway_and_fresh_telemetry() {
    let file = |time: u64, pid: u32, age: u64| {
        format!(
            r#"{{"pid":{pid},"time_ms":{time},"ready":true,"streaming":false,"acked_ms":null,
            "node":{{"boot_nonce":"00000000000000ab","boot":{{"source":"b","fallback":false,
            "version":"0.2.0","security_version":2,"floor":1}},"telemetry_age_ms":{age},
            "restart":{{"boot_nonce":"00000000000000ab","outcome":"unanswered"}}}}}}"#
        )
    };
    let good = report(file(10_000, 42, 100).as_bytes(), 11_000, Some(42));
    assert_eq!(
        good,
        NodeReport {
            fresh: true,
            nonce: Some("00000000000000ab".into()),
            source: Some("b".into()),
            version: Some("0.2.0".into()),
            unanswered: Some("00000000000000ab".into()),
        }
    );
    assert!(report(file(10_000, 42, 100).as_bytes(), 11_000, None).fresh);
    // An old file, another process's, or old telemetry.
    assert!(!report(file(10_000, 42, 100).as_bytes(), 13_000, Some(42)).fresh);
    assert!(!report(file(10_000, 41, 100).as_bytes(), 11_000, Some(42)).fresh);
    assert!(!report(file(10_000, 42, 3_000).as_bytes(), 11_000, Some(42)).fresh);
    // A gateway that hasn't heard from the node, and a file that isn't one.
    let none = report(
        br#"{"pid":42,"time_ms":10000,"ready":true,"streaming":false,"acked_ms":null,"node":null}"#,
        11_000,
        Some(42),
    );
    assert_eq!(none, NodeReport::default());
    assert_eq!(report(b"{", 0, None), NodeReport::default());
    // A restart taken isn't unanswered.
    let taken = file(10_000, 42, 100).replace("unanswered", "taken");
    assert_eq!(report(taken.as_bytes(), 11_000, None).unanswered, None);
}

#[test]
fn the_key_is_64_hex_digits() {
    let dir = scratch("key");
    let path = dir.join("node-release.pub");
    let key = signature::public_key(&SEED);
    let text: String = key.iter().map(|b| format!("{b:02x}")).collect();
    fs::write(&path, format!("{text}\n")).unwrap();
    assert_eq!(read_key(&path), Ok(key));
    fs::write(&path, &text[..62]).unwrap();
    assert!(read_key(&path).is_err());
    fs::write(&path, format!("{}zz", &text[..62])).unwrap();
    assert!(read_key(&path).is_err());
}

#[test]
fn a_restart_request_is_the_nonce_on_a_line() {
    let dir = scratch("restart");
    let path = dir.join("restart");
    request_restart(&path, "00000000000000ab").unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), "00000000000000ab\n");
    assert!(!dir.join("restart.next").exists());
}
