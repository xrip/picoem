//! What the keys plug into the board beside the memories: a monitor, a
//! listener at the sound, a keyboard, a mouse, a pad, the USB port and a serial
//! line. The pins are the Murmulator 2.0's.

use std::collections::VecDeque;
use std::path::Path;

use picoem_devices::i2s_capture::{I2sCapture, write_wav};
use picoem_devices::monitor::Dot;
use picoem_devices::ps2::Lines;
use picoem_devices::{Keyboard, Link, Monitor, Mouse, NesPad, Picture};
use rp2350_emu::{Emulator, HstxSent};

use crate::keys::{Keys, Screen, Sound};
use crate::serial::Wire;
use crate::usb::Port;

/// CLK; DATA is the next one.
const KEYBOARD_CLK: u32 = 2;
const MOUSE_CLK: u32 = 0;
const PAD_CLK: u32 = 20;
const PAD_LATCH: u32 = 21;
const PAD_DATA: u32 = 26;
const I2S_DATA: u8 = 9;
const I2S_BCLK: u8 = 10;
const I2S_LRCLK: u8 = 11;
/// GPIO 10 is its output A and the right channel, 11 is B and the left.
const PWM_SLICE: usize = 5;
/// The low-pass filters behind these two and the beeper's pin, 9, are
/// stronger than a pad's pull-up.
const PWM_PINS: u64 = 7 << 9;
/// The colours' resistor ladders, 470 and 1000 ohms to the monitor's 75.
const VGA_COLOURS: u64 = 0x3F << 12;

/// The screen's last words, enough for two pictures of any mode.
const KEPT_WORDS: usize = 4_000_000;

struct MonitorInput {
    link: Link,
    sent: VecDeque<HstxSent>,
    words: usize,
}

impl MonitorInput {
    fn keep(&mut self, sent: Vec<HstxSent>) {
        self.words += sent.iter().map(|s| s.words.len()).sum::<usize>();
        self.sent.extend(sent);
        while let Some(first) = self.sent.front()
            && self.words - first.words.len() >= KEPT_WORDS
        {
            self.words -= first.words.len();
            self.sent.pop_front();
        }
    }

    /// The last whole picture; empty if there is none.
    fn picture(&self) -> Picture {
        let mut monitor = Monitor::new();
        // Most of a picture is the same few words again and again
        let mut known = vec![(0, Dot::Noise); 4096];
        let mut wiring = None;
        for part in &self.sent {
            if wiring != Some(part.wiring) {
                wiring = Some(part.wiring);
                known.fill((0, self.link.dot(part.wiring.pins(0))));
            }
            for &word in &part.words {
                let slot = &mut known[(word.wrapping_mul(0x9E37_79B1) >> 20) as usize];
                if slot.0 != word {
                    *slot = (word, self.link.dot(part.wiring.pins(word)));
                }
                monitor.push(slot.1);
            }
        }
        monitor.picture().clone()
    }
}

enum Listener {
    Pwm {
        frames: Vec<(i16, i16)>,
        rate: f64,
    },
    I2s {
        capture: I2sCapture,
        /// When the last frame came, in ns.
        last: u64,
        /// The time between frames, and how often it was counted.
        time: u64,
        count: u64,
    },
}

/// Two frames of sound that is on are never so far apart, in ns.
const PAUSE: u64 = 1_000_000;

/// All of it, in the order of the pins' owners.
pub struct Outside {
    monitor: Option<MonitorInput>,
    listener: Option<Listener>,
    pub keyboard: Option<Keyboard>,
    pub mouse: Option<Mouse>,
    pub pad: Option<NesPad>,
    pub usb: Port,
    pub serial: Option<Wire>,
    now: u64,
    /// Pins that are held low all the time.
    low: u64,
    /// One of them has to look at the pins in each step.
    busy: bool,
}

impl Outside {
    pub fn new(keys: &Keys, emu: &mut Emulator) -> Result<Self, String> {
        let monitor = keys.screen.map(|screen| MonitorInput {
            link: match screen {
                Screen::Hdmi => Link::Dvi,
                Screen::Vga => Link::Vga,
            },
            sent: VecDeque::new(),
            words: 0,
        });
        if monitor.is_some() {
            emu.hstx_listen();
        }
        let listener = keys.sound.map(|sound| match sound {
            Sound::Pwm => {
                emu.pwm_listen(PWM_SLICE);
                Listener::Pwm {
                    frames: Vec::new(),
                    rate: 0.0,
                }
            }
            Sound::I2s => Listener::I2s {
                capture: I2sCapture::new(emu.sys_clk_hz(), I2S_BCLK, I2S_LRCLK, I2S_DATA),
                last: 0,
                time: 0,
                count: 0,
            },
        });
        let mut low = 0;
        if keys.screen == Some(Screen::Vga) {
            low |= VGA_COLOURS;
        }
        if keys.sound == Some(Sound::Pwm) {
            low |= PWM_PINS;
        }
        emu.gpio_wire(low, 0);
        Ok(Self {
            monitor,
            listener,
            keyboard: keys.keyboard.then(Keyboard::new),
            mouse: keys.mouse.then(Mouse::new),
            pad: keys.pad.then(NesPad::new),
            usb: Port::new(keys.usb, keys.stick.clone(), keys.usb_serial, emu)?,
            serial: match keys.serial {
                Some((tx, port)) => Some(Wire::new(tx, port, emu)?),
                None => None,
            },
            now: 0,
            low,
            busy: keys.keyboard || keys.mouse || keys.pad || keys.sound == Some(Sound::I2s),
        })
    }

    /// After each step of the emulator, at `now` in ns.
    #[inline]
    pub fn step(&mut self, emu: &mut Emulator, now: u64) {
        self.now = now;
        if self.busy {
            self.wires(emu, now);
        }
    }

    fn wires(&mut self, emu: &mut Emulator, now: u64) {
        let pins = emu.gpio_read_all();
        let level = |pin: u32| pins >> pin & 1 != 0;
        if let Some(Listener::I2s {
            capture,
            last,
            time,
            count,
        }) = &mut self.listener
        {
            let frames = capture.frames().len();
            capture.tick(pins as u32, emu.cycles());
            if capture.frames().len() != frames {
                if now - *last < PAUSE {
                    *time += now - *last;
                    *count += 1;
                }
                *last = now;
            }
        }
        let mut wired = self.low;
        let mut high = 0;
        let at = |clk| Lines {
            clk: level(clk),
            data: level(clk + 1),
        };
        let mut hold = |clk: u32, lines: Lines| {
            wired |= 3 << clk;
            high |= (u64::from(lines.clk) | u64::from(lines.data) << 1) << clk;
        };
        if let Some(keyboard) = &mut self.keyboard {
            keyboard.tick(now, at(KEYBOARD_CLK));
            hold(KEYBOARD_CLK, keyboard.lines());
        }
        if let Some(mouse) = &mut self.mouse {
            mouse.tick(now, at(MOUSE_CLK));
            hold(MOUSE_CLK, mouse.lines());
        }
        if let Some(pad) = &mut self.pad {
            wired |= 1 << PAD_DATA;
            high |= u64::from(pad.tick(level(PAD_LATCH), level(PAD_CLK))) << PAD_DATA;
        }
        emu.gpio_wire(wired, high);
    }

    /// Now and then: takes what the chip has sent.
    pub fn collect(&mut self, emu: &mut Emulator) {
        if let Some(wire) = &mut self.serial {
            wire.exchange(emu);
        }
        if let Some(mut adapter) = self.usb.adapter() {
            adapter.exchange(self.now);
        }
        if let Some(monitor) = &mut self.monitor {
            monitor.keep(emu.hstx_take_sent());
        }
        if let Some(Listener::Pwm { frames, rate }) = &mut self.listener {
            let heard = emu.pwm_take_heard(PWM_SLICE);
            if !heard.is_empty() {
                let (counts, periods) = emu.pwm_period(PWM_SLICE);
                let sample = |level: u16| {
                    ((u32::from(level) * 0x1_0000 / counts) as i32 - 0x8000).min(0x7FFF) as i16
                };
                frames.extend(heard.iter().map(|&[a, b]| (sample(b), sample(a))));
                *rate = periods;
            }
        }
    }

    /// The keyboard, the mouse, the pad and the USB port have told the chip all.
    pub fn is_idle(&self) -> bool {
        self.keyboard.as_ref().is_none_or(Keyboard::is_idle)
            && self.mouse.as_ref().is_none_or(Mouse::is_idle)
            && self.usb.is_idle()
    }

    /// The screen into a PNG file; `Err` too if there is no picture.
    pub fn save_picture(&self, path: &str) -> Result<(), String> {
        let picture = self.monitor.as_ref().map(MonitorInput::picture);
        let Some(picture) = picture.filter(|p| p.width != 0) else {
            return Err(format!("{path}: no picture on the screen"));
        };
        crate::png::encode(&picture)
            .and_then(|file| std::fs::write(path, file))
            .map_err(|e| format!("{path}: {e}"))
    }

    /// The sound into a WAV file; `Err` too if there was none.
    pub fn save_sound(&self, path: &str) -> Result<(), String> {
        let (frames, rate) = match &self.listener {
            Some(Listener::Pwm { frames, rate }) => (&frames[..], *rate),
            Some(Listener::I2s {
                capture,
                time,
                count,
                ..
            }) => (capture.frames(), *count as f64 * 1e9 / *time as f64),
            None => (&[][..], 0.0),
        };
        if frames.len() < 2 {
            return Err(format!("{path}: no sound"));
        }
        write_wav(Path::new(path), rate.round() as u32, frames).map_err(|e| format!("{path}: {e}"))
    }
}
