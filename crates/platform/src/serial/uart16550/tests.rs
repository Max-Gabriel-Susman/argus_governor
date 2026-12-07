//! The RTU port against a model of a 16550: its FIFOs, its shift register,
//! its interrupt identification and its line status, stepped a character at
//! a time.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::vec::Vec;

use super::*;

/// What the model holds.
#[derive(Default)]
struct Chip {
    ier: u8,
    lcr: u8,
    mcr: u8,
    fcr: u8,
    dll: u8,
    dlm: u8,
    /// Received bytes with the line status bits each brings (parity,
    /// framing, break).
    rx: VecDeque<(u8, u8)>,
    /// Set when a byte arrived with the receive FIFO full; reported once.
    overrun: bool,
    /// The receive FIFO's character timeout has fired.
    timed_out: bool,
    tx: VecDeque<u8>,
    /// The byte in the shift register, going out.
    shift: Option<u8>,
    /// THRE's interrupt: set when the transmit FIFO empties, cleared by a
    /// read of IIR that reports it or a write to THR.
    thre_pending: bool,
    /// Each byte that left the wire, and whether RTS was set while its stop
    /// bit went out.
    wire: Vec<(u8, bool)>,
    /// Whether the FIFOs work, as a 16550A's do.
    fifos: bool,
}

impl Chip {
    fn lsr(&self) -> u8 {
        let mut lsr = 0;
        if let Some(&(_, errors)) = self.rx.front() {
            lsr |= LSR_DATA_READY | errors;
        }
        if self.overrun {
            lsr |= LSR_OVERRUN;
        }
        if self.tx.is_empty() {
            lsr |= LSR_THR_EMPTY;
            if self.shift.is_none() {
                lsr |= LSR_TEMT;
            }
        }
        lsr
    }

    fn iir(&mut self) -> u8 {
        let fifos = if self.fifos && self.fcr & 1 != 0 {
            IIR_FIFOS
        } else {
            0
        };
        let has_error = self.overrun || self.rx.front().is_some_and(|&(_, e)| e != 0);
        let id = if self.ier & IER_LINE_STATUS != 0 && has_error {
            IIR_LINE_STATUS
        } else if self.ier & IER_RECEIVED != 0 && self.rx.len() >= RX_TRIGGER {
            IIR_RECEIVED
        } else if self.ier & IER_RECEIVED != 0 && self.timed_out && !self.rx.is_empty() {
            IIR_TIMEOUT
        } else if self.ier & IER_THR_EMPTY != 0 && self.thre_pending {
            self.thre_pending = false;
            IIR_THR_EMPTY
        } else {
            IIR_NONE
        };
        fifos | id
    }

    /// One character's time on the wire: the shift register's byte leaves,
    /// and the FIFO's head moves into it.
    fn tick(&mut self) {
        if let Some(byte) = self.shift.take() {
            self.wire.push((byte, self.mcr & MCR_RTS != 0));
        }
        if let Some(byte) = self.tx.pop_front() {
            self.shift = Some(byte);
            if self.tx.is_empty() {
                self.thre_pending = true;
            }
        }
    }

    fn receive(&mut self, byte: u8, errors: u8) {
        if self.rx.len() == RX_FIFO {
            self.overrun = true;
        } else {
            self.rx.push_back((byte, errors));
        }
    }
}

#[derive(Clone)]
struct Fake(Rc<RefCell<Chip>>);

impl Registers for Fake {
    fn read(&mut self, register: u8) -> u8 {
        let mut chip = self.0.borrow_mut();
        let dlab = chip.lcr & LCR_DLAB != 0;
        match register {
            THR if dlab => chip.dll,
            THR => {
                let byte = chip.rx.pop_front().map_or(0, |(b, _)| b);
                if chip.rx.is_empty() {
                    chip.timed_out = false;
                }
                byte
            }
            IER if dlab => chip.dlm,
            IER => chip.ier,
            IIR => chip.iir(),
            LCR => chip.lcr,
            MCR => chip.mcr,
            LSR => {
                let lsr = chip.lsr();
                chip.overrun = false;
                lsr
            }
            _ => 0,
        }
    }

    fn write(&mut self, register: u8, value: u8) {
        let mut chip = self.0.borrow_mut();
        let dlab = chip.lcr & LCR_DLAB != 0;
        match register {
            THR if dlab => chip.dll = value,
            THR => {
                let room = if chip.fifos { TX_FIFO } else { 1 };
                assert!(
                    chip.tx.len() < room,
                    "a byte written to a full transmit FIFO"
                );
                chip.tx.push_back(value);
                chip.thre_pending = false;
            }
            IER if dlab => chip.dlm = value,
            IER => {
                // Turning THRE's interrupt on with the FIFO empty raises it
                // at once, as on a real 16550.
                if value & IER_THR_EMPTY != 0 && chip.ier & IER_THR_EMPTY == 0 && chip.tx.is_empty()
                {
                    chip.thre_pending = true;
                }
                chip.ier = value;
            }
            FCR => chip.fcr = value,
            LCR => chip.lcr = value,
            MCR => chip.mcr = value,
            _ => {}
        }
    }
}

fn chip() -> (Fake, Rc<RefCell<Chip>>) {
    let chip = Rc::new(RefCell::new(Chip {
        fifos: true,
        ..Chip::default()
    }));
    (Fake(chip.clone()), chip)
}

#[test]
fn rtus_default_line_is_19200_8e1_and_the_divisor_must_be_whole() {
    assert_eq!(Line::RTU.divisor(), Ok(6));
    assert_eq!(
        Line::RTU.lcr(),
        Ok(0x1B),
        "8 data bits, even parity, 1 stop"
    );
    let n2 = Line {
        baud: 9_600,
        parity: Parity::None,
        stop_bits: 2,
    };
    assert_eq!((n2.divisor(), n2.lcr()), (Ok(12), Ok(0x07)));
    let o1 = Line {
        parity: Parity::Odd,
        ..Line::RTU
    };
    assert_eq!(o1.lcr(), Ok(0x0B));
    for baud in [0, 7_000, 115_201] {
        let line = Line { baud, ..Line::RTU };
        assert_eq!(line.divisor(), Err(LineError::Baud(baud)));
    }
    assert_eq!(
        Line {
            stop_bits: 3,
            ..Line::RTU
        }
        .lcr(),
        Err(LineError::StopBits(3))
    );
}

#[test]
fn a_port_is_programmed_for_its_line_with_the_fifos_and_interrupts_on() {
    let (fake, model) = chip();
    let port = Port::new(fake, Line::RTU, Direction::Rts).unwrap();
    let m = model.borrow();
    assert_eq!((m.dll, m.dlm), (6, 0));
    assert_eq!(m.lcr, 0x1B, "DLAB cleared, 8E1");
    assert_eq!(m.fcr, 0xC7, "FIFOs on and cleared, trigger at 14");
    assert_eq!(m.ier, IER_RECEIVED | IER_LINE_STATUS);
    assert_eq!(m.mcr, MCR_DTR | MCR_OUT2, "RTS off until a frame goes out");
    assert!(port.has_fifos());
    drop(m);

    let (fake, chip) = chip();
    Port::new(fake, Line::RTU, Direction::Auto).unwrap();
    assert_eq!(chip.borrow().mcr, MCR_DTR | MCR_RTS | MCR_OUT2);
}

/// Runs the port and the chip until the frame being sent has left, a
/// character at a time, servicing interrupts as they come and asking the
/// port to finish once it says the frame is all in. Returns the ticks taken.
fn run_out(port: &mut Port<Fake>, chip: &Rc<RefCell<Chip>>) -> usize {
    let mut all_in = port.sending() == Sending::Draining;
    for tick in 0..1_000 {
        if port.interrupt(|_| {}) {
            all_in = true;
        }
        if all_in && port.finish() {
            return tick;
        }
        chip.borrow_mut().tick();
    }
    panic!("the frame never left");
}

#[test]
fn in_the_rts_mode_rts_stays_set_until_the_last_stop_bit_has_left() {
    let (fake, chip) = chip();
    let mut port = Port::new(fake, Line::RTU, Direction::Rts).unwrap();
    let frame: Vec<u8> = (0..40).collect();
    port.send(&frame).unwrap();
    assert_eq!(port.send(&frame), Err(SendError::Busy));
    run_out(&mut port, &chip);
    let chip = chip.borrow();
    assert_eq!(chip.wire.iter().map(|&(b, _)| b).collect::<Vec<_>>(), frame);
    assert!(
        chip.wire.iter().all(|&(_, rts)| rts),
        "every byte, the last included, left with RTS set"
    );
    assert_eq!(chip.mcr & MCR_RTS, 0, "and RTS cleared after");
    assert_eq!(port.sending(), Sending::Idle);
}

#[test]
fn the_bus_is_released_no_later_than_a_character_after_the_last_byte() {
    let (fake, chip) = chip();
    let mut port = Port::new(fake, Line::RTU, Direction::Rts).unwrap();
    port.send(&[1, 2, 3]).unwrap();
    let ticks = run_out(&mut port, &chip);
    // Three bytes, each a character on the wire, and the port asked as soon
    // as the transmitter emptied.
    assert_eq!(ticks, 4);
}

#[test]
fn in_the_auto_mode_rts_is_left_alone() {
    let (fake, chip) = chip();
    let mut port = Port::new(fake, Line::RTU, Direction::Auto).unwrap();
    port.send(&[9; 20]).unwrap();
    run_out(&mut port, &chip);
    let chip = chip.borrow();
    assert_eq!(chip.wire.len(), 20);
    assert_eq!(chip.mcr & MCR_RTS, MCR_RTS);
}

#[test]
fn a_frame_goes_into_the_fifo_sixteen_bytes_at_a_time() {
    let (fake, chip) = chip();
    let mut port = Port::new(fake, Line::RTU, Direction::Auto).unwrap();
    port.send(&[7; 40]).unwrap();
    assert_eq!(chip.borrow().tx.len(), TX_FIFO);
    assert_eq!(port.sending(), Sending::Filling);
    assert_ne!(chip.borrow().ier & IER_THR_EMPTY, 0, "THRE's interrupt on");
    for in_fifo in [32, 40] {
        for _ in 0..TX_FIFO {
            chip.borrow_mut().tick();
        }
        port.interrupt(|_| {});
        let c = chip.borrow();
        let written = c.wire.len() + usize::from(c.shift.is_some()) + c.tx.len();
        assert_eq!(written, in_fifo, "another FIFO's worth, or the rest");
    }
    // The interrupt that put the last bytes in turned itself off.
    assert_eq!(port.sending(), Sending::Draining);
    assert_eq!(chip.borrow().ier & IER_THR_EMPTY, 0, "and off again");
    run_out(&mut port, &chip);
    assert_eq!(port.send(&[0; MAX_FRAME + 1]), Err(SendError::TooLong));
    // A frame that fits in the FIFO is all in at once, and asks for no
    // transmit interrupt at all.
    port.send(&[3; 10]).unwrap();
    assert_eq!(port.sending(), Sending::Draining);
    assert_eq!(chip.borrow().ier & IER_THR_EMPTY, 0);
}

#[test]
fn without_working_fifos_a_byte_goes_in_per_interrupt() {
    let (fake, chip) = chip();
    chip.borrow_mut().fifos = false;
    let mut port = Port::new(fake, Line::RTU, Direction::Rts).unwrap();
    assert!(!port.has_fifos());
    port.send(&[1, 2, 3, 4]).unwrap();
    run_out(&mut port, &chip);
    let chip = chip.borrow();
    assert_eq!(chip.wire, [(1, true), (2, true), (3, true), (4, true)]);
}

#[test]
fn received_bytes_come_in_batches_with_how_they_were_raised() {
    let (fake, chip) = chip();
    let mut port = Port::new(fake, Line::RTU, Direction::Auto).unwrap();
    let mut batches = Vec::new();
    // Fourteen bytes: the trigger level.
    for b in 0..14 {
        chip.borrow_mut().receive(b, 0);
    }
    port.interrupt(|batch| batches.push((batch.bytes().to_vec(), batch.timed_out)));
    // Three more, then the FIFO's timeout.
    for b in 14..17 {
        chip.borrow_mut().receive(b, 0);
    }
    port.interrupt(|batch| batches.push((batch.bytes().to_vec(), batch.timed_out)));
    assert!(batches.len() == 1, "under the trigger, nothing raised yet");
    chip.borrow_mut().timed_out = true;
    port.interrupt(|batch| batches.push((batch.bytes().to_vec(), batch.timed_out)));
    assert_eq!(
        batches,
        [
            ((0..14).collect::<Vec<u8>>(), false),
            ((14..17).collect(), true)
        ]
    );
}

#[test]
fn a_byte_with_a_line_error_is_flagged_and_counted() {
    let (fake, chip) = chip();
    let mut port = Port::new(fake, Line::RTU, Direction::Auto).unwrap();
    {
        let mut chip = chip.borrow_mut();
        chip.receive(1, 0);
        chip.receive(2, LSR_PARITY);
        chip.receive(3, LSR_FRAMING);
        chip.receive(4, 0);
        chip.receive(0, LSR_BREAK | LSR_FRAMING);
        chip.timed_out = true;
    }
    let mut got = Vec::new();
    port.interrupt(|batch| got.push((batch.bytes().to_vec(), batch.errors)));
    assert_eq!(got, [(vec![1, 2, 3, 4, 0], 0b10110)]);
    let errors = port.errors();
    assert_eq!(
        (errors.parity, errors.framing, errors.breaks, errors.overrun),
        (1, 2, 1, 0)
    );
}

#[test]
fn an_overrun_breaks_the_batch_it_lands_in() {
    let (fake, chip) = chip();
    let mut port = Port::new(fake, Line::RTU, Direction::Auto).unwrap();
    {
        let mut chip = chip.borrow_mut();
        // Seventeen bytes into a sixteen-byte FIFO: the last is lost.
        for b in 0..17 {
            chip.receive(b, 0);
        }
    }
    let mut got = Vec::new();
    port.interrupt(|batch| got.push((batch.bytes().len(), batch.errors)));
    assert_eq!(port.errors().overrun, 1);
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].0, 16);
    assert_ne!(got[0].1, 0, "the batch is marked broken");
}

#[test]
fn sending_and_receiving_interleave_in_one_interrupt() {
    let (fake, chip) = chip();
    let mut port = Port::new(fake, Line::RTU, Direction::Rts).unwrap();
    port.send(&[5; 20]).unwrap();
    for b in 0..14 {
        chip.borrow_mut().receive(b, 0);
    }
    for _ in 0..TX_FIFO {
        chip.borrow_mut().tick();
    }
    let mut got = 0;
    port.interrupt(|batch| got += batch.bytes().len());
    assert_eq!(got, 14);
    assert_eq!(port.sending(), Sending::Draining, "the rest went in too");
}
