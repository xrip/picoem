//! Runs a firmware image on the emulated RP2350, from the boot ROM on, with
//! its UART on the console. What a board has around the chip is off unless
//! its key says otherwise. See README.md.

mod card;
mod image;
mod keys;
mod outside;
mod png;
mod script;
mod serial;
mod usb;

use std::io::Write;
use std::process::ExitCode;

use keys::Keys;
use outside::Outside;
use rp2350_emu::{Config, CortexM33, Emulator, EmulatorBuilder, XipTimingConfig};
use script::Script;

const MB: usize = 1 << 20;

/// The chip's own boot ROM; its license is in NOTICE.
const BOOTROM: &[u8] = include_bytes!("../../../roms/rp2350/bootrom-combined.bin");

/// Drain video and audio in batches to limit capture allocations.
const COLLECT_CYCLES: u64 = 100_000;

fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "error".into()),
        )
        .with_writer(std::io::stderr)
        .init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    match Keys::parse(&args).and_then(|k| run(&k)) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(e) => {
            eprintln!("rp2350-run: {e}");
            ExitCode::from(2)
        }
    }
}

fn read(path: &str) -> Result<Vec<u8>, String> {
    std::fs::read(path).map_err(|e| format!("{path}: {e}"))
}

/// The board: the chip and what the keys put around it.
fn board(keys: &Keys) -> Result<Emulator, String> {
    let mut emu = EmulatorBuilder::new(Config::default())
        .build()
        .map_err(|e| format!("{e:?}"))?;
    match &keys.bootrom {
        Some(path) => emu.load_bootrom(&read(path)?),
        None => emu.load_bootrom(BOOTROM),
    }
    if keys.flash != 0 {
        emu.attach_flash(keys.flash * MB);
        if let Some(path) = keys
            .flash_file
            .as_deref()
            .filter(|p| std::path::Path::new(p).exists())
        {
            let held = read(path)?;
            if held.len() != keys.flash * MB {
                return Err(format!(
                    "{path}: {} bytes, and FLASH={}",
                    held.len(),
                    keys.flash
                ));
            }
            emu.program_flash(0, &held);
        }
    }
    if keys.psram != 0 {
        emu.attach_psram(keys.psram * MB);
    }
    let parts = image::parts(&keys.image, &read(&keys.image)?)?;
    if parts.iter().any(|(addr, _)| addr >> 28 == 2) {
        return Err(format!(
            "{}: a program for the SRAM needs a debugger to start it",
            keys.image
        ));
    }
    let end = parts
        .iter()
        .map(|(addr, data)| (addr - image::FLASH) as usize + data.len())
        .max()
        .unwrap_or(0);
    if end > keys.flash * MB {
        return Err(format!(
            "{} needs {} KB of flash, and FLASH={}",
            keys.image,
            end.div_ceil(1024),
            keys.flash
        ));
    }
    for (addr, data) in &parts {
        emu.program_flash(addr - image::FLASH, data);
    }
    if let Some(path) = &keys.sd {
        let store = card::open(path)?;
        if keys.sd_pio {
            // the Murmulator 2.0's pins, as with SPI0
            let pins = rp2350_emu::SdPins {
                sck: 6,
                mosi: 7,
                miso: 4,
                cs: keys.sd_cs,
            };
            emu.attach_sd_pins(pins, store);
        } else {
            emu.attach_sd(0, keys.sd_cs, store);
        }
    }
    emu.uart_listen(0);
    emu.reset();
    if keys.timing {
        emu.bus.set_xip_timing(XipTimingConfig {
            auto_qmi_timing: true,
            ..Default::default()
        });
        emu.bus.sync_xip_timing_from_qmi();
    }
    Ok(emu)
}

fn consume_until(tail: &mut Vec<u8>, text: &[u8]) -> bool {
    if let Some(at) = tail.windows(text.len()).position(|w| w == text) {
        tail.drain(..at + text.len());
        return true;
    }
    let discard = tail.len().saturating_sub(text.len() - 1);
    tail.drain(..discard);
    false
}

fn run_console(
    emu: &mut Emulator,
    keys: &Keys,
    outside: &mut Outside,
    mut script: Option<&mut Script>,
    out: &mut impl Write,
) -> Result<(bool, f64), String> {
    let mut tail = Vec::new();
    let mut input = keys.input.clone();
    let mut found = keys.until.is_none();
    let mut collected = emu.cycles();
    let quantum = emu.step_quantum;
    let mut hz = emu.sys_clk_hz();
    let mut remaining = keys.ms as f64 * f64::from(hz) / 1000.0;
    let mut now_ns = 0;
    // The console, unless UART0 is at the pins of SERIAL
    let console = outside.serial.as_ref().is_none_or(|w| w.uart != 0);
    loop {
        let mut heard = if console {
            emu.uart_take_heard(0)
        } else {
            Vec::new()
        };
        if let Some(mut desk) = outside.usb.desk() {
            heard.append(&mut desk.heard);
            // Its terminal is the console as soon as it has one
            if desk.serial {
                desk.typed.extend(input.drain(..));
            }
        }
        if !heard.is_empty() {
            out.write_all(&heard)
                .and_then(|_| out.flush())
                .map_err(|e| e.to_string())?;
            if let Some(text) = &keys.until {
                tail.extend_from_slice(&heard);
                found = consume_until(&mut tail, text);
            }
        }
        if let Some(script) = &mut script {
            if let Err(e) = script.go(now_ns, emu, outside, &heard, &mut input) {
                eprintln!("\nrp2350-run: {e}");
                found = false;
                break;
            }
            if script.line().is_none() && keys.until.is_none() {
                break;
            }
        }
        if (keys.until.is_some() && found) || remaining < 1.0 {
            break;
        }
        if (0..2).all(|i| emu.core(i).is_halted() && !emu.core(i).is_wfi_waiting()) {
            eprintln!("\nrp2350-run: both cores are halted");
            break;
        }
        if console && !input.is_empty() {
            let taken = input
                .iter()
                .take_while(|&&b| emu.uart_receive(0, b))
                .count();
            input.drain(..taken);
        }
        emu.step_quantum = quantum.min(remaining as u32);
        let before = emu.cycles();
        let advanced = emu.step().map_err(|e| format!("{e:?}"))? - before;
        // The peripheral clocks use the frequency at the end of each quantum.
        let current_hz = emu.sys_clk_hz();
        if current_hz != hz {
            if current_hz == 0 {
                return Err("clk_sys stopped".into());
            }
            remaining *= f64::from(current_hz) / f64::from(hz);
            hz = current_hz;
        }
        remaining -= advanced as f64;
        if remaining < 0.0 {
            break;
        }
        now_ns = (keys.ms as f64 * 1e6 - remaining * 1e9 / f64::from(hz)).round() as u64;
        outside.step(emu, now_ns);
        if emu.cycles() - collected >= COLLECT_CYCLES {
            outside.collect(emu);
            collected = emu.cycles();
        }
    }
    emu.step_quantum = quantum;
    outside.collect(emu);
    Ok((found, keys.ms as f64 - remaining * 1000.0 / f64::from(hz)))
}

fn core_status(core: &CortexM33) -> &'static str {
    if core.is_wfi_waiting() {
        " (WFI)"
    } else if core.is_halted() {
        " (halted)"
    } else {
        ""
    }
}

fn run(keys: &Keys) -> Result<bool, String> {
    let mut script = match &keys.script {
        Some(path) => {
            let text = std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?;
            Some(Script::parse(path, &text, keys)?)
        }
        None => None,
    };
    let mut emu = board(keys)?;
    let mut outside = Outside::new(keys, &mut emu)?;
    let started = std::time::Instant::now();
    let (mut good, elapsed_ms) = run_console(
        &mut emu,
        keys,
        &mut outside,
        script.as_mut(),
        &mut std::io::stdout().lock(),
    )?;
    eprintln!(
        "\nrp2350-run: {:.0} ms of the chip's time in {:.1} s; core 0 at {:08x}{}, core 1 at {:08x}{}",
        elapsed_ms,
        started.elapsed().as_secs_f64(),
        emu.core(0).regs.pc(),
        core_status(emu.core(0)),
        emu.core(1).regs.pc(),
        core_status(emu.core(1)),
    );
    if good && let Some(line) = script.as_ref().and_then(Script::line) {
        eprintln!("rp2350-run: the script got to its line {line}");
        good = false;
    }
    if let Some(adapter) = outside.usb.adapter()
        && adapter.lost != 0
    {
        let lost = adapter.lost;
        eprintln!("rp2350-run: the serial adapter had no room for {lost} bytes");
    }
    let saved = [
        keys.picture.as_ref().map(|p| outside.save_picture(p)),
        keys.record.as_ref().map(|p| outside.save_sound(p)),
    ];
    for e in saved.into_iter().flatten().filter_map(Result::err) {
        eprintln!("rp2350-run: {e}");
        good = false;
    }
    if let Some(path) = &keys.flash_file {
        std::fs::write(path, emu.flash()).map_err(|e| format!("{path}: {e}"))?;
    }
    if let Some(path) = &keys.dump {
        let sram: Vec<u8> = (0x2000_0000..0x2008_2000)
            .step_by(4)
            .flat_map(|a| emu.peek(a).to_le_bytes())
            .collect();
        std::fs::write(path, sram).map_err(|e| format!("{path}: {e}"))?;
    }
    Ok(good)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_across_reads_with_bounded_history() {
        let mut tail = Vec::new();
        tail.extend_from_slice(b"noise ab");
        assert!(!consume_until(&mut tail, b"abc"));
        assert_eq!(tail, b"ab");
        tail.extend_from_slice(b"c!");
        assert!(consume_until(&mut tail, b"abc"));
        assert_eq!(tail, b"!");
    }

    #[test]
    fn clock_change_and_wfi_preserve_the_deadline() {
        let keys = Keys::parse(&["firmware.bin".into(), "MS=1".into()]).unwrap();
        let mut emu = Emulator::new(Config::default());
        const CODE: u32 = 0x2000_0000;
        const CLK_REF_CTRL: u32 = 0x4001_0030;
        const CLK_SYS_DIV: u32 = 0x4001_0040;
        emu.bus.write32(CLK_REF_CTRL, 2, 0); // 12 MHz crystal
        emu.bus.write16(CODE, 0x6001, 0); // str r1, [r0]
        emu.bus.write16(CODE + 2, 0xbf30, 0); // wfi
        for i in 0..2 {
            let core = emu.core_mut(i);
            core.regs.set_pc(CODE);
            core.set_reg(0, CLK_SYS_DIV);
            core.set_reg(1, 12 << 16);
            core.wake();
        }
        let mut outside = Outside::new(&keys, &mut emu).unwrap();
        let (found, ms) =
            run_console(&mut emu, &keys, &mut outside, None, &mut std::io::sink()).unwrap();
        assert!(found);
        assert!(emu.core(0).is_wfi_waiting() && emu.core(1).is_wfi_waiting());
        assert_eq!(emu.sys_clk_hz(), 1_000_000);
        assert_eq!(emu.clock.cycles, 1000);
        assert_eq!(ms, 1.0);
    }
}
