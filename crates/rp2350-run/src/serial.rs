//! What is at the other end of a serial line: a program at a TCP port of
//! this computer. `SERIAL=38:PORT` is a line at two of the chip's pins,
//! `USB_SERIAL=PORT` one behind an adapter in the USB port.
//!
//! PORT has the bytes. What else a line has goes to PORT + 1, if somebody
//! listens there: `speed N` when the baud rate changes, and `reset` when the
//! adapter lets go of the module's reset.

use std::collections::VecDeque;
use std::io::{ErrorKind, Read, Write};
use std::net::{Ipv4Addr, TcpStream};

use rp2350_emu::Emulator;

/// An adapter's buffer in each direction.
const BUFFER: usize = 128;
/// So much is taken from the program before it is on the wire.
const AHEAD: usize = 64;

/// The program.
pub struct Far {
    data: TcpStream,
    orders: Option<TcpStream>,
    /// What it has not taken yet.
    unsent: VecDeque<u8>,
    speed: u64,
}

impl Far {
    pub fn open(port: u16) -> Result<Self, String> {
        let at = |port| TcpStream::connect((Ipv4Addr::LOCALHOST, port));
        let data = at(port).map_err(|e| format!("nobody at TCP port {port}: {e}"))?;
        data.set_nonblocking(true)
            .and_then(|()| data.set_nodelay(true))
            .map_err(|e| e.to_string())?;
        Ok(Self {
            data,
            orders: port.checked_add(1).and_then(|p| at(p).ok()),
            unsent: VecDeque::new(),
            speed: 0,
        })
    }

    fn send(&mut self, bytes: &[u8]) {
        self.unsent.extend(bytes);
        while !self.unsent.is_empty() {
            match self.data.write(self.unsent.as_slices().0) {
                Ok(n) if n > 0 => drop(self.unsent.drain(..n)),
                _ => break,
            }
        }
    }

    /// What it has said, `most` bytes at most.
    fn take(&mut self, most: usize) -> Vec<u8> {
        let mut said = vec![0; most];
        loop {
            match self.data.read(&mut said) {
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                n => {
                    said.truncate(n.unwrap_or(0));
                    return said;
                }
            }
        }
    }

    fn order(&mut self, line: &str) {
        if let Some(orders) = &mut self.orders {
            // An error: it listens no more
            let _ = orders.write_all(format!("{line}\n").as_bytes());
        }
    }

    fn speed(&mut self, baud: u64) {
        if baud != 0 && self.speed != baud {
            self.speed = baud;
            self.order(&format!("speed {baud}"));
        }
    }
}

/// A module at two pins: the chip's TX, and RX, the next one.
pub struct Wire {
    far: Far,
    tx: u32,
    /// The UART that can be there.
    pub uart: usize,
}

impl Wire {
    pub fn new(tx: u32, port: u16, emu: &mut Emulator) -> Result<Self, String> {
        let uart = ((tx + 4) / 8 % 2) as usize;
        emu.uart_listen(uart);
        Ok(Self {
            far: Far::open(port)?,
            tx,
            uart,
        })
    }

    /// The firmware has given both pins to the UART.
    fn connected(&self, emu: &mut Emulator) -> bool {
        const IO_BANK0_CTRL: u32 = 0x4002_8004;
        const PADS_BANK0: u32 = 0x4003_8004;
        const ISOLATED: u32 = 1 << 8;
        const INPUT_ON: u32 = 1 << 6;
        let function = if self.tx & 2 != 0 { 11 } else { 2 };
        (self.tx..self.tx + 2).all(|pin| {
            let pad = emu.bus.read32(PADS_BANK0 + 4 * pin, 0);
            emu.bus.read32(IO_BANK0_CTRL + 8 * pin, 0) & 0x1F == function
                && pad & ISOLATED == 0
                && (pin == self.tx || pad & INPUT_ON != 0)
        })
    }

    /// Now and then.
    pub fn exchange(&mut self, emu: &mut Emulator) {
        let sent = emu.uart_take_heard(self.uart);
        let connected = self.connected(emu);
        if connected {
            self.far.speed(emu.uart_baud(self.uart));
            self.far.send(&sent);
        }
        if emu.uart_on_the_line(self.uart) < AHEAD {
            let said = self.far.take(AHEAD);
            // Nobody listens at pins that are something else
            if connected && !said.is_empty() {
                emu.uart_arrive(self.uart, &said);
            }
        }
    }
}

/// An adapter: what is between the USB's side of it and the line's.
pub struct Adapter {
    far: Far,
    pub baud: u64,
    to_host: VecDeque<u8>,
    to_line: VecDeque<u8>,
    /// When the last byte of each direction was over, in ns.
    came: u64,
    went: u64,
    /// RTS without DTR holds the reset of an ESP32.
    held: bool,
    /// Bytes that its buffer had no room for.
    pub lost: usize,
    /// The host's next acknowledgements get lost, so many.
    pub noise: usize,
}

impl Adapter {
    pub fn new(port: u16) -> Result<Self, String> {
        Ok(Self {
            far: Far::open(port)?,
            baud: 9600,
            to_host: VecDeque::new(),
            to_line: VecDeque::new(),
            came: 0,
            went: 0,
            held: false,
            lost: 0,
            noise: 0,
        })
    }

    pub fn input(&mut self, packet: usize) -> Option<Vec<u8>> {
        let n = self.to_host.len().min(packet);
        (n != 0).then(|| self.to_host.drain(..n).collect())
    }

    pub fn output(&mut self, data: &[u8]) -> bool {
        let room = self.to_line.len() + data.len() <= BUFFER;
        if room {
            self.to_line.extend(data);
        }
        room
    }

    pub fn lines(&mut self, dtr: bool, rts: bool) {
        let held = rts && !dtr;
        if self.held && !held {
            self.far.order("reset");
        }
        self.held = held;
    }

    /// The line, until `now`: it goes at its baud rate, whether the host asks
    /// for the bytes or not.
    pub fn exchange(&mut self, now: u64) {
        let byte = 10_000_000_000 / self.baud.max(1);
        self.far.speed(self.baud);
        let went = ((now - self.went) / byte) as usize;
        self.went = now - (now - self.went) % byte;
        let sent: Vec<u8> = self.to_line.drain(..went.min(self.to_line.len())).collect();
        self.far.send(&sent);
        let came = ((now - self.came) / byte) as usize;
        self.came = now - (now - self.came) % byte;
        if came != 0 {
            for byte in self.far.take(came) {
                if self.to_host.len() < BUFFER {
                    self.to_host.push_back(byte);
                } else {
                    self.lost += 1;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    /// Two ports, one after the other.
    fn program() -> (TcpListener, TcpListener, u16) {
        loop {
            let data = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            let port = data.local_addr().unwrap().port();
            if let Some(next) = port.checked_add(1)
                && let Ok(orders) = TcpListener::bind((Ipv4Addr::LOCALHOST, next))
            {
                return (data, orders, port);
            }
        }
    }

    #[test]
    fn an_adapter_goes_at_its_speed() {
        let (data, orders, port) = program();
        let mut adapter = Adapter::new(port).unwrap();
        let mut far = data.accept().unwrap().0;
        let mut told = orders.accept().unwrap().0;
        adapter.baud = 1_000_000; // 10 us a byte
        assert!(adapter.output(b"hello"));
        assert!(!adapter.output(&[0; BUFFER]));
        adapter.exchange(29_000);
        let mut got = [0; 8];
        assert_eq!(far.read(&mut got).unwrap(), 2);
        adapter.exchange(31_000);
        assert_eq!(far.read(&mut got).unwrap(), 1);
        adapter.lines(false, true);
        adapter.lines(false, false);
        let mut line = [0; 20];
        told.read_exact(&mut line).unwrap();
        assert_eq!(&line, b"speed 1000000\nreset\n");
    }

    #[test]
    fn an_adapter_loses_what_the_host_does_not_ask_for() {
        let (data, _orders, port) = program();
        let mut adapter = Adapter::new(port).unwrap();
        let mut far = data.accept().unwrap().0;
        far.write_all(&[5; BUFFER + 3]).unwrap();
        adapter.baud = 1_000_000;
        // The bytes may take a moment from one socket to the other
        for ms in 1..1000 {
            adapter.exchange(ms * 1_000_000);
            if adapter.lost == 3 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert_eq!((adapter.lost, adapter.to_host.len()), (3, BUFFER));
        assert_eq!(adapter.input(32), Some(vec![5; 32]));
    }
}
