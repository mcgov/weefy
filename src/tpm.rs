//! The TPM and measured boot: what the firmware says about the TPM, the
//! event log it kept while starting, and the registers (PCRs) the events
//! were measured into.

use crate::tui::{self, BrowseState, Doc, Item, Outcome, Screen, st};
use crate::util;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use uefi::boot::{self, ScopedProtocol, SearchType};
use uefi::proto::tcg::v2::{BootServiceCapability, Tcg};
use uefi::{Guid, Identify, Status, guid, system};

/// The TPM 1.2 protocol, which this program only recognises.
const TCG1: Guid = guid!("f541796d-a62e-4954-a775-9584f61b9cdd");
const FINAL_EVENTS: Guid = guid!("1e2ed096-30e2-4254-bd89-863bbef82325");

/// A hash algorithm a TPM can keep a set of PCRs in: its bit in the
/// protocol's bitmaps and the TPM's own number for it.
pub struct Bank {
    pub bit: u32,
    pub alg: u16,
    pub name: &'static str,
}

pub const BANKS: [Bank; 5] = [
    Bank { bit: 1, alg: 0x0004, name: "SHA-1" },
    Bank { bit: 2, alg: 0x000b, name: "SHA-256" },
    Bank { bit: 4, alg: 0x000c, name: "SHA-384" },
    Bank { bit: 8, alg: 0x000d, name: "SHA-512" },
    Bank { bit: 16, alg: 0x0012, name: "SM3-256" },
];

fn bank_names(bits: u32) -> String {
    let names: Vec<&str> = BANKS.iter().filter(|b| bits & b.bit != 0).map(|b| b.name).collect();
    if names.is_empty() { String::from("none") } else { names.join(", ") }
}

/// What the firmware profile says each of the firmware's PCRs is for.
const PCRS: [(&str, &str); 8] = [
    ("firmware code", "The platform firmware itself: the first code to run measures the rest of the firmware image into this register before running it. A firmware update changes it."),
    ("firmware settings", "The firmware's configuration: setup options, the tables it hands to the OS, and on some machines the boot variables."),
    ("code from devices", "Drivers that came from outside the firmware image: option ROMs on add-in cards, and drivers loaded from a disk."),
    ("settings of devices", "The configuration of the code measured into PCR 2."),
    ("boot loaders", "Every application the boot manager starts, measured as it is loaded: the OS loader, anything it chains to through LoadImage(), and this program."),
    ("boot configuration", "The partition table of the disk being booted from, and markers for what the boot manager did (each boot attempt, the call to ExitBootServices())."),
    ("manufacturer's use", "Left to the machine's manufacturer."),
    ("Secure Boot policy", "The Secure Boot state and keys (SecureBoot, PK, KEK, db, dbx), and the db entry that vouched for each image as it was verified. A disk encryption key sealed to this register is released only while the same keys are enrolled."),
];

/// The names the specification gives the event types.
const EVENT_TYPES: [(u32, &str); 34] = [
    (0x0000_0000, "EV_PREBOOT_CERT"),
    (0x0000_0001, "EV_POST_CODE"),
    (0x0000_0003, "EV_NO_ACTION"),
    (0x0000_0004, "EV_SEPARATOR"),
    (0x0000_0005, "EV_ACTION"),
    (0x0000_0006, "EV_EVENT_TAG"),
    (0x0000_0007, "EV_S_CRTM_CONTENTS"),
    (0x0000_0008, "EV_S_CRTM_VERSION"),
    (0x0000_0009, "EV_CPU_MICROCODE"),
    (0x0000_000a, "EV_PLATFORM_CONFIG_FLAGS"),
    (0x0000_000b, "EV_TABLE_OF_DEVICES"),
    (0x0000_000c, "EV_COMPACT_HASH"),
    (0x0000_000d, "EV_IPL"),
    (0x0000_000e, "EV_IPL_PARTITION_DATA"),
    (0x0000_000f, "EV_NONHOST_CODE"),
    (0x0000_0010, "EV_NONHOST_CONFIG"),
    (0x0000_0011, "EV_NONHOST_INFO"),
    (0x0000_0012, "EV_OMIT_BOOT_DEVICE_EVENTS"),
    (0x8000_0001, "EV_EFI_VARIABLE_DRIVER_CONFIG"),
    (0x8000_0002, "EV_EFI_VARIABLE_BOOT"),
    (0x8000_0003, "EV_EFI_BOOT_SERVICES_APPLICATION"),
    (0x8000_0004, "EV_EFI_BOOT_SERVICES_DRIVER"),
    (0x8000_0005, "EV_EFI_RUNTIME_SERVICES_DRIVER"),
    (0x8000_0006, "EV_EFI_GPT_EVENT"),
    (0x8000_0007, "EV_EFI_ACTION"),
    (0x8000_0008, "EV_EFI_PLATFORM_FIRMWARE_BLOB"),
    (0x8000_0009, "EV_EFI_HANDOFF_TABLES"),
    (0x8000_000a, "EV_EFI_PLATFORM_FIRMWARE_BLOB2"),
    (0x8000_000b, "EV_EFI_HANDOFF_TABLES2"),
    (0x8000_000c, "EV_EFI_VARIABLE_BOOT2"),
    (0x8000_0010, "EV_EFI_HCRTM_EVENT"),
    (0x8000_00e0, "EV_EFI_VARIABLE_AUTHORITY"),
    (0x8000_00e1, "EV_EFI_SPDM_FIRMWARE_BLOB"),
    (0x8000_00e2, "EV_EFI_SPDM_FIRMWARE_CONFIG"),
];

pub fn event_type_name(kind: u32) -> String {
    match EVENT_TYPES.iter().find(|e| e.0 == kind) {
        Some(e) => String::from(e.1),
        None => format!("type {kind:#x}"),
    }
}

/// One entry of the event log, copied out of the firmware's memory.
pub struct Event {
    pub pcr: u32,
    pub kind: u32,
    /// The digest that was extended into each bank: (algorithm, digest).
    /// Kept, with `data`, for walking and replaying the log; the screen so
    /// far only counts the entries.
    #[allow(dead_code)]
    pub digests: Vec<(u16, Vec<u8>)>,
    /// What the firmware wrote down about the thing measured.
    #[allow(dead_code)]
    pub data: Vec<u8>,
}

/// Everything read from the TPM for one showing of the screen.
pub struct Tpm {
    pub cap: BootServiceCapability,
    /// The banks in use, as the protocol's bitmap.
    pub active: u32,
    pub events: Vec<Event>,
    /// The log ran out of room, so it doesn't account for the PCRs.
    pub truncated: bool,
    /// GetEventLog() failed.
    pub log_error: Option<Status>,
}

fn protocol() -> Option<ScopedProtocol<Tcg>> {
    let handles = boot::locate_handle_buffer(SearchType::ByProtocol(&Tcg::GUID)).ok()?;
    util::open::<Tcg>(*handles.first()?)
}

fn has_tpm12() -> bool {
    boot::locate_handle_buffer(SearchType::ByProtocol(&TCG1)).is_ok_and(|h| !h.is_empty())
}

/// The capability, the active banks and the event log. None without a
/// TPM 2.0 protocol, or with one that says no TPM is there.
pub fn read() -> Option<Tpm> {
    let mut tcg = protocol()?;
    let cap = tcg.get_capability().ok()?;
    if !cap.tpm_present() {
        return None;
    }
    let active = tcg.get_active_pcr_banks().map(|b| b.bits()).unwrap_or(cap.active_pcr_banks.bits());
    let mut tpm = Tpm {
        cap,
        active,
        events: Vec::new(),
        truncated: false,
        log_error: None,
    };
    match tcg.get_event_log_v2() {
        Ok(log) => {
            tpm.truncated = log.is_truncated();
            // A log that is damaged could go on for ever; none is this long.
            for e in log.iter().take(4096) {
                tpm.events.push(Event {
                    pcr: e.pcr_index().0,
                    kind: e.event_type().0,
                    digests: e.digests().into_iter().map(|(alg, d)| (alg.0, d.to_vec())).collect(),
                    data: e.event_data().to_vec(),
                });
            }
        }
        Err(e) => tpm.log_error = Some(e.status()),
    }
    Some(tpm)
}

fn be16(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(b.get(at..at + 2)?.try_into().ok()?))
}

fn be32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

/// Why a PCR couldn't be read.
pub enum PcrError {
    /// SubmitCommand() itself failed.
    Protocol(Status),
    /// The TPM answered with this response code.
    Tpm(u32),
    /// The answer wasn't the shape TPM2_PCR_Read's should be, or the TPM
    /// has no such register in this bank.
    Malformed,
}

impl PcrError {
    pub fn text(&self) -> String {
        match self {
            PcrError::Protocol(s) => format!("SubmitCommand() returned {s:?}"),
            PcrError::Tpm(rc) => format!("the TPM answered with response code {rc:#x}"),
            PcrError::Malformed => String::from("the TPM returned no value"),
        }
    }
}

/// The value of one PCR in one bank, asked of the TPM itself with
/// TPM2_PCR_Read. TPM structures are big-endian.
pub fn pcr_read(alg: u16, index: u32) -> Result<Vec<u8>, PcrError> {
    let mut tcg = protocol().ok_or(PcrError::Protocol(Status::NOT_FOUND))?;
    let mut cmd = Vec::with_capacity(20);
    cmd.extend_from_slice(&0x8001u16.to_be_bytes()); // TPM_ST_NO_SESSIONS
    cmd.extend_from_slice(&20u32.to_be_bytes()); // the command's length
    cmd.extend_from_slice(&0x0000_017eu32.to_be_bytes()); // TPM_CC_PCR_Read
    cmd.extend_from_slice(&1u32.to_be_bytes()); // one selection:
    cmd.extend_from_slice(&alg.to_be_bytes()); // this bank,
    cmd.push(3); // a bitmap of three bytes, PCRs 0 to 23,
    let mut select = [0u8; 3];
    if let Some(byte) = select.get_mut(index as usize / 8) {
        *byte = 1 << (index % 8);
    }
    cmd.extend_from_slice(&select); // with this one's bit set
    let mut resp = [0u8; 128];
    tcg.submit_command(&cmd, &mut resp).map_err(|e| PcrError::Protocol(e.status()))?;
    // The header: tag, length, response code.
    let rc = be32(&resp, 6).ok_or(PcrError::Malformed)?;
    if rc != 0 {
        return Err(PcrError::Tpm(rc));
    }
    let parse = || {
        let len = (be32(&resp, 2)? as usize).min(resp.len());
        let resp = &resp[..len];
        // The update counter, then the selection echoed back, saying which
        // of the PCRs asked for were read.
        let mut at = 14;
        let selections = be32(resp, at)?;
        at += 4;
        for _ in 0..selections {
            at += 3 + *resp.get(at + 2)? as usize;
        }
        // Then the digests: a count, and each with its length.
        if be32(resp, at)? != 1 {
            return None;
        }
        let size = be16(resp, at + 4)? as usize;
        Some(resp.get(at + 6..at + 6 + size)?.to_vec())
    };
    parse().ok_or(PcrError::Malformed)
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// A digest in hex, on as many lines as the pane's width needs.
fn digest_lines(doc: &mut Doc, style: tui::Style, digest: &[u8]) {
    let text = hex(digest);
    let per = doc.width.saturating_sub(2).max(16) & !1;
    for chunk in text.as_bytes().chunks(per) {
        doc.raw(style, format!("  {}", core::str::from_utf8(chunk).unwrap_or("")));
    }
}

/// For the main menu.
pub fn summary() -> String {
    match read() {
        Some(t) => format!("TPM 2.0, {} events in the log", t.events.len()),
        None if has_tpm12() => String::from("a TPM 1.2, which this program doesn't read"),
        None => String::from("none"),
    }
}

fn manufacturer(id: u32) -> String {
    // Four characters, kept in the order the TPM sent them.
    let text: String = id.to_le_bytes().iter().filter(|&&b| b != 0).map(|&b| if (0x20..0x7f).contains(&b) { b as char } else { '?' }).collect();
    format!("{} ({id:#010x})", text.trim())
}

fn tpm_page(doc: &mut Doc, t: &Tpm) {
    doc.p("A TPM is a small separate processor with its own storage. For booting, the part that matters is its Platform Configuration Registers: values that start at zero on power-on and can only be extended, never set. Extending replaces a register with the hash of its old value followed by a new digest, so its final value depends on everything measured into it, in order.");
    doc.blank();
    doc.p("The firmware talks to it through the TCG2 protocol, and this is what GetCapability() says:");
    doc.blank();
    doc.kv("Protocol version", format!("{}.{}", t.cap.protocol_version.major, t.cap.protocol_version.minor));
    doc.kv("Manufacturer", manufacturer(t.cap.manufacturer_id));
    doc.kv("Banks supported", bank_names(t.cap.hash_algorithm_bitmap.bits()));
    doc.kv("Banks active", bank_names(t.active));
    doc.kv("Largest command", format!("{} bytes", t.cap.max_command_size));
    doc.kv("Largest response", format!("{} bytes", t.cap.max_response_size));
    doc.blank();
    doc.p("A bank is a full set of PCRs kept in one hash algorithm. Each measurement is extended into every active bank, and the event log carries one digest per bank.");
}

fn log_page(doc: &mut Doc, t: &Tpm) {
    doc.p("The PCRs say that something was measured, not what. So the firmware also keeps a log, in ordinary memory: one entry per measurement, with the register, the kind of thing measured, its digest in each bank and a description.");
    doc.blank();
    doc.p("The log itself is not protected. It is believed because replaying it (extending each entry's digest, in order, starting from zero) must arrive at the values the TPM holds.");
    doc.blank();
    if let Some(status) = t.log_error {
        doc.kv_styled("GetEventLog()", st::BAD, &format!("{status:?}"));
        return;
    }
    doc.kv("Entries", format!("{}", t.events.len()));
    if t.truncated {
        doc.kv_styled("Truncated", st::BAD, "yes: the log ran out of room, so replaying it won't match the PCRs");
    }
    let table = system::with_config_table(|c| c.iter().any(|e| e.guid == FINAL_EVENTS));
    doc.kv("Final events table", if table { "present" } else { "absent" });
    doc.dim("Once a program has fetched the log, as this one just did, later measurements are also recorded in that configuration table, where the OS will find them.");

    doc.h("By register");
    let mut pcrs: Vec<u32> = t.events.iter().map(|e| e.pcr).collect();
    pcrs.sort_unstable();
    pcrs.dedup();
    for pcr in pcrs {
        let n = t.events.iter().filter(|e| e.pcr == pcr).count();
        let what = PCRS.get(pcr as usize).map(|p| p.0).unwrap_or("");
        doc.line(tui::Line::of(st::KEY, format!("{n:>4} ")).push(st::NORMAL, format!("PCR {pcr}  ")).push(st::DIM, what));
    }
    doc.h("By kind");
    let mut kinds: Vec<u32> = t.events.iter().map(|e| e.kind).collect();
    kinds.sort_unstable();
    kinds.dedup();
    for kind in kinds {
        let n = t.events.iter().filter(|e| e.kind == kind).count();
        doc.line(tui::Line::of(st::KEY, format!("{n:>4} ")).push(st::NORMAL, event_type_name(kind)));
    }
}

fn pcr_page(doc: &mut Doc, t: &Tpm, pcr: u32) {
    if let Some((what, about)) = PCRS.get(pcr as usize) {
        doc.styled(st::HEAD, &format!("PCR {pcr}: {what}"));
        doc.blank();
        doc.p(about);
    } else {
        doc.styled(st::HEAD, &format!("PCR {pcr}"));
        doc.blank();
        doc.p("Not one of the eight the firmware's own measurements go into: PCRs 8 to 15 are for the OS and its loader, and the rest have special uses.");
    }
    doc.h("Value, read from the TPM");
    for bank in BANKS.iter().filter(|b| t.active & b.bit != 0) {
        doc.line(tui::Line::of(st::KEY, bank.name));
        match pcr_read(bank.alg, pcr) {
            Ok(value) => {
                digest_lines(doc, st::BRIGHT, &value);
                if value.iter().all(|&b| b == 0) {
                    doc.dim("  All zeros: nothing has been measured into it.");
                }
            }
            Err(e) => doc.styled(st::BAD, &format!("  Not read: {}.", e.text())),
        }
    }
    let events: Vec<&Event> = t.events.iter().filter(|e| e.pcr == pcr).collect();
    doc.h(&format!("{} log entr{} for it", events.len(), if events.len() == 1 { "y" } else { "ies" }));
    let mut kinds: Vec<u32> = events.iter().map(|e| e.kind).collect();
    kinds.sort_unstable();
    kinds.dedup();
    for kind in kinds {
        let n = events.iter().filter(|e| e.kind == kind).count();
        doc.line(tui::Line::of(st::KEY, format!("{n:>4} ")).push(st::NORMAL, event_type_name(kind)));
    }
}

fn absent_page(doc: &mut Doc) {
    if has_tpm12() {
        doc.styled(st::HEAD, "This machine has a TPM 1.2.");
        doc.blank();
        doc.p("Its protocol and its SHA-1-only event log are older than the ones this screen reads.");
        return;
    }
    doc.styled(st::HEAD, "This firmware offers no TPM.");
    doc.blank();
    doc.p(if protocol().is_some() {
        "The TCG2 protocol is installed, but its GetCapability() says no TPM is present."
    } else {
        "No handle carries the TCG2 protocol, which is how firmware gives a program access to a TPM 2.0."
    });
    doc.blank();
    doc.p("Either the machine has none, it is switched off in firmware setup, or this firmware was built without the drivers for it. Without one nothing is measured: Secure Boot can still refuse an image, but nothing records what did run.");
    doc.blank();
    doc.dim("In QEMU: scripts/run-qemu.sh --tpm");
}

#[derive(Clone, Copy)]
enum Row {
    Absent,
    Tpm,
    Log,
    Pcr(u32),
}

pub fn run(scr: &mut Screen) {
    let mut state = BrowseState::default();
    loop {
        let tpm = read();
        let mut rows: Vec<(Option<Row>, String)> = Vec::new();
        match &tpm {
            None => {
                rows.push((None, "This firmware".into()));
                rows.push((Some(Row::Absent), "No TPM".into()));
            }
            Some(t) => {
                rows.push((None, "This firmware".into()));
                rows.push((Some(Row::Tpm), "The TPM".into()));
                rows.push((Some(Row::Log), format!("Event log: {} entries", t.events.len())));
                rows.push((None, "The registers (PCRs)".into()));
                // The firmware's eight, and any other the log mentions.
                let mut pcrs: Vec<u32> = (0..8).chain(t.events.iter().map(|e| e.pcr)).collect();
                pcrs.sort_unstable();
                pcrs.dedup();
                for pcr in pcrs {
                    let what = PCRS.get(pcr as usize).map(|p| p.0).unwrap_or("");
                    rows.push((Some(Row::Pcr(pcr)), format!("PCR {pcr:<2} {what}")));
                }
            }
        }
        let items: Vec<Item> = rows
            .iter()
            .map(|(row, label)| match row {
                None => Item::header(label.clone()),
                Some(Row::Absent) => Item::new(label.clone()).styled(st::DIM),
                Some(_) => Item::new(label.clone()),
            })
            .collect();
        let out = tui::browse(scr, &mut state, "TPM and measured boot", "Measured boot", &items, &[("r", "Refresh")], &mut |row, width| {
            let mut doc = Doc::new(width);
            match (rows[row].0, &tpm) {
                (Some(Row::Tpm), Some(t)) => tpm_page(&mut doc, t),
                (Some(Row::Log), Some(t)) => log_page(&mut doc, t),
                (Some(Row::Pcr(pcr)), Some(t)) => pcr_page(&mut doc, t, pcr),
                (Some(_), _) => absent_page(&mut doc),
                (None, _) => {}
            }
            doc
        });
        match out {
            Outcome::Back => return,
            Outcome::Open(_) => state.zoom = true,
            Outcome::Char(_) => {}
        }
    }
}
