//! The command line: an image and KEY=VALUE. Everything outside the chip is
//! off if its key is not given, or 0.

pub const USAGE: &str = "usage: rp2350-run IMAGE [KEY=VALUE]...
  IMAGE        .uf2, .elf or .bin (for the start of the flash)
outside the chip, off if not given or 0:
  FLASH=4      a flash chip of 4 MB on chip select 0 (1, 2, 4, 8, 16)
  FLASH_FILE=FILE
               what the flash holds, from the last run: read at the start if
               the file is there, the image over it, and written at the end
  PSRAM=8      a PSRAM chip of 8 MB on chip select 1 (2, 4, 8, 16)
  SD=PATH      an SD card on SPI0: an image, which is written to as well, or
               a folder, whose files are copied to a FAT32 card in memory
  SD_CS=5      the GPIO of its chip select, 5 if not given
  SCREEN=HDMI  a monitor on GPIO 12 to 19 (HDMI, VGA)
  SOUND=PWM    a listener at the sound (PWM: GPIO 10 and 11; I2S: 9 to 11)
  KEYBOARD=1   a PS/2 keyboard on GPIO 2 and 3
  MOUSE=1      a PS/2 mouse on GPIO 0 and 1, where the console's UART is too
  PAD=1        an NES pad on GPIO 20, 21 and 26
  USB=KEYBOARD what is in the USB port at the start (KEYBOARD, MOUSE, STICK,
               COMPUTER, and the serial adapters ACM and CH340); a script can
               change it
  STICK=PATH   what the USB stick holds: an image or a folder, as with SD
  USB_SERIAL=PORT
               what is behind the USB port's serial adapter: a program at
               that TCP port of this computer
  SERIAL=38:PORT
               the same at the chip's pins: TX is GPIO 38, RX the next one
the run:
  MS=1000      so much of the chip's time, 1000 if not given
  UNTIL=TEXT   until the console says that; exit code 1 if it does not in MS
  INPUT=TEXT   typed on the console, \\r and \\n as in C
  SCRIPT=FILE  what is done with keyboard, mouse and pad, line by line (see
               README.md); without UNTIL the run ends with it
  PICTURE=FILE at the end, the screen's picture as PNG
  RECORD=FILE  the sound as WAV
  DUMP=FILE    at the end, the SRAM as from 0x20000000
  BOOTROM=FILE another boot ROM than the one inside, of roms/rp2350";

/// The cable that is plugged in, of the two that a board has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Screen {
    Hdmi,
    Vga,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sound {
    Pwm,
    I2s,
}

/// What can be in the USB port.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Usb {
    Keyboard,
    Mouse,
    Stick,
    Acm,
    Ch340,
    Computer,
}

pub const USB: [(&str, Usb); 6] = [
    ("KEYBOARD", Usb::Keyboard),
    ("MOUSE", Usb::Mouse),
    ("STICK", Usb::Stick),
    ("ACM", Usb::Acm),
    ("CH340", Usb::Ch340),
    ("COMPUTER", Usb::Computer),
];

#[derive(Debug)]
pub struct Keys {
    pub image: String,
    pub bootrom: Option<String>,
    /// MB
    pub flash: usize,
    pub flash_file: Option<String>,
    pub psram: usize,
    pub sd: Option<String>,
    pub sd_cs: u8,
    /// Wait states of the flash and the PSRAM, by the QMI registers.
    pub timing: bool,
    /// The card is at the pins of a PIO program, not at SPI0.
    pub sd_pio: bool,
    pub screen: Option<Screen>,
    pub sound: Option<Sound>,
    pub keyboard: bool,
    pub mouse: bool,
    pub pad: bool,
    pub usb: Option<Usb>,
    pub stick: Option<String>,
    pub usb_serial: Option<u16>,
    /// The GPIO of TX, and the TCP port.
    pub serial: Option<(u32, u16)>,
    pub ms: u64,
    pub until: Option<Vec<u8>>,
    pub input: Vec<u8>,
    pub script: Option<String>,
    pub picture: Option<String>,
    pub record: Option<String>,
    pub dump: Option<String>,
}

fn number(key: &str, value: &str) -> Result<u64, String> {
    value
        .parse()
        .map_err(|_| format!("{key}={value}: not a number"))
}

fn megabytes(key: &str, value: &str, sizes: &[u64]) -> Result<usize, String> {
    match number(key, value)? {
        0 => Ok(0),
        n if sizes.contains(&n) => Ok(n as usize),
        _ => Err(format!("{key}={value}: one of {sizes:?} MB, or 0 for none")),
    }
}

/// A TCP port; 0: none.
fn tcp(key: &str, value: &str) -> Result<Option<u16>, String> {
    let port: u16 = value
        .parse()
        .map_err(|_| format!("{key}={value}: a TCP port, or 0 for none"))?;
    Ok((port != 0).then_some(port))
}

fn on(key: &str, value: &str) -> Result<bool, String> {
    match value {
        "0" => Ok(false),
        "1" => Ok(true),
        _ => Err(format!("{key}={value}: 1, or 0 for none")),
    }
}

/// One of the names in `of`; `0` or nothing: none.
pub fn one_of<T: Copy>(key: &str, value: &str, of: &[(&str, T)]) -> Result<Option<T>, String> {
    if matches!(value, "" | "0") {
        return Ok(None);
    }
    let known = of.iter().find(|(n, _)| n.eq_ignore_ascii_case(value));
    known.map(|(_, t)| Some(*t)).ok_or_else(|| {
        let names: Vec<_> = of.iter().map(|(n, _)| *n).collect();
        format!("{key}={value}: {}, or 0 for none", names.join(" or "))
    })
}

pub fn text(value: &str) -> Vec<u8> {
    value.replace("\\r", "\r").replace("\\n", "\n").into_bytes()
}

impl Keys {
    pub fn parse(args: &[String]) -> Result<Self, String> {
        let mut keys = Keys {
            image: String::new(),
            bootrom: None,
            flash: 0,
            flash_file: None,
            psram: 0,
            sd: None,
            sd_cs: 5,
            sd_pio: false,
            timing: false,
            screen: None,
            sound: None,
            keyboard: false,
            mouse: false,
            pad: false,
            usb: None,
            stick: None,
            usb_serial: None,
            serial: None,
            ms: 1000,
            until: None,
            input: Vec::new(),
            script: None,
            picture: None,
            record: None,
            dump: None,
        };
        for arg in args {
            let Some((key, value)) = arg.split_once('=') else {
                if !keys.image.is_empty() {
                    return Err(format!("{arg}: a second image\n{USAGE}"));
                }
                keys.image = arg.clone();
                continue;
            };
            match key {
                "FLASH" => keys.flash = megabytes(key, value, &[1, 2, 4, 8, 16])?,
                "FLASH_FILE" => {
                    keys.flash_file = (!matches!(value, "" | "0")).then(|| value.into())
                }
                "PSRAM" => keys.psram = megabytes(key, value, &[2, 4, 8, 16])?,
                "SD" => keys.sd = (!matches!(value, "" | "0")).then(|| value.into()),
                "SD_CS" => {
                    keys.sd_cs = match number(key, value)? {
                        n @ 0..32 => n as u8,
                        _ => return Err(format!("{key}={value}: a GPIO from 0 to 31")),
                    }
                }
                "TIMING" => keys.timing = on(key, value)?,
                "SD_BUS" => {
                    keys.sd_pio =
                        one_of(key, value, &[("SPI", false), ("PIO", true)])?.unwrap_or(false)
                }
                "SCREEN" => {
                    keys.screen =
                        one_of(key, value, &[("HDMI", Screen::Hdmi), ("VGA", Screen::Vga)])?
                }
                "SOUND" => {
                    keys.sound = one_of(key, value, &[("PWM", Sound::Pwm), ("I2S", Sound::I2s)])?
                }
                "KEYBOARD" => keys.keyboard = on(key, value)?,
                "MOUSE" => keys.mouse = on(key, value)?,
                "PAD" => keys.pad = on(key, value)?,
                "USB" => keys.usb = one_of(key, value, &USB)?,
                "STICK" => keys.stick = (!matches!(value, "" | "0")).then(|| value.into()),
                "USB_SERIAL" => keys.usb_serial = tcp(key, value)?,
                "SERIAL" if matches!(value, "" | "0") => keys.serial = None,
                "SERIAL" => {
                    let wrong = || format!("{key}={value}: GPIO:PORT, and TX's GPIO is even");
                    let (tx, port) = value.split_once(':').ok_or_else(wrong)?;
                    let tx = tx.parse().map_err(|_| wrong())?;
                    if tx % 2 != 0 || tx > 46 {
                        return Err(wrong());
                    }
                    keys.serial = tcp(key, port)?.map(|port| (tx, port));
                }
                "SCRIPT" => keys.script = Some(value.into()),
                "PICTURE" => keys.picture = Some(value.into()),
                "RECORD" => keys.record = Some(value.into()),
                "MS" => keys.ms = number(key, value)?,
                "UNTIL" if value.is_empty() => return Err("UNTIL needs nonempty text".into()),
                "UNTIL" => keys.until = Some(text(value)),
                "INPUT" => keys.input = text(value),
                "DUMP" => keys.dump = Some(value.into()),
                "BOOTROM" => keys.bootrom = Some(value.into()),
                _ => return Err(format!("{key}: no such key\n{USAGE}")),
            }
        }
        if keys.image.is_empty() {
            return Err(format!("no image\n{USAGE}"));
        }
        if keys.flash_file.is_some() && keys.flash == 0 {
            return Err("FLASH_FILE without FLASH".into());
        }
        if keys.picture.is_some() && keys.screen.is_none() {
            return Err("PICTURE without SCREEN".into());
        }
        if keys.record.is_some() && keys.sound.is_none() {
            return Err("RECORD without SOUND".into());
        }
        if keys.usb == Some(Usb::Stick) && keys.stick.is_none() {
            return Err("USB=STICK without STICK".into());
        }
        if matches!(keys.usb, Some(Usb::Acm | Usb::Ch340)) && keys.usb_serial.is_none() {
            return Err("a serial adapter without USB_SERIAL".into());
        }
        Ok(keys)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Keys, String> {
        Keys::parse(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn nothing_outside_the_chip_unless_asked_for() {
        let k = parse(&["a.uf2"]).unwrap();
        assert_eq!((k.flash, k.psram, k.sd), (0, 0, None));
        assert_eq!((k.screen, k.sound), (None, None));
        assert!(!k.keyboard && !k.mouse && !k.pad);
        let k = parse(&["a.uf2", "FLASH=16", "PSRAM=0", "SD=0"]).unwrap();
        assert_eq!((k.flash, k.psram, k.sd), (16, 0, None));
        assert_eq!(
            parse(&["a.uf2", "SD=c:\\card"]).unwrap().sd.unwrap(),
            "c:\\card"
        );
        let k = parse(&["a.uf2", "SCREEN=vga", "SOUND=0", "MOUSE=1"]).unwrap();
        assert_eq!((k.screen, k.sound), (Some(Screen::Vga), None));
        assert!(k.mouse && k.usb.is_none());
        let k = parse(&["a.uf2", "USB=stick", "STICK=files"]).unwrap();
        assert_eq!(
            (k.usb, k.stick.as_deref()),
            (Some(Usb::Stick), Some("files"))
        );
        assert_eq!((k.serial, k.usb_serial), (None, None));
        let k = parse(&["a.uf2", "SERIAL=38:5000", "USB=ch340", "USB_SERIAL=5002"]).unwrap();
        assert_eq!((k.serial, k.usb_serial), (Some((38, 5000)), Some(5002)));
    }

    #[test]
    fn what_no_chip_has_is_refused() {
        assert!(parse(&["a.uf2", "FLASH=5"]).is_err());
        assert!(parse(&["a.uf2", "PSRAM=x"]).is_err());
        assert!(parse(&["a.uf2", "FLSH=4"]).is_err());
        assert!(parse(&["a.uf2", "SD_CS=48"]).is_err());
        assert!(parse(&["FLASH=4"]).is_err());
        assert!(parse(&["a.uf2", "FLASH_FILE=f"]).is_err());
        assert!(parse(&["a.uf2", "SCREEN=CGA"]).is_err());
        assert!(parse(&["a.uf2", "KEYBOARD=yes"]).is_err());
        assert!(parse(&["a.uf2", "PICTURE=p.png"]).is_err());
        assert!(parse(&["a.uf2", "SOUND=0", "RECORD=s.wav"]).is_err());
        assert!(parse(&["a.uf2", "UNTIL="]).is_err());
        assert!(parse(&["a.uf2", "USB=HUB"]).is_err());
        assert!(parse(&["a.uf2", "USB=STICK"]).is_err());
        assert!(parse(&["a.uf2", "USB=ACM"]).is_err());
        assert!(parse(&["a.uf2", "SERIAL=5000"]).is_err());
        assert!(parse(&["a.uf2", "SERIAL=39:5000"]).is_err());
    }
}
