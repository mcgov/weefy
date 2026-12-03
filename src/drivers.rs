//! The driver model: every driver the firmware has loaded, the controllers
//! each one manages and the child handles it made from them.
//!
//! The handle database records this itself. A driver that takes charge of a
//! controller opens one of the controller's protocols "by driver", and when
//! it makes a child handle it opens the parent's protocol again "by child
//! controller". OpenProtocolInformation() lists those opens.

use crate::handles;
use crate::tui::{self, BrowseState, Doc, Item, Outcome, Screen, st};
use crate::util;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::ptr::{self, NonNull};
use uefi::boot::{self, SearchType};
// The first Component Name is deprecated, and older drivers have no other.
#[allow(deprecated)]
use uefi::proto::driver::ComponentName1;
use uefi::proto::driver::ComponentName2;
use uefi::proto::unsafe_protocol;
use uefi::{Guid, Handle};
use uefi_raw::protocol::driver::DriverBindingProtocol;
use uefi_raw::table::boot::OpenProtocolInformationEntry;

const BY_CHILD_CONTROLLER: u32 = 0x08;
const BY_DRIVER: u32 = 0x10;

/// The protocol every driver that follows the driver model installs.
#[repr(transparent)]
#[unsafe_protocol("18a031ab-b443-4d1a-a5c0-0c09261e9f71")]
struct DriverBinding(DriverBindingProtocol);

/// Who has a protocol on a handle open, as OpenProtocolInformation() tells
/// it: (agent, controller, attributes) for each open.
fn opens(handle: Handle, protocol: &Guid) -> Vec<(Option<Handle>, Option<Handle>, u32)> {
    let Some(st) = uefi::table::system_table_raw() else {
        return Vec::new();
    };
    let mut entries: *mut OpenProtocolInformationEntry = ptr::null_mut();
    let mut count = 0usize;
    // SAFETY: the system table is valid while boot services are, and the
    // call fills in a buffer it allocates and how many entries are in it.
    let status = unsafe {
        let bt = (*st.as_ptr()).boot_services;
        ((*bt).open_protocol_information)(handle.as_ptr(), protocol, &mut entries, &mut count)
    };
    let Some(buffer) = NonNull::new(entries).filter(|_| status.is_success()) else {
        return Vec::new();
    };
    // SAFETY: the firmware said `count` entries are at `entries`; the
    // handles in them are null or handles in its database.
    let out = unsafe {
        core::slice::from_raw_parts(entries, count)
            .iter()
            .map(|e| (Handle::from_ptr(e.agent_handle), Handle::from_ptr(e.controller_handle), e.attributes))
            .collect()
    };
    // SAFETY: the buffer came from the firmware's pool for the caller to free.
    let _ = unsafe { boot::free_pool(buffer.cast()) };
    out
}

/// A controller a driver manages, and the handles it made from it.
pub struct Managed {
    /// Index into `Model::handles`.
    pub controller: usize,
    pub children: Vec<usize>,
}

pub struct Driver {
    /// Index into `Model::handles` of the handle with the Driver Binding.
    pub handle: usize,
    pub name: String,
    pub version: u32,
    /// The image the driver's code is in.
    pub image: Option<String>,
    pub manages: Vec<Managed>,
}

/// The handle database as the driver model sees it.
pub struct Model {
    /// Every handle, in the order the Handles screen numbers them.
    pub handles: Vec<Handle>,
    pub drivers: Vec<Driver>,
}

impl Model {
    /// The drivers managing a controller: indexes into `drivers`.
    pub fn managers(&self, controller: usize) -> Vec<usize> {
        (0..self.drivers.len()).filter(|&d| self.drivers[d].manages.iter().any(|m| m.controller == controller)).collect()
    }

    /// The controllers a handle was made from: (controller, driver).
    pub fn parents(&self, child: usize) -> Vec<(usize, usize)> {
        let mut out = Vec::new();
        for (d, driver) in self.drivers.iter().enumerate() {
            for m in &driver.manages {
                if m.children.contains(&child) {
                    out.push((m.controller, d));
                }
            }
        }
        out
    }

    /// Every handle some driver manages, in handle order.
    pub fn controllers(&self) -> Vec<usize> {
        let mut out: Vec<usize> = self.drivers.iter().flat_map(|d| d.manages.iter().map(|m| m.controller)).collect();
        out.sort_unstable();
        out.dedup();
        out
    }
}

/// The driver's own name for itself, in English if it has one.
fn component_name(handle: Handle) -> Option<String> {
    if let Some(cn) = util::open::<ComponentName2>(handle) {
        let lang = cn.supported_languages().ok().and_then(|mut l| l.find(|l| l.starts_with("en")));
        if let Some(name) = lang.and_then(|l| cn.driver_name(l).ok()) {
            return Some(String::from(name));
        }
    }
    #[allow(deprecated)]
    let cn = util::open::<ComponentName1>(handle)?;
    cn.driver_name("eng").ok().map(String::from)
}

pub fn model() -> Model {
    let handles: Vec<Handle> = boot::locate_handle_buffer(SearchType::AllHandles).map(|h| h.to_vec()).unwrap_or_default();
    let index = |h: Handle| handles.iter().position(|&x| x == h);
    let mut drivers: Vec<Driver> = Vec::new();
    for (i, &h) in handles.iter().enumerate() {
        let Some(binding) = util::open::<DriverBinding>(h) else {
            continue;
        };
        // SAFETY: a handle the firmware's driver put in its own protocol.
        let image = unsafe { Handle::from_ptr(binding.0.image_handle) }.and_then(handles::image_name_of);
        let name = component_name(h).or_else(|| image.clone()).unwrap_or_else(|| String::from("(unnamed driver)"));
        drivers.push(Driver {
            handle: i,
            name,
            version: binding.0.version,
            image,
            manages: Vec::new(),
        });
    }
    // Every open of every protocol on every handle, sorted into the driver
    // that made it.
    for (c, &h) in handles.iter().enumerate() {
        let Ok(protocols) = boot::protocols_per_handle(h) else {
            continue;
        };
        for g in protocols.iter() {
            for (agent, other, attributes) in opens(h, g) {
                if attributes & (BY_DRIVER | BY_CHILD_CONTROLLER) == 0 {
                    continue;
                }
                let Some(driver) = agent.and_then(index).and_then(|a| drivers.iter_mut().find(|d| d.handle == a)) else {
                    continue;
                };
                let at = match driver.manages.iter().position(|m| m.controller == c) {
                    Some(at) => at,
                    None => {
                        driver.manages.push(Managed {
                            controller: c,
                            children: Vec::new(),
                        });
                        driver.manages.len() - 1
                    }
                };
                if attributes & BY_CHILD_CONTROLLER != 0 {
                    if let Some(child) = other.and_then(index) {
                        let children = &mut driver.manages[at].children;
                        if !children.contains(&child) {
                            children.push(child);
                        }
                    }
                }
            }
        }
    }
    for d in &mut drivers {
        d.manages.sort_by_key(|m| m.controller);
        for m in &mut d.manages {
            m.children.sort_unstable();
        }
    }
    Model { handles, drivers }
}

/// For the main menu: how many drivers, and how many of them are in use.
pub fn summary() -> String {
    let m = model();
    let busy = m.drivers.iter().filter(|d| !d.manages.is_empty()).count();
    format!("{}, {busy} managing something", m.drivers.len())
}

fn handle_line(doc: &mut Doc, m: &Model, lead: &str, i: usize) {
    doc.line(tui::Line::of(st::NORMAL, lead).push(st::KEY, format!("#{i} ")).push(st::NORMAL, handles::describe(m.handles[i])));
}

fn driver_page(doc: &mut Doc, m: &Model, d: &Driver) {
    doc.kv("Driver", d.name.clone());
    doc.kv("Handle", format!("#{}", d.handle));
    doc.kv("Version", format!("{:#x}", d.version));
    if let Some(image) = &d.image {
        doc.kv("Image", image.clone());
    }
    if d.manages.is_empty() {
        doc.blank();
        doc.styled(st::HEAD, "Manages nothing.");
        doc.blank();
        doc.p("It is loaded and has registered its Driver Binding, and that is all. When the firmware connects a controller it calls every driver's Supported() to ask whether that driver can run it. This one has said no each time, or has not been asked: firmware that boots quickly connects only the devices it needs.");
        return;
    }
    doc.h(&format!("Manages {} controller{}", d.manages.len(), if d.manages.len() == 1 { "" } else { "s" }));
    for managed in &d.manages {
        handle_line(doc, m, "", managed.controller);
        if let Some(dp) = util::handle_dp(m.handles[managed.controller]) {
            doc.dim(&format!("  {}", util::dp_bytes_text(&dp)));
        }
        for &child in &managed.children {
            handle_line(doc, m, "  made ", child);
        }
    }
    doc.blank();
    doc.dim("Its Supported() said yes to each of these and its Start() took charge. A bus driver makes a child handle for each device it finds; a device driver makes none, and installs protocols on the controller instead.");
}

fn controller_page(doc: &mut Doc, m: &Model, c: usize) {
    doc.kv("Handle", format!("#{c}"));
    doc.kv("What", handles::describe(m.handles[c]));
    if let Some(dp) = util::handle_dp(m.handles[c]) {
        doc.kv("Device path", util::dp_bytes_text(&dp));
    }
    let parents = m.parents(c);
    if !parents.is_empty() {
        doc.h("Made from");
        for (parent, d) in parents {
            handle_line(doc, m, "", parent);
            doc.dim(&format!("  by {}", m.drivers[d].name));
        }
    }
    doc.h("Managed by");
    for d in m.managers(c) {
        let driver = &m.drivers[d];
        doc.line(tui::Line::of(st::BRIGHT, driver.name.clone()));
        for managed in driver.manages.iter().filter(|x| x.controller == c) {
            for &child in &managed.children {
                handle_line(doc, m, "  made ", child);
            }
        }
    }
}

#[derive(Clone, Copy)]
enum Row {
    Driver(usize),
    Controller(usize),
}

pub fn run(scr: &mut Screen) {
    let mut state = BrowseState::default();
    loop {
        let m = model();
        let mut rows: Vec<(Option<Row>, String, tui::Style)> = Vec::new();
        rows.push((None, "Controllers with a driver".into(), st::NORMAL));
        for c in m.controllers() {
            rows.push((Some(Row::Controller(c)), format!("{c:>3} {}", handles::describe(m.handles[c])), st::NORMAL));
        }
        rows.push((None, "Drivers: controllers, name".into(), st::NORMAL));
        // The ones in use first, then by name.
        let mut order: Vec<usize> = (0..m.drivers.len()).collect();
        order.sort_by_cached_key(|&d| (m.drivers[d].manages.is_empty(), m.drivers[d].name.to_lowercase()));
        for d in order {
            let n = m.drivers[d].manages.len();
            rows.push((Some(Row::Driver(d)), format!("{n:>3} {}", m.drivers[d].name), if n == 0 { st::DIM } else { st::NORMAL }));
        }
        let items: Vec<Item> = rows
            .iter()
            .map(|(row, label, style)| match row {
                None => Item::header(label.clone()),
                Some(_) => Item::new(label.clone()).styled(*style),
            })
            .collect();
        let out = tui::browse(scr, &mut state, "Drivers", "Drivers", &items, &[], &mut |row, width| {
            let mut doc = Doc::new(width);
            match rows[row].0 {
                Some(Row::Driver(d)) => driver_page(&mut doc, &m, &m.drivers[d]),
                Some(Row::Controller(c)) => controller_page(&mut doc, &m, c),
                None => {}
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
