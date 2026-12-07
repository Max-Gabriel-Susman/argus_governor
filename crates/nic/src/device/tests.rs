use super::*;
use crate::fake::{Handle, MAC, image};
use crate::steps::tests::Counter;
use crate::variant::{I210, Igb82576, Model};
use embassy_net_driver::{Driver, RxToken as _, TxToken as _};
use proptest::prelude::*;
use std::task::{Context, Waker};

fn identity(pointer: usize) -> u64 {
    pointer as u64
}

fn memory() -> &'static mut Memory {
    Box::leak(Box::new(Memory::new()))
}

fn slot() -> &'static WakerSlot {
    Box::leak(Box::new(WakerSlot::new()))
}

fn bring_up(device: &Handle, model: Model) -> Result<Nic<Handle, Model>, Problem> {
    Nic::new(
        device.clone(),
        model,
        memory(),
        identity,
        slot(),
        &mut Counter::default(),
    )
}

fn up(i210: bool) -> (Nic<Handle, Model>, Handle) {
    let device = Handle::new(i210);
    let model = if i210 {
        Model::I210(I210)
    } else {
        Model::Igb82576(Igb82576)
    };
    let nic = bring_up(&device, model).expect("bring-up");
    (nic, device)
}

/// A frame to `to` of `length` bytes, with the test ethertype and `mark`
/// in its first payload byte.
fn frame(to: [u8; 6], length: usize, mark: u8) -> Vec<u8> {
    let mut f = vec![0u8; length];
    f[..6].copy_from_slice(&to);
    f[6..12].copy_from_slice(&[0x02, 0, 0, 0, 0, 0x01]);
    f[12..14].copy_from_slice(&0x88B5u16.to_be_bytes());
    f[14] = mark;
    f
}

fn ptp_frame(message_type: u8, sequence: u16) -> Vec<u8> {
    let mut f = vec![0u8; ptp::ETHERNET_HEADER + 44];
    f[..6].copy_from_slice(&ptp::MULTICAST);
    f[6..12].copy_from_slice(&[0x02, 0, 0, 0, 0, 0x01]);
    f[12..14].copy_from_slice(&ptp::ETHERTYPE.to_be_bytes());
    ptp::write_header(
        &mut f[ptp::ETHERNET_HEADER..],
        message_type,
        44,
        [1; 8],
        1,
        sequence,
    );
    f
}

fn noop() -> Context<'static> {
    Context::from_waker(Waker::noop())
}

#[test]
fn bring_up_sets_the_address_rings_interrupts_and_time() {
    let (mut nic, device) = up(false);
    assert_eq!(nic.mac(), MAC);
    assert!(nic.link_up());
    assert_eq!(nic.speed(), Some(1000));
    let d = device.0.borrow();
    assert_eq!(d.get(regs::RAL0), 0x1200_5452);
    assert_eq!(d.get(regs::RAH0), 0x5634 | rah::AV);
    assert_eq!(d.get(regs::RDLEN0), (RX_COUNT * 16) as u32);
    assert_eq!(d.get(regs::TDLEN0), (TX_COUNT * 16) as u32);
    assert_eq!(d.get(regs::RDT0), RX_COUNT as u32 - 1);
    assert_eq!(d.get(regs::SRRCTL0) & 0x7F, 2);
    assert_ne!(d.get(regs::RCTL) & rctl::EN, 0);
    assert_ne!(d.get(regs::TCTL) & tctl::EN, 0);
    assert_eq!(d.get(regs::IMS), icr::RXT0 | icr::TXDW | icr::LSC);
    assert_eq!(d.get(regs::TIMINCA), crate::variant::TIMINCA_NANOSECONDS);
    assert_ne!(d.get(regs::CTRL_EXT) & ctrl_ext::PFRSTD, 0);
    // The descriptor bases are 128-byte aligned.
    assert_eq!(d.get(regs::RDBAL0) % 128, 0);
    assert_eq!(d.get(regs::TDBAL0) % 128, 0);
    // No LaunchTime on the 82576.
    assert!(!d.writes.iter().any(|(o, _)| *o == regs::TQAVCTRL_I210));
}

#[test]
fn interrupts_are_masked_before_the_reset_and_unmasked_last() {
    let (_nic, device) = up(false);
    let d = device.0.borrow();
    assert_eq!(d.writes[0], (regs::IMC, !0));
    let reset = d
        .writes
        .iter()
        .position(|(o, v)| *o == regs::CTRL && v & regs::ctrl::RST != 0)
        .unwrap();
    assert!(reset > 0);
    assert_eq!(d.writes.last().unwrap().0, regs::IMS);
}

#[test]
fn a_bad_nvm_checksum_stops_bring_up() {
    let device = Handle::new(false);
    device.0.borrow_mut().nvm[7] ^= 1;
    let problem = bring_up(&device, Model::Igb82576(Igb82576)).err().unwrap();
    assert!(
        matches!(problem, Problem::Nvm(nvm::Problem::Checksum(_))),
        "{problem:?}"
    );
}

#[test]
fn the_wrong_phy_stops_bring_up() {
    // An 82576 model that answers with the I210's PHY.
    let device = Handle::new(false);
    device.0.borrow_mut().phy.insert(mdio::PHYID1, 0x0141);
    device.0.borrow_mut().phy.insert(mdio::PHYID2, 0x0C00);
    let problem = bring_up(&device, Model::Igb82576(Igb82576)).err().unwrap();
    assert_eq!(
        problem,
        Problem::WrongPhy {
            read: 0x0141_0C00,
            want: 0x02A8_0390
        }
    );
}

#[test]
fn a_phy_at_another_address_stops_bring_up() {
    let device = Handle::new(false);
    device.0.borrow_mut().phy_address = 2;
    let problem = bring_up(&device, Model::Igb82576(Igb82576)).err().unwrap();
    assert_eq!(
        problem,
        Problem::Phy(mdio::Problem::NoAnswer {
            phy: 1,
            register: mdio::PHYID1
        })
    );
}

#[test]
fn a_reset_that_never_ends_stops_bring_up() {
    let device = Handle::new(false);
    device.0.borrow_mut().stuck_reset = true;
    let problem = bring_up(&device, Model::Igb82576(Igb82576)).err().unwrap();
    assert!(matches!(problem, Problem::Reset(_)), "{problem:?}");
}

#[test]
fn a_phy_not_negotiating_is_told_to() {
    let device = Handle::new(false);
    device.0.borrow_mut().phy.insert(mdio::BMCR, 0);
    let mut nic = bring_up(&device, Model::Igb82576(Igb82576)).unwrap();
    let d = device.0.borrow();
    assert_eq!(d.restarts, 1);
    assert_eq!(d.phy[&mdio::BMCR], mdio::bmcr::AUTONEG_ENABLE);
    drop(d);
    assert!(nic.link_up());
}

#[test]
fn a_negotiated_link_is_left_alone() {
    let device = Handle::new(false);
    let mut nic = bring_up(&device, Model::Igb82576(Igb82576)).unwrap();
    assert_eq!(device.0.borrow().restarts, 0);
    assert!(nic.link_up());
}

#[test]
fn a_negotiation_lost_in_the_reset_is_started_again() {
    for i210 in [false, true] {
        let device = Handle::new(i210);
        device.0.borrow_mut().reset_loses_negotiation = true;
        let model = if i210 {
            Model::I210(I210)
        } else {
            Model::Igb82576(Igb82576)
        };
        let mut nic = bring_up(&device, model).unwrap();
        assert_eq!(device.0.borrow().restarts, 1);
        assert!(nic.link_up(), "i210: {i210}");
    }
}

#[test]
fn no_cable_no_link() {
    let device = Handle::new(false);
    device.0.borrow_mut().cable = false;
    let mut nic = bring_up(&device, Model::Igb82576(Igb82576)).unwrap();
    assert!(!nic.link_up());
    assert_eq!(nic.speed(), None);
    assert!(!device.0.borrow_mut().deliver(&frame(MAC, 60, 0), false));
}

#[test]
fn frames_come_in_in_order_and_the_ring_goes_round() {
    let (mut nic, device) = up(false);
    for round in 0..4u8 {
        for i in 0..20u8 {
            assert!(
                device
                    .0
                    .borrow_mut()
                    .deliver(&frame(MAC, 64, round * 20 + i), false)
            );
        }
        for i in 0..20u8 {
            let mark = nic.receive_with(|f| {
                assert_eq!(f.len(), 64);
                f[14]
            });
            assert_eq!(mark, Some(round * 20 + i));
        }
        assert_eq!(nic.receive_with(|f| f[14]), None);
    }
    assert_eq!(device.0.borrow().missed, 0);
}

#[test]
fn a_full_receive_ring_misses_frames_and_recovers() {
    let (mut nic, device) = up(false);
    let mut taken = 0;
    for i in 0..RX_COUNT as u8 + 5 {
        if device.0.borrow_mut().deliver(&frame(MAC, 60, i), false) {
            taken += 1;
        }
    }
    // One descriptor always stays the driver's.
    assert_eq!(taken, RX_COUNT - 1);
    assert_eq!(device.0.borrow().missed, 6);
    while nic.receive_with(|_| ()).is_some() {}
    assert!(device.0.borrow_mut().deliver(&frame(MAC, 60, 0), false));
}

#[test]
fn bad_frames_are_dropped_and_counted() {
    let (mut nic, device) = up(false);
    device.0.borrow_mut().deliver(&frame(MAC, 60, 1), true);
    device.0.borrow_mut().deliver(&frame(MAC, 60, 2), false);
    assert_eq!(nic.receive_with(|f| f[14]), Some(2));
    assert_eq!(nic.dropped(), 1);
}

#[test]
fn only_our_address_broadcast_and_ptp_multicast_get_in() {
    let (_nic, device) = up(false);
    let mut d = device.0.borrow_mut();
    assert!(d.deliver(&frame(MAC, 60, 0), false));
    assert!(d.deliver(&frame([0xFF; 6], 60, 0), false));
    assert!(d.deliver(&ptp_frame(ptp::message::SYNC, 1), false));
    assert!(!d.deliver(&frame([0x02, 0, 0, 0, 0, 9], 60, 0), false));
    assert!(!d.deliver(&frame([0x01, 0, 0x5E, 0, 0, 0x10], 60, 0), false));
}

#[test]
fn the_multicast_hash_takes_the_address_s_bits_47_to_36() {
    assert_eq!(mta_bit(ptp::MULTICAST), (0, 0));
    assert_eq!(mta_bit([0, 0, 0, 0, 0x10, 0]), (0, 1));
    assert_eq!(mta_bit([0, 0, 0, 0, 0, 0x02]), (1, 0));
    assert_eq!(mta_bit([0, 0, 0, 0, 0xF0, 0xFF]), (127, 31));
}

#[test]
fn frames_go_out_padded_to_the_minimum() {
    let (mut nic, device) = up(false);
    nic.transmit_with(42, false, |f| f.copy_from_slice(&frame([0xFF; 6], 42, 7)))
        .unwrap();
    let d = device.0.borrow();
    assert_eq!(d.sent.len(), 1);
    assert_eq!(d.sent[0].bytes.len(), 60);
    assert_eq!(d.sent[0].bytes[14], 7);
    assert!(d.sent[0].bytes[42..].iter().all(|b| *b == 0));
    assert_eq!(d.sent[0].launch, None);
}

#[test]
fn a_frame_over_the_mtu_is_refused() {
    let (mut nic, _device) = up(false);
    assert_eq!(
        nic.transmit_with(MTU + 1, false, |_| ()),
        Err(SendProblem::TooLong(MTU + 1))
    );
}

#[test]
fn a_held_transmitter_fills_the_ring_then_frees_it() {
    let (mut nic, device) = up(false);
    device.0.borrow_mut().hold_tx = true;
    for i in 0..TX_COUNT - 1 {
        nic.transmit_with(60, false, |f| f[14] = i as u8).unwrap();
    }
    assert_eq!(nic.transmit_with(60, false, |_| ()), Err(SendProblem::Full));
    device.0.borrow_mut().release_tx();
    nic.transmit_with(60, false, |f| f[14] = 0xEE).unwrap();
    let d = device.0.borrow();
    assert_eq!(d.sent.len(), TX_COUNT);
    for (i, sent) in d.sent.iter().take(TX_COUNT - 1).enumerate() {
        assert_eq!(sent.bytes[14], i as u8);
    }
    assert_eq!(d.sent[TX_COUNT - 1].bytes[14], 0xEE);
}

#[test]
fn a_sent_frame_s_timestamp_is_read_once() {
    let (mut nic, device) = up(false);
    device.0.borrow_mut().now_ns = 1_234_567;
    assert_eq!(nic.tx_timestamp(), None);
    nic.transmit_with(60, true, |_| ()).unwrap();
    assert!(device.0.borrow().sent[0].timestamped);
    assert_eq!(nic.tx_timestamp(), Some(1_234_567));
    assert_eq!(nic.tx_timestamp(), None);
    // Not asked for, not taken.
    nic.transmit_with(60, false, |_| ()).unwrap();
    assert_eq!(nic.tx_timestamp(), None);
}

#[test]
fn a_received_sync_s_timestamp_is_read_once_and_frees_the_next() {
    let (mut nic, device) = up(false);
    device.0.borrow_mut().now_ns = 5_000;
    device
        .0
        .borrow_mut()
        .deliver(&ptp_frame(ptp::message::SYNC, 1), false);
    // A delay request isn't the type asked for.
    device.0.borrow_mut().now_ns = 6_000;
    device
        .0
        .borrow_mut()
        .deliver(&ptp_frame(ptp::message::DELAY_REQ, 2), false);
    assert_eq!(nic.rx_timestamp(), Some(5_000));
    assert_eq!(nic.rx_timestamp(), None);
    device.0.borrow_mut().now_ns = 7_000;
    device
        .0
        .borrow_mut()
        .deliver(&ptp_frame(ptp::message::SYNC, 3), false);
    assert_eq!(nic.rx_timestamp(), Some(7_000));
    nic.timestamp_received(ptp::message::DELAY_REQ, &mut Counter::default());
    device
        .0
        .borrow_mut()
        .deliver(&ptp_frame(ptp::message::DELAY_REQ, 4), false);
    assert_eq!(nic.rx_timestamp(), Some(7_000));
}

#[test]
fn systim_counts_nanoseconds_on_both_parts() {
    for i210 in [false, true] {
        let (mut nic, device) = up(i210);
        device.0.borrow_mut().now_ns = 3_000_000_123;
        assert_eq!(nic.now_ns(), 3_000_000_123, "i210: {i210}");
    }
}

#[test]
fn the_i210_comes_up_with_its_semaphore_and_launch_time() {
    let (mut nic, device) = up(true);
    assert_eq!(nic.mac(), MAC);
    assert!(nic.link_up());
    let d = device.0.borrow();
    // The semaphore was taken and given back.
    assert_eq!(d.get(regs::SW_FW_SYNC) & regs::sw_fw_sync::SW_EEP, 0);
    assert_eq!(d.get(regs::SWSM) & (swsm_bits()), 0);
    // SYSTIM runs, and LaunchTime is on, set before queue 0 was enabled.
    assert_eq!(d.get(regs::TSAUXC), 0);
    let tqav = d.get(regs::TQAVCTRL_I210);
    assert_ne!(tqav & regs::tqavctrl::DATATRANTIM, 0);
    let launch_set = d
        .writes
        .iter()
        .rposition(|(o, _)| *o == regs::TQAVCTRL_I210)
        .unwrap();
    let enabled = d
        .writes
        .iter()
        .position(|(o, v)| *o == regs::TXDCTL0 && v & dctl::ENABLE != 0)
        .unwrap();
    assert!(launch_set < enabled);
    assert_ne!(d.get(regs::TXDCTL0) & dctl::PRIORITY_I210, 0);
}

fn swsm_bits() -> u32 {
    regs::swsm::SMBI | regs::swsm::SWESMBI
}

#[test]
fn firmware_that_keeps_the_nvm_stops_the_i210() {
    let device = Handle::new(true);
    device.0.borrow_mut().firmware_holds_nvm = true;
    let problem = bring_up(&device, Model::I210(I210)).err().unwrap();
    assert_eq!(problem, Problem::Nvm(nvm::Problem::FirmwareHolds));
}

#[test]
fn a_launched_frame_carries_its_field_and_both_descriptors_come_back() {
    let (mut nic, device) = up(true);
    device.0.borrow_mut().now_ns = 10_000_000_000;
    let at = 10_100_000_000;
    nic.transmit_at(60, at, |f| f[14] = 1).unwrap();
    {
        let d = device.0.borrow();
        assert_eq!(d.sent.len(), 1);
        assert_eq!(
            d.sent[0].launch,
            Some(ptp::launch_field(at, 10_000_000_000).unwrap())
        );
    }
    // Fill the rest of the ring with plain frames: the context descriptor
    // must have come back too.
    for _ in 0..TX_COUNT - 1 {
        nic.transmit_with(60, false, |_| ()).unwrap();
    }
    assert_eq!(device.0.borrow().sent.len(), TX_COUNT);
}

#[test]
fn a_plain_frame_in_a_former_context_slot_is_one_descriptor() {
    let (mut nic, device) = up(true);
    device.0.borrow_mut().now_ns = 10_000_000_000;
    nic.transmit_at(60, 10_100_000_000, |_| ()).unwrap();
    // Two more rounds of plain frames: the first lands in the slot the
    // launch context had, and each must be taken back as one descriptor.
    for _ in 0..2 * TX_COUNT {
        nic.transmit_with(60, false, |_| ()).unwrap();
    }
    assert_eq!(device.0.borrow().sent.len(), 2 * TX_COUNT + 1);
    // Held by the device, a plain frame isn't taken back early because the
    // slot after it still shows the last round's done bit.
    device.0.borrow_mut().hold_tx = true;
    let mut accepted = 0;
    while nic.transmit_with(60, false, |_| ()).is_ok() {
        accepted += 1;
        assert!(
            accepted < TX_COUNT,
            "the ring took more frames than it holds"
        );
    }
    // One slot stays empty so a full ring isn't read as an empty one.
    assert_eq!(accepted, TX_COUNT - 1);
}

#[test]
fn launch_room_means_two_descriptors_free() {
    let (mut nic, device) = up(true);
    device.0.borrow_mut().hold_tx = true;
    let mut cx = noop();
    // One slot always stays empty, so TX_COUNT - 3 frames leave two free.
    for _ in 0..TX_COUNT - 3 {
        nic.transmit_with(60, false, |_| ()).unwrap();
    }
    let waiting = nic.check(&mut cx);
    assert!(waiting.room && waiting.launch_room);
    nic.transmit_with(60, false, |_| ()).unwrap();
    let waiting = nic.check(&mut cx);
    assert!(waiting.room);
    assert!(
        !waiting.launch_room,
        "one free descriptor can't take a launch"
    );
    device.0.borrow_mut().now_ns = 1_000_000_000;
    assert_eq!(
        nic.transmit_at(60, 1_100_000_000, |_| ()),
        Err(SendProblem::Full)
    );
}

#[test]
fn launches_too_soon_or_too_far_are_refused() {
    let (mut nic, device) = up(true);
    device.0.borrow_mut().now_ns = 1_000_000_000;
    assert!(matches!(
        nic.transmit_at(60, 1_000_001_000, |_| ()),
        Err(SendProblem::Launch(LaunchProblem::TooSoon { .. }))
    ));
    assert!(matches!(
        nic.transmit_at(60, 2_000_000_000, |_| ()),
        Err(SendProblem::Launch(LaunchProblem::TooFar { .. }))
    ));
    assert!(device.0.borrow().sent.is_empty());
}

#[test]
fn the_82576_has_no_launch_time() {
    let (mut nic, _device) = up(false);
    assert_eq!(
        nic.transmit_at(60, 100_000_000, |_| ()),
        Err(SendProblem::NoLaunchTime)
    );
}

#[test]
fn a_held_ring_with_one_slot_left_refuses_a_launch() {
    let (mut nic, device) = up(true);
    device.0.borrow_mut().hold_tx = true;
    for _ in 0..TX_COUNT - 2 {
        nic.transmit_with(60, false, |_| ()).unwrap();
    }
    assert_eq!(
        nic.transmit_at(60, 100_000_000, |_| ()),
        Err(SendProblem::Full)
    );
    nic.transmit_with(60, false, |_| ()).unwrap();
}

#[test]
fn a_network_stack_receives_and_answers_through_the_driver_trait() {
    let (mut nic, device) = up(false);
    let mut cx = noop();
    assert!(nic.receive(&mut cx).is_none());
    device.0.borrow_mut().deliver(&frame(MAC, 64, 9), false);
    let (rx, tx) = nic.receive(&mut cx).unwrap();
    let mark = rx.consume(|f| f[14]);
    tx.consume(60, |f| f[14] = mark + 1);
    assert_eq!(device.0.borrow().sent[0].bytes[14], 10);
    // The receive descriptor's tail write waited for the next call.
    assert_eq!(device.0.borrow().get(regs::RDT0), RX_COUNT as u32 - 1);
    assert!(nic.transmit(&mut cx).is_some());
    assert_eq!(device.0.borrow().get(regs::RDT0), 0);
    assert!(matches!(
        nic.link_state(&mut cx),
        embassy_net_driver::LinkState::Up
    ));
    assert_eq!(
        nic.hardware_address(),
        embassy_net_driver::HardwareAddress::Ethernet(MAC)
    );
    assert_eq!(nic.capabilities().max_transmission_unit, MTU);
}

#[test]
fn polling_takes_the_causes_so_the_next_one_interrupts_again() {
    let (mut nic, device) = up(false);
    nic.poll();
    device.0.borrow_mut().deliver(&frame(MAC, 60, 0), false);
    assert_eq!(device.0.borrow().pending(), icr::RXT0);
    assert_eq!(nic.poll() & icr::RXT0, icr::RXT0);
    assert_eq!(device.0.borrow().pending(), 0);
}

#[test]
fn the_nvm_image_helper_makes_a_good_checksum() {
    // The sum both datasheets give, written out rather than taken from the
    // driver's constant, so a wrong constant can't agree with itself.
    let words = image(MAC);
    let sum = words.iter().fold(0u16, |s, w| s.wrapping_add(*w));
    assert_eq!(sum, 0xBABA);
    assert_eq!(nvm::CHECKSUM_SUM, 0xBABA);
}

#[derive(Clone, Debug)]
enum Op {
    Deliver,
    Receive,
    Send,
    Hold(bool),
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        3 => Just(Op::Deliver),
        3 => Just(Op::Receive),
        3 => Just(Op::Send),
        1 => any::<bool>().prop_map(Op::Hold),
    ]
}

proptest! {
    /// Whatever the order of arrivals, receives, sends and stalls, every
    /// frame the device took comes out once and in order, and every frame
    /// the driver accepted is sent once and in order.
    #[test]
    fn no_frame_is_lost_or_reordered(ops in prop::collection::vec(op(), 1..400)) {
        let (mut nic, device) = up(false);
        let (mut delivered, mut received) = (Vec::new(), Vec::new());
        let (mut accepted, mut next) = (Vec::new(), 0u16);
        for op in ops {
            match op {
                Op::Deliver => {
                    let mark = next;
                    next = next.wrapping_add(1);
                    let mut f = frame(MAC, 64, 0);
                    f[14..16].copy_from_slice(&mark.to_be_bytes());
                    if device.0.borrow_mut().deliver(&f, false) {
                        delivered.push(mark);
                    }
                }
                Op::Receive => {
                    if let Some(mark) = nic.receive_with(|f| u16::from_be_bytes([f[14], f[15]])) {
                        received.push(mark);
                    }
                }
                Op::Send => {
                    let mark = next;
                    next = next.wrapping_add(1);
                    if nic.transmit_with(60, false, |f| f[14..16].copy_from_slice(&mark.to_be_bytes())).is_ok() {
                        accepted.push(mark);
                    }
                }
                Op::Hold(true) => device.0.borrow_mut().hold_tx = true,
                Op::Hold(false) => device.0.borrow_mut().release_tx(),
            }
        }
        while let Some(mark) = nic.receive_with(|f| u16::from_be_bytes([f[14], f[15]])) {
            received.push(mark);
        }
        device.0.borrow_mut().release_tx();
        prop_assert_eq!(received, delivered);
        let sent: Vec<u16> = device.0.borrow().sent.iter()
            .map(|s| u16::from_be_bytes([s.bytes[14], s.bytes[15]])).collect();
        prop_assert_eq!(sent, accepted);
    }
}
