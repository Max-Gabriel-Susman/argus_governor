//! governor_kernel: the Embassy application, built for x86_64-unknown-none.
//!
//! The loader carries it inside its own image, copies it into loader-code
//! pages and relocates it before ExitBootServices (step 4.2), then jumps to
//! [`_start`] with a [`Handoff`] (step 4.3), on the loader's stack and page
//! tables. The kernel loads its own GDT, TSS and IDT, so it no longer needs
//! anything from the loader's image, reports what it was handed, sets up the
//! interrupt controllers and the time base, and runs the Embassy executor
//! with its task (step 4.4), halting the CPU whenever there's nothing to do.
//!
//! With a configuration for the node (milestone 5), from fw_cfg under QEMU
//! or embedded in the hardware image, the kernel also starts the node
//! (src/node.rs): the RTU slave on COM3, the field's master on COM2 or on
//! the second Ethernet port (src/node/net.rs), the control step and the
//! hardware watchdog (src/watchdog.rs), and then runs for good.
//!
//! With the port check asked for instead (fw_cfg under QEMU, GOVERNOR_NIC
//! in a bench build), the kernel brings up the igb devices it finds and runs
//! the check on each (src/nic.rs) until each is told to stop.
//!
//! Without either, with the `qemu` feature the run ends through
//! isa-debug-exit; without it, as on the real box, the kernel halts.

#![no_std]
#![no_main]

mod executor;
mod halt;
mod interrupts;
mod nic;
mod node;
mod panic;
#[cfg(feature = "qemu")]
mod qemu;
mod time;
mod watchdog;

use core::arch::asm;
use core::fmt::Write;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use embassy_executor::Spawner;
use embassy_time::{Instant, Timer};
use governor_platform::clock;
use governor_platform::comports;
use governor_platform::cpuid::{self, CpuInfo, ThisCpu};
use governor_platform::devices::Devices;
use governor_platform::frames::Kept;
use governor_platform::idt::Frame;
use governor_platform::pci::EcamConfig;
use governor_platform::phys::IdentityMapped;
use governor_platform::random;
use governor_platform::serial::SerialWriter;
use governor_platform::serial::uart16550;
use governor_platform::serial::uart16550::{BAUD_115200, COM1_BASE, PortIo, Uart16550};
use governor_platform::{gdt, idt};
use governor_proto::{Handoff, boot_source};

/// The entry point, where the loader jumps with interrupts masked.
///
/// `extern "sysv64"` names the calling convention the loader uses for that
/// jump: the Handoff's address in RDI. The loader is compiled for UEFI, where
/// plain `extern "C"` would mean the Microsoft x64 convention instead.
#[unsafe(no_mangle)]
extern "sysv64" fn _start(handoff: *const Handoff) -> ! {
    // The Handoff sits in the loader's last stack frame, which this stack
    // continues below; copy it out before using any more of the stack.
    //
    // SAFETY: the loader passes a pointer to a Handoff it built, mapped and
    // aligned; read_volatile keeps the copy here, at the top.
    let handoff = unsafe { core::ptr::read_volatile(handoff) };

    // Our own GDT, TSS and IDT, in the kernel's image, before anything can
    // fault. The loader's are in its image, which the kernel won't need.
    //
    // SAFETY: once, on the boot CPU, with interrupts masked, the GDT first.
    unsafe {
        gdt::load();
        idt::load();
    }
    #[cfg(feature = "qemu")]
    governor_platform::fault::on_fault(qemu::fault_exit);

    // SAFETY: the loader is done with COM1, and the panic handler takes it
    // over only when this code can no longer run.
    let mut com1 = Uart16550::new(unsafe { PortIo::new(COM1_BASE) }, BAUD_115200);
    if let Err(problem) = handoff.check() {
        panic!("the kernel was started without a good handoff: {problem}");
    }
    // SAFETY: the check passed, and the map is the loader's copy, in loader
    // data, which nothing hands out or changes.
    let regions = unsafe { handoff.regions() };
    let _ = writeln!(
        SerialWriter(&mut com1),
        "Hello from the kernel: {} KiB at {:#x}, handed {} memory regions, page tables at {:#x} and a {} KiB stack at {:#x}",
        (handoff.kernel_end - handoff.kernel_start) / 1024,
        handoff.kernel_start,
        regions.len(),
        handoff.page_tables,
        (handoff.stack_end - handoff.stack_start) / 1024,
        handoff.stack_start,
    );
    // Which kernel this is, as the loader chose and checked it
    // (docs/signed-boot.md). The node link serves the same record.
    let _ = writeln!(
        SerialWriter(&mut com1),
        "This kernel is {}{}: version {}, security version {}, security floor {}",
        match handoff.boot_source {
            boot_source::SLOT_A => "slot a",
            boot_source::SLOT_B => "slot b",
            _ => "the built-in kernel",
        },
        if handoff.fallback != 0 {
            ", a fallback"
        } else {
            ""
        },
        handoff.kernel_version(),
        handoff.security_version,
        handoff.floor,
    );
    // Off the firmware's stack and tables since the loader's last steps,
    // boot-services memory may now be handed out; what never is stays as
    // the map says.
    let _ = Kept::of(regions).line(&mut SerialWriter(&mut com1));

    #[cfg(feature = "qemu")]
    if let Some(fault) = qemu::drill() {
        fault.raise();
    }

    // The interrupt controllers, from what the ACPI tables say, then one
    // interrupt from COM1 to show its IRQ reaches us through the I/O APIC.
    let cpu = CpuInfo::new(ThisCpu);
    // SAFETY: the loader's tables map RAM and the devices one to one, and
    // nothing else drives a device.
    let physical = unsafe { IdentityMapped::new(cpu.physical_address_bits()) };
    let rsdp = (handoff.rsdp != 0).then_some(handoff.rsdp);
    let devices = Devices::discover(&physical, rsdp);
    #[cfg(feature = "qemu")]
    let limits = qemu::time_limits();
    #[cfg(not(feature = "qemu"))]
    let limits = governor_platform::clock::Limits::default();
    let x2apic = cpu.has(&cpuid::X2APIC) && !limits.xapic;

    // The COM ports, from the ACPI namespace or the legacy addresses.
    let com_ports = comports::assign(&devices.uarts, |base| {
        // SAFETY: on a PC, a legacy COM address belongs to a 16550 or to
        // nothing, as does an address ACPI gives a PNP0501 device; only the
        // scratch register is touched, so COM1 carries on undisturbed.
        unsafe { uart16550::responds(base) }
    });
    let _ = writeln!(
        SerialWriter(&mut com1),
        "{}",
        comports::Report {
            ports: &com_ports,
            found: &devices.uarts,
        }
    );
    let mut com_irqs = comports::DEFAULT_IRQS;
    for (irq, port) in com_irqs.iter_mut().zip(&com_ports) {
        if let Some(port) = port {
            *irq = port.irq;
        }
    }

    let setup = match interrupts::init(&devices, x2apic, com_irqs) {
        Ok(setup) => setup,
        Err(problem) => panic!("no interrupts: {problem}"),
    };
    let _ = write!(
        SerialWriter(&mut com1),
        "Interrupts: both 8259s masked, local APIC {} (version {:#x}) in {} mode; the I/O APIC routes",
        setup.apic_id,
        setup.apic_version,
        if setup.x2apic { "x2APIC" } else { "xAPIC" },
    );
    for (n, (irq, route)) in setup.routes.into_iter().flatten().enumerate() {
        let _ = match route {
            Some(gsi) => write!(
                SerialWriter(&mut com1),
                " IRQ {irq} (GSI {gsi}) to {:#x}{},",
                interrupts::ISA_BASE + irq,
                if n == 0 { "" } else { " masked" },
            ),
            None => write!(SerialWriter(&mut com1), " IRQ {irq} nowhere,"),
        };
    }
    let _ = writeln!(
        SerialWriter(&mut com1),
        " the rest masked{}",
        if limits.xapic && cpu.has(&cpuid::X2APIC) {
            "; xAPIC by the xapic test option"
        } else {
            ""
        }
    );

    // The time base, measured with interrupts still masked.
    let time = match time::init(&devices, &cpu, &limits) {
        Ok(time) => time,
        Err(problem) => panic!("no time base: {problem}"),
    };
    let _ = writeln!(
        SerialWriter(&mut com1),
        "{}",
        clock::Report {
            facts: &time.facts,
            limits: &limits,
            plan: &time.plan,
        }
    );
    let com1_vector = interrupts::ISA_BASE + com_irqs[0];
    governor_platform::idt::set_handler(com1_vector, com1_interrupt);
    com1.request_interrupt();
    // SAFETY: every vector that can arrive now has a handler or reaches the
    // IDT's default, which reports it.
    unsafe { asm!("sti", options(nomem, nostack)) };
    let arrived = (0..100_000_000).any(|_| {
        core::hint::spin_loop();
        COM1_INTERRUPTS.load(Ordering::Acquire) > 0
    });
    if !arrived {
        panic!("COM1's IRQ {} never arrived", com_irqs[0]);
    }
    let _ = writeln!(
        SerialWriter(&mut com1),
        "COM1's IRQ {} arrived through the I/O APIC at vector {com1_vector:#x}",
        com_irqs[0]
    );

    // The node, if this run or this image has a configuration for it.
    let mut config = [0u8; governor_node::config::MAX_ENCODED];
    #[cfg(feature = "qemu")]
    let length = qemu::node_config(&mut config);
    #[cfg(not(feature = "qemu"))]
    let length = {
        let embedded = EMBEDDED_CONFIG;
        if embedded.len() > config.len() {
            panic!(
                "the embedded node configuration is {} bytes, more than one can be",
                embedded.len()
            );
        }
        config[..embedded.len()].copy_from_slice(embedded);
        embedded.len()
    };
    let node = (length > 0).then(|| {
        // SAFETY: RDRAND is used only when CPUID says the CPU has it.
        let random = cpu
            .has(&cpuid::RDRAND)
            .then(|| unsafe { random::rdrand() })
            .flatten();
        // Which kernel this is, for the node link's boot block. The loader
        // only writes the three sources the record knows.
        let boot = governor_node::link::BootRecord {
            source: governor_node::link::BootSource::from_code(handoff.boot_source)
                .unwrap_or(governor_node::link::BootSource::BuiltIn),
            fallback: handoff.fallback != 0,
            version: handoff.kernel_version,
            security_version: handoff.security_version,
            floor: handoff.floor,
        };
        // What the loader's TPM said of this start, for the node link's
        // attestation block (docs/attestation.md).
        let attestation = attestation(&handoff.attestation);
        match node::start(
            &config[..length],
            random,
            boot,
            attestation,
            &devices,
            &com_ports,
        ) {
            Ok(started) => started,
            Err(problem) => panic!("the node can't start: {problem}"),
        }
    });
    // The port check, if this run or this image asks for it.
    #[cfg(feature = "qemu")]
    let check_ports = qemu::port_check();
    #[cfg(not(feature = "qemu"))]
    let check_ports = option_env!("GOVERNOR_NIC").is_some();
    let mut ports: [Option<nic::Port>; nic::MAX_PORTS] = [const { None }; nic::MAX_PORTS];
    let mut port_count = 0;
    if check_ports {
        if node.is_some() {
            panic!("the port check and the node don't run together yet");
        }
        let Some(ecam) = devices.ecam else {
            panic!("the port check needs PCI configuration space, and there's no MCFG");
        };
        let config = EcamConfig::new(&physical, ecam);
        let mut found = [None; nic::MAX_PORTS];
        let total = nic::find(&config, &mut found);
        for f in found.into_iter().flatten() {
            let model = match f.model {
                Ok(model) => model,
                Err(unsupported) => {
                    let _ = writeln!(
                        SerialWriter(&mut com1),
                        "The igb device at {} (device {:#06x}) isn't driven: it's {}",
                        f.at,
                        unsupported.device,
                        unsupported.why
                    );
                    continue;
                }
            };
            // interrupts::init refused an APIC ID over 255.
            match nic::start(&config, f.at, model, port_count, setup.apic_id as u8) {
                Ok(port) => {
                    let _ = writeln!(
                        SerialWriter(&mut com1),
                        "{}",
                        nic::Started {
                            index: port_count,
                            at: f.at,
                            port: &port,
                        }
                    );
                    ports[port_count] = Some(port);
                    port_count += 1;
                }
                Err(problem) => panic!("port {port_count} at {} didn't come up: {problem}", f.at),
            }
        }
        if total > nic::MAX_PORTS {
            let _ = writeln!(
                SerialWriter(&mut com1),
                "{} more igb devices are left alone",
                total - nic::MAX_PORTS
            );
        }
        if port_count == 0 {
            panic!("the port check found no igb device to check");
        }
    }

    // The field network, if the node's field is there: the second igb
    // function the scan finds, with embassy-net's stack on it.
    let field_net = node
        .as_ref()
        .and_then(|s| s.config.field.as_ref())
        .and_then(|f| f.network())
        .copied();
    let net = field_net.map(|network| {
        let Some(ecam) = devices.ecam else {
            panic!("the field network needs PCI configuration space, and there's no MCFG");
        };
        let config = EcamConfig::new(&physical, ecam);
        let mut found = [None; nic::MAX_PORTS];
        nic::find(&config, &mut found);
        let Some(f) = found[1] else {
            panic!(
                "the field network is on the second Ethernet port, and there's no second igb device"
            );
        };
        let model = match f.model {
            Ok(model) => model,
            Err(unsupported) => panic!(
                "the field network's port at {} isn't driven: it's {}",
                f.at, unsupported.why
            ),
        };
        let port = match nic::start(&config, f.at, model, 1, setup.apic_id as u8) {
            Ok(port) => port,
            Err(problem) => panic!(
                "the field network's port at {} didn't come up: {problem}",
                f.at
            ),
        };
        let _ = writeln!(
            SerialWriter(&mut com1),
            "{}",
            nic::Started {
                index: 1,
                at: f.at,
                port: &port,
            }
        );
        // The stack's seed picks its TCP ports and sequence numbers.
        // SAFETY: RDRAND is used only when CPUID says the CPU has it.
        let seed = cpu
            .has(&cpuid::RDRAND)
            .then(|| unsafe { random::rdrand() })
            .flatten()
            .unwrap_or_else(|| panic!("RDRAND gave no seed for the field network's stack"));
        let (stack, runner) = node::net::stack(port, &network, seed);
        (stack, runner, network)
    });

    if let Some(started) = &node {
        let _ = writeln!(SerialWriter(&mut com1), "{started}");
        time::control_every(governor_node::site::PERIOD);
        // The watchdog, now the step that feeds it runs; the tasks have its
        // grace to start.
        node::watch(&devices, &mut SerialWriter(&mut com1));
    }

    // An Embassy task. COM1 moves into it, and the executor runs until the
    // task says it has printed, or, with the node, for good. unwrap() fails
    // only if the task's pool, one slot by default, is already taken.
    // The node's tasks start with the executor; its status line takes COM1
    // over once `hello` is done with it.
    let with_node = node.is_some();
    // The watchdog drill's hang, which only a test run or a bench build asks
    // for.
    #[cfg(feature = "qemu")]
    let stall = with_node.then(qemu::stall).flatten();
    #[cfg(not(feature = "qemu"))]
    let stall = with_node.then(embedded_stall).flatten();
    if let Some(stall) = stall {
        let _ = writeln!(
            SerialWriter(&mut com1),
            "Stall drill: this run hangs the node on purpose, with {stall}"
        );
    }
    let then = if with_node {
        Then::Node
    } else if port_count > 0 {
        Then::Ports(port_count)
    } else {
        Then::End
    };
    executor::run(
        move |spawner| {
            spawner.spawn(hello(com1, spawner, then).unwrap());
            for (index, port) in ports.into_iter().enumerate() {
                if let Some(port) = port {
                    // A pool of two, for the two ports.
                    spawner.spawn(nic::reflect(port, index).unwrap());
                }
            }
            if with_node {
                // Each task has a pool of one, and each is spawned once.
                spawner.spawn(node::link().unwrap());
                if node::has_field_bus() {
                    spawner.spawn(node::field().unwrap());
                }
                if let Some((stack, runner, network)) = net {
                    use governor_node::field::Who;
                    spawner.spawn(node::net::runner(runner).unwrap());
                    // A pool of two, one for each slave.
                    for (who, at) in [(Who::Plc, network.plc), (Who::Battery, network.battery)] {
                        if let Some(at) = at {
                            spawner.spawn(node::net::connection(stack, who, at).unwrap());
                        }
                    }
                    spawner.spawn(node::net::field().unwrap());
                }
                if let Some(stall) = stall {
                    spawner.spawn(node::stall(stall).unwrap());
                }
            }
        },
        move || match then {
            Then::End => HELLO_DONE.load(Ordering::Acquire),
            Then::Node => false,
            Then::Ports(_) => nic::done(),
        },
    );

    finish()
}

/// COM1's interrupts so far.
static COM1_INTERRUPTS: AtomicU32 = AtomicU32::new(0);

/// COM1's IRQ: quiets the UART again, counts, and ends the interrupt.
fn com1_interrupt(_frame: &Frame) {
    // SAFETY: COM1 is a 16550; its interrupt registers are only touched by
    // request_interrupt, before this, and here.
    unsafe { uart16550::quiet(COM1_BASE) };
    COM1_INTERRUPTS.fetch_add(1, Ordering::AcqRel);
    interrupts::end_of_interrupt();
}

/// The node's configuration in the hardware image, from GOVERNOR_NODE_CONFIG
/// when it was built (build.rs); empty without one.
#[cfg(not(feature = "qemu"))]
static EMBEDDED_CONFIG: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/node-config.bin"));

/// The hang the hardware image was built to put on its node, from
/// GOVERNOR_STALL (build.rs checks its words), for the watchdog's check on
/// the box.
#[cfg(not(feature = "qemu"))]
fn embedded_stall() -> Option<governor_platform::drill::Stall> {
    let text = option_env!("GOVERNOR_STALL")?;
    match governor_platform::drill::Stall::parse(text) {
        Ok(stall) => Some(stall),
        Err(bad) => panic!("GOVERNOR_STALL is {text}, but {bad}"),
    }
}

/// Set by `hello` once it has printed.
static HELLO_DONE: AtomicBool = AtomicBool::new(false);

/// Says hello once four 25 ms timers have run out one after another, with
/// how long they took by the kernel's clock and how often the CPU halted
/// meanwhile: the timer's interrupt is the only thing that can wake it while
/// the task waits, so it halts at least once a timer. More than one timer
/// shows each interrupt was ended: without the end of interrupt, the local
/// APIC holds back the next one and the task never finishes.
///
/// With the node, COM1 then moves on to the node's status line; with the
/// port check, to its report.
#[embassy_executor::task]
async fn hello(mut com1: Uart16550<PortIo>, spawner: Spawner, then: Then) {
    let halts = executor::halts();
    let start = Instant::now();
    for _ in 0..4 {
        Timer::after_millis(25).await;
    }
    let took = start.elapsed().as_micros();
    let _ = writeln!(
        SerialWriter(&mut com1),
        "Hello from an Embassy task, after four 25 ms timers that took {took} us by the kernel's clock, with the CPU halted {} while it waited",
        Times(executor::halts() - halts),
    );
    HELLO_DONE.store(true, Ordering::Release);
    match then {
        Then::End => {}
        Then::Node => spawner.spawn(node::status(com1).unwrap()),
        Then::Ports(count) => spawner.spawn(nic::report(com1, count).unwrap()),
    }
}

/// What the kernel goes on to after `hello`, and when its run ends.
#[derive(Clone, Copy)]
enum Then {
    /// Nothing: the run ends after `hello`.
    End,
    /// The node, for good.
    Node,
    /// The port check on this many ports, until each is told to stop.
    Ports(usize),
}

/// A count of times, as "once" or "3 times".
struct Times(u64);

impl core::fmt::Display for Times {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self.0 {
            1 => f.write_str("once"),
            n => write!(f, "{n} times"),
        }
    }
}

/// Ends a successful run under QEMU: the success code goes to isa-debug-exit,
/// and the run script turns it into exit status 0.
#[cfg(feature = "qemu")]
fn finish() -> ! {
    qemu::exit(qemu::ExitCode::Success);
    halt::forever()
}

/// Ends a successful run on the real box, where nothing waits for a status:
/// the output stays on the serial console, and the CPU halts.
#[cfg(not(feature = "qemu"))]
fn finish() -> ! {
    halt::forever()
}

/// The loader's attestation as the node link serves it. An outcome or a
/// length the link doesn't know is served as a failure, so the gateway
/// never takes it for a quote.
fn attestation(a: &governor_proto::Attestation) -> governor_node::link::Attestation {
    use governor_node::link::{Attestation, Outcome, QUOTE_MAX};
    use governor_proto::attestation as raw;
    let len = a.quote_len as usize;
    let outcome = match a.outcome {
        raw::QUOTED if len <= QUOTE_MAX => Outcome::Quoted,
        raw::NO_TPM => Outcome::NoTpm,
        raw::NO_NONCE => Outcome::NoNonce,
        raw::FAILED => Outcome::Failed {
            step: a.step as u16,
            code: a.code,
        },
        other => Outcome::Failed {
            step: 0,
            code: other,
        },
    };
    let mut out = Attestation {
        outcome,
        pcr7: a.pcr7,
        pcr12: a.pcr12,
        key: a.key,
        signature: a.signature,
        ..Attestation::NONE
    };
    if outcome == Outcome::Quoted {
        out.quote[..len].copy_from_slice(&a.quote[..len]);
        out.quote_len = len as u16;
    }
    out
}
