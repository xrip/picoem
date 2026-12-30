//! `SCRIPT=FILE`: what a user does, one command a line, one after the other.
//! README.md has the commands.

use picoem_devices::nes_pad;
use picoem_devices::ps2::{Key, LEFT, MIDDLE, RIGHT};
use rp2350_emu::Emulator;

use crate::keys::{Keys, USB, Usb, one_of, text};
use crate::outside::Outside;
use crate::usb::Job;

/// How long a key or a button is down, and then up, in ms.
const TAP: u64 = 50;
/// The same when text is typed.
const TYPING: u64 = 25;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Step {
    Wait(u64),
    Until(Vec<u8>),
    Console(Vec<u8>),
    Down(Key),
    Up(Key),
    Move(i32, i32),
    Wheel(i32),
    ButtonDown(u8),
    ButtonUp(u8),
    Pad(u8),
    Plug(Option<Usb>),
    Disk(Job),
    Noise(usize),
    Picture(String),
}

#[derive(Debug)]
pub struct Script {
    /// With the number of its line.
    steps: Vec<(usize, Step)>,
    next: usize,
    /// The step that is waited for ends then, in ns.
    wake: Option<u64>,
    /// UART output can arrive while an earlier command still waits.
    next_match: usize,
    uart_tail: Vec<u8>,
}

fn key(name: &str) -> Result<Key, String> {
    Key::named(name).ok_or_else(|| format!("{name}: no such key"))
}

fn button(name: &str) -> Result<u8, String> {
    match name.to_ascii_lowercase().as_str() {
        "" | "left" => Ok(LEFT),
        "right" => Ok(RIGHT),
        "middle" => Ok(MIDDLE),
        _ => Err(format!("{name}: left, right or middle")),
    }
}

fn pad(names: &str) -> Result<u8, String> {
    names
        .split('+')
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .try_fold(0, |held, name| {
            nes_pad::BUTTONS
                .iter()
                .position(|b| b.eq_ignore_ascii_case(name))
                .map(|i| held | 1 << i)
                .ok_or_else(|| format!("{name}: one of {:?}", nes_pad::BUTTONS))
        })
}

fn number<T: std::str::FromStr>(value: &str) -> Result<T, String> {
    value
        .parse()
        .map_err(|_| format!("{value:?} is not such a number"))
}

fn typing(text: &[u8]) -> Result<Vec<Step>, String> {
    let shift = key("Shift")?;
    let mut steps = Vec::new();
    for c in String::from_utf8_lossy(text).chars() {
        let (key, shifted) =
            Key::typing(c).ok_or_else(|| format!("{c:?} is on no key of a US keyboard"))?;
        if shifted {
            steps.push(Step::Down(shift));
        }
        steps.extend([Step::Down(key), Step::Wait(TYPING), Step::Up(key)]);
        if shifted {
            steps.push(Step::Up(shift));
        }
        steps.push(Step::Wait(TYPING));
    }
    Ok(steps)
}

/// `read BLOCK COUNT FILE`, `write BLOCK FILE`, `eject`
fn disk(rest: &str) -> Result<Job, String> {
    let words: Vec<_> = rest.splitn(4, ' ').collect();
    match words[..] {
        ["read", first, count, file] => Ok(Job::Read(number(first)?, number(count)?, file.into())),
        ["write", first, ..] => {
            let file = rest.splitn(3, ' ').nth(2).ok_or("disk write BLOCK FILE")?;
            Ok(Job::Write(number(first)?, file.into()))
        }
        ["eject"] => Ok(Job::Eject),
        _ => Err("disk read BLOCK COUNT FILE, write BLOCK FILE or eject".into()),
    }
}

/// The steps of a line. The device they are for has to be there; `plugged`
/// is what the script has put into the USB port last.
fn line(line: &str, keys: &Keys, plugged: Option<Usb>) -> Result<Vec<Step>, String> {
    let (command, rest) = line.split_once(' ').unwrap_or((line, ""));
    let rest = rest.trim();
    let steps = match command {
        "wait" => vec![Step::Wait(number(rest)?)],
        "until" if rest.is_empty() => return Err("until needs nonempty text".into()),
        "until" => vec![Step::Until(text(rest))],
        "console" => vec![Step::Console(text(rest))],
        "type" => typing(&text(rest))?,
        "key" => {
            let held = rest.split('+').map(key).collect::<Result<Vec<_>, _>>()?;
            let down = held.iter().map(|&k| Step::Down(k));
            let up = held.iter().rev().map(|&k| Step::Up(k));
            down.chain([Step::Wait(TAP)])
                .chain(up)
                .chain([Step::Wait(TAP)])
                .collect()
        }
        "press" => vec![Step::Down(key(rest)?)],
        "release" => vec![Step::Up(key(rest)?)],
        "mouse" => {
            let (x, y) = rest.split_once(' ').ok_or("mouse DX DY")?;
            vec![Step::Move(number(x)?, number(y.trim())?)]
        }
        "wheel" => vec![Step::Wheel(number(rest)?)],
        "click" => {
            let b = button(rest)?;
            vec![
                Step::ButtonDown(b),
                Step::Wait(TAP),
                Step::ButtonUp(b),
                Step::Wait(TAP),
            ]
        }
        "hold" => vec![Step::ButtonDown(button(rest)?)],
        "drop" => vec![Step::ButtonUp(button(rest)?)],
        "pad" => vec![Step::Pad(pad(rest)?)],
        "plug" => {
            let what = one_of("plug", rest, &USB)?.ok_or("plug WHAT")?;
            vec![Step::Plug(Some(what))]
        }
        "unplug" => vec![Step::Plug(None)],
        "disk" => vec![Step::Disk(disk(rest)?)],
        "noise" => vec![Step::Noise(number(rest)?)],
        "picture" if !rest.is_empty() => vec![Step::Picture(rest.into())],
        _ => return Err(format!("{command}: no such command")),
    };
    let usb = |what| keys.usb == Some(what) || plugged == Some(what);
    let (key, there) = match steps[0] {
        Step::Wait(_) | Step::Until(_) | Step::Console(_) | Step::Disk(_) => return Ok(steps),
        Step::Plug(Some(Usb::Stick)) => ("STICK=", keys.stick.is_some()),
        Step::Plug(Some(Usb::Acm | Usb::Ch340)) => ("USB_SERIAL=", keys.usb_serial.is_some()),
        Step::Plug(_) => return Ok(steps),
        Step::Noise(_) => ("USB=ACM or CH340", usb(Usb::Acm) || usb(Usb::Ch340)),
        Step::Down(_) | Step::Up(_) => ("KEYBOARD=1", keys.keyboard || usb(Usb::Keyboard)),
        Step::Move(..) | Step::Wheel(_) | Step::ButtonDown(_) | Step::ButtonUp(_) => {
            ("MOUSE=1", keys.mouse || usb(Usb::Mouse))
        }
        Step::Pad(_) => ("PAD=1", keys.pad),
        Step::Picture(_) => ("SCREEN=", keys.screen.is_some()),
    };
    if !there {
        return Err(format!("{command} without {key}"));
    }
    Ok(steps)
}

impl Script {
    /// `name` is the file's, for messages.
    pub fn parse(name: &str, script: &str, keys: &Keys) -> Result<Self, String> {
        let mut steps = Vec::new();
        let mut plugged = None;
        for (i, text) in script.lines().map(str::trim).enumerate() {
            if text.is_empty() || text.starts_with('#') {
                continue;
            }
            let of_line =
                line(text, keys, plugged).map_err(|e| format!("{name}:{}: {e}", i + 1))?;
            if let Step::Plug(what) = of_line[0] {
                plugged = what;
            }
            steps.extend(of_line.into_iter().map(|s| (i + 1, s)));
        }
        Ok(Self {
            steps,
            next: 0,
            wake: None,
            next_match: 0,
            uart_tail: Vec::new(),
        })
    }

    /// The line it is at; `None` at its end.
    pub fn line(&self) -> Option<usize> {
        self.steps.get(self.next).map(|s| s.0)
    }

    fn observe_uart(&mut self, heard: &[u8]) {
        self.uart_tail.extend_from_slice(heard);
        while let Some((_, step)) = self.steps.get(self.next_match) {
            if let Step::Until(text) = step
                && !crate::consume_until(&mut self.uart_tail, text)
            {
                return;
            }
            self.next_match += 1;
        }
        self.uart_tail.clear();
    }

    /// Run ready commands at `now` in nanoseconds.
    pub fn go(
        &mut self,
        now: u64,
        emu: &mut Emulator,
        outside: &mut Outside,
        heard: &[u8],
        typed: &mut Vec<u8>,
    ) -> Result<(), String> {
        if !heard.is_empty() && self.next_match < self.steps.len() {
            self.observe_uart(heard);
        }
        while let Some((_, step)) = self.steps.get(self.next) {
            // What the user does next, the chip has heard of the last
            if !outside.is_idle() {
                return Ok(());
            }
            let keyboard = outside.keyboard.as_mut();
            let mouse = outside.mouse.as_mut();
            match step {
                Step::Wait(ms) => {
                    let deadline = self
                        .wake
                        .get_or_insert_with(|| now.saturating_add(ms.saturating_mul(1_000_000)));
                    if now < *deadline {
                        return Ok(());
                    }
                    self.wake = None;
                }
                Step::Until(_) => {
                    if self.next >= self.next_match {
                        return Ok(());
                    }
                }
                Step::Console(text) => typed.extend(text),
                // The keyboard or the mouse in the USB port, else the other
                Step::Down(key) => match outside.usb.hands(false) {
                    Some(mut hands) => hands.key(*key, true),
                    None => keyboard.into_iter().for_each(|k| k.press(*key)),
                },
                Step::Up(key) => match outside.usb.hands(false) {
                    Some(mut hands) => hands.key(*key, false),
                    None => keyboard.into_iter().for_each(|k| k.release(*key)),
                },
                Step::Move(x, y) => match outside.usb.hands(true) {
                    Some(mut hands) => hands.move_by(*x, *y, 0),
                    None => mouse.into_iter().for_each(|m| m.move_by(*x, *y)),
                },
                Step::Wheel(n) => match outside.usb.hands(true) {
                    Some(mut hands) => hands.move_by(0, 0, -*n),
                    None => mouse.into_iter().for_each(|m| m.turn(*n)),
                },
                Step::ButtonDown(b) => match outside.usb.hands(true) {
                    Some(mut hands) => hands.button(*b, true),
                    None => mouse.into_iter().for_each(|m| m.press(*b)),
                },
                Step::ButtonUp(b) => match outside.usb.hands(true) {
                    Some(mut hands) => hands.button(*b, false),
                    None => mouse.into_iter().for_each(|m| m.release(*b)),
                },
                Step::Plug(what) => outside.usb.plug(*what, emu)?,
                Step::Disk(job) => match outside.usb.desk() {
                    Some(mut desk) => desk.order(job.clone())?,
                    None => return Err("disk without a computer in the USB port".into()),
                },
                Step::Noise(n) => match outside.usb.adapter() {
                    Some(mut adapter) => adapter.noise = *n,
                    None => return Err("noise without a serial adapter".into()),
                },
                Step::Pad(held) => outside.pad.iter_mut().for_each(|p| p.set(*held)),
                Step::Picture(path) => {
                    outside.collect(emu);
                    outside.save_picture(path)?;
                }
            }
            self.next += 1;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(args: &[&str]) -> Keys {
        let args = ["a.uf2"].iter().chain(args).map(|s| s.to_string());
        Keys::parse(&args.collect::<Vec<_>>()).unwrap()
    }

    fn steps(script: &str) -> Result<Vec<(usize, Step)>, String> {
        let keys = keys(&["KEYBOARD=1", "MOUSE=1", "PAD=1", "SCREEN=VGA"]);
        Script::parse("s", script, &keys).map(|s| s.steps)
    }

    #[test]
    fn commands() {
        let k = |name| Key::named(name).unwrap();
        assert_eq!(
            steps("# a comment\n\nwait 20\nkey Win+F11\n").unwrap(),
            [
                (3, Step::Wait(20)),
                (4, Step::Down(k("Win"))),
                (4, Step::Down(k("F11"))),
                (4, Step::Wait(TAP)),
                (4, Step::Up(k("F11"))),
                (4, Step::Up(k("Win"))),
                (4, Step::Wait(TAP)),
            ]
        );
        assert_eq!(steps("type A").unwrap()[0].1, Step::Down(k("Shift")));
        assert_eq!(steps("type a\\r").unwrap().len(), 8);
        assert_eq!(steps("mouse -5 7").unwrap(), [(1, Step::Move(-5, 7))]);
        assert_eq!(steps("click right").unwrap().len(), 4);
        assert_eq!(steps("pad A+right").unwrap(), [(1, Step::Pad(0x81))]);
        assert_eq!(steps("pad").unwrap(), [(1, Step::Pad(0))]);
        assert_eq!(
            steps("plug computer").unwrap(),
            [(1, Step::Plug(Some(Usb::Computer)))]
        );
        assert_eq!(
            steps("disk write 5 a b").unwrap(),
            [(1, Step::Disk(Job::Write(5, "a b".into())))]
        );
        assert_eq!(
            steps("console ls\\r").unwrap(),
            [(1, Step::Console(b"ls\r".into()))]
        );
    }

    #[test]
    fn uart_matches_are_ordered_even_during_a_wait() {
        let keys = keys(&[]);
        let mut script = Script::parse("s", "wait 1\nuntil hello\nuntil hello", &keys).unwrap();
        let mut emu = Emulator::new(Default::default());
        let mut outside = Outside::new(&keys, &mut emu).unwrap();
        let mut input = Vec::new();
        script
            .go(0, &mut emu, &mut outside, b"noise hel", &mut input)
            .unwrap();
        assert_eq!(script.line(), Some(1));
        script
            .go(1_000_000, &mut emu, &mut outside, b"lohe", &mut input)
            .unwrap();
        assert_eq!(script.line(), Some(3));
        script
            .go(1_000_001, &mut emu, &mut outside, b"llo", &mut input)
            .unwrap();
        assert_eq!(script.line(), None);
    }

    #[test]
    fn mistakes_say_where() {
        for bad in [
            "jump",
            "wait x",
            "until",
            "key Hyper",
            "mouse 5",
            "pad C",
            "picture",
            "plug",
            "plug stick",
            "disk read 5",
            "plug acm",
            "noise 1",
        ] {
            let e = steps(&format!("wait 1\n{bad}")).unwrap_err();
            assert!(e.starts_with("s:2: "), "{e}");
        }
        let e = Script::parse("s", "key a", &keys(&[])).unwrap_err();
        assert_eq!(e, "s:1: key without KEYBOARD=1");
    }
}
