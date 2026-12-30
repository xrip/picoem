//! A PS/2 keyboard and a PS/2 mouse, from the wires on.
//!
//! CLK and DATA are open collector: each side only pulls them low. The app
//! calls `tick` with the time and the levels that the two wires have, often
//! enough for a clock of 12.5 kHz, and pulls them low where `lines` says so.

use std::collections::VecDeque;

/// Half a period of the clock, in ns. A device's clock is 10 to 16.7 kHz.
const HALF: u64 = 40_000;
/// The clock has to be up for so long before a device sends.
const QUIET: u64 = 50_000;
/// From the power-up to the end of the self-test.
const SELF_TEST: u64 = 500_000_000;

const ACK: u8 = 0xFA;
const RESEND: u8 = 0xFE;
const TEST_PASSED: u8 = 0xAA;

/// A wire that this side pulls low is `false`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Lines {
    pub clk: bool,
    pub data: bool,
}

const RELEASED: Lines = Lines {
    clk: true,
    data: true,
};

/// What the wires are used for. The steps are parts of a clock period.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Idle,
    /// The host holds CLK low.
    Inhibited,
    /// To the host: start, eight bits, odd parity, stop, the first the
    /// lowest; three steps a bit.
    Send {
        frame: u16,
        step: u8,
    },
    /// From the host: eight bits, parity, stop; two steps a bit, then the
    /// acknowledgement.
    Receive {
        frame: u16,
        step: u8,
    },
}

/// The device's end of the cable.
#[derive(Debug)]
struct Port {
    phase: Phase,
    lines: Lines,
    /// When the phase's next step is.
    due: u64,
    to_send: VecDeque<u8>,
}

fn odd_parity(byte: u8) -> bool {
    byte.count_ones() & 1 == 0
}

impl Port {
    fn new() -> Self {
        Self {
            phase: Phase::Idle,
            lines: RELEASED,
            due: 0,
            to_send: VecDeque::new(),
        }
    }

    fn is_idle(&self) -> bool {
        self.phase == Phase::Idle && self.to_send.is_empty()
    }

    /// The levels of the wires at `now`, in ns; a byte from the host, `None`
    /// in it: damaged.
    fn tick(&mut self, now: u64, wires: Lines) -> Option<Option<u8>> {
        // Low, and not by this side: the host stops everything
        if self.lines.clk && !wires.clk {
            self.phase = Phase::Inhibited;
            self.lines = RELEASED;
            return None;
        }
        if self.phase == Phase::Inhibited {
            // CLK is up again: a low DATA is the start bit of a command
            (self.phase, self.due) = if wires.data {
                (Phase::Idle, now + QUIET)
            } else {
                (Phase::Receive { frame: 0, step: 0 }, now + HALF)
            };
            return None;
        }
        if now < self.due {
            return None;
        }
        match self.phase {
            Phase::Idle | Phase::Inhibited => {
                if let Some(&byte) = self.to_send.front() {
                    let parity = u16::from(odd_parity(byte));
                    self.phase = Phase::Send {
                        frame: 1 << 10 | parity << 9 | u16::from(byte) << 1,
                        step: 0,
                    };
                }
            }
            Phase::Send { frame, step } => {
                let wait = match step % 3 {
                    // DATA changes while CLK is up
                    0 => {
                        self.lines.data = frame >> (step / 3) & 1 != 0;
                        HALF / 2
                    }
                    1 => {
                        self.lines.clk = false;
                        HALF
                    }
                    _ => {
                        self.lines.clk = true;
                        HALF / 2
                    }
                };
                self.due = now + wait;
                self.phase = if step == 32 {
                    self.to_send.pop_front();
                    self.due = now + QUIET;
                    Phase::Idle
                } else {
                    Phase::Send {
                        frame,
                        step: step + 1,
                    }
                };
            }
            Phase::Receive { mut frame, step } => {
                self.due = now + HALF;
                match step {
                    // The host changes DATA after CLK has gone down
                    0..20 if step % 2 == 0 => self.lines.clk = false,
                    0..20 => {
                        self.lines.clk = true;
                        frame |= u16::from(wires.data) << (step / 2);
                        if step == 19 {
                            self.due = now + HALF / 2;
                        }
                    }
                    20 => {
                        self.lines.data = false;
                        self.due = now + HALF / 2;
                    }
                    21 => self.lines.clk = false,
                    22 => {
                        self.lines.clk = true;
                        self.due = now + HALF / 2;
                    }
                    _ => {
                        self.lines.data = true;
                        self.phase = Phase::Idle;
                        self.due = now + QUIET;
                        let byte = frame as u8;
                        let good = frame >> 9 == 1 && (frame >> 8 & 1 != 0) == odd_parity(byte);
                        return Some(good.then_some(byte));
                    }
                }
                self.phase = Phase::Receive {
                    frame,
                    step: step + 1,
                };
            }
        }
        None
    }
}

/// A key of the scan code set 2: its code, and `0xE000` with the prefix E0.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Key(u16);

/// The keys with names; a letter, a digit or a sign is a key by itself.
const NAMED: [(&str, u16); 73] = [
    ("esc", 0x76),
    ("f1", 0x05),
    ("f2", 0x06),
    ("f3", 0x04),
    ("f4", 0x0C),
    ("f5", 0x03),
    ("f6", 0x0B),
    ("f7", 0x83),
    ("f8", 0x0A),
    ("f9", 0x01),
    ("f10", 0x09),
    ("f11", 0x78),
    ("f12", 0x07),
    ("backspace", 0x66),
    ("tab", 0x0D),
    ("enter", 0x5A),
    ("space", 0x29),
    ("capslock", 0x58),
    ("numlock", 0x77),
    ("scrolllock", 0x7E),
    ("shift", 0x12),
    ("lshift", 0x12),
    ("rshift", 0x59),
    ("ctrl", 0x14),
    ("lctrl", 0x14),
    ("rctrl", 0xE014),
    ("alt", 0x11),
    ("lalt", 0x11),
    ("ralt", 0xE011),
    ("win", 0xE01F),
    ("lwin", 0xE01F),
    ("rwin", 0xE027),
    ("menu", 0xE02F),
    ("insert", 0xE070),
    ("ins", 0xE070),
    ("delete", 0xE071),
    ("del", 0xE071),
    ("home", 0xE06C),
    ("end", 0xE069),
    ("pageup", 0xE07D),
    ("pgup", 0xE07D),
    ("pagedown", 0xE07A),
    ("pgdn", 0xE07A),
    ("up", 0xE075),
    ("down", 0xE072),
    ("left", 0xE06B),
    ("right", 0xE074),
    ("num0", 0x70),
    ("num1", 0x69),
    ("num2", 0x72),
    ("num3", 0x7A),
    ("num4", 0x6B),
    ("num5", 0x73),
    ("num6", 0x74),
    ("num7", 0x6C),
    ("num8", 0x75),
    ("num9", 0x7D),
    ("numdot", 0x71),
    ("numdel", 0x71),
    ("numplus", 0x79),
    ("numminus", 0x7B),
    ("numstar", 0x7C),
    ("numslash", 0xE04A),
    ("numenter", 0xE05A),
    ("plus", 0x55),
    ("minus", 0x4E),
    ("comma", 0x41),
    ("dot", 0x49),
    ("slash", 0x4A),
    ("backslash", 0x5D),
    ("semicolon", 0x4C),
    ("quote", 0x52),
    ("tilde", 0x0E),
];

/// The US layout: a key's sign without and with Shift.
const SIGNS: [(char, char, u16); 48] = [
    ('`', '~', 0x0E),
    ('1', '!', 0x16),
    ('2', '@', 0x1E),
    ('3', '#', 0x26),
    ('4', '$', 0x25),
    ('5', '%', 0x2E),
    ('6', '^', 0x36),
    ('7', '&', 0x3D),
    ('8', '*', 0x3E),
    ('9', '(', 0x46),
    ('0', ')', 0x45),
    ('-', '_', 0x4E),
    ('=', '+', 0x55),
    ('q', 'Q', 0x15),
    ('w', 'W', 0x1D),
    ('e', 'E', 0x24),
    ('r', 'R', 0x2D),
    ('t', 'T', 0x2C),
    ('y', 'Y', 0x35),
    ('u', 'U', 0x3C),
    ('i', 'I', 0x43),
    ('o', 'O', 0x44),
    ('p', 'P', 0x4D),
    ('[', '{', 0x54),
    (']', '}', 0x5B),
    ('\\', '|', 0x5D),
    ('a', 'A', 0x1C),
    ('s', 'S', 0x1B),
    ('d', 'D', 0x23),
    ('f', 'F', 0x2B),
    ('g', 'G', 0x34),
    ('h', 'H', 0x33),
    ('j', 'J', 0x3B),
    ('k', 'K', 0x42),
    ('l', 'L', 0x4B),
    (';', ':', 0x4C),
    ('\'', '"', 0x52),
    ('z', 'Z', 0x1A),
    ('x', 'X', 0x22),
    ('c', 'C', 0x21),
    ('v', 'V', 0x2A),
    ('b', 'B', 0x32),
    ('n', 'N', 0x31),
    ('m', 'M', 0x3A),
    (',', '<', 0x41),
    ('.', '>', 0x49),
    ('/', '?', 0x4A),
    (' ', ' ', 0x29),
];

/// The keyboard page of the HID usage tables: the scan code of each usage from
/// 4 on, then from 0xE0 on.
const USAGES: [u16; 98] = [
    0x1C, 0x32, 0x21, 0x23, 0x24, 0x2B, 0x34, 0x33, 0x43, 0x3B, 0x42, 0x4B, 0x3A, 0x31, 0x44, 0x4D,
    0x15, 0x2D, 0x1B, 0x2C, 0x3C, 0x2A, 0x1D, 0x22, 0x35, 0x1A, 0x16, 0x1E, 0x26, 0x25, 0x2E, 0x36,
    0x3D, 0x3E, 0x46, 0x45, 0x5A, 0x76, 0x66, 0x0D, 0x29, 0x4E, 0x55, 0x54, 0x5B, 0x5D, 0, 0x4C,
    0x52, 0x0E, 0x41, 0x49, 0x4A, 0x58, 0x05, 0x06, 0x04, 0x0C, 0x03, 0x0B, 0x83, 0x0A, 0x01, 0x09,
    0x78, 0x07, 0, 0x7E, 0, 0xE070, 0xE06C, 0xE07D, 0xE071, 0xE069, 0xE07A, 0xE074, 0xE06B, 0xE072,
    0xE075, 0x77, 0xE04A, 0x7C, 0x7B, 0x79, 0xE05A, 0x69, 0x72, 0x7A, 0x6B, 0x73, 0x74, 0x6C, 0x75,
    0x7D, 0x70, 0x71, 0x61, 0xE02F,
];
const MODIFIERS: [u16; 8] = [0x14, 0x12, 0x11, 0xE01F, 0xE014, 0x59, 0xE011, 0xE027];

impl Key {
    /// `F11`, `Win`, `a`, `7`; upper and lower case are the same.
    pub fn named(name: &str) -> Option<Key> {
        let mut chars = name.chars();
        if let (Some(c), None) = (chars.next(), chars.next()) {
            return SIGNS
                .iter()
                .find(|s| s.0 == c.to_ascii_lowercase())
                .map(|s| Key(s.2));
        }
        NAMED
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|&(_, code)| Key(code))
    }

    /// What a USB keyboard calls it: its usage on the keyboard page.
    pub fn usage(self) -> u8 {
        let find = |of: &[u16], first: u8| {
            let at = of.iter().position(|&code| code == self.0);
            at.map(|i| first + i as u8)
        };
        find(&USAGES, 4)
            .or_else(|| find(&MODIFIERS, 0xE0))
            .unwrap_or(0)
    }

    /// The key for `c` with the US layout, and whether Shift belongs to it.
    pub fn typing(c: char) -> Option<(Key, bool)> {
        match c {
            '\r' | '\n' => return Some((Key(0x5A), false)),
            '\t' => return Some((Key(0x0D), false)),
            _ => {}
        }
        SIGNS
            .iter()
            .find(|s| s.0 == c || s.1 == c)
            .map(|s| (Key(s.2), s.0 != c))
    }
}

/// How long a key is down before it repeats, and how often then, in ns.
const REPEAT_DELAY: u64 = 500_000_000;
const REPEAT_PERIOD: u64 = 91_743_000;

/// A keyboard with the scan code set 2.
#[derive(Debug)]
pub struct Keyboard {
    port: Port,
    now: u64,
    /// The self-test has still to be reported.
    starting: bool,
    /// The key that repeats, and when.
    repeats: Option<(Key, u64)>,
    /// The next byte belongs to the last command.
    argument: bool,
}

impl Default for Keyboard {
    fn default() -> Self {
        Self::new()
    }
}

impl Keyboard {
    /// The power comes on at the time 0.
    pub fn new() -> Self {
        Self {
            port: Port::new(),
            now: 0,
            starting: true,
            repeats: None,
            argument: false,
        }
    }

    pub fn lines(&self) -> Lines {
        self.port.lines
    }

    /// The host has got all that there is.
    pub fn is_idle(&self) -> bool {
        self.port.is_idle()
    }

    fn send(&mut self, key: Key, up: bool) {
        if key.0 >> 8 != 0 {
            self.port.to_send.push_back(0xE0);
        }
        if up {
            self.port.to_send.push_back(0xF0);
        }
        self.port.to_send.push_back(key.0 as u8);
    }

    pub fn press(&mut self, key: Key) {
        self.send(key, false);
        self.repeats = Some((key, self.now + REPEAT_DELAY));
    }

    pub fn release(&mut self, key: Key) {
        self.send(key, true);
        self.repeats = self.repeats.filter(|r| r.0 != key);
    }

    /// The levels of the wires at `now`, in ns.
    pub fn tick(&mut self, now: u64, wires: Lines) {
        self.now = now;
        if self.starting && now >= SELF_TEST {
            self.starting = false;
            self.port.to_send.push_back(TEST_PASSED);
        }
        if let Some((key, at)) = self.repeats
            && now >= at
            && self.is_idle()
        {
            self.send(key, false);
            self.repeats = Some((key, now + REPEAT_PERIOD));
        }
        let Some(heard) = self.port.tick(now, wires) else {
            return;
        };
        let answer: &[u8] = match heard {
            _ if std::mem::take(&mut self.argument) => &[ACK],
            Some(0xED | 0xF0 | 0xF3) => {
                self.argument = true;
                &[ACK]
            }
            Some(0xEE) => &[0xEE],
            Some(0xF2) => &[ACK, 0xAB, 0x83],
            Some(0xF4..=0xF6) => &[ACK],
            Some(0xFF) => &[ACK, TEST_PASSED],
            _ => &[RESEND],
        };
        self.port.to_send.extend(answer);
    }
}

/// The buttons of [`Mouse::press`].
pub const LEFT: u8 = 1;
pub const RIGHT: u8 = 2;
pub const MIDDLE: u8 = 4;

/// The most counts that go into one packet. A packet has nine bits for them;
/// a hand gets to about this.
const MOST: i32 = 100;

/// A mouse with a wheel. It says so once the host has asked for 200, 100 and
/// 80 samples a second one after the other, as Microsoft's does; before, it is
/// one with two buttons.
#[derive(Debug)]
pub struct Mouse {
    port: Port,
    starting: bool,
    streaming: bool,
    wheel_told: bool,
    rate: u8,
    /// The last three rates that the host has set.
    rates: [u8; 3],
    resolution: u8,
    /// The command that the next byte belongs to.
    command: Option<u8>,
    /// When the next packet may go.
    due: u64,
    buttons: u8,
    buttons_told: u8,
    moved: [i32; 3],
}

impl Default for Mouse {
    fn default() -> Self {
        Self::new()
    }
}

impl Mouse {
    /// The power comes on at the time 0.
    pub fn new() -> Self {
        Self {
            port: Port::new(),
            starting: true,
            streaming: false,
            wheel_told: false,
            rate: 100,
            rates: [0; 3],
            resolution: 2,
            command: None,
            due: 0,
            buttons: 0,
            buttons_told: 0,
            moved: [0; 3],
        }
    }

    pub fn lines(&self) -> Lines {
        self.port.lines
    }

    /// The host has got all that there is; also if it does not want it.
    pub fn is_idle(&self) -> bool {
        self.port.is_idle()
            && (!self.streaming || self.moved == [0; 3] && self.buttons == self.buttons_told)
    }

    /// Counts to the right and towards the user.
    pub fn move_by(&mut self, x: i32, y: i32) {
        self.moved[0] += x;
        self.moved[1] += y;
    }

    /// Notches of the wheel towards the user.
    pub fn turn(&mut self, notches: i32) {
        self.moved[2] += notches;
    }

    pub fn press(&mut self, buttons: u8) {
        self.buttons |= buttons;
    }

    pub fn release(&mut self, buttons: u8) {
        self.buttons &= !buttons;
    }

    fn take(&mut self, axis: usize, most: i32) -> i32 {
        let part = self.moved[axis].clamp(-most, most);
        self.moved[axis] -= part;
        part
    }

    fn send_packet(&mut self) {
        let x = self.take(0, MOST);
        let y = -self.take(1, MOST);
        let signs = u8::from(x < 0) << 4 | u8::from(y < 0) << 5;
        self.buttons_told = self.buttons;
        self.port
            .to_send
            .extend([self.buttons | 8 | signs, x as u8, y as u8]);
        let z = self.take(2, 7);
        if self.wheel_told {
            self.port.to_send.push_back(z as u8);
        }
    }

    fn defaults(&mut self) {
        self.streaming = false;
        self.rate = 100;
        self.resolution = 2;
        self.moved = [0; 3];
    }

    fn hear(&mut self, byte: Option<u8>) {
        let Some(byte) = byte else {
            self.port.to_send.push_back(RESEND);
            return;
        };
        // What it has not got rid of yet is void
        self.port.to_send.clear();
        self.port.to_send.push_back(ACK);
        match self.command.take() {
            Some(0xF3) => {
                self.rate = byte;
                self.rates = [self.rates[1], self.rates[2], byte];
                self.wheel_told |= self.rates == [200, 100, 80];
                return;
            }
            Some(_) => {
                self.resolution = byte;
                return;
            }
            None => {}
        }
        match byte {
            0xE8 | 0xF3 => self.command = Some(byte),
            0xE9 => {
                let status = u8::from(self.streaming) << 5;
                self.port
                    .to_send
                    .extend([status, self.resolution, self.rate]);
            }
            0xEB => self.send_packet(),
            0xF2 => self
                .port
                .to_send
                .push_back(if self.wheel_told { 3 } else { 0 }),
            0xF4 => self.streaming = true,
            0xF5 | 0xF0 => self.streaming = false,
            0xF6 => self.defaults(),
            0xE6 | 0xE7 | 0xEA => {}
            0xFF => {
                self.defaults();
                self.wheel_told = false;
                self.rates = [0; 3];
                self.port.to_send.extend([TEST_PASSED, 0]);
            }
            _ => {
                self.port.to_send.clear();
                self.port.to_send.push_back(RESEND);
            }
        }
    }

    /// The levels of the wires at `now`, in ns.
    pub fn tick(&mut self, now: u64, wires: Lines) {
        if self.starting && now >= SELF_TEST {
            self.starting = false;
            self.port.to_send.extend([TEST_PASSED, 0]);
        }
        if self.streaming && now >= self.due && self.port.is_idle() && !self.is_idle() {
            self.send_packet();
            self.due = now + 1_000_000_000 / u64::from(self.rate.max(10));
        }
        if let Some(heard) = self.port.tick(now, wires) {
            self.starting = false;
            self.hear(heard);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The host's side of the wires, with steps of a microsecond.
    struct Host {
        now: u64,
        lines: Lines,
        clk: bool,
        frame: u16,
        bits: u8,
        heard: Vec<u8>,
    }

    trait Device {
        fn lines(&self) -> Lines;
        fn tick(&mut self, now: u64, wires: Lines);
    }

    impl Device for Keyboard {
        fn lines(&self) -> Lines {
            self.lines()
        }
        fn tick(&mut self, now: u64, wires: Lines) {
            self.tick(now, wires)
        }
    }

    impl Device for Mouse {
        fn lines(&self) -> Lines {
            self.lines()
        }
        fn tick(&mut self, now: u64, wires: Lines) {
            self.tick(now, wires)
        }
    }

    impl Host {
        fn new() -> Self {
            Self {
                now: 0,
                lines: RELEASED,
                clk: true,
                frame: 0,
                bits: 0,
                heard: Vec::new(),
            }
        }

        fn wires(&self, device: &impl Device) -> Lines {
            Lines {
                clk: self.lines.clk && device.lines().clk,
                data: self.lines.data && device.lines().data,
            }
        }

        fn step(&mut self, device: &mut impl Device) {
            self.now += 1000;
            device.tick(self.now, self.wires(device));
        }

        /// Listens for `us`; what it has heard.
        fn listen(&mut self, device: &mut impl Device, us: u64) -> Vec<u8> {
            for _ in 0..us {
                self.step(device);
                let wires = self.wires(device);
                if self.clk && !wires.clk {
                    self.frame |= u16::from(wires.data) << self.bits;
                    self.bits += 1;
                    if self.bits == 11 {
                        let byte = (self.frame >> 1) as u8;
                        assert_eq!(self.frame & 1, 0);
                        assert_eq!(self.frame >> 9, 2 | u16::from(odd_parity(byte)));
                        self.heard.push(byte);
                        self.bits = 0;
                        self.frame = 0;
                    }
                }
                self.clk = wires.clk;
            }
            std::mem::take(&mut self.heard)
        }

        fn wait(&mut self, device: &mut impl Device, clk: bool) {
            let began = self.now;
            while self.wires(device).clk != clk {
                self.step(device);
                assert!(self.now - began < 15_000_000);
            }
        }

        /// Sends a byte, with a wrong parity bit if `spoilt`.
        fn send(&mut self, device: &mut impl Device, byte: u8, spoilt: bool) {
            self.lines.clk = false;
            (0..100).for_each(|_| self.step(device));
            self.lines = Lines {
                clk: true,
                data: false,
            };
            let frame = u16::from(odd_parity(byte) != spoilt) << 8 | u16::from(byte) | 1 << 9;
            for i in 0..10 {
                self.wait(device, true);
                self.wait(device, false);
                (0..5).for_each(|_| self.step(device));
                self.lines.data = frame >> i & 1 != 0;
            }
            self.wait(device, true);
            self.wait(device, false);
            assert!(!self.wires(device).data, "no acknowledgement");
            self.wait(device, true);
            (0..30).for_each(|_| self.step(device));
            assert!(self.wires(device).data);
            (self.clk, self.bits, self.frame) = (true, 0, 0);
        }

        fn ask(&mut self, device: &mut impl Device, bytes: &[u8]) -> Vec<u8> {
            let mut answer = Vec::new();
            for &byte in bytes {
                self.send(device, byte, false);
                answer.extend(self.listen(device, 6_000));
            }
            answer
        }
    }

    #[test]
    fn usages() {
        for (name, usage) in [
            ("a", 4),
            ("z", 0x1D),
            ("1", 0x1E),
            ("0", 0x27),
            ("Enter", 0x28),
            ("/", 0x38),
            ("F1", 0x3A),
            ("F12", 0x45),
            ("Right", 0x4F),
            ("Up", 0x52),
            ("NumEnter", 0x58),
            ("Num0", 0x62),
            ("Menu", 0x65),
            ("Ctrl", 0xE0),
            ("RWin", 0xE7),
        ] {
            assert_eq!(Key::named(name).unwrap().usage(), usage, "{name}");
        }
        for (name, code) in NAMED {
            assert_ne!(Key(code).usage(), 0, "{name}");
        }
        for (sign, _, code) in SIGNS {
            assert_ne!(Key(code).usage(), 0, "{sign}");
        }
    }

    #[test]
    fn keys_go_down_and_up() {
        let mut host = Host::new();
        let mut keyboard = Keyboard::new();
        assert_eq!(host.listen(&mut keyboard, 510_000), [0xAA]);
        keyboard.press(Key::named("Win").unwrap());
        keyboard.press(Key::named("f11").unwrap());
        assert!(!keyboard.is_idle());
        assert_eq!(host.listen(&mut keyboard, 10_000), [0xE0, 0x1F, 0x78]);
        assert!(keyboard.is_idle());
        keyboard.release(Key::named("F11").unwrap());
        keyboard.release(Key::named("win").unwrap());
        assert_eq!(
            host.listen(&mut keyboard, 1_000_000),
            [0xF0, 0x78, 0xE0, 0xF0, 0x1F]
        );
    }

    #[test]
    fn a_key_repeats_while_it_is_down() {
        let mut host = Host::new();
        let mut keyboard = Keyboard::new();
        host.listen(&mut keyboard, 510_000);
        keyboard.press(Key::named("a").unwrap());
        assert_eq!(host.listen(&mut keyboard, 499_000), [0x1C]);
        assert_eq!(host.listen(&mut keyboard, 190_000), [0x1C; 3]);
        keyboard.release(Key::named("A").unwrap());
        assert_eq!(host.listen(&mut keyboard, 500_000), [0xF0, 0x1C]);
    }

    #[test]
    fn what_is_cut_off_comes_again() {
        let mut host = Host::new();
        let mut keyboard = Keyboard::new();
        host.listen(&mut keyboard, 510_000);
        keyboard.press(Key::named("a").unwrap());
        assert!(host.listen(&mut keyboard, 500).is_empty());
        host.lines.clk = false;
        (0..100).for_each(|_| host.step(&mut keyboard));
        host.lines.clk = true;
        (host.clk, host.bits, host.frame) = (true, 0, 0);
        assert_eq!(host.listen(&mut keyboard, 2_000), [0x1C]);
    }

    #[test]
    fn the_host_s_commands() {
        let mut host = Host::new();
        let mut keyboard = Keyboard::new();
        host.listen(&mut keyboard, 510_000);
        assert_eq!(host.ask(&mut keyboard, &[0xED, 0xFF]), [0xFA, 0xFA]);
        assert_eq!(host.ask(&mut keyboard, &[0xFF]), [0xFA, 0xAA]);
        assert_eq!(host.ask(&mut keyboard, &[0xF2]), [0xFA, 0xAB, 0x83]);
        host.send(&mut keyboard, 0xF2, true);
        assert_eq!(host.listen(&mut keyboard, 3_000), [0xFE]);
    }

    #[test]
    fn names_and_letters() {
        for (name, _) in NAMED {
            assert!(Key::named(name).is_some());
        }
        assert_eq!(Key::named("nokey"), None);
        assert_eq!(Key::typing('A'), Some((Key(0x1C), true)));
        assert_eq!(Key::typing('/'), Some((Key(0x4A), false)));
        assert_eq!(Key::typing(' '), Some((Key(0x29), false)));
        assert_eq!(Key::typing('\r'), Key::named("Enter").map(|k| (k, false)));
        assert_eq!(Key::typing('\u{444}'), None);
    }

    #[test]
    fn a_mouse_with_a_wheel() {
        let mut host = Host::new();
        let mut mouse = Mouse::new();
        assert_eq!(host.listen(&mut mouse, 510_000), [0xAA, 0]);
        mouse.move_by(5, 5);
        assert!(host.listen(&mut mouse, 50_000).is_empty(), "not asked for");
        assert_eq!(host.ask(&mut mouse, &[0xFF]), [0xFA, 0xAA, 0]);
        assert_eq!(host.ask(&mut mouse, &[0xF2]), [0xFA, 0]);
        let knock = [0xF3, 200, 0xF3, 100, 0xF3, 80];
        assert_eq!(host.ask(&mut mouse, &knock), [0xFA; 6]);
        assert_eq!(host.ask(&mut mouse, &[0xF2]), [0xFA, 3]);
        assert_eq!(host.ask(&mut mouse, &[0xF3, 200, 0xE8, 3, 0xE6]), [0xFA; 5]);
        assert_eq!(host.ask(&mut mouse, &[0xF4]), [0xFA]);
        assert!(mouse.is_idle());

        mouse.move_by(150, -3);
        mouse.press(LEFT);
        assert!(!mouse.is_idle());
        assert_eq!(
            host.listen(&mut mouse, 20_000),
            [0x09, 100, 3, 0, 0x09, 50, 0, 0]
        );
        mouse.move_by(-1, 2);
        mouse.turn(-1);
        mouse.release(LEFT);
        assert_eq!(host.listen(&mut mouse, 20_000), [0x38, 0xFF, 0xFE, 0xFF]);
        assert!(mouse.is_idle());
        assert_eq!(host.ask(&mut mouse, &[0xE9]), [0xFA, 0x20, 3, 200]);
    }

    #[test]
    fn a_mouse_that_was_not_asked_for_its_wheel() {
        let mut host = Host::new();
        let mut mouse = Mouse::new();
        host.listen(&mut mouse, 510_000);
        host.ask(&mut mouse, &[0xF4]);
        mouse.press(RIGHT | MIDDLE);
        mouse.turn(3);
        assert_eq!(host.listen(&mut mouse, 20_000), [0x0E, 0, 0]);
        assert!(mouse.is_idle());
    }
}
