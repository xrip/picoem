//! What can be plugged into the USB port: a keyboard or a mouse, a stick, a
//! serial adapter, or a computer, which has a use for a serial port and for a disk.

use std::collections::VecDeque;
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, Mutex, MutexGuard};

use picoem_devices::ps2::Key;
use rp2350_emu::{Emulator, SdBlockStore, UsbDevice, UsbHost, UsbPacket, UsbPlug, UsbReply};

use crate::keys::Usb;
use crate::serial::Adapter;

const BLOCK: usize = 512;

// Descriptors
const DEVICE: u8 = 1;
const CONFIGURATION: u8 = 2;
const STRING: u8 = 3;
const INTERFACE: u8 = 4;
const ENDPOINT: u8 = 5;
const HID: u8 = 0x21;
const REPORT: u8 = 0x22;

// Standard requests
const CLEAR_FEATURE: u8 = 1;
const SET_ADDRESS: u8 = 5;
const GET_DESCRIPTOR: u8 = 6;
const GET_CONFIGURATION: u8 = 8;
const SET_CONFIGURATION: u8 = 9;

// SCSI commands
const TEST_UNIT_READY: u8 = 0x00;
const REQUEST_SENSE: u8 = 0x03;
const INQUIRY: u8 = 0x12;
const MODE_SENSE: u8 = 0x1A;
const START_STOP: u8 = 0x1B;
const PREVENT_REMOVAL: u8 = 0x1E;
const READ_CAPACITY: u8 = 0x25;
const READ: u8 = 0x28;
const WRITE: u8 = 0x2A;

fn lock<T>(of: &Mutex<T>) -> MutexGuard<'_, T> {
    of.lock().unwrap_or_else(|e| e.into_inner())
}

/// The first `2 + first[0]` bytes and so on: descriptors, one after another.
fn descriptors(mut all: &[u8]) -> Vec<&[u8]> {
    let mut each = Vec::new();
    while let Some(&len) = all.first()
        && (2..=all.len()).contains(&usize::from(len))
    {
        let (one, rest) = all.split_at(usize::from(len));
        each.push(one);
        all = rest;
    }
    each
}

/// What makes one device different from another.
trait Function: Send {
    /// Low speed; the packets of endpoint 0 have 8 bytes then, else 64.
    fn is_low_speed(&self) -> bool;
    fn name(&self) -> &'static str;
    /// From the interface descriptors on.
    fn interfaces(&self) -> (u8, Vec<u8>);
    /// The host has begun to use it, or does not any more.
    fn configured(&mut self, is: bool);
    /// A request that is not a standard one, or for an interface; `None`: not
    /// known. With data from the host it comes when that is there.
    fn control(&mut self, request: [u8; 8], data: &[u8]) -> Option<Vec<u8>>;
    /// Data for the host, if there is some.
    fn input(&mut self, endpoint: u8) -> Option<Vec<u8>>;
    fn output(&mut self, _endpoint: u8, _data: &[u8]) -> bool {
        false
    }
    /// Vendor and product: pid.codes' product for tests.
    fn ids(&self) -> (u16, u16) {
        (0x1209, 0x0001)
    }
    /// It has heard that the host has got the data of its last IN.
    fn hears_ack(&mut self, _endpoint: u8) -> bool {
        true
    }
}

/// Where a control transfer is.
#[derive(Debug, PartialEq, Eq)]
enum Control {
    Idle,
    Stalled,
    /// What is left for the host; an empty packet ends it.
    Input(Vec<u8>, bool),
    /// So many bytes are to come.
    Output([u8; 8], usize, Vec<u8>),
    /// The host asks if all is well.
    Status,
}

/// The part that all devices have in common.
struct Gadget<F> {
    function: F,
    address: u8,
    new_address: Option<u8>,
    configuration: u8,
    control: Control,
    /// DATA1 is next, for each endpoint, and for endpoint 0 in the data stage.
    data1: [[bool; 16]; 2],
    /// What the host has been given and has not taken yet, for each endpoint.
    given: [Option<Vec<u8>>; 16],
}

impl<F: Function> Gadget<F> {
    fn new(function: F) -> Self {
        Self {
            function,
            address: 0,
            new_address: None,
            configuration: 0,
            control: Control::Idle,
            data1: [[false; 16]; 2],
            given: Default::default(),
        }
    }

    fn packet(&self) -> usize {
        if self.function.is_low_speed() { 8 } else { 64 }
    }

    fn descriptor(&self, kind: u8, index: u8) -> Option<Vec<u8>> {
        Some(match (kind, index) {
            (DEVICE, _) => {
                let (vendor, product) = self.function.ids();
                let mut all = vec![18, DEVICE, 0x10, 0x01, 0, 0, 0, self.packet() as u8];
                all.extend(vendor.to_le_bytes());
                all.extend(product.to_le_bytes());
                all.extend([0x00, 0x01, 0, 1, 0, 1]);
                all
            }
            (CONFIGURATION, 0) => {
                let (count, interfaces) = self.function.interfaces();
                let len = (9 + interfaces.len()) as u16;
                let [low, high] = len.to_le_bytes();
                let mut all = vec![9, CONFIGURATION, low, high, count, 1, 0, 0x80, 50];
                all.extend(interfaces);
                all
            }
            (STRING, 0) => vec![4, STRING, 0x09, 0x04],
            (STRING, 1) => {
                let name = self.function.name();
                let mut all = vec![2 + 2 * name.len() as u8, STRING];
                all.extend(name.bytes().flat_map(|c| [c, 0]));
                all
            }
            _ => return None,
        })
    }

    /// `None`: not known.
    fn request(&mut self, request: [u8; 8], data: &[u8]) -> Option<Vec<u8>> {
        let [kind, code, value, index, ..] = request;
        let whole = kind & 0x1F == 0;
        match (kind & 0x60, code) {
            (0, GET_DESCRIPTOR) if whole => return self.descriptor(index, value),
            (0, SET_ADDRESS) if whole => self.new_address = Some(value),
            (0, GET_CONFIGURATION) if whole => return Some(vec![self.configuration]),
            (0, SET_CONFIGURATION) if whole => {
                self.configuration = value;
                self.data1 = [[false; 16]; 2];
                self.given = Default::default();
                self.function.configured(value != 0);
            }
            (0, CLEAR_FEATURE) if kind & 0x1F == 2 => {
                let endpoint = request[4];
                self.data1[usize::from(endpoint >> 7)][usize::from(endpoint & 0xF)] = false;
            }
            _ => return self.function.control(request, data),
        }
        Some(Vec::new())
    }

    fn is_for(&self, address: u8, endpoint: u8) -> bool {
        address == self.address && (endpoint == 0 || self.configuration != 0)
    }

    /// What an IN of endpoint 0 gets.
    fn answer(&mut self) -> Result<Vec<u8>, UsbReply> {
        let packet = self.packet();
        match &mut self.control {
            Control::Input(left, ends) => {
                if left.is_empty() && !*ends {
                    return Err(UsbReply::Nak);
                }
                *ends &= !left.is_empty();
                Ok(left.drain(..left.len().min(packet)).collect())
            }
            Control::Status => {
                self.control = Control::Idle;
                self.data1[1][0] = true;
                Ok(Vec::new())
            }
            Control::Stalled => Err(UsbReply::Stall),
            _ => Err(UsbReply::Nak),
        }
    }
}

impl<F: Function> UsbDevice for Gadget<F> {
    fn is_low_speed(&self) -> bool {
        self.function.is_low_speed()
    }

    fn reset(&mut self) {
        self.address = 0;
        self.new_address = None;
        self.configuration = 0;
        self.given = Default::default();
        self.function.configured(false);
        self.control = Control::Idle;
    }

    fn setup(&mut self, address: u8, endpoint: u8, request: [u8; 8]) -> UsbReply {
        if address != self.address || endpoint != 0 {
            return UsbReply::Nothing;
        }
        self.data1[0][0] = true;
        self.data1[1][0] = true;
        self.given[0] = None;
        self.new_address = None;
        let len = usize::from(u16::from_le_bytes([request[6], request[7]]));
        self.control = if request[0] & 0x80 == 0 && len != 0 {
            Control::Output(request, len, Vec::new())
        } else {
            match self.request(request, &[]) {
                None => Control::Stalled,
                Some(_) if len == 0 => Control::Status,
                Some(mut data) => {
                    let short = data.len() < len;
                    data.truncate(len);
                    let ends = short && data.len().is_multiple_of(self.packet());
                    Control::Input(data, ends)
                }
            }
        };
        UsbReply::Ack
    }

    fn output(&mut self, address: u8, endpoint: u8, data1: bool, data: &[u8]) -> UsbReply {
        if !self.is_for(address, endpoint) {
            return UsbReply::Nothing;
        }
        if endpoint != 0 {
            let next = &mut self.data1[0][usize::from(endpoint)];
            if *next != data1 {
                return UsbReply::Ack;
            }
            if !self.function.output(endpoint, data) {
                return UsbReply::Nak;
            }
            *next = !*next;
            return UsbReply::Ack;
        }
        match std::mem::replace(&mut self.control, Control::Idle) {
            Control::Output(request, len, mut got) => {
                got.extend(data);
                self.control = if got.len() < len {
                    Control::Output(request, len, got)
                } else if self.request(request, &got).is_some() {
                    Control::Status
                } else {
                    Control::Stalled
                };
            }
            Control::Stalled => {
                self.control = Control::Stalled;
                return UsbReply::Stall;
            }
            // The end of a transfer to the host
            _ => {}
        }
        UsbReply::Ack
    }

    fn input(&mut self, address: u8, endpoint: u8) -> UsbReply {
        if !self.is_for(address, endpoint) {
            return UsbReply::Nothing;
        }
        let n = usize::from(endpoint);
        if self.given[n].is_none() {
            let next = if n == 0 {
                self.answer()
            } else {
                self.function.input(endpoint).ok_or(UsbReply::Nak)
            };
            match next {
                Ok(data) => self.given[n] = Some(data),
                Err(reply) => return reply,
            }
        }
        UsbReply::Data(self.data1[1][n], self.given[n].clone().unwrap_or_default())
    }

    fn taken(&mut self, endpoint: u8) {
        let n = usize::from(endpoint);
        if n != 0 && !self.function.hears_ack(endpoint) {
            return;
        }
        self.given[n] = None;
        self.data1[1][n] ^= true;
        // The new address counts from the end of SET_ADDRESS
        if n == 0
            && let Some(address) = self.new_address.take()
        {
            self.address = address;
        }
    }
}

/// Of the HID specification's appendix B, a wheel added to the mouse.
const KEYBOARD_REPORT: &[u8] = &[
    0x05, 0x01, 0x09, 0x06, 0xA1, 0x01, 0x05, 0x07, 0x19, 0xE0, 0x29, 0xE7, 0x15, 0x00, 0x25, 0x01,
    0x75, 0x01, 0x95, 0x08, 0x81, 0x02, 0x95, 0x01, 0x75, 0x08, 0x81, 0x01, 0x95, 0x05, 0x75, 0x01,
    0x05, 0x08, 0x19, 0x01, 0x29, 0x05, 0x91, 0x02, 0x95, 0x01, 0x75, 0x03, 0x91, 0x01, 0x95, 0x06,
    0x75, 0x08, 0x15, 0x00, 0x25, 0x65, 0x05, 0x07, 0x19, 0x00, 0x29, 0x65, 0x81, 0x00, 0xC0,
];
const MOUSE_REPORT: &[u8] = &[
    0x05, 0x01, 0x09, 0x02, 0xA1, 0x01, 0x09, 0x01, 0xA1, 0x00, 0x05, 0x09, 0x19, 0x01, 0x29, 0x03,
    0x15, 0x00, 0x25, 0x01, 0x95, 0x03, 0x75, 0x01, 0x81, 0x02, 0x95, 0x01, 0x75, 0x05, 0x81, 0x01,
    0x05, 0x01, 0x09, 0x30, 0x09, 0x31, 0x09, 0x38, 0x15, 0x81, 0x25, 0x7F, 0x75, 0x08, 0x95, 0x03,
    0x81, 0x06, 0xC0, 0xC0,
];

/// What the user does with a keyboard or a mouse at the port.
#[derive(Default)]
pub struct Hands {
    is_mouse: bool,
    configured: bool,
    /// The first eight are the modifiers.
    held: Vec<u8>,
    buttons: u8,
    reports: VecDeque<Vec<u8>>,
}

impl Hands {
    fn report(&self) -> Vec<u8> {
        if self.is_mouse {
            return vec![self.buttons, 0, 0, 0];
        }
        let mut report = vec![0; 8];
        let mut keys = 2;
        for &usage in &self.held {
            if usage >= 0xE0 {
                report[0] |= 1 << (usage & 7);
            } else if keys < 8 {
                report[keys] = usage;
                keys += 1;
            }
        }
        report
    }

    fn tell(&mut self, report: Vec<u8>) {
        // Before that the device is not at work
        if self.configured {
            self.reports.push_back(report);
        }
    }

    pub fn key(&mut self, key: Key, down: bool) {
        self.held.retain(|&u| u != key.usage());
        if down {
            self.held.push(key.usage());
        }
        self.tell(self.report());
    }

    pub fn button(&mut self, button: u8, down: bool) {
        self.buttons = self.buttons & !button | if down { button } else { 0 };
        self.tell(self.report());
    }

    /// `y` is down, `wheel` away from the user.
    pub fn move_by(&mut self, mut x: i32, mut y: i32, mut wheel: i32) {
        while (x, y, wheel) != (0, 0, 0) {
            let mut report = self.report();
            for (byte, left) in report[1..].iter_mut().zip([&mut x, &mut y, &mut wheel]) {
                let part = (*left).clamp(-127, 127);
                *byte = part as i8 as u8;
                *left -= part;
            }
            self.tell(report);
        }
    }

    fn is_idle(&self) -> bool {
        self.reports.is_empty()
    }
}

struct Hid(Arc<Mutex<Hands>>, bool);

impl Function for Hid {
    fn is_low_speed(&self) -> bool {
        true
    }

    fn name(&self) -> &'static str {
        if self.1 { "Mouse" } else { "Keyboard" }
    }

    fn interfaces(&self) -> (u8, Vec<u8>) {
        let (protocol, report, bytes) = if self.1 {
            (2, MOUSE_REPORT, 4)
        } else {
            (1, KEYBOARD_REPORT, 8)
        };
        let mut all = vec![9, INTERFACE, 0, 0, 1, 3, 1, protocol, 0];
        all.extend([9, HID, 0x11, 0x01, 0, 1, REPORT, report.len() as u8, 0]);
        all.extend([7, ENDPOINT, 0x81, 3, bytes, 0, 10]);
        (1, all)
    }

    fn configured(&mut self, is: bool) {
        let mut hands = lock(&self.0);
        hands.configured = is;
        hands.reports.clear();
    }

    fn control(&mut self, request: [u8; 8], _: &[u8]) -> Option<Vec<u8>> {
        match (request[0], request[1], request[3]) {
            (0x81, GET_DESCRIPTOR, REPORT) => {
                let report = if self.1 {
                    MOUSE_REPORT
                } else {
                    KEYBOARD_REPORT
                };
                Some(report.into())
            }
            // GET_REPORT
            (0xA1, 1, _) => Some(lock(&self.0).report()),
            // SET_REPORT, SET_IDLE, SET_PROTOCOL
            (0x21, 9..=11, _) => Some(Vec::new()),
            _ => None,
        }
    }

    fn input(&mut self, _: u8) -> Option<Vec<u8>> {
        lock(&self.0).reports.pop_front()
    }
}

/// Where a stick is with a command.
enum Bulk {
    Command,
    ToHost(VecDeque<u8>),
    /// The block that the data is for.
    FromHost(u32, Vec<u8>, usize),
    Status,
}

struct Stick {
    store: Box<dyn SdBlockStore>,
    bulk: Bulk,
    tag: [u8; 4],
    failed: bool,
}

impl Stick {
    fn command(&mut self, wrapper: &[u8]) {
        self.tag.copy_from_slice(&wrapper[4..8]);
        self.failed = false;
        let command = &wrapper[15..31];
        let len = u32::from_le_bytes([wrapper[8], wrapper[9], wrapper[10], wrapper[11]]) as usize;
        let first = u32::from_be_bytes([command[2], command[3], command[4], command[5]]);
        let count = usize::from(u16::from_be_bytes([command[7], command[8]]));
        let blocks = self.store.blocks();
        let mut answer = match command[0] {
            TEST_UNIT_READY | START_STOP | PREVENT_REMOVAL => Vec::new(),
            REQUEST_SENSE => {
                let mut sense = vec![0; 18];
                sense[0] = 0x70;
                sense[7] = 10;
                sense
            }
            INQUIRY => {
                let mut about = vec![0, 0x80, 4, 2, 31, 0, 0, 0];
                about.extend(b"picoem  USB stick       1.00");
                about
            }
            MODE_SENSE => vec![3, 0, 0, 0],
            READ_CAPACITY => [blocks.wrapping_sub(1), BLOCK as u32]
                .iter()
                .flat_map(|n| n.to_be_bytes())
                .collect(),
            READ => {
                let mut all = Vec::with_capacity(count * BLOCK);
                for n in 0..count as u32 {
                    let mut data = [0; BLOCK];
                    self.failed |= first + n >= blocks || !self.store.read(first + n, &mut data);
                    all.extend(data);
                }
                all
            }
            WRITE => {
                self.bulk = Bulk::FromHost(first, Vec::new(), len);
                return;
            }
            _ => {
                self.failed = true;
                Vec::new()
            }
        };
        answer.truncate(len);
        self.bulk = if answer.is_empty() {
            Bulk::Status
        } else {
            Bulk::ToHost(answer.into())
        };
    }
}

impl Function for Stick {
    fn is_low_speed(&self) -> bool {
        false
    }

    fn name(&self) -> &'static str {
        "Stick"
    }

    fn interfaces(&self) -> (u8, Vec<u8>) {
        let mut all = vec![9, INTERFACE, 0, 0, 2, 8, 6, 0x50, 0];
        all.extend([7, ENDPOINT, 0x81, 2, 64, 0, 0]);
        all.extend([7, ENDPOINT, 0x02, 2, 64, 0, 0]);
        (1, all)
    }

    fn configured(&mut self, _: bool) {
        self.bulk = Bulk::Command;
    }

    fn control(&mut self, request: [u8; 8], _: &[u8]) -> Option<Vec<u8>> {
        match (request[0], request[1]) {
            // Get Max LUN
            (0xA1, 0xFE) => Some(vec![0]),
            // Bulk-Only Mass Storage Reset
            (0x21, 0xFF) => {
                self.bulk = Bulk::Command;
                Some(Vec::new())
            }
            _ => None,
        }
    }

    fn input(&mut self, _: u8) -> Option<Vec<u8>> {
        match &mut self.bulk {
            Bulk::ToHost(left) => {
                let data = left.drain(..left.len().min(64)).collect();
                if left.is_empty() {
                    self.bulk = Bulk::Status;
                }
                Some(data)
            }
            Bulk::Status => {
                self.bulk = Bulk::Command;
                let mut status = b"USBS".to_vec();
                status.extend(self.tag);
                status.extend([0, 0, 0, 0, u8::from(self.failed)]);
                Some(status)
            }
            _ => None,
        }
    }

    fn output(&mut self, _: u8, data: &[u8]) -> bool {
        match &mut self.bulk {
            Bulk::Command if data.len() == 31 && data.starts_with(b"USBC") => self.command(data),
            Bulk::FromHost(block, got, left) => {
                got.extend(data);
                *left -= data.len().min(*left);
                if got.len() >= BLOCK {
                    let mut whole = [0; BLOCK];
                    whole.copy_from_slice(&got[..BLOCK]);
                    got.drain(..BLOCK);
                    self.failed |=
                        *block >= self.store.blocks() || !self.store.write(*block, &whole);
                    *block += 1;
                }
                if *left == 0 {
                    self.bulk = Bulk::Status;
                }
            }
            _ => return false,
        }
        true
    }
}

/// A serial adapter, as most boards with an ESP32 have one: a class device,
/// or a CH340 with its own requests and its small packets.
struct Serial {
    adapter: Arc<Mutex<Adapter>>,
    ch340: bool,
}

impl Function for Serial {
    fn is_low_speed(&self) -> bool {
        false
    }

    fn name(&self) -> &'static str {
        if self.ch340 { "USB Serial" } else { "Serial" }
    }

    fn ids(&self) -> (u16, u16) {
        if self.ch340 {
            (0x1A86, 0x7523)
        } else {
            (0x1209, 0x0001)
        }
    }

    fn interfaces(&self) -> (u8, Vec<u8>) {
        if self.ch340 {
            let mut all = vec![9, INTERFACE, 0, 0, 3, 0xFF, 1, 2, 0];
            all.extend([7, ENDPOINT, 0x82, 2, 32, 0, 0]);
            all.extend([7, ENDPOINT, 0x02, 2, 32, 0, 0]);
            all.extend([7, ENDPOINT, 0x81, 3, 8, 0, 1]);
            return (1, all);
        }
        let mut all = vec![9, INTERFACE, 0, 0, 1, 2, 2, 1, 0];
        // Header, call management, abstract control with its requests, union
        all.extend([5, 0x24, 0, 0x10, 0x01, 5, 0x24, 1, 0, 1]);
        all.extend([4, 0x24, 2, 2, 5, 0x24, 6, 0, 1]);
        all.extend([7, ENDPOINT, 0x81, 3, 8, 0, 16]);
        all.extend([9, INTERFACE, 1, 0, 2, 10, 0, 0, 0]);
        all.extend([7, ENDPOINT, 0x82, 2, 64, 0, 0]);
        all.extend([7, ENDPOINT, 0x02, 2, 64, 0, 0]);
        (2, all)
    }

    fn configured(&mut self, _: bool) {}

    fn control(&mut self, request: [u8; 8], data: &[u8]) -> Option<Vec<u8>> {
        let mut adapter = lock(&self.adapter);
        let value = u16::from_le_bytes([request[2], request[3]]);
        // A CH340's divisor and prescaler, for the registers 0x13 and 0x12
        let baud = || {
            let clock = [11_719, 93_750, 750_000, 6_000_000];
            match (request[5], request[4] & 7) {
                (0xF3, 7) => 921_600,
                (0xD9, 7) => 307_200,
                (divisor, scale) => clock[usize::from(scale & 3)] / (256 - u64::from(divisor)),
            }
        };
        match (self.ch340, request[0], request[1]) {
            // SET_LINE_CODING, SET_CONTROL_LINE_STATE
            (false, 0x21, 0x20) if data.len() == 7 => {
                adapter.baud = u32::from_le_bytes([data[0], data[1], data[2], data[3]]).into();
            }
            (false, 0x21, 0x22) => adapter.lines(value & 1 != 0, value & 2 != 0),
            // Its version, and a register
            (true, 0xC0, 0x5F | 0x95) => return Some(vec![0x31, 0]),
            (true, 0x40, 0xA1) => adapter.baud = baud(),
            (true, 0x40, 0x9A) if value == 0x1312 => adapter.baud = baud(),
            (true, 0x40, 0x9A) => {}
            // The levels of its pins: 0 is on
            (true, 0x40, 0xA4) => adapter.lines(value & 0x20 == 0, value & 0x40 == 0),
            _ => return None,
        }
        Some(Vec::new())
    }

    fn input(&mut self, endpoint: u8) -> Option<Vec<u8>> {
        let packet = if self.ch340 { 32 } else { 64 };
        (endpoint == 2).then(|| lock(&self.adapter).input(packet))?
    }

    fn output(&mut self, _: u8, data: &[u8]) -> bool {
        lock(&self.adapter).output(data)
    }

    fn hears_ack(&mut self, _: u8) -> bool {
        let mut adapter = lock(&self.adapter);
        let hears = adapter.noise == 0;
        adapter.noise = adapter.noise.saturating_sub(1);
        hears
    }
}

/// What the user does at the computer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Job {
    /// Blocks into a file: the first, how many.
    Read(u32, u32, String),
    /// A file onto the disk, from that block on.
    Write(u32, String),
    Eject,
}

/// The computer's own state, on both sides of its thread.
#[derive(Default)]
pub struct Desk {
    /// What the serial port has received, and what the computer tells.
    pub heard: Vec<u8>,
    pub typed: VecDeque<u8>,
    /// It has a serial port of the chip's.
    pub serial: bool,
    pub disk: bool,
    jobs: VecDeque<Job>,
}

impl Desk {
    pub fn order(&mut self, job: Job) -> Result<(), String> {
        if !self.disk {
            return Err("the computer has no disk of the chip's".into());
        }
        self.jobs.push_back(job);
        Ok(())
    }
}

/// The chip is not there any more.
struct Gone;

/// The computer's thread runs only while the emulator waits for its next
/// packet, so it does the same in every run.
struct Computer {
    desk: Arc<Mutex<Desk>>,
    line: Option<(Receiver<UsbPacket>, SyncSender<UsbReply>)>,
}

impl UsbHost for Computer {
    fn attached(&mut self, there: bool) {
        self.line = None;
        let mut desk = lock(&self.desk);
        if desk.serial || desk.disk {
            desk.heard.extend(b"[computer: the device is gone]\r\n");
        }
        desk.serial = false;
        desk.disk = false;
        desk.jobs.clear();
        if there {
            let (packets, from_thread) = sync_channel(0);
            let (to_thread, replies) = sync_channel(1);
            let mut bus = Bus {
                packets,
                replies,
                address: 0,
                data1: [[false; 16]; 2],
                desk: self.desk.clone(),
                tag: 0,
            };
            self.line = Some((from_thread, to_thread));
            std::thread::spawn(move || bus.work());
        }
    }

    fn next(&mut self) -> UsbPacket {
        let packet = self.line.as_ref().and_then(|l| l.0.recv().ok());
        packet.unwrap_or(UsbPacket::Wait(1_000_000))
    }

    fn reply(&mut self, reply: UsbReply) {
        if let Some((_, replies)) = &self.line {
            // An error: the thread has ended
            let _ = replies.send(reply);
        }
    }
}

/// The computer's end of the bus.
struct Bus {
    packets: SyncSender<UsbPacket>,
    replies: Receiver<UsbReply>,
    address: u8,
    data1: [[bool; 16]; 2],
    desk: Arc<Mutex<Desk>>,
    tag: u32,
}

/// The endpoints of a disk or of a serial port.
#[derive(Clone, Copy, Default)]
struct Pipes {
    input: u8,
    output: u8,
}

impl Bus {
    fn send(&self, packet: UsbPacket) -> Result<(), Gone> {
        self.packets.send(packet).map_err(|_| Gone)
    }

    fn wait(&self, us: u32) -> Result<(), Gone> {
        self.send(UsbPacket::Wait(us))
    }

    fn ask(&self, packet: UsbPacket) -> Result<UsbReply, Gone> {
        self.send(packet)?;
        self.replies.recv().map_err(|_| Gone)
    }

    fn say(&self, text: &str) {
        let line = format!("[computer: {text}]\r\n");
        lock(&self.desk).heard.extend(line.bytes());
    }

    /// One IN; `None`: nothing now. A stall is taken away and is an empty
    /// packet.
    fn poll(&mut self, endpoint: u8) -> Result<Option<Vec<u8>>, Gone> {
        let n = usize::from(endpoint & 0xF);
        match self.ask(UsbPacket::In(self.address, endpoint & 0xF))? {
            UsbReply::Data(data1, data) if data1 == self.data1[1][n] => {
                self.data1[1][n] = !data1;
                Ok(Some(data))
            }
            UsbReply::Data(..) => {
                self.say(&format!("endpoint {endpoint:02x}: the wrong data toggle"));
                Ok(None)
            }
            UsbReply::Stall if n != 0 => {
                self.unstall(endpoint)?;
                Ok(Some(Vec::new()))
            }
            UsbReply::Stall => Ok(Some(Vec::new())),
            UsbReply::Nothing => {
                self.wait(1000)?;
                Ok(None)
            }
            _ => Ok(None),
        }
    }

    fn unstall(&mut self, endpoint: u8) -> Result<(), Gone> {
        self.control([2, CLEAR_FEATURE, 0, 0, endpoint, 0, 0, 0], &[])?;
        self.data1[usize::from(endpoint >> 7)][usize::from(endpoint & 0xF)] = false;
        Ok(())
    }

    /// Up to `len` bytes from a bulk endpoint; for 5 s at most.
    fn read(&mut self, endpoint: u8, len: usize) -> Result<Vec<u8>, Gone> {
        let mut all = Vec::new();
        let mut tries = 0;
        while all.len() < len && tries < 100_000 {
            let Some(data) = self.poll(endpoint)? else {
                tries += 1;
                continue;
            };
            tries = 0;
            all.extend(&data);
            if data.len() < 64 {
                break;
            }
        }
        Ok(all)
    }

    fn write(&mut self, endpoint: u8, data: &[u8]) -> Result<bool, Gone> {
        let n = usize::from(endpoint);
        for part in data.chunks(64) {
            let mut tries = 0;
            loop {
                let packet = UsbPacket::Out(self.address, endpoint, self.data1[0][n], part.into());
                match self.ask(packet)? {
                    UsbReply::Ack => break,
                    UsbReply::Stall => {
                        self.unstall(endpoint)?;
                        return Ok(false);
                    }
                    _ if tries == 100_000 => return Ok(false),
                    _ => tries += 1,
                }
            }
            self.data1[0][n] = !self.data1[0][n];
        }
        Ok(true)
    }

    /// A control transfer; `None`: the device does not know it.
    fn control(&mut self, request: [u8; 8], data: &[u8]) -> Result<Option<Vec<u8>>, Gone> {
        let mut tries = 0;
        while self.ask(UsbPacket::Setup(self.address, request))? != UsbReply::Ack {
            self.wait(1000)?;
            tries += 1;
            if tries == 100 {
                return Ok(None);
            }
        }
        let len = usize::from(u16::from_le_bytes([request[6], request[7]]));
        let input = request[0] & 0x80 != 0;
        let mut got = Vec::new();
        let mut data1 = true;
        // The data
        let mut parts = data.chunks(64);
        let mut part = parts.next();
        while if input {
            got.len() < len
        } else {
            part.is_some()
        } {
            let packet = match part {
                Some(part) if !input => UsbPacket::Out(self.address, 0, data1, part.into()),
                _ => UsbPacket::In(self.address, 0),
            };
            match self.ask(packet)? {
                UsbReply::Ack => part = parts.next(),
                UsbReply::Data(is, data) if is == data1 => {
                    got.extend(&data);
                    if data.len() < 64 {
                        break;
                    }
                }
                UsbReply::Nak => {
                    tries += 1;
                    if tries == 100_000 {
                        return Ok(None);
                    }
                    continue;
                }
                _ => return Ok(None),
            }
            data1 = !data1;
        }
        // The other direction ends it
        loop {
            let packet = if input && len != 0 {
                UsbPacket::Out(self.address, 0, true, Vec::new())
            } else {
                UsbPacket::In(self.address, 0)
            };
            match self.ask(packet)? {
                UsbReply::Ack | UsbReply::Data(true, _) => return Ok(Some(got)),
                UsbReply::Nak if tries < 100_000 => tries += 1,
                _ => return Ok(None),
            }
        }
    }

    fn descriptor(&mut self, kind: u8, index: u8, len: u16) -> Result<Vec<u8>, Gone> {
        let language: u16 = if kind == STRING && index != 0 {
            0x409
        } else {
            0
        };
        let ([l0, l1], [n0, n1]) = (language.to_le_bytes(), len.to_le_bytes());
        let request = [0x80, GET_DESCRIPTOR, index, kind, l0, l1, n0, n1];
        Ok(self.control(request, &[])?.unwrap_or_default())
    }

    /// A command to the disk; `None`: it has failed.
    fn scsi(
        &mut self,
        disk: Pipes,
        command: &[u8],
        read: usize,
        data: &[u8],
    ) -> Result<Option<Vec<u8>>, Gone> {
        self.tag += 1;
        let mut wrapper = b"USBC".to_vec();
        wrapper.extend(self.tag.to_le_bytes());
        wrapper.extend(((read + data.len()) as u32).to_le_bytes());
        wrapper.extend([if read != 0 { 0x80 } else { 0 }, 0, command.len() as u8]);
        wrapper.extend(command);
        wrapper.resize(31, 0);
        if !self.write(disk.output, &wrapper)? {
            return Ok(None);
        }
        let got = self.read(disk.input, read)?;
        self.write(disk.output, data)?;
        let mut status = self.read(disk.input, 13)?;
        if status.is_empty() {
            // It had stalled
            status = self.read(disk.input, 13)?;
        }
        let good =
            status.len() == 13 && status.starts_with(b"USBS") && status[4..8] == wrapper[4..8];
        if !good {
            self.say(&format!("a wrong status of the disk: {status:02x?}"));
        }
        Ok((good && status[12] == 0).then_some(got))
    }

    /// One of the disk's two commands for blocks.
    fn blocks(code: u8, first: u32, count: usize) -> [u8; 10] {
        let [a, b, c, d] = first.to_be_bytes();
        let [m, n] = (count as u16).to_be_bytes();
        [code, 0, a, b, c, d, 0, m, n, 0]
    }

    fn do_job(&mut self, disk: Pipes, job: &Job) -> Result<Result<String, String>, Gone> {
        const AT_ONCE: usize = 64;
        match job {
            Job::Read(first, count, path) => {
                let mut all = Vec::new();
                let end = first + count;
                let mut at = *first;
                while at < end {
                    let n = ((end - at) as usize).min(AT_ONCE);
                    let command = Self::blocks(READ, at, n);
                    match self.scsi(disk, &command, n * BLOCK, &[])? {
                        Some(data) if data.len() == n * BLOCK => all.extend(data),
                        _ => return Ok(Err(format!("block {at} cannot be read"))),
                    }
                    at += n as u32;
                }
                let saved = std::fs::write(path, all).map_err(|e| format!("{path}: {e}"));
                Ok(saved.map(|()| format!("{count} blocks read")))
            }
            Job::Write(first, path) => {
                let mut data = match std::fs::read(path) {
                    Ok(data) => data,
                    Err(e) => return Ok(Err(format!("{path}: {e}"))),
                };
                data.resize(data.len().next_multiple_of(BLOCK), 0);
                let mut at = *first;
                for part in data.chunks(AT_ONCE * BLOCK) {
                    let command = Self::blocks(WRITE, at, part.len() / BLOCK);
                    if self.scsi(disk, &command, 0, part)?.is_none() {
                        return Ok(Err(format!("block {at} cannot be written")));
                    }
                    at += (part.len() / BLOCK) as u32;
                }
                Ok(Ok(format!("{} blocks written", data.len() / BLOCK)))
            }
            Job::Eject => {
                self.scsi(disk, &[PREVENT_REMOVAL, 0, 0, 0, 0, 0], 0, &[])?;
                let done = self.scsi(disk, &[START_STOP, 0, 0, 0, 2, 0], 0, &[])?;
                Ok(done.map(|_| "ejected".into()).ok_or("not ejected".into()))
            }
        }
    }

    /// The number of the disk's blocks, if there is something in it.
    fn capacity(&mut self, disk: Pipes) -> Result<Option<u32>, Gone> {
        if self.scsi(disk, &[TEST_UNIT_READY; 6], 0, &[])?.is_none() {
            self.scsi(disk, &[REQUEST_SENSE, 0, 0, 0, 18, 0], 18, &[])?;
            return Ok(None);
        }
        let command = [READ_CAPACITY, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        let last = self.scsi(disk, &command, 8, &[])?;
        Ok(last
            .filter(|l| l.len() == 8)
            .map(|l| u32::from_be_bytes([l[0], l[1], l[2], l[3]]) + 1))
    }

    fn work(&mut self) -> Result<(), Gone> {
        self.wait(100_000)?;
        self.send(UsbPacket::Reset)?;
        let first = self.descriptor(DEVICE, 0, 64)?;
        if first.len() < 8 {
            self.say("a device that does not answer");
            return Ok(());
        }
        self.send(UsbPacket::Reset)?;
        self.control([0, SET_ADDRESS, 5, 0, 0, 0, 0, 0], &[])?;
        self.address = 5;
        self.wait(2000)?;
        let device = self.descriptor(DEVICE, 0, 18)?;
        let short = self.descriptor(CONFIGURATION, 0, 9)?;
        if device.len() < 18 || short.len() < 9 {
            self.say("wrong descriptors");
            return Ok(());
        }
        let len = u16::from_le_bytes([short[2], short[3]]);
        let configuration = self.descriptor(CONFIGURATION, 0, len)?;
        let name = self.descriptor(STRING, device[15], 255)?;
        let name: Vec<u16> = name
            .get(2..)
            .unwrap_or_default()
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        self.say(&format!(
            "{:04x}:{:04x} {}",
            u16::from_le_bytes([device[8], device[9]]),
            u16::from_le_bytes([device[10], device[11]]),
            String::from_utf16_lossy(&name)
        ));
        self.control([0, SET_CONFIGURATION, short[5], 0, 0, 0, 0, 0], &[])?;

        let (mut disk, mut serial) = (Pipes::default(), Pipes::default());
        let mut control = None;
        let mut class = 0;
        for d in descriptors(&configuration) {
            match (d[1], d.len()) {
                (INTERFACE, 9) => {
                    class = d[5];
                    if class == 2 {
                        control = Some(d[2]);
                    }
                }
                (ENDPOINT, 7) if class == 8 || class == 10 => {
                    let pipes = if class == 8 { &mut disk } else { &mut serial };
                    if d[2] & 0x80 != 0 {
                        pipes.input = d[2];
                    } else {
                        pipes.output = d[2];
                    }
                }
                _ => {}
            }
        }
        if let Some(interface) = control {
            // 115200 8N1, and a terminal has opened the port
            let coding = [0x00, 0xC2, 0x01, 0, 0, 0, 8];
            self.control([0x21, 0x20, 0, 0, interface, 0, 7, 0], &coding)?;
            self.control([0x21, 0x22, 3, 0, interface, 0, 0, 0], &[])?;
            self.say("a serial port");
            lock(&self.desk).serial = true;
        }
        if disk.input != 0 {
            self.scsi(disk, &[INQUIRY, 0, 0, 0, 36, 0], 36, &[])?;
        }
        let mut turn = 0u32;
        loop {
            if serial.input != 0 {
                if let Some(data) = self.poll(serial.input)? {
                    lock(&self.desk).heard.extend(data);
                    continue;
                }
                let typed: Vec<u8> = {
                    let mut desk = lock(&self.desk);
                    let n = desk.typed.len().min(64);
                    desk.typed.drain(..n).collect()
                };
                self.write(serial.output, &typed)?;
            }
            // About twice a second
            if disk.input != 0 && turn.is_multiple_of(500) {
                let blocks = self.capacity(disk)?;
                if blocks.is_some() != lock(&self.desk).disk {
                    match blocks {
                        Some(n) => self.say(&format!("a disk of {n} blocks")),
                        None => self.say("the disk is empty"),
                    }
                    lock(&self.desk).disk = blocks.is_some();
                }
            }
            let job = lock(&self.desk).jobs.front().cloned();
            if let Some(job) = job {
                match self.do_job(disk, &job)? {
                    Ok(what) => self.say(&what),
                    Err(e) => self.say(&format!("WRONG: {e}")),
                }
                lock(&self.desk).jobs.pop_front();
                turn = 0;
                continue;
            }
            self.wait(1000)?;
            turn += 1;
        }
    }
}

/// What is in the port now.
enum Plugged {
    Hands(Arc<Mutex<Hands>>),
    Stick,
    Serial(Arc<Mutex<Adapter>>),
    Computer(Arc<Mutex<Desk>>),
}

/// The port, and what lies beside it.
pub struct Port {
    plugged: Option<Plugged>,
    /// The files for a stick.
    stick: Option<String>,
    /// The TCP port for a serial adapter.
    serial: Option<u16>,
}

impl Port {
    pub fn new(
        what: Option<Usb>,
        stick: Option<String>,
        serial: Option<u16>,
        emu: &mut Emulator,
    ) -> Result<Self, String> {
        let mut port = Self {
            plugged: None,
            stick,
            serial,
        };
        if what.is_some() {
            port.plug(what, emu)?;
        }
        Ok(port)
    }

    /// Takes out what is there, and puts `what` in.
    pub fn plug(&mut self, what: Option<Usb>, emu: &mut Emulator) -> Result<(), String> {
        let (plugged, plug) = match what {
            None => (None, None),
            Some(Usb::Keyboard | Usb::Mouse) => {
                let is_mouse = what == Some(Usb::Mouse);
                let hands = Arc::new(Mutex::new(Hands {
                    is_mouse,
                    ..Hands::default()
                }));
                let device = Gadget::new(Hid(hands.clone(), is_mouse));
                (
                    Some(Plugged::Hands(hands)),
                    Some(UsbPlug::Device(Box::new(device))),
                )
            }
            Some(Usb::Stick) => {
                let path = self.stick.as_ref().ok_or("a stick without STICK=")?;
                let device = Gadget::new(Stick {
                    store: crate::card::open(path)?,
                    bulk: Bulk::Command,
                    tag: [0; 4],
                    failed: false,
                });
                (
                    Some(Plugged::Stick),
                    Some(UsbPlug::Device(Box::new(device))),
                )
            }
            Some(Usb::Acm | Usb::Ch340) => {
                let port = self.serial.ok_or("an adapter without USB_SERIAL=")?;
                let adapter = Arc::new(Mutex::new(Adapter::new(port)?));
                let device = Gadget::new(Serial {
                    adapter: adapter.clone(),
                    ch340: what == Some(Usb::Ch340),
                });
                (
                    Some(Plugged::Serial(adapter)),
                    Some(UsbPlug::Device(Box::new(device))),
                )
            }
            Some(Usb::Computer) => {
                let desk = Arc::new(Mutex::new(Desk::default()));
                let host = Computer {
                    desk: desk.clone(),
                    line: None,
                };
                (
                    Some(Plugged::Computer(desk)),
                    Some(UsbPlug::Host(Box::new(host))),
                )
            }
        };
        self.plugged = plugged;
        emu.plug_usb(plug);
        Ok(())
    }

    /// The keyboard or the mouse in the port.
    pub fn hands(&self, mouse: bool) -> Option<MutexGuard<'_, Hands>> {
        match &self.plugged {
            Some(Plugged::Hands(hands)) => Some(lock(hands)).filter(|h| h.is_mouse == mouse),
            _ => None,
        }
    }

    /// The serial adapter in the port.
    pub fn adapter(&self) -> Option<MutexGuard<'_, Adapter>> {
        match &self.plugged {
            Some(Plugged::Serial(adapter)) => Some(lock(adapter)),
            _ => None,
        }
    }

    pub fn desk(&self) -> Option<MutexGuard<'_, Desk>> {
        match &self.plugged {
            Some(Plugged::Computer(desk)) => Some(lock(desk)),
            _ => None,
        }
    }

    /// The chip has got all that the user has done.
    pub fn is_idle(&self) -> bool {
        match &self.plugged {
            Some(Plugged::Hands(hands)) => lock(hands).is_idle(),
            Some(Plugged::Computer(desk)) => lock(desk).jobs.is_empty(),
            _ => true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The computer with `function` at its port, until `done`; what it says.
    fn at_the_computer<F: Function>(
        function: F,
        job: Option<Job>,
        done: impl Fn(&Desk) -> bool,
    ) -> String {
        let desk = Arc::new(Mutex::new(Desk::default()));
        let mut computer = Computer {
            desk: desk.clone(),
            line: None,
        };
        let mut device = Gadget::new(function);
        computer.attached(true);
        for _ in 0..200_000 {
            let reply = match computer.next() {
                UsbPacket::Wait(_) => {
                    let mut desk = lock(&desk);
                    if desk.disk && !desk.heard.ends_with(b"read]\r\n") && desk.jobs.is_empty() {
                        desk.jobs.extend(job.clone());
                    }
                    if done(&desk) {
                        break;
                    }
                    continue;
                }
                UsbPacket::Reset => {
                    device.reset();
                    continue;
                }
                UsbPacket::Setup(address, request) => device.setup(address, 0, request),
                UsbPacket::Out(address, endpoint, data1, data) => {
                    device.output(address, endpoint, data1, &data)
                }
                UsbPacket::In(address, endpoint) => {
                    let reply = device.input(address, endpoint);
                    if matches!(reply, UsbReply::Data(..)) {
                        device.taken(endpoint);
                    }
                    reply
                }
            };
            computer.reply(reply);
        }
        String::from_utf8(lock(&desk).heard.clone()).unwrap()
    }

    #[test]
    fn a_stick_at_the_computer() {
        let mut disk = vec![0u8; 100 * BLOCK];
        disk[70 * BLOCK..][..5].copy_from_slice(b"hello");
        let file = std::env::temp_dir().join(format!("rp2350-run-{}", std::process::id()));
        let path = file.to_str().unwrap().to_string();
        let stick = Stick {
            store: Box::new(disk.clone()),
            bulk: Bulk::Command,
            tag: [0; 4],
            failed: false,
        };
        let said = at_the_computer(stick, Some(Job::Read(0, 100, path)), |desk| {
            desk.heard.ends_with(b"blocks read]\r\n")
        });
        assert_eq!(
            said,
            "[computer: 1209:0001 Stick]\r\n\
             [computer: a disk of 100 blocks]\r\n\
             [computer: 100 blocks read]\r\n"
        );
        assert_eq!(std::fs::read(&file).unwrap(), disk);
        std::fs::remove_file(file).unwrap();
    }

    #[test]
    fn keys_and_their_reports() {
        let key = |name| Key::named(name).unwrap();
        let mut hands = Hands::default();
        hands.key(key("a"), true);
        assert!(hands.is_idle(), "nobody has asked for reports yet");
        hands.configured = true;
        hands.key(key("Win"), true);
        hands.key(key("F10"), true);
        hands.key(key("a"), false);
        let reports: Vec<_> = hands.reports.drain(..).collect();
        assert_eq!(reports[0], [8, 0, 4, 0, 0, 0, 0, 0]);
        assert_eq!(reports[1], [8, 0, 4, 0x43, 0, 0, 0, 0]);
        assert_eq!(reports[2], [8, 0, 0x43, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn a_long_way_takes_the_mouse_more_reports() {
        let mut hands = Hands {
            is_mouse: true,
            configured: true,
            ..Hands::default()
        };
        hands.button(1, true);
        hands.move_by(200, -5, 0);
        assert_eq!(
            hands.reports,
            [[1, 0, 0, 0], [1, 127, 251, 0], [1, 73, 0, 0]]
        );
    }
}
