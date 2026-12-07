use std::boxed::Box;
use std::string::{String, ToString};
use std::vec::Vec;
use std::{format, vec};

use super::json::parse;
use super::*;

const SUNSPEC: &str = include_str!("../../../../profiles/sunspec.json");
const AWKWARD: &str = include_str!("../../../../profiles/vendor-awkward.json");

/// The SunSpec map with the scale factors its profile gives the
/// simulator: 0 for power and -1 for the state of charge.
fn sunspec() -> Map {
    let profile = parse(SUNSPEC).unwrap().profile;
    let scales: Vec<(u16, u16)> = profile
        .scale_registers()
        .into_iter()
        .map(|a| (a, if a == 40300 { (-1_i16) as u16 } else { 0 }))
        .collect();
    profile.resolve(&scales).unwrap()
}

fn awkward() -> Map {
    let profile = parse(AWKWARD).unwrap().profile;
    assert!(profile.scale_registers().is_empty());
    profile.resolve(&[]).unwrap()
}

fn write(address: u16, words: &[u16]) -> Write {
    Write::new(address, words)
}

#[test]
fn both_profiles_in_the_repository_can_be_used() {
    let sunspec = parse(SUNSPEC).unwrap();
    assert_eq!(
        (sunspec.name.as_str(), sunspec.profile.unit_id),
        ("sunspec", 1)
    );
    // WSet_SF, VarSet_SF, W_SF, Var_SF and Pct_SF.
    assert_eq!(
        sunspec.profile.scale_registers()[..],
        [40186, 40189, 40280, 40282, 40300]
    );
    let awkward = parse(AWKWARD).unwrap();
    assert_eq!(
        (awkward.name.as_str(), awkward.profile.unit_id),
        ("vendor-awkward", 7)
    );
}

#[test]
fn the_sunspec_map_enables_and_opens_its_gates_on_connecting() {
    // Ena, then WSetEna, WSetMod (watts), VarSetEna, VarSetMod (vars).
    assert_eq!(
        sunspec().setup()[..],
        [
            write(40368, &[1]),
            write(40247, &[1]),
            write(40248, &[1]),
            write(40260, &[1]),
            write(40261, &[4]),
        ]
    );
}

#[test]
fn the_awkward_map_is_unlocked_last_on_connecting() {
    assert_eq!(
        awkward().setup()[..],
        [write(1011, &[1]), write(1012, &[0x55AA])]
    );
}

#[test]
fn each_period_writes_the_setpoints_then_the_heartbeat() {
    // SunSpec: int32 high word first, in whole watts and vars.
    assert_eq!(
        sunspec().period(7, 3_000_000, -1_500_000),
        [
            write(40249, &[0, 3000]),
            write(40263, &[0xFFFF, (-1500_i16) as u16]),
            write(40367, &[7]),
        ]
    );
    // Awkward: low word first, in tens of watts and vars.
    assert_eq!(
        awkward().period(65535, 3_000_000, -1_500_000),
        [
            write(1014, &[300, 0]),
            write(1016, &[(-150_i16) as u16, 0xFFFF]),
            write(1010, &[65535]),
        ]
    );
}

#[test]
fn setpoints_round_to_the_nearest_step_halves_away_from_zero() {
    let map = awkward();
    let raw = |mw| {
        decode(
            Kind::Int32,
            map.period(0, mw, 0)[0].words(),
            WordOrder::LowFirst,
        )
    };
    // Steps of 10 W.
    assert_eq!(raw(4_999), Some(0));
    assert_eq!(raw(5_000), Some(1));
    assert_eq!(raw(14_999), Some(1));
    assert_eq!(raw(-5_000), Some(-1));
    assert_eq!(raw(-4_999), Some(0));
    assert_eq!(raw(-15_000), Some(-2));
}

#[test]
fn a_setpoint_past_what_the_register_carries_is_held_at_its_limit() {
    let map = sunspec();
    let raw = |mw| {
        decode(
            Kind::Int32,
            map.period(0, mw, 0)[0].words(),
            WordOrder::HighFirst,
        )
    };
    assert_eq!(raw(i64::MAX), Some(0x7FFF_FFFF));
    // Never the "not implemented" pattern, 0x80000000.
    assert_eq!(raw(i64::MIN), Some(-0x7FFF_FFFF));
}

#[test]
fn readings_come_back_in_watts_vars_and_tenths_of_a_percent() {
    // SunSpec: int16 in whole watts, the state of charge in tenths of a
    // percent (Pct_SF -1).
    let measured = sunspec()
        .measured(&[3000], &[(-1500_i16) as u16], &[497])
        .unwrap();
    assert_eq!(
        measured,
        Measured {
            output_mw: 3_000_000,
            output_mvar: -1_500_000,
            soc: Soc::from_permille(497),
        }
    );
    // Awkward: low word first in tens of watts, and hundredths of a
    // percent, of which a tenth of a percent is the finest kept.
    let measured = awkward()
        .measured(&[(-300_i16) as u16, 0xFFFF], &[150, 0], &[4979])
        .unwrap();
    assert_eq!(
        measured,
        Measured {
            output_mw: -3_000_000,
            output_mvar: 1_500_000,
            soc: Soc::from_permille(497),
        }
    );
}

#[test]
fn a_reading_the_device_doesnt_implement_is_unreadable() {
    let map = sunspec();
    assert_eq!(
        map.measured(&[0x8000], &[0], &[500]),
        Err(Unreadable { address: 40080 })
    );
    assert_eq!(
        map.measured(&[0], &[0], &[0xFFFF]),
        Err(Unreadable { address: 40296 })
    );
    let map = awkward();
    assert_eq!(
        map.measured(&[0, 0], &[0, 0x8000], &[0]),
        Err(Unreadable { address: 1004 })
    );
}

#[test]
fn a_reading_of_the_wrong_length_is_unreadable() {
    let map = sunspec();
    assert_eq!(
        map.measured(&[0, 0], &[0], &[0]),
        Err(Unreadable { address: 40080 })
    );
    assert_eq!(
        map.measured(&[0], &[], &[0]),
        Err(Unreadable { address: 40082 })
    );
}

#[test]
fn the_state_of_charge_is_held_between_empty_and_full() {
    // Pct_SF -1: 1200 is 120.0 %.
    let map = sunspec();
    assert_eq!(map.measured(&[0], &[0], &[1200]).unwrap().soc, Soc::FULL);
}

#[test]
fn the_scale_factors_come_from_the_device_not_the_profile() {
    let profile = parse(SUNSPEC).unwrap().profile;
    // W_SF 1: the device counts in tens of watts.
    let scales: Vec<(u16, u16)> = profile
        .scale_registers()
        .into_iter()
        .map(|a| (a, if a == 40186 { 1 } else { 0 }))
        .collect();
    let map = profile.resolve(&scales).unwrap();
    assert_eq!(
        map.measured(&[300], &[0], &[50]).unwrap().output_mw,
        3_000_000
    );
}

#[test]
fn scale_factors_that_cant_be_used_are_refused() {
    let profile = parse(SUNSPEC).unwrap().profile;
    let with = |at: u16, raw: u16| {
        let scales: Vec<(u16, u16)> = profile
            .scale_registers()
            .into_iter()
            .map(|a| (a, if a == at { raw } else { 0 }))
            .collect();
        profile.resolve(&scales)
    };
    assert!(with(40280, 6).is_ok());
    assert!(with(40280, (-3_i16) as u16).is_ok());
    assert!(with(40280, 7).is_err());
    assert!(with(40280, (-4_i16) as u16).is_err());
    assert!(with(40280, 300).is_err());
    assert_eq!(
        with(40280, 0x8000),
        Err(ResolveError::NotImplemented(40280))
    );
    assert_eq!(
        with(40280, 0x8000).unwrap_err().to_string(),
        "the scale factor at 40280 isn't implemented"
    );
    assert_eq!(
        with(40280, 7).unwrap_err().to_string(),
        "scale factor 7 at 40280 is outside -3 to 6"
    );
    assert!(profile.resolve(&[]).is_err(), "none read");
}

#[test]
fn profiles_the_site_cant_use_are_refused() {
    let points = r#"
        {"point": "w", "address": 0, "type": "int16"},
        {"point": "var", "address": 1, "type": "int16"},
        {"point": "soc", "address": 2, "type": "uint16"},
        {"point": "heartbeat", "address": 3, "type": "uint16", "access": "rw"},
        {"point": "enable", "address": 4, "type": "uint16", "access": "rw"},
        {"point": "wset", "address": 5, "type": "int32", "access": "rw"}"#;
    let profile = |extra: &str, rule: &str| {
        parse(&format!(
            r#"{{"name": "t", "unit_id": 1, "word_order": "high_first",
                "points": [{points}, {extra}] {rule}}}"#
        ))
    };
    let varset = r#"{"point": "varset", "address": 7, "type": "int32", "access": "rw"}"#;
    assert!(profile(varset, "").is_ok());
    let refused = |extra: &str, rule: &str, why: &str| {
        let e = profile(extra, rule).unwrap_err();
        assert!(e.0.contains(why), "{e} should say {why}");
    };
    refused(
        r#"{"point": "other", "address": 7, "type": "int32"}"#,
        "",
        "no varset point",
    );
    refused(
        r#"{"point": "varset", "address": 7, "type": "int32"}"#,
        "",
        "varset isn't writable",
    );
    refused(
        r#"{"point": "varset", "address": 7, "type": "float32", "access": "rw"}"#,
        "",
        "can't read: float32",
    );
    for kind in ["uint16", "enum16", "uint32"] {
        refused(
            &format!(r#"{{"point": "varset", "address": 7, "type": "{kind}", "access": "rw"}}"#),
            "",
            &format!("varset goes either way and needs a signed type, not {kind}"),
        );
    }
    // The same for the measured output and the real power setpoint.
    for (name, signed) in [("w", "int16"), ("var", "int16"), ("wset", "int32")] {
        for kind in ["uint16", "enum16", "uint32"] {
            let changed: Vec<String> = points
                .lines()
                .map(|line| {
                    if line.contains(&format!(r#""point": "{name}","#)) {
                        line.replace(
                            &format!(r#""type": "{signed}""#),
                            &format!(r#""type": "{kind}""#),
                        )
                    } else {
                        line.to_string()
                    }
                })
                .collect();
            let e = parse(&format!(
                r#"{{"name": "t", "unit_id": 1, "word_order": "high_first",
                    "points": [{}, {varset}]}}"#,
                changed.join("\n")
            ))
            .unwrap_err();
            let why = format!("{name} goes either way and needs a signed type, not {kind}");
            assert!(e.0.contains(&why), "{e} should say {why}");
        }
    }
    refused(
        r#"{"point": "varset", "address": 7, "type": "int32", "access": "rw", "sf": 7}"#,
        "",
        "outside -3 to 6",
    );
    refused(
        &format!(
            r#"{varset}, {{"point": "wset_ena", "address": 9, "type": "uint16", "access": "rw", "sf": 1}}"#
        ),
        "",
        "wset_ena takes no scale factor",
    );
    refused(
        r#"{"point": "varset", "address": 65535, "type": "int32", "access": "rw"}"#,
        "",
        "past register 65535",
    );
    refused(
        varset,
        r#", "write_enable": {"point": "lock", "value": 1}"#,
        "no lock point",
    );
    refused(varset, r#", "word_order": "middle_first""#, "malformed");
}

#[test]
fn plain_values_encode_and_decode_in_either_word_order() {
    for order in [WordOrder::HighFirst, WordOrder::LowFirst] {
        for kind in [Kind::Int16, Kind::Uint16, Kind::Int32, Kind::Uint32] {
            let (low, high) = kind.range();
            for raw in [low, -1, 0, 1, high] {
                if raw < low {
                    continue;
                }
                let write = encode(0, kind, raw, order);
                assert_eq!(
                    decode(kind, write.words(), order),
                    Some(raw),
                    "{kind:?} {order:?} {raw}"
                );
            }
        }
    }
    assert_eq!(
        encode(0, Kind::Int32, 0x0001_0002, WordOrder::HighFirst).words(),
        [1, 2]
    );
    assert_eq!(
        encode(0, Kind::Int32, 0x0001_0002, WordOrder::LowFirst).words(),
        [2, 1]
    );
}

use proptest::prelude::*;
use proptest::test_runner::FileFailurePersistence;

/// A map with every power point an int32 at a fixed scale factor, so
/// the setpoint written can be read back as the output.
fn fixed(order: WordOrder, sf: i8) -> Map {
    let order = match order {
        WordOrder::HighFirst => "high_first",
        WordOrder::LowFirst => "low_first",
    };
    parse(&format!(
        r#"{{"name": "t", "unit_id": 1, "word_order": "{order}", "points": [
            {{"point": "w", "address": 0, "type": "int32", "sf": {sf}}},
            {{"point": "var", "address": 2, "type": "int32", "sf": {sf}}},
            {{"point": "soc", "address": 4, "type": "uint16", "sf": -1}},
            {{"point": "heartbeat", "address": 5, "type": "uint16", "access": "rw"}},
            {{"point": "enable", "address": 6, "type": "uint16", "access": "rw"}},
            {{"point": "wset", "address": 7, "type": "int32", "sf": {sf}, "access": "rw"}},
            {{"point": "varset", "address": 9, "type": "int32", "sf": {sf}, "access": "rw"}}]}}"#
    ))
    .unwrap()
    .profile
    .resolve(&[])
    .unwrap()
}

fn word_order() -> impl Strategy<Value = WordOrder> {
    prop_oneof![Just(WordOrder::HighFirst), Just(WordOrder::LowFirst)]
}

fn config() -> ProptestConfig {
    ProptestConfig {
        cases: 2000,
        failure_persistence: Some(Box::new(FileFailurePersistence::WithSource(
            "proptest-regressions",
        ))),
        ..ProptestConfig::default()
    }
}

proptest! {
    #![proptest_config(config())]

    /// A setpoint written is the plain model's: the value over the
    /// step, rounded halves away from zero (as f64's `round` does, and
    /// exactly, since every value here is below 2^53), held to the
    /// register's range short of its "not implemented" pattern. Read
    /// back, it's that many steps.
    #[test]
    fn a_setpoint_is_written_as_the_model_rounds_it_and_reads_back(
        order in word_order(),
        sf in -3_i8..=6,
        mw in -(1_i64 << 52)..=(1_i64 << 52),
        half in any::<Option<bool>>(),
    ) {
        let map = fixed(order, sf);
        let step = 10_i64.pow((i32::from(sf) + 3) as u32);
        // Two times in three, exactly half way between two steps, on
        // one side of zero or the other, where rounding has to choose.
        let mw = match half {
            None => mw,
            Some(up) => (mw / step) * step + if up { step / 2 } else { -step / 2 },
        };
        let model = ((mw as f64 / step as f64).round() as i64).clamp(-0x7FFF_FFFF, 0x7FFF_FFFF);
        let [wset, varset, _] = map.period(0, mw, -mw);
        prop_assert_eq!(decode(Kind::Int32, wset.words(), order), Some(model));
        let model_var = ((-mw as f64 / step as f64).round() as i64).clamp(-0x7FFF_FFFF, 0x7FFF_FFFF);
        prop_assert_eq!(decode(Kind::Int32, varset.words(), order), Some(model_var));
        let measured = map.measured(wset.words(), varset.words(), &[500]).unwrap();
        prop_assert_eq!(measured.output_mw, model * step);
        prop_assert_eq!(measured.output_mvar, model_var * step);
        // Within half a step of what was asked, unless held at the limit.
        if model.abs() < 0x7FFF_FFFF {
            prop_assert!(2 * (measured.output_mw - mw).abs() <= step);
        }
    }

    /// Any register contents are read as a value or refused, never a
    /// panic, and only the "not implemented" pattern is refused.
    #[test]
    fn any_registers_read_as_a_value_or_unreadable(
        order in word_order(),
        sf in -3_i8..=6,
        // Random, or at the ends of the type, the "not implemented"
        // pattern in either word order among them.
        w in prop_oneof![
            any::<[u16; 2]>(),
            prop::sample::select(vec![
                [0x8000, 0], [0, 0x8000], [0x8000, 1], [1, 0x8000],
                [0x7FFF, 0xFFFF], [0xFFFF, 0x7FFF],
            ]),
        ],
        soc in prop_oneof![any::<u16>(), prop::sample::select(vec![0xFFFF, 0xFFFE, 0])],
    ) {
        let map = fixed(order, sf);
        let result = map.measured(&w, &[0, 0], &[soc]);
        let not_implemented = match order {
            WordOrder::HighFirst => [0x8000, 0],
            WordOrder::LowFirst => [0, 0x8000],
        };
        prop_assert_eq!(result.is_err(), w == not_implemented || soc == 0xFFFF);
        if let Ok(m) = result {
            prop_assert!(m.soc <= Soc::FULL);
        }
    }
}

#[test]
fn both_profiles_come_back_the_same_from_binary() {
    for json in [SUNSPEC, AWKWARD] {
        let profile = parse(json).unwrap().profile;
        let mut buf = [0; MAX_ENCODED];
        let len = profile.encode(&mut buf).unwrap();
        assert_eq!(Profile::decode(&buf[..len]), Ok(profile));
        // Short of room by a byte, it says so rather than writing part.
        assert_eq!(profile.encode(&mut buf[..len - 1]), None);
    }
    // The awkward map has the write enable, the SunSpec map all four gates.
    let mut buf = [0; MAX_ENCODED];
    let awkward = parse(AWKWARD).unwrap().profile;
    assert_eq!(awkward.encode(&mut buf), Some(8 + 7 * 6 + 6 + 2));
    let sunspec = parse(SUNSPEC).unwrap().profile;
    assert_eq!(sunspec.encode(&mut buf), Some(8 + 11 * 6));
}

/// The awkward profile in binary, with one byte changed.
fn awkward_with(at: usize, value: u8) -> Result<Profile, Invalid> {
    let mut buf = [0; MAX_ENCODED];
    let len = parse(AWKWARD).unwrap().profile.encode(&mut buf).unwrap();
    buf[at] = value;
    Profile::decode(&buf[..len])
}

#[test]
fn binary_that_isnt_a_profile_is_refused() {
    let mut buf = [0; MAX_ENCODED];
    let len = parse(AWKWARD).unwrap().profile.encode(&mut buf).unwrap();
    assert_eq!(Profile::decode(&buf[..len - 1]), Err(Invalid::Truncated));
    assert_eq!(Profile::decode(&buf[..len + 1]), Err(Invalid::Trailing));
    assert_eq!(Profile::decode(&[]), Err(Invalid::Truncated));
    assert_eq!(awkward_with(0, b'X'), Err(Invalid::Magic));
    assert_eq!(awkward_with(4, 2), Err(Invalid::Version(2)));
    assert_eq!(awkward_with(6, 2), Err(Invalid::WordOrder(2)));
    assert_eq!(awkward_with(7, 0x30), Err(Invalid::Flags(0x30)));
    // The first point, w: its type, then how it's scaled.
    assert_eq!(awkward_with(10, 4), Err(Invalid::Kind(4)));
    assert_eq!(awkward_with(11, 2), Err(Invalid::ScaleTag(2)));
}

#[test]
fn binary_is_checked_as_the_json_is() {
    // w (bytes 8 to 13) unsigned.
    assert_eq!(awkward_with(10, 3), Err(Invalid::Unsigned(PointName::W)));
    // w's fixed scale factor, the low byte, at 7 and at -4.
    assert_eq!(
        awkward_with(13, 7),
        Err(Invalid::Scale {
            point: PointName::W,
            sf: 7
        })
    );
    // A scale factor too big for any point, as an i8 can't hold it.
    let mut buf = [0; MAX_ENCODED];
    let len = parse(AWKWARD).unwrap().profile.encode(&mut buf).unwrap();
    buf[12..14].copy_from_slice(&300_u16.to_be_bytes());
    assert_eq!(
        Profile::decode(&buf[..len]),
        Err(Invalid::Scale {
            point: PointName::W,
            sf: 300
        })
    );
    // The heartbeat, the sixth point, read from a register.
    assert_eq!(
        awkward_with(8 + 5 * 6 + 3, 1),
        Err(Invalid::Unscaled(PointName::Heartbeat))
    );
    // w, an int32, at register 65535.
    let mut buf = [0; MAX_ENCODED];
    let len = parse(AWKWARD).unwrap().profile.encode(&mut buf).unwrap();
    buf[8..10].copy_from_slice(&[0xFF, 0xFF]);
    assert_eq!(
        Profile::decode(&buf[..len]),
        Err(Invalid::PastTheEnd(PointName::W))
    );
    assert_eq!(
        Invalid::Unsigned(PointName::Varset).to_string(),
        "point varset goes either way and needs a signed type"
    );
}

proptest! {
    #![proptest_config(config())]

    /// Any bytes decode to a profile or are refused, never a panic, and a
    /// profile that decodes encodes back to the same bytes.
    #[test]
    fn any_bytes_decode_or_are_refused(
        bytes in prop_oneof![
            prop::collection::vec(any::<u8>(), 0..=MAX_ENCODED + 2),
            // The awkward profile with a few bytes changed, which gets
            // past the header far more often than random bytes do.
            prop::collection::vec((0..58_usize, any::<u8>()), 1..4).prop_map(|changes| {
                let mut buf = [0; MAX_ENCODED];
                let len = parse(AWKWARD).unwrap().profile.encode(&mut buf).unwrap();
                for (at, value) in changes {
                    buf[at] = value;
                }
                buf[..len].to_vec()
            }),
        ],
    ) {
        if let Ok(profile) = Profile::decode(&bytes) {
            let mut buf = [0; MAX_ENCODED];
            let len = profile.encode(&mut buf).unwrap();
            prop_assert_eq!(&buf[..len], &bytes[..]);
        }
    }
}

#[test]
fn a_scale_factor_register_two_points_share_is_read_once() {
    let profile = parse(
        r#"{"name": "t", "unit_id": 1, "word_order": "high_first", "points": [
            {"point": "w", "address": 0, "type": "int16", "sf": {"address": 20}},
            {"point": "var", "address": 1, "type": "int16", "sf": {"address": 21}},
            {"point": "soc", "address": 2, "type": "uint16"},
            {"point": "heartbeat", "address": 3, "type": "uint16", "access": "rw"},
            {"point": "enable", "address": 4, "type": "uint16", "access": "rw"},
            {"point": "wset", "address": 5, "type": "int16", "access": "rw", "sf": {"address": 20}},
            {"point": "varset", "address": 6, "type": "int16", "access": "rw", "sf": {"address": 21}}]}"#,
    )
    .unwrap()
    .profile;
    assert_eq!(profile.scale_registers()[..], [20, 21]);
    let map = profile.resolve(&[(20, 1), (21, 0)]).unwrap();
    // Tens of watts both ways, whole vars.
    assert_eq!(map.period(0, 30_000, 30_000)[0], write(5, &[3]));
    assert_eq!(map.period(0, 30_000, 30_000)[1], write(6, &[30]));
}
