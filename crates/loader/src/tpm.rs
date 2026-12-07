//! The kernel's measurement and the TPM's quote of it (docs/attestation.md),
//! through the firmware's EFI_TCG2 protocol, before ExitBootServices: after
//! it, the protocol is gone, and nothing in the node drives the TPM.
//!
//! The kernel's bytes, the ones its signature covers, are hashed into PCR
//! 12 with an EV_IPL entry in the firmware's event log. Then, if the medium
//! holds a nonce from the gateway, the TPM makes its attestation key, reads
//! PCRs 7 and 12, quotes them over the nonce and flushes the key again. The
//! commands and replies are governor_boot::tpm's; this module only carries
//! them.

use core::fmt;

use governor_boot::tpm::{self, Command, NONCE, RESPONSE_MAX};
use governor_proto::attestation::{self, step};
use governor_proto::{Attestation, PCR_DIGEST};
use uefi::boot;
use uefi::proto::tcg::v2::{HashLogExtendEventFlags, PcrEventInputs, Tcg};
use uefi::proto::tcg::{EventType, PcrIndex};

/// The event log entry's text for the kernel's measurement.
const EVENT: &[u8] = b"governor kernel";

/// Where the gateway leaves the nonce for the next start: 64 hex digits.
pub const NONCE_PATH: &str = "governor/nonce";

/// Response codes that ask for the same command again: TPM_RC_YIELDED,
/// TPM_RC_TESTING and TPM_RC_RETRY. swtpm answered the first quote after
/// making the key with TPM_RC_RETRY.
const AGAIN: [u32; 3] = [0x908, 0x90a, 0x922];

/// The code a failure carries: the TPM's response code as it is, the
/// firmware's status with the top bit set (a response code never has it),
/// or a reply the loader couldn't read, as 0x4000_0000 and where.
fn code(error: tpm::Error) -> u32 {
    match error {
        tpm::Error::Tpm(rc) => rc,
        tpm::Error::Field(at) => 0x4000_0000 | (at as u32 & 0xffff),
        tpm::Error::Size => 0x4000_ffff,
        tpm::Error::Truncated => 0x4000_fffe,
    }
}

fn firmware(status: uefi::Status) -> u32 {
    0x8000_0000 | (status.0 as u32 & 0x7fff_ffff)
}

/// Reads the nonce off the medium: 64 hex digits, then perhaps a newline.
pub fn nonce(text: &[u8]) -> Option<[u8; NONCE]> {
    let text = text.strip_suffix(b"\n").unwrap_or(text);
    if text.len() != 2 * NONCE {
        return None;
    }
    let digit = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
    let mut out = [0; NONCE];
    let (pairs, _) = text.as_chunks::<2>();
    for (byte, &[high, low]) in out.iter_mut().zip(pairs) {
        *byte = digit(high)? << 4 | digit(low)?;
    }
    Some(out)
}

/// Sends one command, again while the TPM asks for it, and returns the
/// reply, or the failure for `step`.
fn submit<'a>(
    tcg: &mut Tcg,
    command: &Command,
    reply: &'a mut [u8; RESPONSE_MAX],
    step: u32,
) -> Result<&'a [u8], (u32, u32)> {
    for _ in 0..10 {
        reply.fill(0);
        tcg.submit_command(command.as_bytes(), reply)
            .map_err(|e| (step, firmware(e.status())))?;
        let len = u32::from_be_bytes([reply[2], reply[3], reply[4], reply[5]]) as usize;
        let rc = u32::from_be_bytes([reply[6], reply[7], reply[8], reply[9]]);
        if !AGAIN.contains(&rc) {
            let len = len.clamp(10, RESPONSE_MAX);
            return Ok(&reply[..len]);
        }
    }
    Err((step, 0x922))
}

/// Measures `kernel` and, given a nonce, quotes it. Never fails: what went
/// wrong is in the attestation, for the gateway to read.
pub fn attest(kernel: &[u8], nonce: Option<[u8; NONCE]>) -> Attestation {
    let mut a = Attestation::NONE;
    let Ok(handle) = boot::get_handle_for_protocol::<Tcg>() else {
        return a;
    };
    let Ok(mut tcg) = boot::open_protocol_exclusive::<Tcg>(handle) else {
        return a;
    };
    match tcg.get_capability() {
        Ok(capability) if capability.tpm_present() => {}
        _ => return a,
    }
    if let Err((step, code)) = run(&mut tcg, kernel, nonce, &mut a) {
        a.outcome = attestation::FAILED;
        a.step = step;
        a.code = code;
    }
    a
}

fn run(
    tcg: &mut Tcg,
    kernel: &[u8],
    nonce: Option<[u8; NONCE]>,
    a: &mut Attestation,
) -> Result<(), (u32, u32)> {
    let mut buf = [0_u8; 64];
    let event =
        PcrEventInputs::new_in_buffer(&mut buf, PcrIndex(tpm::KERNEL_PCR), EventType::IPL, EVENT)
            .map_err(|e| (step::MEASURE, firmware(e.status())))?;
    tcg.hash_log_extend_event(HashLogExtendEventFlags::empty(), kernel, event)
        .map_err(|e| (step::MEASURE, firmware(e.status())))?;

    let mut reply = [0_u8; RESPONSE_MAX];
    let read = submit(tcg, &tpm::pcr_read(), &mut reply, step::READ_PCRS)?;
    let [pcr7, pcr12] = tpm::pcrs(read).map_err(|e| (step::READ_PCRS, code(e)))?;
    a.pcr7 = pcr7;
    a.pcr12 = pcr12;
    let Some(nonce) = nonce else {
        a.outcome = attestation::NO_NONCE;
        return Ok(());
    };

    let made = submit(tcg, &tpm::create_primary(), &mut reply, step::CREATE_KEY)?;
    let (key, point) = tpm::created(made).map_err(|e| (step::CREATE_KEY, code(e)))?;
    a.key = point;
    let quoted = submit(tcg, &tpm::quote(key, &nonce), &mut reply, step::QUOTE)
        .and_then(|r| tpm::quoted(r).map_err(|e| (step::QUOTE, code(e))));
    // The key goes whether or not the quote came, so the TPM's object
    // slots are as the firmware left them.
    let mut flush_reply = [0_u8; RESPONSE_MAX];
    let flushed = submit(tcg, &tpm::flush(key), &mut flush_reply, step::FLUSH)
        .and_then(|r| tpm::flushed(r).map_err(|e| (step::FLUSH, code(e))));
    let signed = quoted?;
    flushed?;
    a.quote_len = signed.len as u32;
    a.quote[..signed.len].copy_from_slice(signed.attest());
    a.signature = signed.signature;
    a.outcome = attestation::QUOTED;
    Ok(())
}

/// The attestation as lines for COM1, after ExitBootServices.
pub struct Lines<'a>(pub &'a Attestation);

impl fmt::Display for Lines<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let a = self.0;
        let step = match a.step {
            step::MEASURE => "measuring the kernel",
            step::CREATE_KEY => "making the attestation key",
            step::READ_PCRS => "reading PCRs 7 and 12",
            step::QUOTE => "the quote",
            step::FLUSH => "flushing the attestation key",
            _ => "an unknown step",
        };
        match a.outcome {
            attestation::QUOTED => writeln!(
                f,
                "The TPM measured the kernel into PCR 12 and quoted PCRs 7 and 12 over the gateway's nonce"
            )?,
            attestation::NO_NONCE => writeln!(
                f,
                "The TPM measured the kernel into PCR 12; no nonce from the gateway on the medium, so no quote"
            )?,
            attestation::FAILED => {
                return writeln!(
                    f,
                    "The TPM failed at {step}: code {:#x}, so this start isn't attested",
                    a.code
                );
            }
            _ => {
                return writeln!(
                    f,
                    "No TPM 2.0 through the firmware: the kernel isn't measured"
                );
            }
        }
        write!(f, "PCR 7 is ")?;
        hex(f, &a.pcr7)?;
        write!(f, ", PCR 12 is ")?;
        hex(f, &a.pcr12)?;
        writeln!(f)
    }
}

fn hex(f: &mut fmt::Formatter<'_>, bytes: &[u8; PCR_DIGEST]) -> fmt::Result {
    for b in bytes {
        write!(f, "{b:02x}")?;
    }
    Ok(())
}
