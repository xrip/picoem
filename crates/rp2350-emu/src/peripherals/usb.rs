//! RP2350 USB controller (datasheet §12.7): both of its roles, a transaction
//! at a time, with whatever an app has plugged in at the other end.
//!
//! # Address map
//!
//! | Region                | Base         | Size  | Purpose                            |
//! |-----------------------|--------------|-------|------------------------------------|
//! | `USBCTRL_DPRAM_BASE`  | `0x5010_0000`| 4 KB  | Endpoint buffers + buffer-control  |
//! | `USBCTRL_REGS_BASE`   | `0x5011_0000`| 16 KB | MAIN_CTRL / SIE_* / INTR / INTS / … |
//!
//! DPRAM is plain RAM (4096 bytes) that the controller reads and writes as
//! well. The lower `0x000..0x180` is the endpoint-control, buffer-control and
//! setup-packet region. `reset()` zeros only that.
//!
//! # What is plugged in
//!
//! Nothing, until [`crate::Emulator::plug_usb`]: then no status bit is ever
//! set and no interrupt raised, as on a board whose USB port is free. With a
//! [`UsbDevice`] the controller's host role finds it, resets it and carries
//! out the transfers that the firmware starts; with a [`UsbHost`] its device
//! role answers the packets of that host once the pull-up is on.
//!
//! # What is not modelled
//!
//! Electrical things, bus errors, isochronous transfers, remote wake-up, a
//! low-speed device behind a hub, and the PHY's direct registers, which hold
//! what is written. A double-buffered endpoint of the device role goes on with
//! its other buffer after a short packet. Packets take the time they have on a
//! full-speed bus.

use picoem_common::clocks::ClockTree;

use crate::irq::IRQ_USBCTRL_IRQ;

/// USB control-register base — `0x5011_0000` (RP2350 datasheet §Appendix A).
pub const USBCTRL_REGS_BASE: u32 = 0x5011_0000;
/// USB DPRAM base — `0x5010_0000`, 4 KB.
pub const USBCTRL_DPRAM_BASE: u32 = 0x5010_0000;
/// DPRAM size in bytes.
pub const USBCTRL_DPRAM_SIZE: u32 = 0x1000;
/// Buffer-control window cleared on `reset()` (V5 HLD §Component 1).
pub const DPRAM_BUFFER_CONTROL_END: u32 = 0x180;

// --- Register offsets (datasheet §12.7.5 / pico-sdk hardware/regs/usb.h) ---
const ADDR_ENDP: u32 = 0x000;
const ADDR_ENDP15: u32 = 0x03C;
const MAIN_CTRL: u32 = 0x040;
const SOF_WR: u32 = 0x044;
const SOF_RD: u32 = 0x048;
const SIE_CTRL: u32 = 0x04C;
const SIE_STATUS: u32 = 0x050;
const INT_EP_CTRL: u32 = 0x054;
const BUFF_STATUS: u32 = 0x058;
const BUFF_CPU_SHOULD_HANDLE: u32 = 0x05C;
const EP_ABORT: u32 = 0x060;
const EP_ABORT_DONE: u32 = 0x064;
const EP_STALL_ARM: u32 = 0x068;
const NAK_POLL: u32 = 0x06C;
const EP_STATUS_STALL_NAK: u32 = 0x070;
const USB_MUXING: u32 = 0x074;
const USB_PWR: u32 = 0x078;
const USBPHY_DIRECT: u32 = 0x07C;
const USBPHY_DIRECT_OVERRIDE: u32 = 0x080;
const USBPHY_TRIM: u32 = 0x084;
const LINESTATE_TUNING: u32 = 0x088;
const INTR: u32 = 0x08C;
const INTE: u32 = 0x090;
const INTF: u32 = 0x094;
const INTS: u32 = 0x098;

// MAIN_CTRL
const CONTROLLER_EN: u32 = 1 << 0;
const HOST_NDEVICE: u32 = 1 << 1;

// SIE_CTRL
const START_TRANS: u32 = 1 << 0;
const SEND_SETUP: u32 = 1 << 1;
const SEND_DATA: u32 = 1 << 2;
const RECEIVE_DATA: u32 = 1 << 3;
const STOP_TRANS: u32 = 1 << 4;
const SOF_EN: u32 = 1 << 9;
const KEEP_ALIVE_EN: u32 = 1 << 10;
const PULLUP_EN: u32 = 1 << 16;

// SIE_STATUS
const SUSPENDED: u32 = 1 << 4;
const SPEED: u32 = 3 << 8;
const RESUME: u32 = 1 << 11;
const RX_SHORT_PACKET: u32 = 1 << 12;
const CONNECTED: u32 = 1 << 16;
const SETUP_REC: u32 = 1 << 17;
const TRANS_COMPLETE: u32 = 1 << 18;
const BUS_RESET: u32 = 1 << 19;
const RX_TIMEOUT: u32 = 1 << 27;
const NAK_REC: u32 = 1 << 28;
const STALL_REC: u32 = 1 << 29;
const ACK_REC: u32 = 1 << 30;
const DATA_SEQ_ERROR: u32 = 1 << 31;

// NAK_POLL
const STOP_EPX_ON_NAK: u32 = 1 << 26;
const EPX_STOPPED_ON_NAK: u32 = 1 << 27;

// An endpoint's control word in the DPRAM; for endpoint 0 of the device role
// SIE_CTRL has the last three, at the same bits
const EP_ENABLE: u32 = 1 << 31;
const EP_DOUBLE: u32 = 1 << 30;
const EP_INT_PER_BUFFER: u32 = 1 << 29;
const EP_INT_PER_PAIR: u32 = 1 << 28;

// A buffer's control halfword there
const FULL: u16 = 1 << 15;
const LAST: u16 = 1 << 14;
const DATA1: u16 = 1 << 13;
const SEL: u16 = 1 << 12;
const STALL: u16 = 1 << 11;
const AVAILABLE: u16 = 1 << 10;
const LEN: u16 = 0x3FF;

/// A frame, in us.
const FRAME: f64 = 1000.0;
/// The bus has been idle for so long: suspended.
const IDLE: f64 = 3000.0;
/// The pause before a packet that got a NAK is tried again.
const RETRY: f64 = 20.0;
/// From one device's going until the host role sees another: the controller
/// waits for 100 ms and resets the bus for 50 ms.
const SWAP: f64 = 150_000.0;

/// The time of a transaction with `bytes` of data on a full-speed bus: with
/// the token, the handshake, the gaps and some bit stuffing.
fn time_of(bytes: usize) -> f64 {
    (bytes as f64 + 14.0) * 8.0 / 12.0
}

/// What comes back for a packet, or instead of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UsbReply {
    Ack,
    Nak,
    Stall,
    /// The answer to an IN: DATA1 or DATA0, and what it holds. It counts as
    /// acknowledged.
    Data(bool, Vec<u8>),
    /// Nobody has answered.
    Nothing,
}

/// A device at the port, for the controller's host role.
pub trait UsbDevice: Send {
    fn is_low_speed(&self) -> bool;
    /// The bus is reset, or the host has left it: the address is 0 again.
    fn reset(&mut self);
    /// SETUP with its eight bytes; anything but `Ack`: there is no such
    /// address.
    fn setup(&mut self, address: u8, endpoint: u8, request: [u8; 8]) -> UsbReply;
    /// OUT with DATA1 or DATA0.
    fn output(&mut self, address: u8, endpoint: u8, data1: bool, data: &[u8]) -> UsbReply;
    /// IN. Data is given again and again until `taken`.
    fn input(&mut self, address: u8, endpoint: u8) -> UsbReply;
    /// The host has acknowledged the data of the endpoint's last IN: it was
    /// of the DATA0 or DATA1 that the host waited for.
    fn taken(&mut self, endpoint: u8);
}

/// What a host does next on the bus.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UsbPacket {
    /// Nothing for so many us.
    Wait(u32),
    Reset,
    Setup(u8, [u8; 8]),
    /// Address, endpoint, DATA1 or DATA0, data.
    Out(u8, u8, bool, Vec<u8>),
    /// Address, endpoint.
    In(u8, u8),
}

/// A host at the port, for the controller's device role. While it is there
/// the frames start on time.
pub trait UsbHost: Send {
    /// The device has put its pull-up on, or taken it off.
    fn attached(&mut self, there: bool);
    /// Called while a device is there, and again when what it has said is
    /// over.
    fn next(&mut self) -> UsbPacket;
    /// The answer to the last packet but for `Wait` and `Reset`.
    fn reply(&mut self, reply: UsbReply);
}

/// The other end of the cable.
pub enum UsbPlug {
    Device(Box<dyn UsbDevice>),
    Host(Box<dyn UsbHost>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    Off,
    Host,
    Device,
}

/// How a transaction has ended.
enum End {
    /// The buffer is done; it was the last one.
    Done(bool),
    /// The buffer is done, and the device has given less than would fit: the
    /// transfer goes no further, though this was not to be the last one.
    Short,
    /// There is no buffer yet.
    NotReady,
    Nak,
    Stall,
    Timeout,
    WrongData,
}

/// USB controller. See module docs.
pub struct UsbCtrl {
    /// ADDR_ENDP, then those of the host's interrupt endpoints.
    addr_endp: [u32; 16],
    int_ep_ctrl: u32,
    main_ctrl: u32,
    sof_wr: u32,
    sie_ctrl: u32,
    /// Without SPEED and CONNECTED, which are what they are now.
    sie_status: u32,
    /// The buffers that are done and not yet seen by the firmware, the first
    /// first, for each bit of BUFF_STATUS: a double-buffered endpoint can have
    /// two of them.
    done: [Vec<u8>; 32],
    ep_abort: u32,
    ep_abort_done: u32,
    ep_stall_arm: u32,
    nak_poll: u32,
    ep_status_stall_nak: u32,
    usb_muxing: u32,
    usb_pwr: u32,
    usbphy_direct: u32,
    usbphy_direct_override: u32,
    usbphy_trim: u32,
    linestate_tuning: u32,
    inte: u32,
    intf: u32,
    /// Dual-port RAM — 4 KB plain memory at `USBCTRL_DPRAM_BASE`.
    /// Boxed because `[u8; 4096]` is too large for a stack-resident
    /// struct (mirrors `Bus::boot_ram`).
    dpram: Box<[u8; 4096]>,

    /// Something is plugged in, or was: the bus has to be looked at.
    live: bool,
    plug: Option<UsbPlug>,
    role: Role,
    /// Of the device at the port: 0 for none, 1 low, 2 full.
    speed: u32,
    /// SPEED has changed: HOST_CONN_DIS.
    speed_changed: bool,
    /// Until then the host role finds the port empty.
    empty_until: f64,
    /// A frame has begun: HOST_SOF, DEV_SOF.
    frame_begun: bool,
    frame: u32,
    /// The host has reset the bus: its frames go on from then.
    bus_up: bool,
    /// The buffer that is next, for each bit of BUFF_STATUS.
    selected: [u8; 32],
    /// The transfer that START_TRANS has begun goes on.
    running: bool,
    /// The time, that of the next packet, of the next frame, and of the last
    /// sign of the host, in us.
    now: f64,
    packet_at: f64,
    frame_at: f64,
    heard_at: f64,
}

impl UsbCtrl {
    /// Construct a fresh USB controller in post-reset state.
    pub fn new() -> Self {
        Self {
            addr_endp: [0; 16],
            int_ep_ctrl: 0,
            main_ctrl: 0,
            sof_wr: 0,
            sie_ctrl: 0,
            sie_status: 0,
            done: [const { Vec::new() }; 32],
            ep_abort: 0,
            ep_abort_done: 0,
            ep_stall_arm: 0,
            nak_poll: 0,
            ep_status_stall_nak: 0,
            usb_muxing: 0,
            usb_pwr: 0,
            usbphy_direct: 0,
            usbphy_direct_override: 0,
            usbphy_trim: 0,
            linestate_tuning: 0,
            inte: 0,
            intf: 0,
            dpram: Box::new([0u8; 4096]),
            live: false,
            plug: None,
            role: Role::Off,
            speed: 0,
            speed_changed: false,
            empty_until: 0.0,
            frame_begun: false,
            frame: 0,
            bus_up: false,
            selected: [0; 32],
            running: false,
            now: 0.0,
            packet_at: 0.0,
            frame_at: 0.0,
            heard_at: 0.0,
        }
    }

    /// Restore post-reset state. Clears every register and the
    /// `0x000..0x180` DPRAM buffer-control window. The `0x180..0x1000`
    /// data region is left as last-written (V5 HLD §Component 1). What is
    /// plugged in stays so, and sees the port go.
    pub fn reset(&mut self) {
        self.leave();
        let old = std::mem::take(self);
        self.dpram = old.dpram;
        self.dpram[..DPRAM_BUFFER_CONTROL_END as usize].fill(0);
        self.live = old.live;
        self.plug = old.plug;
        self.now = old.now;
        self.frame_at = old.frame_at;
    }

    /// Puts `plug` into the port, or empties it. What was there goes first, and
    /// the host role sees that before it sees a new device.
    pub fn plug(&mut self, plug: Option<UsbPlug>) {
        self.leave();
        self.live = true;
        self.plug = None;
        self.look_at_line();
        self.plug = plug;
        self.bus_up = false;
        self.heard_at = self.now;
        self.role = Role::Off;
        self.look_at_line();
    }

    /// The other end sees that this one is gone.
    fn leave(&mut self) {
        match &mut self.plug {
            Some(UsbPlug::Host(host)) if self.role == Role::Device => host.attached(false),
            Some(UsbPlug::Device(device)) if self.role == Role::Host => device.reset(),
            _ => {}
        }
    }

    /// After anything that changes what the two ends see of each other.
    fn look_at_line(&mut self) {
        if !self.live {
            return;
        }
        let role = match self.main_ctrl & (CONTROLLER_EN | HOST_NDEVICE) {
            CONTROLLER_EN if self.sie_ctrl & PULLUP_EN != 0 => Role::Device,
            0b11 => Role::Host,
            _ => Role::Off,
        };
        if role != self.role {
            self.leave();
            self.role = role;
            if role == Role::Device
                && let Some(UsbPlug::Host(host)) = &mut self.plug
            {
                host.attached(true);
            }
            self.running = false;
            self.bus_up = false;
            self.heard_at = self.now;
            self.packet_at = self.now;
        }
        let speed = match &mut self.plug {
            Some(UsbPlug::Device(device)) if role == Role::Host && self.now >= self.empty_until => {
                if self.speed == 0 {
                    device.reset();
                }
                2 - u32::from(device.is_low_speed())
            }
            _ => 0,
        };
        if speed == 0 && self.speed != 0 {
            self.empty_until = self.now + SWAP;
        }
        self.speed_changed |= speed != self.speed;
        self.speed = speed;
    }

    /// The bit in BUFF_STATUS of the endpoint with the buffer control there.
    fn bit_of(&self, buffers: usize) -> usize {
        let n = (buffers - 0x80) / 4;
        // The host has one for both directions of an interrupt endpoint
        if self.main_ctrl & HOST_NDEVICE != 0 && n > 1 {
            n | usize::from(self.addr_endp[n / 2] >> 25 & 1 != 0)
        } else {
            n
        }
    }

    fn word(&self, offset: usize) -> u32 {
        self.read_dpram(offset as u32, 4)
    }

    fn half(&self, offset: usize) -> u16 {
        self.read_dpram(offset as u32, 2) as u16
    }

    fn set_half(&mut self, offset: usize, value: u16) {
        self.dpram[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
    }

    /// The control halfword of the endpoint's buffer that is next, its number
    /// and where its data is.
    fn next_buffer(&self, control: u32, buffers: usize, bit: usize) -> (usize, u8, usize) {
        let which = if control & EP_DOUBLE != 0 {
            self.selected[bit]
        } else {
            0
        };
        let of_it = usize::from(which);
        let data = (control & 0xFFC0) as usize + 64 * of_it;
        (buffers + 2 * of_it, which, data & 0xFFF)
    }

    /// A buffer has been sent or filled; `over`: the transfer ends with it.
    fn finish(&mut self, at: usize, value: u16, which: u8, control: u32, bit: usize, over: bool) {
        self.set_half(at, value);
        let double = control & EP_DOUBLE != 0;
        // With an interrupt per two buffers the second one raises it. The
        // datasheet does not say what a transfer does that ends with the first
        // one; TinyUSB's host has no other sign of its end
        let of_pair = double && control & EP_INT_PER_PAIR != 0 && (which != 0 || over);
        if control & EP_INT_PER_BUFFER != 0 || of_pair {
            self.done[bit].push(which);
        }
        if double {
            self.selected[bit] = which ^ 1;
        }
    }

    /// One transaction of the host's with the device: `target` is an
    /// ADDR_ENDP, `buffers` where the endpoint's buffer control is.
    fn exchange(
        &mut self,
        target: u32,
        out: bool,
        control: u32,
        buffers: usize,
        bit: usize,
    ) -> End {
        let (at, which, data) = self.next_buffer(control, buffers, bit);
        let buffer = self.half(at);
        if buffer & AVAILABLE == 0 {
            return End::NotReady;
        }
        let (address, endpoint) = (target as u8 & 0x7F, (target >> 16) as u8 & 0xF);
        let len = usize::from(buffer & LEN);
        let Some(UsbPlug::Device(device)) = &mut self.plug else {
            return End::Timeout;
        };
        let reply = if out {
            let sent = &self.dpram[data..(data + len).min(4096)];
            device.output(address, endpoint, buffer & DATA1 != 0, sent)
        } else {
            device.input(address, endpoint)
        };
        let last = buffer & LAST != 0;
        let (value, end) = match reply {
            UsbReply::Ack if out => (buffer & !(AVAILABLE | FULL), End::Done(last)),
            UsbReply::Data(data1, _) if data1 != (buffer & DATA1 != 0) => return End::WrongData,
            UsbReply::Data(_, got) => {
                device.taken(endpoint);
                let got = &got[..got.len().min(len)];
                self.dpram[data..data + got.len()].copy_from_slice(got);
                let short = got.len() < len;
                if short {
                    self.sie_status |= RX_SHORT_PACKET;
                }
                (
                    buffer & (LAST | DATA1) | FULL | got.len() as u16,
                    if short && !last && !got.is_empty() {
                        End::Short
                    } else {
                        End::Done(last || got.is_empty())
                    },
                )
            }
            UsbReply::Nak => return End::Nak,
            UsbReply::Stall => return End::Stall,
            UsbReply::Ack | UsbReply::Nothing => return End::Timeout,
        };
        let over = !matches!(end, End::Done(false));
        self.finish(at, value, which, control, bit, over);
        end
    }

    /// The next packet of the transfer that the firmware has started.
    fn host_packet(&mut self) {
        let target = self.addr_endp[0];
        if self.sie_ctrl & SEND_SETUP != 0 {
            self.running = false;
            let mut request = [0; 8];
            request.copy_from_slice(&self.dpram[..8]);
            let reply = match &mut self.plug {
                Some(UsbPlug::Device(device)) => {
                    device.setup(target as u8 & 0x7F, (target >> 16) as u8 & 0xF, request)
                }
                _ => UsbReply::Nothing,
            };
            self.sie_status |= if reply == UsbReply::Ack {
                ACK_REC | TRANS_COMPLETE
            } else {
                RX_TIMEOUT
            };
            return;
        }
        let out = self.sie_ctrl & RECEIVE_DATA == 0;
        let control = self.word(0x100);
        let len = self.half(0x80) & LEN;
        match self.exchange(target, out, control, 0x80, 0) {
            End::Done(last) => {
                self.packet_at = self.now + time_of(usize::from(len));
                if last {
                    self.running = false;
                    self.sie_status |= TRANS_COMPLETE;
                }
            }
            End::Short => self.running = false,
            End::NotReady => self.packet_at = self.now + 1.0,
            End::Nak => {
                self.sie_status |= NAK_REC;
                self.packet_at = self.now + RETRY;
                if self.nak_poll & STOP_EPX_ON_NAK != 0 {
                    self.running = false;
                    self.nak_poll |= EPX_STOPPED_ON_NAK;
                }
            }
            End::Stall => self.host_error(STALL_REC),
            End::Timeout => self.host_error(RX_TIMEOUT),
            End::WrongData => self.host_error(DATA_SEQ_ERROR),
        }
    }

    fn host_error(&mut self, status: u32) {
        self.running = false;
        self.sie_status |= status;
    }

    /// A frame of the host's: its interrupt endpoints get their turn.
    fn host_frame(&mut self) {
        for n in 1..16 {
            let control = self.word(8 * n);
            // The interval, less one, in frames
            let period = (control >> 16 & 0x3FF) + 1;
            if self.int_ep_ctrl >> n & 1 == 0
                || control & EP_ENABLE == 0
                || !self.frame.is_multiple_of(period)
            {
                continue;
            }
            let target = self.addr_endp[n];
            let out = target >> 25 & 1 != 0;
            let bit = 2 * n + usize::from(out);
            match self.exchange(target, out, control, 0x80 + 8 * n, bit) {
                End::Done(_) | End::Short | End::NotReady | End::Nak => {}
                End::Stall => self.sie_status |= STALL_REC,
                End::Timeout => self.sie_status |= RX_TIMEOUT,
                End::WrongData => self.sie_status |= DATA_SEQ_ERROR,
            }
        }
    }

    /// What the device role says to a packet.
    fn answer(&mut self, packet: UsbPacket) -> UsbReply {
        let (address, endpoint, sent) = match packet {
            UsbPacket::Setup(address, request) => {
                if u32::from(address) != self.addr_endp[0] & 0x7F {
                    return UsbReply::Nothing;
                }
                self.dpram[..8].copy_from_slice(&request);
                self.sie_status |= SETUP_REC;
                self.ep_stall_arm = 0;
                return UsbReply::Ack;
            }
            UsbPacket::Out(address, endpoint, data1, data) => {
                (address, endpoint, Some((data1, data)))
            }
            UsbPacket::In(address, endpoint) => (address, endpoint, None),
            UsbPacket::Wait(_) | UsbPacket::Reset => return UsbReply::Nothing,
        };
        let n = usize::from(endpoint & 0xF);
        let bit = 2 * n + usize::from(sent.is_some());
        let control = match n {
            0 => {
                let of_sie = EP_DOUBLE | EP_INT_PER_BUFFER | EP_INT_PER_PAIR;
                EP_ENABLE | self.sie_ctrl & of_sie | 0x100
            }
            _ => self.word(4 * bit),
        };
        if u32::from(address) != self.addr_endp[0] & 0x7F || control & EP_ENABLE == 0 {
            return UsbReply::Nothing;
        }
        let buffers = 0x80 + 4 * bit;
        if self.half(buffers) & STALL != 0 && (n != 0 || self.ep_stall_arm >> bit & 1 != 0) {
            return UsbReply::Stall;
        }
        let (at, which, data) = self.next_buffer(control, buffers, bit);
        let buffer = self.half(at);
        let ready = buffer & AVAILABLE != 0 && (buffer & FULL != 0) == sent.is_none();
        if !ready || self.ep_abort >> bit & 1 != 0 {
            return UsbReply::Nak;
        }
        let len = usize::from(buffer & LEN);
        let Some((data1, bytes)) = sent else {
            let bytes = self.dpram[data..(data + len).min(4096)].to_vec();
            let over = buffer & LAST != 0;
            self.finish(at, buffer & !(AVAILABLE | FULL), which, control, bit, over);
            return UsbReply::Data(buffer & DATA1 != 0, bytes);
        };
        if data1 != (buffer & DATA1 != 0) {
            // It has got this one before, and only says so
            self.sie_status |= DATA_SEQ_ERROR;
            return UsbReply::Ack;
        }
        let bytes = &bytes[..bytes.len().min(len)];
        self.dpram[data..data + bytes.len()].copy_from_slice(bytes);
        let value = buffer & (LAST | DATA1) | FULL | bytes.len() as u16;
        let short = bytes.len() < len;
        if short {
            self.sie_status |= RX_SHORT_PACKET;
        }
        let over = short || buffer & LAST != 0;
        self.finish(at, value, which, control, bit, over);
        UsbReply::Ack
    }

    /// The next packet that the host at the port has for the device role.
    fn device_packet(&mut self) {
        let Some(UsbPlug::Host(host)) = &mut self.plug else {
            return;
        };
        let packet = host.next();
        let sent = match &packet {
            UsbPacket::Wait(us) => {
                self.packet_at = self.now + f64::from(*us);
                return;
            }
            UsbPacket::Reset => {
                self.sie_status |= BUS_RESET;
                self.addr_endp[0] &= !0x7F;
                self.bus_up = true;
                self.packet_at = self.now + 10.0 * FRAME;
                self.frame_at = self.packet_at;
                self.heard_at = self.packet_at;
                return;
            }
            UsbPacket::Out(_, _, _, data) => data.len(),
            _ => 0,
        };
        let reply = self.answer(packet);
        let bytes = match &reply {
            UsbReply::Data(_, data) => data.len(),
            _ => sent,
        };
        self.packet_at = self.now + time_of(bytes);
        if reply == UsbReply::Nak {
            self.packet_at += RETRY;
        }
        if let Some(UsbPlug::Host(host)) = &mut self.plug {
            host.reply(reply);
        }
    }

    /// The bus, for `sys_clks` more.
    pub fn tick(&mut self, sys_clks: u32, clock_tree: &ClockTree, irqs: &mut u64) {
        if !self.live {
            return;
        }
        self.now += f64::from(sys_clks) * 1e6 / f64::from(clock_tree.sys_clk_hz.max(1));
        let frame = self.now >= self.frame_at;
        if frame {
            self.frame_at = (self.frame_at + FRAME).max(self.now);
        }
        match self.role {
            Role::Off => return,
            Role::Host if self.speed == 0 => self.look_at_line(),
            Role::Host => {
                if frame && self.sie_ctrl & (SOF_EN | KEEP_ALIVE_EN) != 0 {
                    self.frame = (self.frame + 1) & 0x7FF;
                    self.frame_begun = true;
                    self.host_frame();
                }
                if self.running && self.now >= self.packet_at {
                    self.host_packet();
                }
            }
            Role::Device => {
                if frame && self.bus_up {
                    self.frame = (self.frame + 1) & 0x7FF;
                    self.frame_begun = true;
                    self.heard_at = self.now;
                    if self.sie_status & SUSPENDED != 0 {
                        self.sie_status |= RESUME;
                    }
                }
                if self.now - self.heard_at >= IDLE {
                    self.sie_status |= SUSPENDED;
                    self.heard_at = f64::INFINITY;
                }
                if self.now >= self.packet_at {
                    self.device_packet();
                }
            }
        }
        self.route_irq(irqs);
    }

    fn buff_status(&self, of_second: bool) -> u32 {
        let has = |done: &Vec<u8>| match done.first() {
            Some(&which) => !of_second || which != 0,
            None => false,
        };
        (0..32).fold(0, |all, i| all | u32::from(has(&self.done[i])) << i)
    }

    fn intr(&self) -> u32 {
        let host = self.role == Role::Host;
        let of = |status: u32, bit: u32| u32::from(self.sie_status & status != 0) << bit;
        u32::from(self.speed_changed)
            | of(RESUME, if host { 1 } else { 15 })
            | u32::from(self.frame_begun) << if host { 2 } else { 17 }
            | of(TRANS_COMPLETE, 3)
            | u32::from(self.done.iter().any(|d| !d.is_empty())) << 4
            | of(DATA_SEQ_ERROR, 5)
            | of(RX_TIMEOUT, 6)
            | of(STALL_REC, 10)
            | of(BUS_RESET, 12)
            | of(SUSPENDED, 14)
            | of(SETUP_REC, 16)
            | u32::from(self.ep_abort_done != 0) << 18
            | u32::from(self.ep_status_stall_nak != 0) << 19
            | of(RX_SHORT_PACKET, 20)
            | u32::from(self.nak_poll & EPX_STOPPED_ON_NAK != 0) << 23
    }

    fn ints(&self) -> u32 {
        self.intr() & self.inte | self.intf
    }

    fn route_irq(&self, irqs: &mut u64) {
        if self.live && self.ints() != 0 {
            *irqs |= 1 << IRQ_USBCTRL_IRQ;
        }
    }

    /// Read a USB control register by 12-bit offset. SOF_RD takes back the
    /// interrupt of the frame.
    pub fn read32(&mut self, offset: u32) -> u32 {
        match offset {
            ADDR_ENDP..=ADDR_ENDP15 => self.addr_endp[(offset / 4) as usize],
            INT_EP_CTRL => self.int_ep_ctrl,
            MAIN_CTRL => self.main_ctrl,
            SOF_WR => self.sof_wr,
            SOF_RD => {
                self.frame_begun = false;
                self.frame
            }
            SIE_CTRL => self.sie_ctrl,
            SIE_STATUS => {
                let connected = self.role == Role::Device && self.bus_up;
                self.sie_status | self.speed << 8 | if connected { CONNECTED } else { 0 }
            }
            BUFF_STATUS => self.buff_status(false),
            BUFF_CPU_SHOULD_HANDLE => self.buff_status(true),
            EP_ABORT => self.ep_abort,
            EP_ABORT_DONE => self.ep_abort_done,
            EP_STALL_ARM => self.ep_stall_arm,
            NAK_POLL => self.nak_poll,
            EP_STATUS_STALL_NAK => self.ep_status_stall_nak,
            USB_MUXING => self.usb_muxing,
            USB_PWR => self.usb_pwr,
            USBPHY_DIRECT => self.usbphy_direct,
            USBPHY_DIRECT_OVERRIDE => self.usbphy_direct_override,
            USBPHY_TRIM => self.usbphy_trim,
            LINESTATE_TUNING => self.linestate_tuning,
            INTR if self.live => self.intr(),
            INTS if self.live => self.ints(),
            INTE => self.inte,
            INTF => self.intf,
            _ => 0,
        }
    }

    /// Write a USB control register. The bits that writing 1 clears are
    /// cleared through any alias. `irqs` is OR'd with the controller's NVIC bit
    /// when an interrupt is due.
    pub fn write32(&mut self, offset: u32, value: u32, alias: u32, irqs: &mut u64) {
        match offset {
            ADDR_ENDP..=ADDR_ENDP15 => {
                super::apply_alias_rmw(&mut self.addr_endp[(offset / 4) as usize], value, alias)
            }
            INT_EP_CTRL => super::apply_alias_rmw(&mut self.int_ep_ctrl, value, alias),
            MAIN_CTRL => {
                super::apply_alias_rmw(&mut self.main_ctrl, value, alias);
                self.look_at_line();
            }
            SOF_WR => super::apply_alias_rmw(&mut self.sof_wr, value, alias),
            // SOF_RD is read-only on silicon.
            SOF_RD => {}
            SIE_CTRL => {
                super::apply_alias_rmw(&mut self.sie_ctrl, value, alias);
                let now = self.sie_ctrl;
                self.sie_ctrl &= !(START_TRANS | STOP_TRANS);
                if now & STOP_TRANS != 0 {
                    self.running = false;
                } else if now & START_TRANS != 0
                    && now & (SEND_SETUP | SEND_DATA | RECEIVE_DATA) != 0
                    && self.role == Role::Host
                {
                    self.running = true;
                    self.packet_at = self.now + time_of(8);
                }
                self.look_at_line();
            }
            SIE_STATUS => {
                self.sie_status &= !value;
                if value & SPEED != 0 {
                    self.speed_changed = false;
                }
            }
            BUFF_STATUS => {
                for (i, done) in self.done.iter_mut().enumerate() {
                    if value >> i & 1 != 0 && !done.is_empty() {
                        done.remove(0);
                    }
                }
            }
            // Read-only on silicon.
            BUFF_CPU_SHOULD_HANDLE => {}
            EP_ABORT => {
                super::apply_alias_rmw(&mut self.ep_abort, value, alias);
                self.ep_abort_done |= self.ep_abort;
            }
            EP_ABORT_DONE => self.ep_abort_done &= !value,
            EP_STALL_ARM => super::apply_alias_rmw(&mut self.ep_stall_arm, value, alias),
            NAK_POLL => super::apply_alias_rmw(&mut self.nak_poll, value, alias),
            EP_STATUS_STALL_NAK => self.ep_status_stall_nak &= !value,
            USB_MUXING => super::apply_alias_rmw(&mut self.usb_muxing, value, alias),
            USB_PWR => super::apply_alias_rmw(&mut self.usb_pwr, value, alias),
            USBPHY_DIRECT => super::apply_alias_rmw(&mut self.usbphy_direct, value, alias),
            USBPHY_DIRECT_OVERRIDE => {
                super::apply_alias_rmw(&mut self.usbphy_direct_override, value, alias)
            }
            USBPHY_TRIM => super::apply_alias_rmw(&mut self.usbphy_trim, value, alias),
            LINESTATE_TUNING => super::apply_alias_rmw(&mut self.linestate_tuning, value, alias),
            // INTR / INTS: read-only on silicon.
            INTR | INTS => {}
            INTE => super::apply_alias_rmw(&mut self.inte, value, alias),
            INTF => super::apply_alias_rmw(&mut self.intf, value, alias),
            _ => {}
        }
        self.route_irq(irqs);
    }

    /// Read 1, 2, or 4 bytes from DPRAM at byte `offset`. Returns the
    /// value zero-extended into a u32; sub-word reads do not touch
    /// adjacent bytes. Bus alias masking is applied by the caller —
    /// `offset` here is already canonical (`0..0x1000`).
    pub fn read_dpram(&self, offset: u32, size: u8) -> u32 {
        let off = (offset & (USBCTRL_DPRAM_SIZE - 1)) as usize;
        match size {
            1 => self.dpram[off] as u32,
            2 => {
                let lo = self.dpram[off] as u32;
                let hi = self.dpram[off + 1] as u32;
                lo | (hi << 8)
            }
            4 => {
                let b0 = self.dpram[off] as u32;
                let b1 = self.dpram[off + 1] as u32;
                let b2 = self.dpram[off + 2] as u32;
                let b3 = self.dpram[off + 3] as u32;
                b0 | (b1 << 8) | (b2 << 16) | (b3 << 24)
            }
            _ => 0,
        }
    }

    /// Write 1, 2, or 4 bytes into DPRAM at byte `offset`. Plain
    /// last-write-wins; APB-style alias semantics do not apply
    /// (DPRAM is AHB-Lite plain memory). A buffer control with the bit
    /// "reset the buffer selector" makes the endpoint's first buffer the next.
    pub fn write_dpram(&mut self, offset: u32, value: u32, size: u8) {
        let off = (offset & (USBCTRL_DPRAM_SIZE - 1)) as usize;
        match size {
            1 => self.dpram[off] = value as u8,
            2 => {
                self.dpram[off] = value as u8;
                self.dpram[off + 1] = (value >> 8) as u8;
            }
            4 => {
                self.dpram[off] = value as u8;
                self.dpram[off + 1] = (value >> 8) as u8;
                self.dpram[off + 2] = (value >> 16) as u8;
                self.dpram[off + 3] = (value >> 24) as u8;
            }
            _ => {}
        }
        let first = off & !3;
        if (0x80..0x100).contains(&first) && self.half(first) & SEL != 0 {
            self.set_half(first, self.half(first) & !SEL);
            self.selected[self.bit_of(first)] = 0;
        }
    }
}

impl Default for UsbCtrl {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Bus;
    use crate::bus::RESET_USBCTRL;
    use crate::irq::IRQ_USBCTRL_IRQ;

    const RESETS_BASE: u32 = 0x4002_0000;
    const RESETS_CLR: u32 = RESETS_BASE + 0x3000;

    fn release_usbctrl(bus: &mut Bus) {
        // USBCTRL is held in reset post-bootrom; firmware must release
        // it before any register read returns non-zero. Mirrors the
        // `runtime_init_bootrom_reset` step pico-sdk emits.
        bus.write32(RESETS_CLR, 1 << RESET_USBCTRL, 0);
    }

    // --- Module-level (no Bus) -------------------------------------------

    #[test]
    fn default_reads_static_no_device() {
        let mut u = UsbCtrl::new();
        assert_eq!(
            u.read32(SIE_STATUS),
            0,
            "VBUS_DETECTED, CONNECTED, etc all 0"
        );
        assert_eq!(u.read32(BUFF_STATUS), 0);
        assert_eq!(u.read32(INTS), 0);
        assert_eq!(u.read32(INTR), 0);
    }

    #[test]
    fn pico_sdk_init_sequence_no_fault() {
        let mut u = UsbCtrl::new();
        let mut irqs = 0u64;
        // Slim transcription of pico-sdk's `usb_device_init`: program
        // USB_MUXING + USB_PWR, set MAIN_CTRL.CONTROLLER_EN, then
        // SIE_CTRL with PULLUP_EN. Read SIE_STATUS — must report no
        // VBUS, no IRQ.
        u.write32(USB_MUXING, 0x00000009, 0, &mut irqs); // TO_PHY | SOFTCON
        u.write32(USB_PWR, 0x000000A0, 0, &mut irqs); // VBUS_DETECT_OVERRIDE_EN | VBUS_EN_OVERRIDE_EN
        u.write32(MAIN_CTRL, 0x00000001, 0, &mut irqs); // CONTROLLER_EN
        u.write32(SIE_CTRL, 0x00010000, 0, &mut irqs); // PULLUP_EN
        let status = u.read32(SIE_STATUS);
        assert_eq!(status & (1 << 17), 0, "VBUS_DETECTED clear");
        assert_eq!(status & (1 << 16), 0, "CONNECTED clear");
        assert_eq!(status, 0, "every status bit must read 0 on stub");
        assert_eq!(irqs, 0, "init sequence raises no NVIC bit");
    }

    #[test]
    fn sie_status_writes_drop_silently_reads_return_zero() {
        let mut u = UsbCtrl::new();
        let mut irqs = 0u64;
        // The HLD-cited W1C bits (V5 §Component 1): {SUSPENDED=4,
        // RESUME=11, VBUS_DETECTED=17, TRANS_COMPLETE=18, BUS_RESET=19}.
        // For each, writing `1` must leave the register at 0.
        for bit in [4, 11, 17, 18, 19] {
            u.write32(SIE_STATUS, 1u32 << bit, 0, &mut irqs);
            let status = u.read32(SIE_STATUS);
            assert_eq!(
                status & (1u32 << bit),
                0,
                "SIE_STATUS bit {bit} must read 0 after write",
            );
        }
        // A write with all-ones still reads 0 (writes drop silently).
        u.write32(SIE_STATUS, 0xFFFF_FFFF, 0, &mut irqs);
        assert_eq!(u.read32(SIE_STATUS), 0);
        assert_eq!(irqs, 0);
    }

    #[test]
    fn plain_storage_registers_round_trip() {
        let mut u = UsbCtrl::new();
        let mut irqs = 0u64;
        u.write32(MAIN_CTRL, 0x0000_0001, 0, &mut irqs);
        u.write32(SIE_CTRL, 0x4000_0000, 0, &mut irqs);
        u.write32(USB_MUXING, 0xDEAD_BEEF, 0, &mut irqs);
        assert_eq!(u.read32(MAIN_CTRL), 0x0000_0001);
        assert_eq!(u.read32(SIE_CTRL), 0x4000_0000);
        assert_eq!(u.read32(USB_MUXING), 0xDEAD_BEEF);
    }

    #[test]
    fn alias_bitset_works_on_main_ctrl() {
        let mut u = UsbCtrl::new();
        let mut irqs = 0u64;
        u.write32(MAIN_CTRL, 0x1, 2 /* BITSET */, &mut irqs);
        u.write32(MAIN_CTRL, 0x4, 2, &mut irqs);
        assert_eq!(u.read32(MAIN_CTRL), 0x5);
        u.write32(MAIN_CTRL, 0x4, 3 /* BITCLR */, &mut irqs);
        assert_eq!(u.read32(MAIN_CTRL), 0x1);
    }

    #[test]
    fn dpram_word_byte_halfword_round_trip() {
        let mut u = UsbCtrl::new();
        // Word-write at the data region (>= 0x180), then byte/halfword
        // reads should pull the right lanes.
        u.write_dpram(0x200, 0xDEAD_BEEF, 4);
        assert_eq!(u.read_dpram(0x200, 4), 0xDEAD_BEEF);
        assert_eq!(u.read_dpram(0x200, 1), 0xEF);
        assert_eq!(u.read_dpram(0x201, 1), 0xBE);
        assert_eq!(u.read_dpram(0x202, 2), 0xDEAD);

        // Byte writes at scattered offsets, then word read merges them.
        u.write_dpram(0x300, 0x11, 1);
        u.write_dpram(0x301, 0x22, 1);
        u.write_dpram(0x302, 0x33, 1);
        u.write_dpram(0x303, 0x44, 1);
        assert_eq!(u.read_dpram(0x300, 4), 0x4433_2211);

        // Halfword write at 0x400.
        u.write_dpram(0x400, 0xCAFE, 2);
        assert_eq!(u.read_dpram(0x400, 2), 0xCAFE);
        assert_eq!(u.read_dpram(0x400, 1), 0xFE);
        assert_eq!(u.read_dpram(0x401, 1), 0xCA);
    }

    #[test]
    fn reset_clears_buffer_control_region_only() {
        let mut u = UsbCtrl::new();
        // Fill all DPRAM with 0xAA via byte writes.
        for off in 0..USBCTRL_DPRAM_SIZE {
            u.write_dpram(off, 0xAA, 1);
        }
        // Sanity: filled.
        assert_eq!(u.read_dpram(0x000, 1), 0xAA);
        assert_eq!(u.read_dpram(0x180, 1), 0xAA);
        assert_eq!(u.read_dpram(0xFFF, 1), 0xAA);

        // Set a control register so we can prove reset clears it too.
        let mut irqs = 0u64;
        u.write32(MAIN_CTRL, 0x1, 0, &mut irqs);
        assert_eq!(u.read32(MAIN_CTRL), 0x1);

        u.reset();

        // Buffer-control window cleared.
        for off in 0..DPRAM_BUFFER_CONTROL_END {
            assert_eq!(
                u.read_dpram(off, 1),
                0,
                "DPRAM[{off:#X}] must be 0 after reset",
            );
        }
        // Data region preserved.
        for off in DPRAM_BUFFER_CONTROL_END..USBCTRL_DPRAM_SIZE {
            assert_eq!(
                u.read_dpram(off, 1),
                0xAA,
                "DPRAM[{off:#X}] must be 0xAA after reset (data region)",
            );
        }
        // Registers cleared.
        assert_eq!(u.read32(MAIN_CTRL), 0);
    }

    // --- With something at the other end ----------------------------------

    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    const US: u32 = 150;

    fn run(u: &mut UsbCtrl, us: u32) -> bool {
        let tree = ClockTree {
            sys_clk_hz: US * 1_000_000,
            ..ClockTree::default()
        };
        let mut irqs = 0;
        for _ in 0..us {
            u.tick(US, &tree, &mut irqs);
        }
        irqs == 1 << IRQ_USBCTRL_IRQ
    }

    fn write(u: &mut UsbCtrl, offset: u32, value: u32) {
        u.write32(offset, value, 0, &mut 0);
    }

    /// Has ten bytes and then nothing; low speed.
    #[derive(Default)]
    struct TenBytes {
        given: usize,
        data1: bool,
    }

    impl UsbDevice for TenBytes {
        fn is_low_speed(&self) -> bool {
            true
        }
        fn reset(&mut self) {
            self.given = 0;
        }
        fn setup(&mut self, address: u8, _: u8, request: [u8; 8]) -> UsbReply {
            if address == 3 && request == *b"requests" {
                UsbReply::Ack
            } else {
                UsbReply::Nothing
            }
        }
        fn output(&mut self, _: u8, _: u8, _: bool, _: &[u8]) -> UsbReply {
            UsbReply::Stall
        }
        fn input(&mut self, _: u8, _: u8) -> UsbReply {
            if self.given == 10 {
                return UsbReply::Nak;
            }
            let end = (self.given + 8).min(10);
            UsbReply::Data(self.data1, (self.given as u8..end as u8).collect())
        }
        fn taken(&mut self, _: u8) {
            self.given = (self.given + 8).min(10);
            self.data1 = !self.data1;
        }
    }

    fn host_with_ten_bytes() -> UsbCtrl {
        let mut u = UsbCtrl::new();
        u.plug(Some(UsbPlug::Device(Box::new(TenBytes::default()))));
        write(&mut u, MAIN_CTRL, CONTROLLER_EN | HOST_NDEVICE);
        assert_eq!(u.read32(INTR), 1, "HOST_CONN_DIS");
        assert_eq!(u.read32(SIE_STATUS), 1 << 8, "a low-speed device");
        write(&mut u, SIE_STATUS, SPEED);
        assert_eq!(u.read32(INTR), 0);
        write(&mut u, SIE_CTRL, KEEP_ALIVE_EN);
        write(&mut u, ADDR_ENDP, 3);
        u
    }

    #[test]
    fn host_setup_and_double_buffered_in() {
        let mut u = host_with_ten_bytes();
        write(&mut u, INTE, 1 << 3 | 1 << 4 | 1 << 10);
        u.dpram[..8].copy_from_slice(b"requests");
        write(&mut u, SIE_CTRL, KEEP_ALIVE_EN | SEND_SETUP | START_TRANS);
        assert!(run(&mut u, 100));
        assert_ne!(u.read32(SIE_STATUS) & TRANS_COMPLETE, 0);
        write(&mut u, SIE_STATUS, 0xFFFF_FFFF);

        let of = |pid: u16, last: u16| AVAILABLE | 8 | pid | last;
        u.write_dpram(0x100, EP_ENABLE | EP_DOUBLE | EP_INT_PER_BUFFER | 0x180, 4);
        let both = u32::from(of(0, 0) | SEL) | u32::from(of(DATA1, LAST)) << 16;
        u.write_dpram(0x80, both, 4);
        write(&mut u, SIE_CTRL, KEEP_ALIVE_EN | RECEIVE_DATA | START_TRANS);
        run(&mut u, 100);
        // Both are done; the second shows when the first has been seen
        for which in 0..2 {
            assert_eq!(u.read32(BUFF_STATUS), 1);
            assert_eq!(u.read32(BUFF_CPU_SHOULD_HANDLE), which);
            write(&mut u, BUFF_STATUS, 1);
        }
        assert_eq!(u.read32(BUFF_STATUS), 0);
        assert_eq!(u.read_dpram(0x80, 2) as u16, FULL | 8);
        assert_eq!(u.read_dpram(0x82, 2) as u16, FULL | LAST | DATA1 | 2);
        assert_eq!(u.dpram[0x180..0x188], [0, 1, 2, 3, 4, 5, 6, 7]);
        assert_eq!(u.dpram[0x1C0..0x1C2], [8, 9]);
        assert_ne!(u.read32(SIE_STATUS) & TRANS_COMPLETE, 0);

        // A stall ends the transfer
        write(&mut u, SIE_STATUS, 0xFFFF_FFFF);
        u.write_dpram(0x80, u32::from(of(0, LAST) | FULL | SEL), 4);
        write(&mut u, SIE_CTRL, KEEP_ALIVE_EN | SEND_DATA | START_TRANS);
        assert!(run(&mut u, 100));
        assert_ne!(u.read32(SIE_STATUS) & STALL_REC, 0);
        assert!(!u.running);
    }

    /// As TinyUSB 0.18 does it: an interrupt for the two buffers.
    #[test]
    fn host_interrupt_per_two_buffers() {
        let mut u = host_with_ten_bytes();
        u.write_dpram(0x100, EP_ENABLE | EP_DOUBLE | EP_INT_PER_PAIR | 0x180, 4);
        let of = |len: u16, more: u16| u32::from(AVAILABLE | len | more);
        u.write_dpram(0x80, of(8, SEL) | of(2, DATA1 | LAST) << 16, 4);
        write(&mut u, SIE_CTRL, KEEP_ALIVE_EN | RECEIVE_DATA | START_TRANS);
        run(&mut u, 25);
        assert_eq!(u.read_dpram(0x80, 2) as u16, FULL | 8);
        assert_eq!(u.read32(BUFF_STATUS), 0, "one of the two");
        run(&mut u, 100);
        assert_eq!(u.read32(BUFF_STATUS), 1);
        write(&mut u, BUFF_STATUS, 1);
        assert_eq!(u.read32(BUFF_STATUS), 0);
        assert_eq!(u.read32(SIE_STATUS) & RX_SHORT_PACKET, 0);
    }

    #[test]
    fn a_short_packet_ends_the_hosts_transfer() {
        for int in [EP_INT_PER_BUFFER, EP_INT_PER_PAIR] {
            let mut u = host_with_ten_bytes();
            write(&mut u, INTE, 1 << 20);
            u.write_dpram(0x100, EP_ENABLE | EP_DOUBLE | int | 0x180, 4);
            let of = |more: u16| u32::from(AVAILABLE | 64 | more);
            u.write_dpram(0x80, of(SEL) | of(DATA1 | LAST) << 16, 4);
            write(&mut u, SIE_CTRL, KEEP_ALIVE_EN | RECEIVE_DATA | START_TRANS);
            assert!(run(&mut u, 200));
            assert!(!u.running);
            assert_eq!(u.read32(BUFF_STATUS), 1);
            assert_eq!(u.read32(BUFF_CPU_SHOULD_HANDLE), 0);
            assert_eq!(u.read_dpram(0x80, 2) as u16, FULL | 8);
            assert_eq!(u.read_dpram(0x82, 2) as u16, AVAILABLE | 64 | DATA1 | LAST);
            let status = u.read32(SIE_STATUS);
            assert_eq!(status & (RX_SHORT_PACKET | NAK_REC), RX_SHORT_PACKET);
            assert_eq!(status & TRANS_COMPLETE, 0, "for LAST and for no data only");
        }
    }

    #[test]
    fn host_sees_one_device_go_before_the_next_comes() {
        let mut u = host_with_ten_bytes();
        u.plug(Some(UsbPlug::Device(Box::new(TenBytes::default()))));
        assert_eq!(u.read32(INTR) & 1, 1);
        assert_eq!(u.read32(SIE_STATUS) & SPEED, 0);
        write(&mut u, SIE_STATUS, SPEED);
        run(&mut u, 149_000);
        assert_eq!(u.read32(INTR) & 1, 0);
        run(&mut u, 2000);
        assert_eq!(u.read32(INTR) & 1, 1);
        assert_eq!(u.read32(SIE_STATUS) & SPEED, 1 << 8);
    }

    #[test]
    fn host_polls_interrupt_endpoints_by_itself() {
        let mut u = host_with_ten_bytes();
        // Every fourth frame, endpoint 1 of device 3
        u.write_dpram(8, EP_ENABLE | EP_INT_PER_BUFFER | 3 << 16 | 0x200, 4);
        write(&mut u, 4, 1 << 16 | 3);
        u.write_dpram(0x88, u32::from(AVAILABLE | LAST | SEL | DATA1 | 8), 4);
        run(&mut u, 5000);
        assert_eq!(u.read32(BUFF_STATUS), 0, "it is not on");
        write(&mut u, INT_EP_CTRL, 2);
        run(&mut u, 5000);
        assert_eq!(u.read32(BUFF_STATUS), 0, "DATA0 is not what it waits for");
        assert_ne!(u.read32(SIE_STATUS) & DATA_SEQ_ERROR, 0);
        u.write_dpram(0x88, u32::from(AVAILABLE | LAST | SEL | 8), 4);
        run(&mut u, 5000);
        assert_eq!(u.read32(BUFF_STATUS), 4);
        assert_eq!(u.dpram[0x200..0x208], [0, 1, 2, 3, 4, 5, 6, 7]);
        // The device goes
        write(&mut u, SIE_STATUS, 0xFFFF_FFFF);
        u.plug(None);
        assert_eq!(u.read32(INTR) & 1, 1);
        assert_eq!(u.read32(SIE_STATUS) & SPEED, 0);
    }

    #[test]
    fn host_stops_on_nak_if_told_to() {
        let mut u = host_with_ten_bytes();
        u.write_dpram(0x100, EP_ENABLE | EP_INT_PER_BUFFER | 0x180, 4);
        for pid in [0, DATA1, 0] {
            u.write_dpram(0x80, u32::from(AVAILABLE | LAST | SEL | pid | 8), 4);
            write(&mut u, SIE_CTRL, RECEIVE_DATA | START_TRANS);
            run(&mut u, 100);
        }
        assert!(u.running, "the device has nothing more: tried again");
        write(&mut u, NAK_POLL, STOP_EPX_ON_NAK);
        run(&mut u, 100);
        assert!(!u.running);
        assert_eq!(u.read32(INTR) >> 23 & 1, 1);
        u.write32(NAK_POLL, EPX_STOPPED_ON_NAK, 3, &mut 0);
        assert_eq!(u.read32(INTR) >> 23 & 1, 0);
    }

    #[derive(Default)]
    struct Script {
        packets: VecDeque<UsbPacket>,
        replies: Vec<UsbReply>,
        there: Vec<bool>,
    }

    struct Scripted(Arc<Mutex<Script>>);

    impl UsbHost for Scripted {
        fn attached(&mut self, there: bool) {
            self.0.lock().unwrap().there.push(there);
        }
        fn next(&mut self) -> UsbPacket {
            let next = self.0.lock().unwrap().packets.pop_front();
            next.unwrap_or(UsbPacket::Wait(100))
        }
        fn reply(&mut self, reply: UsbReply) {
            self.0.lock().unwrap().replies.push(reply);
        }
    }

    #[test]
    fn device_answers_the_host() {
        let script = Arc::new(Mutex::new(Script::default()));
        let mut u = UsbCtrl::new();
        u.plug(Some(UsbPlug::Host(Box::new(Scripted(script.clone())))));
        write(&mut u, MAIN_CTRL, CONTROLLER_EN);
        write(&mut u, SIE_CTRL, EP_INT_PER_BUFFER);
        assert!(script.lock().unwrap().there.is_empty(), "no pull-up yet");
        write(&mut u, SIE_CTRL, EP_INT_PER_BUFFER | PULLUP_EN);
        assert_eq!(script.lock().unwrap().there, [true]);
        write(&mut u, INTE, 1 << 12);
        script.lock().unwrap().packets.push_back(UsbPacket::Reset);
        assert!(run(&mut u, 10));
        write(&mut u, ADDR_ENDP, 9);
        write(&mut u, SIE_STATUS, 0xFFFF_FFFF);
        // IN of endpoint 0: two packets; OUT of endpoint 2: one, sent twice
        u.dpram[0x100..0x103].copy_from_slice(b"abc");
        let ready = AVAILABLE | FULL | LAST | DATA1 | 3;
        u.write_dpram(0x80, u32::from(ready), 4);
        u.write_dpram(8 * 2 + 4, EP_ENABLE | EP_INT_PER_BUFFER | 0x400, 4);
        u.write_dpram(0x80 + 8 * 2 + 4, u32::from(AVAILABLE | 64), 4);
        let again = UsbPacket::Out(9, 2, false, b"sent".to_vec());
        script.lock().unwrap().packets.extend([
            UsbPacket::Setup(8, [0; 8]),
            UsbPacket::Setup(9, *b"requests"),
            UsbPacket::In(9, 0),
            UsbPacket::In(9, 0),
            UsbPacket::In(9, 1),
            again.clone(),
            again.clone(),
        ]);
        run(&mut u, 11_000);
        assert_eq!(u.dpram[..8], *b"requests");
        assert_eq!(u.read32(BUFF_STATUS), 1 | 1 << 5);
        assert_eq!(u.dpram[0x400..0x404], *b"sent");
        // The next buffer waits for DATA1: the same packet again is dropped
        u.write_dpram(0x94, u32::from(AVAILABLE | DATA1 | 64), 4);
        run(&mut u, 100);
        script.lock().unwrap().packets.push_back(again);
        run(&mut u, 100);
        assert_eq!(u.read_dpram(0x94, 2) as u16 & FULL, 0);
        assert_ne!(u.read32(SIE_STATUS) & DATA_SEQ_ERROR, 0);
        use UsbReply::{Ack, Data, Nak, Nothing};
        assert_eq!(
            script.lock().unwrap().replies,
            [
                Nothing,
                Ack,
                Data(true, b"abc".to_vec()),
                Nak,
                Nothing,
                Ack,
                Nak,
                Ack
            ]
        );
        // The host goes: after 3 ms without a frame the bus is suspended
        assert_eq!(u.read32(SIE_STATUS) & SUSPENDED, 0);
        u.plug(None);
        run(&mut u, 3100);
        assert_ne!(u.read32(SIE_STATUS) & SUSPENDED, 0);
        assert_eq!(script.lock().unwrap().there, [true, false]);
    }

    /// As TinyUSB 0.18 does it with an IN of more than 64 bytes; and endpoint 0
    /// with SIE_CTRL's bits.
    #[test]
    fn device_interrupt_per_two_buffers() {
        for endpoint in [0, 1] {
            let script = Arc::new(Mutex::new(Script::default()));
            let mut u = UsbCtrl::new();
            u.plug(Some(UsbPlug::Host(Box::new(Scripted(script.clone())))));
            write(&mut u, MAIN_CTRL, CONTROLLER_EN);
            let how = EP_DOUBLE | EP_INT_PER_PAIR;
            write(&mut u, SIE_CTRL, PULLUP_EN | how);
            u.write_dpram(8, EP_ENABLE | how | 0x100, 4);
            u.dpram[0x100..0x140].fill(1);
            u.dpram[0x140..0x180].fill(2);
            let of = |more: u16| u32::from(AVAILABLE | FULL | 64 | more);
            let buffers = 0x80 + 8 * u32::from(endpoint);
            u.write_dpram(buffers, of(SEL) | of(DATA1 | LAST) << 16, 4);
            let bit = 1 << (2 * endpoint);
            for status in [0, bit] {
                let packet = UsbPacket::In(0, endpoint);
                script.lock().unwrap().packets.push_back(packet);
                run(&mut u, 500);
                assert_eq!(u.read32(BUFF_STATUS), status);
            }
            assert_eq!(
                script.lock().unwrap().replies,
                [
                    UsbReply::Data(false, vec![1; 64]),
                    UsbReply::Data(true, vec![2; 64])
                ]
            );
        }
    }

    // --- Bus-level integration -------------------------------------------

    #[test]
    fn bus_routes_main_ctrl_round_trip_at_canonical_alias() {
        let mut bus = Bus::new();
        release_usbctrl(&mut bus);
        bus.write32(USBCTRL_REGS_BASE + MAIN_CTRL, 0x0000_0001, 0);
        assert_eq!(bus.read32(USBCTRL_REGS_BASE + MAIN_CTRL, 0), 0x0000_0001);
    }

    #[test]
    fn bus_routes_sie_status_w1c_via_bitset_alias() {
        let mut bus = Bus::new();
        release_usbctrl(&mut bus);
        // Write SIE_STATUS via APB BITSET alias (+0x2000). Stub still
        // reads 0.
        bus.write32(
            USBCTRL_REGS_BASE + SIE_STATUS + 0x2000,
            (1 << 19) | (1 << 18),
            0,
        );
        assert_eq!(bus.read32(USBCTRL_REGS_BASE + SIE_STATUS, 0), 0);
    }

    #[test]
    fn bus_dpram_word_round_trip() {
        let mut bus = Bus::new();
        release_usbctrl(&mut bus);
        bus.write32(USBCTRL_DPRAM_BASE + 0x200, 0xDEAD_BEEF, 0);
        assert_eq!(bus.read32(USBCTRL_DPRAM_BASE + 0x200, 0), 0xDEAD_BEEF);
    }

    #[test]
    fn bus_dpram_byte_halfword_round_trip() {
        let mut bus = Bus::new();
        release_usbctrl(&mut bus);
        bus.write8(USBCTRL_DPRAM_BASE + 0x300, 0x11, 0);
        bus.write8(USBCTRL_DPRAM_BASE + 0x301, 0x22, 0);
        bus.write16(USBCTRL_DPRAM_BASE + 0x302, 0x4433, 0);
        assert_eq!(bus.read32(USBCTRL_DPRAM_BASE + 0x300, 0), 0x4433_2211);
        assert_eq!(bus.read16(USBCTRL_DPRAM_BASE + 0x300, 0), 0x2211);
        assert_eq!(bus.read8(USBCTRL_DPRAM_BASE + 0x303, 0), 0x44);
    }

    #[test]
    fn bus_reads_zero_while_held_in_reset() {
        let mut bus = Bus::new();
        // Don't release USBCTRL; reads must return 0.
        bus.write32(USBCTRL_REGS_BASE + MAIN_CTRL, 0x1, 0);
        assert_eq!(
            bus.read32(USBCTRL_REGS_BASE + MAIN_CTRL, 0),
            0,
            "writes dropped + reads return 0 while USBCTRL held in reset",
        );
    }

    /// Emulator-level: run the pico-sdk init sequence through the
    /// real `Bus`, assert NVIC line 14 (IRQ_USBCTRL_IRQ) is never
    /// pending on either core. Stub never raises, so this is the
    /// invariant we lock in.
    #[test]
    fn usb_irq_stays_low_through_full_init() {
        use crate::{Config, Emulator};
        let mut emu = Emulator::new(Config::default());
        emu.bus.write32(RESETS_CLR, 1 << RESET_USBCTRL, 0);
        emu.bus.write32(USBCTRL_REGS_BASE + USB_MUXING, 0x9, 0);
        emu.bus.write32(USBCTRL_REGS_BASE + USB_PWR, 0xA0, 0);
        emu.bus.write32(USBCTRL_REGS_BASE + MAIN_CTRL, 0x1, 0);
        emu.bus.write32(USBCTRL_REGS_BASE + SIE_CTRL, 0x10000, 0);
        // Read SIE_STATUS via the bus to give the stub a chance to
        // mistakenly raise — it must not.
        let _ = emu.bus.read32(USBCTRL_REGS_BASE + SIE_STATUS, 0);
        let _ = emu.bus.read32(USBCTRL_REGS_BASE + SIE_STATUS, 0);
        for core in 0..2usize {
            let pending = emu.bus.atomics.irq_pending_load(core);
            assert_eq!(
                pending & (1u64 << IRQ_USBCTRL_IRQ),
                0,
                "core {core}: USB IRQ must stay low through init (irq_pending = {pending:#X})",
            );
        }
    }
}
