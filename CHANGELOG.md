# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project follows [Semantic Versioning](https://semver.org/spec/v2.0.0.html)
for published crates.

Per-crate version numbers reflect the workspace's pre-public iteration
history rather than restarting at `0.1.0`. Each crate's own `[package]
version` was bumped in line with the user CLAUDE.md per-file
semantic-versioning convention as the workspace evolved; the inaugural
public release simply ships those current versions.

## [Unreleased]

### Added

- **`rp2350-emu` UART receive side** (`Emulator::uart_arrive`,
  `uart_on_the_line`, `uart_baud`): bytes that come at the baud rate, the
  receive and timeout interrupts, overruns. `rp2350-run` has a program at a TCP
  port at the chip's pins, `SERIAL=`, or behind a serial adapter in the USB
  port, `USB=ACM` or `CH340` with `USB_SERIAL=`, and the script command `noise`.
- **`rp2350-emu` USB controller** (`Emulator::plug_usb`, `UsbDevice`, `UsbHost`):
  both roles, packet by packet; not in the threaded runtime. `rp2350-run` has a
  keyboard, a mouse, a stick or a computer at it with `USB=` and `STICK=`, and
  the script commands `plug`, `unplug` and `disk`.
- **`rp2350-emu` SD card at a PIO block's pins** (`Emulator::attach_sd_pins`,
  `SdPins`): SPI mode 0 by the edges of SCK, stepped along with the block that
  drives it. `rp2350-run` has it as `SD_BUS=PIO`, and the wait states of the
  flash and the PSRAM as `TIMING=1`, or as `TIMING=N` in steps of N clocks.
- **`rp2350-emu` QMI CS1 PSRAM and opt-in XIP cache wait-state model**:
  - Added `Bus::attach_psram` / `Emulator::attach_psram` for the QMI CS1
    window (`0x1100_0000` cached, `0x1500_0000` uncached), CS0 uncached
    reads (`0x1400_0000`), `XIP_CTRL` (`0x400C_8000`) `CTR_HIT`/`CTR_ACC`
    counters, and `0x1800_0000..0x1BFF_FFFF` cache maintenance (clean and
    invalidate by set/way or address).
  - Modelled the 16 KiB 2-way set-associative XIP cache (1024 sets x 2
    ways x 8-byte lines) with dirty CS1 write-back, live XIP fetch waits
    on decoded-op cache hits, and QMI `COOLDOWN` sequential bursts across
    `PAGEBREAK` boundaries.
  - Added `XipTimingConfig` (disabled by default so single-cycle tests
    keep identical cycle counts), `XipTimingConfig::from_qmi_timing`
    (decoding `CLKDIV`, `RXDELAY`, `MIN_DESELECT`, `PAGEBREAK`, and
    `COOLDOWN`), `XipTimingConfig::from_clocks(sys_clk_hz, flash_hz,
    psram_hz)` for overclocked ratios, and optional `auto_qmi_timing`
    recomputation on `M0_TIMING`/`M1_TIMING` writes.
  - Calibrated QMI wait-state constants against physical RP2350 A2 DWT
    `CYCCNT` measurements at 504 MHz (flash `CLKDIV=11` with `0xEB` QSPI,
    QPI PSRAM `CLKDIV=4` at 126 MHz and `CLKDIV=6` at 84 MHz).
- **`rp2350-emu` DMA CS1 timing**: DMA transfers through the uncached CS1
  window (`0x1500_0000`) consume QMI cycles when the XIP timing model is
  enabled. The first access of a run pays the uncached command cost.
  Sequential accesses in one direction inside a `PAGEBREAK` page pay only
  the data cycles (`XipTimingConfig::cs1_uncached_dma_seq_cycles_per_byte`).
  A change of direction, another CS1 transaction or a step without a DMA
  access ends the run. The cores keep running during these waits, so the
  waits advance the master clock instead of the current instruction. One
  RP2350 A2 run anchors the model: 16 MiB in 2 KiB bursts between SRAM and
  PSRAM took 183,288,168 cycles at 504 MHz with 126 MHz PSRAM, and the
  emulator repeats that loop in 160,286,718 cycles. Alternating
  PSRAM-to-PSRAM transfers and flash (CS0) DMA are not measured on silicon.

- **`rp2350-run`**, a new crate: a firmware image from the boot ROM on, its
  UART on the console. Flash, PSRAM, an SD card, a monitor, a listener, a
  PS/2 keyboard, a PS/2 mouse and an NES pad are off unless switched on by
  keys (`FLASH=4 PSRAM=8 SD=card SCREEN=HDMI SOUND=I2S KEYBOARD=1 MOUSE=1
  PAD=1`). A script types, moves the mouse and takes pictures; the sound goes
  to a WAV.
- **`rp2350-emu` HSTX**: its registers, the FIFO, the command expander with
  TMDS, the pins' crossbar. A host hears the words with the wiring they are
  sent with (`hstx_listen`, `hstx_take_sent`). Not there: the coupled mode.
- **`rp2350-emu` pins**: the pads' pull-ups, and `gpio_wire` for what is
  wired to a pin on the board. `pwm_listen`, `pwm_take_heard`, `pwm_period`
  for a host that listens to a PWM slice.
- **`picoem-devices`**: a DVI, HDMI and VGA monitor that makes pictures, a
  PS/2 keyboard, a PS/2 mouse with a wheel, an NES pad.
- **`rp2350-emu` MPU**: the regions count for fetches, reads, writes,
  stacking and the lazy flush of the FPU. A stopped instruction leaves the
  registers and the IT state as they were.
- **`rp2350-emu` QMI**: direct mode, the `ATRANS` windows, a flash chip that
  can be erased and programmed (`Emulator::attach_flash`, `program_flash`),
  the untranslated windows at `0x1C00_0000` and `0x1D00_0000`.
- **`rp2350-emu` SPI devices**: `SpiDevice`, and an SD card
  (`Emulator::attach_sd`).
- **`rp2350-emu` UART host**: `uart_listen`, `uart_take_heard`,
  `uart_receive`.
- **`rp2350-emu`**: BOOTRAM with its boot locks, `LDA*`, `STL*`, `LDAEX*`,
  `STLEX*`, the frequency counter, `CLK_PERI` and the other auxiliary clocks,
  the SIO's registers for GPIO 32 to 47, the DMA requests of the PWM slices.

### Changed

- **`rp2350-emu` DCP (CP4)**: rewritten. Its instructions were ones of the
  emulator's own; now they are those of the pico-sdk's
  `hardware/dcp_instr.inc.S`, checked with the SDK's sequences against the
  host's arithmetic. Denormals as zeros, and 0 for a NaN made an integer,
  are assumed, not measured. `dcp_get_*` and `dcp_set_*` of `CortexM33` are
  gone, and CP5 raises a `UsageFault`.
- **`rp2350-emu` GPIOC (CP0) and RCP (CP7)**: the pico-sdk's encodings in the
  place of the emulator's own.
- **DMA and PIO** pass clocks in which nothing happens at once.

### Fixed

- **`rp2350-emu` Armv8-M FP decode** (`0xFE` prefix): D is read from
  `hw0[6]` and the VSEL condition from `hw0[5:4]`, as the assembler encodes
  them. VSEL, VMAXNM and VMINNM with an odd destination register raised a
  UsageFault. VRINTA, VRINTN, VRINTP and VRINTM are there: the SDK's `sinf`
  and `cosf` use VRINTN.
- **`rp2350-emu` UART1, SPI1 and I2C1 are at 0x4007_8000, 0x4008_8000 and
  0x4009_8000**, as in the SDK's addressmap.h. They were 0x4000 lower, so real
  firmware did not find them.
- **PIO autopush with the RX FIFO full**: the IN that reaches the threshold
  stalls until there is room. It left the push to the next IN, so the last
  byte of a transfer never came if the program was slow to take the others.
- **`rp2350-emu` narrow writes to a PIO TX FIFO**: the byte or halfword is in
  every lane of the word, as on the chip. It was in its own lane only, so a
  program that shifts out to the left, as pico-examples' SPI does, sent zeros.
- **`rp2350-emu` threaded bus**: the same for the narrow writes of the CPU workers
  (`WorkerBus::write8` / `write16` read the FIFO's register and changed one lane).
- **`rp2040-emu` narrow writes to a PIO TX FIFO**: the same for the CPU workers
  of its threaded bus. The serial bus lost a byte or a halfword whose address
  names another lane than the lowest one.
- **SIO FIFO interrupt**: a word in the FIFO between the cores raises the
  receiver's own line, IRQ 25 of the RP2350, 15 or 16 of the RP2040, as a
  level of `FIFO_ST`'s VLD, WOF and ROE. The serial runtimes and the threaded
  RP2350 had only the event for WFE, so that the pico-sdk's
  `multicore_lockout_start_blocking()` waited for ever: a firmware with a
  second core hung at its first write to the flash.
- **`picoem-common` PIO**: `FDEBUG.TXSTALL` and `RXSTALL` are set by a state
  machine that waits for its FIFO. They were always 0, and a firmware that
  waits for the end of a transfer by TXSTALL hung. TXOVER and RXUNDER are
  still not modelled.
- The SPI SD card requires a complete CMD32, CMD33, CMD38 sequence for
  each erase. CMD13 reports a failed write. Folder-backed FAT32 partitions
  fit within the capacity reported by CMD9.
- The RP2350 runner counts boot time and clock changes toward `MS`. It
  waits for interrupts when both cores sleep, rejects an empty `UNTIL`,
  and limits the UART history to the text needed for matching.
- The serial RP2350 model advances peripheral clocks during DMA waits.
  `PAGEBREAK=0` allows sequential CS1 bursts across page boundaries.
  Reads from an absent CS1 raise a bus fault.
- Interrupts wake a core in WFI and leave a debugger halt intact.
- **`rp2350-emu` sleep**: WFI ends with SysTick and PendSV as well, and with
  what only PRIMASK holds back; WFE with an interrupt. The time of a core
  that sleeps goes on.
- **`rp2350-emu` SysTick**: one that reached 0 at the end of a quantum was
  lost.
- **`rp2350-emu` xPSR**: the IT state on the stack had its bits in the wrong
  places: IT[7:2] are bits 15:10, IT[1:0] are bits 26:25. A handler that
  steps over an instruction in an IT block came back to another condition.
- **`rp2350-emu` DMA**: a channel that is started by the end of another one
  used the same request for its first word, in the same clock, so that a FIFO
  of one free place got two words.
- **`rp2350-emu` exceptions**: a return from a nested interrupt faulted while
  the thread's FPU state was still to be saved. `INVPC` is bit 18 of the
  CFSR. `LDM.W` and `LDR.W` with an `EXC_RETURN` write their base back first.
  A fault takes the place of a pending one by its priority. With no room for
  a frame the stack pointer is the limit and the `UsageFault` is entered.
- **`rp2350-emu` stack limits**: instructions that move SP below the limit
  raise `STKOF`.
- **`rp2350-emu`**: `CPSID`/`CPSIE` had I and F the wrong way round. CP10's
  field in the CPACR is for the whole FPU. The XIP SRAM is at `0x13FF_C000`.
  Narrow writes to the BOOTRAM. `TICKS` counts `clk_ref`. SPI frames that go
  out bring one in. `PWM.EN` is another way to the slices' `CSR.EN`. A
  PSRAM's contents repeat past its size.
- **`rp2350-emu` SIO `INTERP0`/`INTERP1`** (RP2350 datasheet §3.1.9):
  Fixed `PEEK_FULL`/`POP_FULL` (`BASE2 + lane0_sm + lane1_sm` and single
  accumulator commit on `POP_FULL`), right-rotate before masking,
  `ADD_RAW`, `INTERP0` `BLEND` gating, `CROSS_RESULT`, and `FORCE_MSB`.
- **`rp2350-emu` Cortex-M33 FPU (CP10/CP11)**: Implemented two-register
  `VMOV` (`ARM <-> S_m:S_{m+1}` and `D_m`) and doubleword `VLDR.64` /
  `VSTR.64` / `VLDM.64` / `VSTM.64` memory transfers aliasing `D0..D15`
  onto `S0..S31`, while keeping unsupported double-precision arithmetic
  faulting with `UsageFault`.
- **`rp2350-emu` Cortex-M33 DSP instructions**: Implemented `PKHBT` and
  `PKHTB`. The saturating and halving byte operations (`QADD8`, `QSUB8`,
  `SHADD8`, `SHSUB8`, `UQADD8`, `UQSUB8`, `UHADD8`, `UHSUB8`) executed
  without an effect. `SSAT16` and `USAT16` ran as a 32-bit saturation
  with `ASR #32`. Unallocated parallel encodings now raise a
  `UsageFault`. The two-cycle cost of `PKHxx`, `SSAT16` and `USAT16` is
  assumed, not measured.
- **`rp2350-emu` DMA trigger aliases and transfer counts**: Decoded
  trigger writes at the last word of each control-block alias
  (`AL1_TRANS_COUNT_TRIG` at `0x1c`, `AL2_WRITE_ADDR_TRIG` at `0x2c`),
  reloaded transfer counts on each accepted trigger and chain, exposed
  the next programmed count in `DBG_TCR`, and honored zero-count
  `IRQ_QUIET` chain termination.
- **`picoem-common` & threaded build**: Wrapped `x86_64::__cpuid` in an
  `unsafe` block for newer Rust toolchains and kept `--all-features`
  (`threading`) compiling and passing tests.

## [2026-05-09] — fifth release

Catch-up patch republication of the three library crates that were
published on 2026-05-05 *before* the `tracing/release_max_level_info`
scoping fix in commit `3d5be42`. At publish time Cargo flattens
`tracing = { workspace = true }` into the literal feature list from
`[workspace.dependencies]`, so the manifests on crates.io baked in
`features = ["release_max_level_info"]` even though the local source
tree never carried it directly. External consumers (e.g. `mddosem`)
pulling `picoem-common 0.2.0` from crates.io were inheriting the
INFO-cap on every release build and silently losing their own
`debug!`/`trace!` output. The fourth release on 2026-05-07
republished the binary-side TUIs but skipped the libraries, leaving
the poison live on crates.io.

This fifth release republishes `picoem-common`, `picoem-devices`, and
`picoem-debug` with no source changes — just patch bumps so the
republished manifests pick up the now-clean workspace dep. After this
ships, `cargo update -p picoem-common` in any downstream consumer
will drop the cap from its release builds.

### Crates published to crates.io

| Crate | Version | Change |
|---|---|---|
| `picoem-common` | `0.2.1` | Strip the inherited `tracing/release_max_level_info` feature from the published manifest. No source or API change. |
| `picoem-devices` | `0.1.3` | Same `tracing` scoping fix as `picoem-common` 0.2.1. No source or API change. |
| `picoem-debug` | `0.1.2` | Same `tracing` scoping fix. No source or API change (still a stub crate). |

## [2026-05-07] — fourth release

Catch-up patch release for the three crates that have accumulated
unpublished changes since the second release on 2026-05-04. No public
API changes; all three are patch bumps over what is currently on
crates.io.

`rp2040-emu` 0.1.3 → 0.1.4 carries the `#[cfg(test)] pub(crate) fn`
accessors and threaded-bus integration tests added during the
coverage-push series (commit `0ad7764`). Test artefacts only — no
production-side change.

`rp2040-emu-tui` 0.1.2 → 0.1.3 and `rp2350-emu-tui` 0.1.2 → 0.1.3
ship the `tracing/release_max_level_info` feature scoping fix from
commit `3d5be42`. The cap was previously declared on
`[workspace.dependencies]`, which Cargo unifies across the dep graph —
every external consumer of `picoem-common` / `rp2040-emu` /
`rp2350-emu` inherited the cap and silently lost their own
`debug!` / `trace!` in release builds. The fix moves the feature to
the binary crates' own `[dependencies]` entries (where it belongs per
the `tracing` maintainers' guidance) so library consumers control
their own log level. No public API change in either TUI crate.

### Crates published to crates.io

| Crate | Version | Change |
|---|---|---|
| `rp2040-emu` | `0.1.4` | Internal test additions only (`#[cfg(test)] pub(crate) fn` accessors + threaded-bus integration tests). No public API change. |
| `rp2040-emu-tui` | `0.1.3` | Scope `tracing/release_max_level_info` to the binary crate so external consumers no longer inherit the cap. No public API change. |
| `rp2350-emu-tui` | `0.1.3` | Same `tracing` scoping fix as `rp2040-emu-tui` 0.1.3. No public API change. |

## [2026-05-07] — third release

Patch release for `rp2350-emu`. Three narrow-write fixes plus an
observation-based smoke verdict in the OneROM full-system harness.

RESETS narrow-write widening: `Bus::write8` / `Bus::write16` for
`0x4002_0000` previously dropped byte/halfword writes (`=> {}` with the
comment "RESETS: only word-aligned writes meaningful"). Real silicon's
AHB widens narrow writes to 32-bit before the peripheral sees them.
RESETS has a single writable register (`RESET` at offset `0x000`) and
no side-effect-on-read, so the standard subword-alias RMW dispatch via
`resets_read` / `resets_write` composes cleanly. `STRB` / `STRH` to
any RESETS alias (plain / XOR / SET / CLR) now lands.

PIO TXF-only narrow-write widening: this morning's earlier 0.2.4
attempt routed every PIO narrow write through the standard
subword-alias RMW used by UART/SPI/I2C. That pattern doesn't transfer
to PIO — FDEBUG / IRQ are W1C with **live read state** (RMW splice
zeros bits outside the targeted byte), `SMn_INSTR` write32 calls
`force_execute` (RMW would re-execute prior opcodes ORed with the
narrow value), CTRL byte 1 carries self-clearing `SM_RESTART` actions,
`SHIFTCTRL` byte 3 carries `FJOIN_TX/RX` FIFO-flush bits, and RXF
**pops the FIFO on read**. After review the design changed to
TXF-only widen (offsets `0x010..=0x01C`) with explicit drop for every
other PIO register — matches `rp2040-emu`'s design philosophy and
sidesteps every side-effect hazard above. Non-TXF narrow writes are
dropped (matching pre-0.2.4 behaviour for those registers); only TXF
gets widened. The widen now uses zero-extension `(val as u32) <<
(byte_idx * 8)` directly instead of the brief subword-alias RMW that
0.2.4 carried on disk — RP2350 is AHB5 (byte-strobed, no
replication), distinct from rp2040-emu's AHB-Lite byte-replication.
Both produce identical observables for OneROM's `OUT PINS, 8`
(bottom byte only).

OneROM full-system smoke harness verdict tightened: criterion 5 was
rewritten from a wrong-formula computation
(`((SHADOW_BASE + addr_word) & 0xFF) ^ 0x55` — assumed pin-to-SHADOW
lift is identity, which it isn't) to an observation-based criterion:
collect the CH1 push-byte set during each dwell window, require at
least one obs cycle in that dwell with `oe == 0xFF` and `data_byte ∈
push_bytes`. Empty dwells are inconclusive (skipped). Post-loop guard
tightened from `pin_matches == 0` to `pin_matches < 2` to mirror
criterion 4's distinct-src-addrs cardinality requirement. Smoke
verdict feeds the harness exit code; sync-without-serve now exits
FAILURE.

Regression coverage in `crates/rp2350-emu/src/pio_tests.rs`:
`pio_narrow_writes_widen_to_32_bit` (extended to lanes 2/3 byte +
halfword lane 1 across PIO0/1/2),
`pio_narrow_writes_to_rxf_dont_pop_fifo`,
`pio_narrow_writes_to_fdebug_dont_corrupt`,
`pio_narrow_writes_to_ctrl_dont_trigger_sm_restart`,
`pio_narrow_writes_to_sm_instr_dont_force_execute`,
plus `tests::resets_narrow_writes_widen_to_32_bit`.

### Crates published to crates.io

| Crate | Version | Change |
|---|---|---|
| `rp2350-emu` | `0.2.5` | RESETS narrow-write widening (subword-alias RMW); PIO TXF-only narrow-write widening with zero-extension for AHB5 byte-strobe semantics (non-TXF PIO narrow writes still dropped — silicon-correct given W1C/force-execute/SM_RESTART/FJOIN/RXF-pop side effects). OneROM full-system smoke harness verdict criterion 5 rewritten observation-based; `pin_matches < 2` now fails. |

## [2026-05-07]

Patch release for `rp2350-emu`. DMA-to-DMA correctness fix: `Bus::tick_dma`
swaps the live `Dma` out of `Bus` for the duration of `dma.tick(bus)` to
avoid a cross-borrow, but pre-fix any DMA-issued bus write whose
destination fell in the DMA register aperture (`0x5000_0000..0x5000_3FFF`)
dispatched through the bus to the empty `Dma::default()` stand-in and was
silently dropped. Chains that update one channel's registers from another
(e.g. `CH0.WRITE_ADDR = CH1.READ_ADDR` — the OneROM SDRR firmware idiom)
appeared to fire and decremented `TRANS_COUNT` but never updated the
target register. Real silicon's AHB carries DMA self-accesses to the DMA
peripheral the same as any other master would; this release routes
DMA-aperture transfers through the live `Dma` directly inside
`Dma::issue_transfer` to match.

Regression covered by the new `dma::tests::dma_to_dma_write_during_tick_lands_on_live_dma`
unit test, plus a tightened `onerom_full_system_rp2350` smoke harness that
sweeps the external address pins through several distinct values and
requires `last_src_addr` to take more than one distinct value across CH1
push edges (the pre-fix harness drove a single all-zero address, which
made a stuck `CH1.READ_ADDR` indistinguishable from a working pipe).

### Crates published to crates.io

| Crate | Version | Change |
|---|---|---|
| `rp2350-emu` | `0.2.3` | Fix DMA-to-DMA write drop in `Bus::tick_dma` borrow trap. DMA-aperture self-accesses now route through the live `Dma` instead of the `mem::take` stand-in. Adds a regression unit test; tightens the OneROM full-system smoke harness with an address-pin sweep. |

## [2026-05-06]

Patch release for `rp2350-emu`. DMA pacing within the step quantum: the DMA
controller now ticks per master-clock cycle inside `step()` (instead of
once per quantum at the boundary), and multiple shared-DREQ channels can
fire on a single tick. Test-only push-event hook added on `Dma`/`Bus`
behind `cfg(feature = "testing")`. Bus-level fast path + `route_irqs`
hoist preserve no-DMA-armed performance.

Reference HLD: `wrk_docs/2026.05.06 - HLD - DMA Pacing Within Step Quantum.md`.

### Crates published to crates.io

| Crate | Version | Change |
|---|---|---|
| `rp2350-emu` | `0.2.2` | Silicon-correct DMA pacing within step quantum; multi-channel-per-tick arbitration for shared DREQs; `cfg(feature = "testing")` push-event hook on `Dma`/`Bus`; bus fast path + `route_irqs` hoist (no perf regression when no DMA channels are armed). |

## [2026-05-04]

Second publication round. Picks up the wide-GPIO bus work (RP2354 high-half
GPIOs 32..47) and the PIO `GPIOBASE` high-bank sampling support.

### Crates published to crates.io

| Crate | Version | Change |
|---|---|---|
| `picoem-common` | `0.2.0` | New public PIO API: `PioBlock::gpio_base`, `local_to_physical_pins`, `step_with_pins`, `step_n_with_pins`. Existing `step` / `step_n` retained as wrappers. |
| `picoem-devices` | `0.1.2` | README polish; no API change. |
| `rp2350-emu` | `0.2.0` | New public API on `Bus` and `Emulator` for GPIOs 32..47 (`gpio_in_hi`, `gpio_external_in_hi`, `gpio_external_mask_hi`); `Emulator::gpio_read` extended to pin range 0..47. PIO `GPIOBASE` register honoured for SM input/output windows. Picks up `picoem-common` 0.2. |
| `rp2040-emu` | `0.1.3` | Internal-only clippy 1.95 lint sweep; picks up `picoem-common` 0.2. No public API change. |
| `picoem-debug` | `0.1.1` | Metadata refresh; placeholder crate. |
| `rp2350-emu-tui` | `0.1.2` | README polish; tracks `rp2350-emu` 0.2. |
| `rp2040-emu-tui` | `0.1.2` | README polish; tracks `rp2040-emu` 0.1. |

## [Initial public release] — 2026-05-03

First publication of the picoem workspace as open source under the
dual MIT OR Apache-2.0 license.

### Crates published to crates.io

| Crate | Version | Notes |
|---|---|---|
| `picoem-common` | `0.1.2` | Shared primitives: `Memory`, `ClockTree`, `Pacer`, PIO building blocks, threading helpers. |
| `picoem-devices` | `0.1.1` | Off-chip device models: PSRAM, LCD, I2S capture. |
| `rp2350-emu` | `0.1.3` | RP2350 / RP2354 emulator library (dual Cortex-M33 + PIO + FPU). |
| `rp2040-emu` | `0.1.2` | RP2040 emulator library (dual Cortex-M0+ + PIO). |
| `picoem-debug` | `0.1.0` | Placeholder for the future GDB RSP server / debug tooling. |
| `rp2350-emu-tui` | `0.1.1` | Interactive ratatui/crossterm TUI for `rp2350-emu`. |
| `rp2040-emu-tui` | `0.1.1` | Interactive ratatui/crossterm TUI for `rp2040-emu`. |

### Not published

- `picoem-harness` — internal differential-test binaries; depends on a
  patched probe-rs and uses path-only deps with crate-private features.
  `publish = false` in its manifest. Namespace squat handled separately
  per OSS-release HLD §13.7.
- `epio-sys` — `-sys` belongs to the upstream `piersfinlayson/epio`
  project; not squatted.

### What's in scope for V1

See the workspace [README](README.md) and per-crate READMEs for the
modelled feature set. Differential validation against QEMU (Cortex-M33,
Cortex-M0, RV32IMC-Zba-Zbb-Zbs) and against real RP2354 / RP2040 silicon
via probe-rs. Phases 1–7 of the workspace restructure complete.

### Acknowledgements

- Raspberry Pi Ltd for the RP2350 and RP2040 bootroms (BSD-3-Clause).
- The `probe-rs` project — vendored fork carrying a small DPv1
  cache-upgrade workaround for upstream issue #3872.
- The Rust embedded ecosystem — `rp235x-hal`, `rp2040-hal`, and the
  Cortex-M tooling crates that informed our naming and API choices.
