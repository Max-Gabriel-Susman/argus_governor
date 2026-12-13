//! The PSE firmware: governor_node's runtime on the Elkhart Lake PSE's
//! Cortex-M7, under Embassy, with fake I/O until the PSE's drivers come.
//!
//! The node's job is the x86 kernel's: the controller every 100 ms from a
//! timer interrupt, heartbeats that count control steps, the Modbus slave
//! toward the gateway and the field bus master. Here the gateway and the
//! PLC are in memory (governor_pse::fake). Nothing here has run on a board.

#![no_std]
#![no_main]

mod hpet;
mod irq;
mod node;
mod panic;

use embassy_executor::Spawner;

#[embassy_executor::main]
async fn main(spawner: Spawner) {
    let mut core = cortex_m::Peripherals::take().expect("taken once, here");
    if let Err(problem) = hpet::init() {
        panic!("the HPET can't be the clock: {problem}");
    }
    if let Err(problem) = node::start() {
        panic!("the node won't run: {problem}");
    }
    irq::enable(&mut core.NVIC);
    spawner.spawn(node::link().unwrap());
    spawner.spawn(node::field().unwrap());
    spawner.spawn(node::status().unwrap());
}
