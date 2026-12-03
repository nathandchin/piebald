mod display;

use display::{Display, SCANLINES_PER_FRAME};

use std::{
    fs::File,
    io::{Read, Write},
    time::{Duration, Instant},
};

use bitflags::bitflags;
use clap::Parser;
use eyre::{Context, OptionExt, Result, eyre};
use log::{debug, info, trace, warn};
use strum_macros::FromRepr;

#[derive(Parser, Debug)]
struct Args {
    /// Path to boot ROM
    boot_rom: String,
    /// Path to game ROM
    rom: String,

    /// Run without graphics, emulating CPU not not PPU
    #[arg(short = 'n', long, default_value_t = false)]
    no_graphic: bool,

    /// File to write serial data to
    #[arg(long)]
    serial: Option<String>,
}

fn main() -> Result<()> {
    env_logger::init();
    let args = Args::parse();

    let mut boot_rom = [0; 256];
    File::open(&args.boot_rom)?.read_exact(&mut boot_rom)?;
    let rom = {
        let mut buf = vec![];
        File::open(&args.rom)?.read_to_end(&mut buf)?;
        buf
    };

    let serial = args
        .serial
        .map(File::create)
        .transpose()
        .wrap_err("Could not open serial file")?;

    let dmg = SimpleDmg::new_with_bootrom(&boot_rom, &rom, serial);
    let display = Display::new()?;

    let mut gb = Gameboy { cpu: dmg, display };

    gb.run()
}

#[allow(unused)]
#[derive(Default, Debug)]
struct RegisterFile {
    /// Instruction register
    ir: u8,
    /// Interrupt enable
    ie: u8,

    /// Accumulator
    a: u8,
    /// Flags
    f: Flags,

    /// General purpose registers
    b: u8,
    c: u8,
    d: u8,
    e: u8,
    h: u8,
    l: u8,

    /// Program counter
    pc: u16,
    /// Stack pointer
    sp: u16,
}

#[allow(clippy::upper_case_acronyms)]
#[repr(u16)]
#[derive(FromRepr, Copy, Clone, Debug)]
enum IoRegisterOffset {
    // Joypad - unimplemented
    JOYP = 0xff00,

    // Serial data transfer - unimplemented
    SB = 0xff01,
    SC = 0xff02,

    DIV = 0xff04,
    // Unimplemented
    TIMA = 0xff05,
    TMA = 0xff06,
    TAC = 0xff07,

    // Interrupts
    IF = 0xff0f,
    // IE/0xffff is handled specially

    // Audio
    NR10 = 0xff10,
    NR11 = 0xff11,
    NR12 = 0xff12,
    NR13 = 0xff13,
    NR14 = 0xff14,
    NR21 = 0xff16,
    NR22 = 0xff17,
    NR23 = 0xff18,
    NR24 = 0xff19,
    NR31 = 0xff1b,
    NR32 = 0xff1c,
    NR33 = 0xff1d,
    NR34 = 0xff1e,
    NR41 = 0xff20,
    NR42 = 0xff21,
    NR43 = 0xff22,
    NR44 = 0xff23,
    NR50 = 0xff24,
    NR30 = 0xff1a,
    NR51 = 0xff25,
    NR52 = 0xff26,

    // Wave pattern - unimplemented
    WAV1 = 0xff30,
    WAV2 = 0xff31,
    WAV3 = 0xff32,
    WAV4 = 0xff33,
    WAV5 = 0xff34,
    WAV6 = 0xff35,
    WAV7 = 0xff36,
    WAV8 = 0xff37,
    WAV9 = 0xff38,
    WAV10 = 0xff39,
    WAV11 = 0xff3a,
    WAV12 = 0xff3b,
    WAV13 = 0xff3c,
    WAV14 = 0xff3d,
    WAV15 = 0xff3e,
    WAV16 = 0xff3f,

    // Display
    LCDC = 0xff40,
    STAT = 0xff41,
    SCY = 0xff42,
    SCX = 0xff43,
    LY = 0xff44,
    LYC = 0xff45,

    OAM = 0xff46,

    // Palettes - unimplemented
    BGP = 0xff47,
    OBP0 = 0xff48,
    OBP1 = 0xff49,

    // Window control - unimplemented
    WY = 0xff4a,
    WX = 0xff4b,

    // Boot ROM mapped
    BANK = 0xff50,
}

#[derive(Clone, Debug)]
struct IoRegisters {
    dat: [u8; IOREG_SIZE],

    // These are separate because IME is not really an IO register, and IE is
    // out of the range of the other IO registers.
    /// IME (interrupt master enable)
    interrupts_enabled: bool,
    ie: u8,

    cycles_since_div_inc: usize,
    cycles_since_tima_inc: usize,
}

impl std::ops::Index<IoRegisterOffset> for IoRegisters {
    type Output = u8;

    fn index(&self, index: IoRegisterOffset) -> &Self::Output {
        &self.dat[index as usize - IOREG_START_ADDRESS]
    }
}

impl std::ops::IndexMut<IoRegisterOffset> for IoRegisters {
    fn index_mut(&mut self, index: IoRegisterOffset) -> &mut Self::Output {
        &mut self.dat[index as usize - IOREG_START_ADDRESS]
    }
}

impl IoRegisters {
    fn new() -> Self {
        let mut res = Self {
            dat: [0; IOREG_SIZE],
            interrupts_enabled: true,
            ie: 0,
            cycles_since_div_inc: 0,
            cycles_since_tima_inc: 0,
        };
        // No mode selected, all inputs buttons release
        res[IoRegisterOffset::JOYP] = 0xf;
        res
    }

    /// Check current DIV value against cycles_since_div_inc and adjust both as
    /// appropriate. Handles cases where cycles_since_div_inc is several times
    /// greater than DIV.
    fn handle_timer_inc(&mut self) {
        const CPU_CLOCK_HZ: usize = 2usize.pow(22);
        const DIV_TIMER_HZ: usize = 2usize.pow(14);
        const M_CYCLES_PER_DIV_INC: usize = CPU_CLOCK_HZ / DIV_TIMER_HZ / DOTS_PER_M_CYCLE;

        if self.cycles_since_div_inc > M_CYCLES_PER_DIV_INC {
            for _ in 0..self.cycles_since_div_inc / M_CYCLES_PER_DIV_INC {
                self[IoRegisterOffset::DIV] = self[IoRegisterOffset::DIV].wrapping_add(1);
                self.cycles_since_div_inc -= M_CYCLES_PER_DIV_INC;
            }
        }

        // https://gbdev.io/pandocs/Timer_and_Divider_Registers.html#ff07--tac-timer-control
        let m_cycles_tac = match self[IoRegisterOffset::TAC] & 0b11 {
            0 => 256,
            1 => 4,
            2 => 16,
            3 => 64,
            _ => unreachable!(),
        };
        info!("{}", self.cycles_since_tima_inc);
        if self.cycles_since_tima_inc > m_cycles_tac {
            for _ in 0..self.cycles_since_tima_inc / m_cycles_tac {
                if let Some(new_tima) = self[IoRegisterOffset::TIMA].checked_add(1) {
                    self[IoRegisterOffset::TIMA] = new_tima;
                } else {
                    info!("requesting timer interrupt m_cycles_tac={m_cycles_tac}");
                    self[IoRegisterOffset::IF] |= INTERRUPT_MASK_TIMER;
                }
                self.cycles_since_tima_inc -= m_cycles_tac;
            }
        }
    }

    fn update_input(&mut self, display: &Display) {
        let inputs = display.get_inputs();
        let joyp = self[IoRegisterOffset::JOYP];
        let new_joyp = if joyp & 0x30 == 0x10 {
            // Buttons
            joyp | inputs.get_button_repr()
        } else if joyp & 0x30 == 0x20 {
            // D-Pad
            joyp | inputs.get_dpad_repr()
        } else {
            // Invalid - reads as all buttons released
            joyp | 0xf
        };
        self[IoRegisterOffset::JOYP] = new_joyp;
    }
}

#[derive(Debug)]
struct Gameboy<'rom> {
    cpu: SimpleDmg<'rom>,
    display: Display,
}

impl Gameboy<'_> {
    fn run(&mut self) -> Result<()> {
        let mut frame = 0;

        loop {
            let frame_start = Instant::now();

            for scanline in 0..SCANLINES_PER_FRAME {
                let _executed_cycles =
                    self.cpu.execute_scanline(&self.display).wrap_err_with(|| {
                        format!(
                            "Error encountered at PC = {:#x}, registers = {:#x?}",
                            self.cpu.rf.pc, self.cpu.rf
                        )
                    })?;

                self.display.update_scanline(
                    scanline,
                    &self.cpu.vram,
                    &self.cpu.oam,
                    &self.cpu.ioreg,
                );

                self.cpu.ioreg[IoRegisterOffset::LY] = scanline.try_into()?;

                if self.cpu.ioreg[IoRegisterOffset::LY] == 144 {
                    self.cpu.ioreg[IoRegisterOffset::IF] |= INTERRUPT_MASK_VBLANK;
                }
            }

            self.display.draw(frame, &self.cpu.ioreg)?;

            frame += 1;

            let inputs = self.display.get_inputs();

            if inputs.end {
                break Ok(());
            }

            if inputs.dump {
                eprintln!("{:x?}", self.cpu.rf);
            }

            if !inputs.warp {
                let elapsed = Instant::now().duration_since(frame_start);
                if elapsed < FRAME_DURATION {
                    std::thread::sleep(FRAME_DURATION - elapsed);
                }
            }
        }
    }
}

#[derive(Debug)]
struct OamDmaState {
    src_addr: u8,
    remaining: usize,
}

#[derive(Default, Debug)]
struct InputState {
    // Part of the device itself
    right: bool,
    left: bool,
    up: bool,
    down: bool,
    a: bool,
    b: bool,
    select: bool,
    start: bool,

    // Emulator-specific
    dump: bool,
    warp: bool,
    end: bool,
}

impl InputState {
    fn get_dpad_repr(&self) -> u8 {
        let mut res = 0x0fu8;
        if self.right {
            res &= !0b0001;
        }
        if self.left {
            res &= !0b0010;
        }
        if self.up {
            res &= !0b0100;
        }
        if self.down {
            res &= !0b1000;
        }
        res
    }

    fn get_button_repr(&self) -> u8 {
        let mut res = 0x0fu8;
        if self.a {
            res &= !0b0001;
        }
        if self.b {
            res &= !0b0010;
        }
        if self.select {
            res &= !0b0100;
        }
        if self.start {
            res &= !0b1000;
        }
        res
    }
}

#[derive(Debug)]
struct SimpleDmg<'rom> {
    rf: RegisterFile,
    vram: Vec<u8>,
    oam: Vec<u8>,
    ram: Vec<u8>, // stores both WRAM banks as well as HRAM
    rom: &'rom [u8],
    wom: Vec<u8>, // WOM :)
    boot_rom: &'rom [u8],
    ioreg: IoRegisters,
    oam_dma_triggered: Option<OamDmaState>,
    serial: Option<File>,
}

const VRAM_START_ADDRESS: usize = 0x8000;
const VRAM_SIZE: usize = 0x2000; // 1 bank
const VRAM_TILE_MAP1_START_ADDRESS: usize = 0x9800;
const VRAM_TILE_MAP1_SIZE: usize = 0x400;
const VRAM_TILE_MAP2_START_ADDRESS: usize = 0x9C00;
const VRAM_TILE_MAP2_SIZE: usize = 0x400;

const OAM_START_ADDRESS: usize = 0xFE00;
const OAM_SIZE: usize = 0xA0;

const WRAM_START_ADDRESS: usize = 0xc000;
const WRAM_SIZE: usize = 0x2000; // 2 banks

const HRAM_START_ADDRESS: usize = 0xff80;
const HRAM_SIZE: usize = 0x80;

const IOREG_START_ADDRESS: usize = 0xff00;
const IOREG_SIZE: usize = 0x78;

const DOTS_PER_FRAME: usize = 70224;
const DOTS_PER_M_CYCLE: usize = 4;
const M_CYCLES_PER_SCANLINE: usize = DOTS_PER_FRAME / SCANLINES_PER_FRAME / DOTS_PER_M_CYCLE;

const INTERRUPT_MASK_VBLANK: u8 = 0b00000001;
const INTERRUPT_MASK_LCD: u8 = 0b00000010;
const INTERRUPT_MASK_TIMER: u8 = 0b00000100;
const INTERRUPT_MASK_SERIAL: u8 = 0b00001000;
const INTERRUPT_MASK_JOYPAD: u8 = 0b00010000;

// Source: https://gbdev.io/pandocs/Rendering.html
const FRAME_DURATION: Duration = Duration::from_micros(16470);

bitflags! {
    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
    struct Flags: u8 {
        /// Carry
        const C = 0b00010000;
        /// Half Carry
        const H = 0b00100000;
        /// Subtraction
        const N = 0b01000000;
        /// Zero
        const Z = 0b10000000;

        // Declare all bits as known so that they aren't invisibly modified
        const _ = !0;
    }
}

type OpcodeFn<'rom> = fn(&mut SimpleDmg<'rom>, opcode: u8) -> Result<usize, eyre::ErrReport>;

impl<'rom> SimpleDmg<'rom> {
    pub fn new_with_bootrom(boot_rom: &'rom [u8], rom: &'rom [u8], serial: Option<File>) -> Self {
        let ram = vec![0; WRAM_SIZE + HRAM_SIZE];

        Self {
            rf: RegisterFile::default(),
            ram,
            vram: vec![0; VRAM_SIZE],
            oam: vec![0; OAM_SIZE],
            rom,
            wom: vec![],
            boot_rom,
            ioreg: IoRegisters::new(),
            oam_dma_triggered: None,
            serial,
        }
    }

    fn get_r8(&self, r: u8) -> Result<u8> {
        Ok(match r {
            0 => self.rf.b,
            1 => self.rf.c,
            2 => self.rf.d,
            3 => self.rf.e,
            4 => self.rf.h,
            5 => self.rf.l,
            6 => {
                let addr = u16::from_be_bytes([self.rf.h, self.rf.l]);
                self.read(addr)?
            }
            7 => self.rf.a,
            _ => unreachable!("Invalid R8 identifier: {r}"),
        })
    }

    fn set_r8(&mut self, r: u8, n: u8) -> Result<()> {
        match r {
            0 => self.rf.b = n,
            1 => self.rf.c = n,
            2 => self.rf.d = n,
            3 => self.rf.e = n,
            4 => self.rf.h = n,
            5 => self.rf.l = n,
            6 => {
                let addr = u16::from_be_bytes([self.rf.h, self.rf.l]);
                self.write(addr, n)?;
            }
            7 => self.rf.a = n,
            _ => unreachable!("Invalid R8 identifier: {r}"),
        }
        Ok(())
    }

    fn get_r8_name(r: u8) -> &'static str {
        match r {
            0 => "B",
            1 => "C",
            2 => "D",
            3 => "E",
            4 => "H",
            5 => "L",
            6 => "(HL)",
            7 => "A",
            _ => unreachable!("Invalid R8 identifier: {r}"),
        }
    }

    fn get_r16(&self, r: u8) -> u16 {
        match r {
            0 => u16::from_be_bytes([self.rf.b, self.rf.c]),
            1 => u16::from_be_bytes([self.rf.d, self.rf.e]),
            2 => u16::from_be_bytes([self.rf.h, self.rf.l]),
            3 => self.rf.sp,
            _ => unreachable!("Invalid R16 identifier: {r}"),
        }
    }

    fn set_r16(&mut self, r: u8, n: u16) {
        let [lsb, msb] = n.to_le_bytes();
        match r {
            0 => {
                self.rf.b = msb;
                self.rf.c = lsb;
            }
            1 => {
                self.rf.d = msb;
                self.rf.e = lsb;
            }
            2 => {
                self.rf.h = msb;
                self.rf.l = lsb;
            }
            3 => {
                self.rf.sp = n;
            }
            _ => unreachable!("Invalid R16 identifier: {r}"),
        };
    }

    fn get_r16_name(r: u8) -> &'static str {
        match r {
            0 => "BC",
            1 => "DE",
            2 => "HL",
            3 => "SP",
            _ => unreachable!("Invalid R16 identifier: {r}"),
        }
    }

    fn get_r16stk(&self, r: u8) -> u16 {
        match r {
            0 => u16::from_be_bytes([self.rf.b, self.rf.c]),
            1 => u16::from_be_bytes([self.rf.d, self.rf.e]),
            2 => u16::from_be_bytes([self.rf.h, self.rf.l]),
            3 => u16::from_be_bytes([self.rf.a, self.rf.f.bits()]),
            _ => unreachable!("Invalid R16stk identifier: {r}"),
        }
    }

    fn set_r16stk(&mut self, r: u8, n: u16) {
        let [lsb, msb] = n.to_le_bytes();
        match r {
            0..=2 => {
                self.set_r16(r, n);
            }
            3 => {
                self.rf.a = msb;
                // Only the top four bits can be set, others must remain 0
                self.rf.f = Flags::from_bits_retain(lsb & 0xf0);
            }
            _ => unreachable!("Invalid R16stk identifier: {r}"),
        };
    }

    fn get_r16stk_name(r: u8) -> &'static str {
        match r {
            0 => "BC",
            1 => "DE",
            2 => "HL",
            3 => "AF",
            _ => unreachable!("Invalid R16stk identifier: {r}"),
        }
    }

    fn get_r16mem(&mut self, r: u8) -> Result<u8> {
        match r {
            0 | 1 => self.read(self.get_r16(r)),
            2 | 3 => {
                let mut hl = u16::from_be_bytes([self.rf.h, self.rf.l]);

                // Unwrap now so that we don't increment/decrement HL if there
                // was an error
                let res = self.read(hl)?;

                // Handle HL+/HL-
                if r == 2 {
                    hl = hl.wrapping_add(1);
                } else {
                    hl = hl.wrapping_sub(1);
                }
                let [h, l] = hl.to_be_bytes();
                self.rf.h = h;
                self.rf.l = l;

                Ok(res)
            }
            _ => unreachable!("Invalid R16mem identifier: {r}"),
        }
    }

    fn set_r16mem(&mut self, r: u8, n: u8) -> Result<()> {
        match r {
            0 | 1 => self.write(self.get_r16(r), n),
            2 | 3 => {
                let mut hl = u16::from_be_bytes([self.rf.h, self.rf.l]);

                self.write(hl, n)?;

                // Handle HL+/HL-
                if r == 2 {
                    hl = hl.wrapping_add(1);
                } else {
                    hl = hl.wrapping_sub(1);
                }
                let [h, l] = hl.to_be_bytes();
                self.rf.h = h;
                self.rf.l = l;

                Ok(())
            }
            _ => unreachable!("Invalid R16mem identifier: {r}"),
        }
    }

    fn get_r16mem_name(r: u8) -> &'static str {
        match r {
            0 => "BC",
            1 => "DE",
            2 => "HL+",
            3 => "HL-",
            _ => unreachable!("Invalid R16mem identifier: {r}"),
        }
    }

    fn read(&self, address: u16) -> Result<u8> {
        // Ranges from https://gbdev.io/pandocs/Memory_Map.html
        match address {
            // 16 KiB ROM bank 00
            0x0000..0x4000 => {
                let actual_addr = usize::from(address);

                // Boot ROM mapped
                let res = if self.ioreg[IoRegisterOffset::BANK] == 0 && actual_addr < 0x100 {
                    self.boot_rom.get(actual_addr).copied()
                } else {
                    self.rom.get(actual_addr).copied()
                };

                if let Some(res) = res {
                    debug!(
                        "Read {:#x} from ROM at {:#x} (={actual_addr:#x})",
                        res, address
                    );
                }
                res.ok_or_else(|| eyre!("Error reading from ROM at address {address:#x}"))
            }
            // 16 KiB ROM Bank 01–NN
            0x4000..0x8000 => {
                // TODO: implement switchable memory
                let actual_addr = usize::from(address);

                let res = self.rom.get(actual_addr).copied();

                if let Some(res) = res {
                    debug!(
                        "Read {:#x} from ROM at {:#x} (={actual_addr:#x})",
                        res, address
                    );
                }
                res.ok_or_else(|| eyre!("Error reading from ROM at address {address:#x}"))
            }
            // 8 KiB Video RAM (VRAM)
            0x8000..0xA000 => {
                let actual_addr = usize::from(address) - VRAM_START_ADDRESS;

                let res = self.vram.get(actual_addr).copied();

                if let Some(res) = res {
                    debug!(
                        "Read {:#x} from VRAM at {:#x} (={actual_addr:#x})",
                        res, address
                    );
                }
                res.ok_or_else(|| eyre!("Error reading from VRAM at address {address:#x}"))
            }
            // 8 KiB External RAM
            0xA000..0xC000 => todo!(),
            // 8 KiB Work RAM (WRAM)
            0xC000..0xE000 => {
                let actual_addr = usize::from(address) - WRAM_START_ADDRESS;
                let res = self.ram.get(actual_addr).copied();

                if let Some(res) = res {
                    debug!(
                        "Read {:#x} from WRAM at {:#x} (={actual_addr:#x})",
                        res, address
                    );
                }

                res.ok_or_else(|| eyre!("Error reading from RAM at address {address:#x}"))
            }
            // Echo RAM (mirror of C000–DDFF)
            0xE000..0xFE00 => Err(eyre!("Invalid read at address {address:#x}")),
            // Object attribute memory (OAM)
            0xFE00..0xFEA0 => todo!(),
            // Not Usable
            0xFEA0..0xFF00 => Err(eyre!("Invalid read at address {address:#x}")),
            // IO Registers
            0xFF00..0xFF80 => {
                if let Some(reg) = IoRegisterOffset::from_repr(address) {
                    let res = self.ioreg[reg];
                    debug!("Read {res:#x} from IO register at {address:#x}");
                    Ok(res)
                } else {
                    match address {
                        // Undocumented in DMG
                        0xff4d => Ok(0xff),
                        _ => Err(eyre!("Unimplemented IO register: {address:#x}")),
                    }
                }
            }
            // "High RAM (HRAM)"
            0xFF80..0xFFFF => {
                let actual_addr = usize::from(address) - HRAM_START_ADDRESS + VRAM_SIZE;
                let res = self.ram.get(actual_addr).copied();

                if let Some(res) = res {
                    debug!(
                        "Read {:#x} from HRAM at {:#x} (={actual_addr:#x})",
                        res, address
                    );
                }

                res.ok_or_else(|| eyre!("Error reading from RAM at address {address:#x}"))
            }
            // Interrupt Enable register (IE)
            0xFFFF => Ok(self.ioreg.ie),
        }
    }

    fn read_inc(&mut self, address: u16) -> Result<u8> {
        // Increment after reading so that if the read fails, we have a correct
        // PC for debugging.
        let res = self.read(address);
        self.rf.pc = self.rf.pc.wrapping_add(1);
        res
    }

    fn read_pc_inc(&mut self) -> Result<u8> {
        self.read_inc(self.rf.pc)
    }

    fn consume_16bit_direct(&mut self) -> Result<u16> {
        let nn_lsb = self.read_pc_inc()?;
        let nn_msb = self.read_pc_inc()?;
        Ok(u16::from_le_bytes([nn_lsb, nn_msb]))
    }

    fn write(&mut self, address: u16, data: u8) -> Result<()> {
        // Ranges from https://gbdev.io/pandocs/Memory_Map.html
        match address {
            // 16 KiB ROM bank 00
            0x0000..0x4000 => {
                let actual_addr = usize::from(address);

                // Boot ROM mapped
                if self.ioreg[IoRegisterOffset::BANK] == 0 && actual_addr < 0x100 {
                    return Err(eyre!("Cannot write to boot ROM"));
                }

                debug!("Write {data:#x} to ROM at {address:#x} (={actual_addr:#x})");

                if actual_addr > self.wom.len() {
                    self.wom.resize(actual_addr + 1, 0);
                }
                *self
                    .wom
                    .get_mut(actual_addr)
                    .ok_or_else(|| eyre!("Invalid write at address {address:#x}"))? = data;
                Ok(())
            }

            // 16 KiB ROM Bank 01–NN
            0x4000..0x8000 => todo!(),
            // 8 KiB Video RAM (VRAM)
            0x8000..0xA000 => {
                let actual_addr = usize::from(address) - VRAM_START_ADDRESS;
                debug!("Write {data:#x} to VRAM at {address:#x} (={actual_addr:#x})");
                *self
                    .vram
                    .get_mut(actual_addr)
                    .ok_or_eyre(eyre!("Invalid write at address {address:#x}"))? = data;
                Ok(())
            }
            // 8 KiB External RAM
            0xA000..0xC000 => todo!(),
            // 8 KiB Work RAM (WRAM)
            0xC000..0xE000 => {
                let actual_addr = usize::from(address) - WRAM_START_ADDRESS;
                debug!("Write {data:#x} to WRAM at {address:#x} (={actual_addr:#x})");
                *self
                    .ram
                    .get_mut(actual_addr)
                    .ok_or_eyre(eyre!("Invalid write at address {address:#x}"))? = data;
                Ok(())
            }
            // Echo RAM (mirror of C000–DDFF)
            0xE000..0xFE00 => Err(eyre!("Invalid write at address {address:#x}")),
            // Object attribute memory (OAM)
            0xFE00..0xFEA0 => {
                let actual_addr = usize::from(address) - OAM_START_ADDRESS;
                debug!("Write {data:#x} to OAM at {address:#x} (={actual_addr:#x})");
                *self
                    .oam
                    .get_mut(actual_addr)
                    .ok_or_eyre(eyre!("Invalid write at address {address:#x}"))? = data;
                Ok(())
            }
            // Not Usable
            0xFEA0..0xFF00 => Ok(()),
            // IO Registers
            0xFF00..0xFF78 => {
                if let Some(reg) = IoRegisterOffset::from_repr(address) {
                    debug!("Write {data:#x} to IO register {reg:?} ({address:#x})");
                    match reg {
                        IoRegisterOffset::JOYP => {
                            self.ioreg[IoRegisterOffset::JOYP] = data & 0x30;
                        }
                        IoRegisterOffset::OAM => {
                            self.oam_dma_triggered = Some(OamDmaState {
                                src_addr: data,
                                remaining: OAM_SIZE,
                            })
                        }
                        IoRegisterOffset::SB => {
                            self.serial
                                .as_mut()
                                .map(|f| f.write(&[data]))
                                .transpose()
                                .wrap_err("Could not write data to serial file")?;
                        }
                        _ => self.ioreg[reg] = data,
                    }
                    Ok(())
                } else {
                    Err(eyre!("Unimplemented IO register: {address:#x}"))
                }
            }
            // ???
            0xFF78..0xFF80 => Ok(()),
            // "High RAM (HRAM)"
            0xFF80..0xFFFF => {
                let actual_addr = usize::from(address) - HRAM_START_ADDRESS + VRAM_SIZE;
                debug!("Write {data:#x} to HRAM at {address:#x} (={actual_addr:#x})");
                *self
                    .ram
                    .get_mut(actual_addr)
                    .ok_or_eyre(eyre!("Invalid write at address {address:#x}"))? = data;
                Ok(())
            }
            // Interrupt Enable register (IE)
            0xFFFF => {
                self.ioreg.ie = data;
                debug!("Write {data:#x} to IE (=0xffff)");
                Ok(())
            }
        }
    }

    /// See https://gbdev.io/pandocs/Accessing_VRAM_and_OAM.html.
    /// TODO: Access times
    /// TODO: OAM corruption
    fn handle_oam_dma_transfer(&mut self, scanline_cycles_remaining: usize) -> Result<usize> {
        if let Some(OamDmaState {
            src_addr: src,
            remaining: rem,
        }) = self.oam_dma_triggered
        {
            // src is only the high byte, so shift up to get the actual source
            let src = u16::from(src) << 8;

            let n = u16::try_from(rem.saturating_sub(scanline_cycles_remaining))?;

            // TODO: optimize with direct memcpy
            for (offset, addr) in (src..src + n).enumerate() {
                self.write(u16::try_from(OAM_START_ADDRESS + offset)?, self.read(addr)?)?;
            }

            if n == 0 {
                self.oam_dma_triggered = None;
            } else {
                self.oam_dma_triggered = Some(OamDmaState {
                    src_addr: (src + n).to_be_bytes()[0],
                    remaining: usize::from(n),
                });
            }

            Ok(usize::from(n))
        } else {
            Ok(0)
        }
    }

    fn handle_interrupts(&mut self, dot: usize) -> Result<usize> {
        /* Check STAT/LCD interrupt conditions.
         * From https://gbdev.io/pandocs/Interrupt_Sources.html:
         * "The various STAT interrupt sources (modes 0-2 and LYC=LY)
         * have their state (inactive=low and active=high) logically
         * ORed into a shared "STAT interrupt line" if their respective
         * enable bit is turned on."
         */
        {
            let ly = self.ioreg[IoRegisterOffset::LY];
            if (ly == self.ioreg[IoRegisterOffset::LYC]) // LYC
                    // Mode 2
                    || (ly < 144 && dot == 0)
                    // Mode 0
                    || (ly < 144 && dot == 268)
                    // Mode 1
                    || (144 <= ly && dot == 0)
            {
                self.ioreg[IoRegisterOffset::IF] |= INTERRUPT_MASK_LCD;
            }
        }

        // Check for which interrupts are requested and dispatch as
        // necessary
        if self.ioreg.interrupts_enabled {
            for (mask, handler) in [
                (INTERRUPT_MASK_VBLANK, 0x40),
                (INTERRUPT_MASK_LCD, 0x48),
                (INTERRUPT_MASK_TIMER, 0x50),
                (INTERRUPT_MASK_SERIAL, 0x58),
                (INTERRUPT_MASK_JOYPAD, 0x60),
            ] {
                if self.ioreg[IoRegisterOffset::IF] & mask == mask && self.ioreg.ie & mask == mask {
                    debug!("Service interrupt mask={mask:#x}, handler={handler:#x}");

                    // IME and relevant IF bit are reset upon servicing
                    self.ioreg.interrupts_enabled = false;
                    self.ioreg[IoRegisterOffset::IF] &= !mask;

                    // Nearly identical to `call`; we push PC to stack and
                    // set PC to the appropriate handler
                    {
                        let [pc_msb, pc_lsb] = self.rf.pc.to_be_bytes();
                        self.rf.sp = self.rf.sp.wrapping_sub(1);
                        self.write(self.rf.sp, pc_msb)?;
                        self.rf.sp = self.rf.sp.wrapping_sub(1);
                        self.write(self.rf.sp, pc_lsb)?;
                        self.rf.pc = handler;
                    }

                    // Servicing an interrupt is always 5 M-cycles.
                    // Can only service one request, and we set IF bit and
                    // IME to 0, so now we move on
                    return Ok(5);
                }
            }
        }

        Ok(0)
    }

    fn execute_scanline(&mut self, display: &Display) -> Result<usize> {
        let mut cycles = 0;

        // This is used throughout the execution loop so that no more M-cycles are executed than
        // could fit in a scanline. Also updates the counters for DIV and TIMA increments.
        macro_rules! check_cycles {
            ($e:expr) => {{
                let c = $e;
                cycles += c;
                self.ioreg.cycles_since_div_inc += c;
                if self.ioreg[IoRegisterOffset::TAC] & (1 << 2) == (1 << 2) {
                    self.ioreg.cycles_since_tima_inc += c;
                }
                if cycles >= M_CYCLES_PER_SCANLINE {
                    break;
                }
            }};
        }

        loop {
            self.ioreg.update_input(display);
            self.ioreg.handle_timer_inc();
            check_cycles!(self.handle_interrupts(cycles * DOTS_PER_M_CYCLE)?);
            check_cycles!(self.handle_oam_dma_transfer(M_CYCLES_PER_SCANLINE - cycles)?);

            // Get next opcode
            let mut cb_prefixed = false;
            let mut opcode = self.read_pc_inc()?;
            debug!("pc:{:#x}, opcode:{:#x}", self.rf.pc, opcode);
            if opcode == 0xcb {
                cb_prefixed = true;
                opcode = self.read_pc_inc()?;
                debug!("pc:{:#x}, opcode:{:#x}", self.rf.pc, opcode);
            }

            // Dispatch
            check_cycles!(if cb_prefixed {
                match Self::CB_OPCODES[usize::from(opcode)] {
                    Some(f) => f(self, opcode)?,
                    None => self.unimplemented_opcode(opcode, true)?,
                }
            } else {
                match Self::OPCODES[usize::from(opcode)] {
                    Some(f) => f(self, opcode)?,
                    None => self.unimplemented_opcode(opcode, false)?,
                }
            });
        }

        Ok(cycles)
    }

    #[rustfmt::skip]
    const OPCODES: [Option<OpcodeFn<'rom>>; 256] = [
        // 0x00-0x0f
        Some(Self::nop), Some(Self::ld_r16_imm16), Some(Self::ld_r16mem_a), Some(Self::inc_r16), Some(Self::inc_r8), Some(Self::dec_r8), Some(Self::ld_r8_imm8), Some(Self::rlca), Some(Self::ld_imm16mem_sp), Some(Self::add_hl_r16), Some(Self::ld_a_r16mem), Some(Self::dec_r16), Some(Self::inc_r8), Some(Self::dec_r8), Some(Self::ld_r8_imm8), None,
        // 0x10-0x1f
        Some(Self::stop), Some(Self::ld_r16_imm16), Some(Self::ld_r16mem_a), Some(Self::inc_r16), Some(Self::inc_r8), Some(Self::dec_r8), Some(Self::ld_r8_imm8), Some(Self::rla), Some(Self::jr_imm8), Some(Self::add_hl_r16), Some(Self::ld_a_r16mem), Some(Self::dec_r16), Some(Self::inc_r8), Some(Self::dec_r8), Some(Self::ld_r8_imm8), Some(Self::rra),
        // 0x20-0x2f
        Some(Self::jr_cond_imm8), Some(Self::ld_r16_imm16), Some(Self::ld_r16mem_a), Some(Self::inc_r16), Some(Self::inc_r8), Some(Self::dec_r8), Some(Self::ld_r8_imm8), None, Some(Self::jr_cond_imm8), Some(Self::add_hl_r16), Some(Self::ld_a_r16mem), Some(Self::dec_r16), Some(Self::inc_r8), Some(Self::dec_r8), Some(Self::ld_r8_imm8), Some(Self::cpl),
        // 0x30-0x3f
        Some(Self::jr_cond_imm8), Some(Self::ld_r16_imm16), Some(Self::ld_r16mem_a), Some(Self::inc_r16), Some(Self::inc_r8), Some(Self::dec_r8), Some(Self::ld_r8_imm8), None, Some(Self::jr_cond_imm8), Some(Self::add_hl_r16), Some(Self::ld_a_r16mem), Some(Self::dec_r16), Some(Self::inc_r8), Some(Self::dec_r8), Some(Self::ld_r8_imm8), None,
        // 0x40-0x4f
        Some(Self::ld_r8_r8), Some(Self::ld_r8_r8), Some(Self::ld_r8_r8), Some(Self::ld_r8_r8), Some(Self::ld_r8_r8), Some(Self::ld_r8_r8), Some(Self::ld_r8_r8), Some(Self::ld_r8_r8), Some(Self::ld_r8_r8), Some(Self::ld_r8_r8), Some(Self::ld_r8_r8), Some(Self::ld_r8_r8), Some(Self::ld_r8_r8), Some(Self::ld_r8_r8), Some(Self::ld_r8_r8), Some(Self::ld_r8_r8),
        // 0x50-0x5f
        Some(Self::ld_r8_r8), Some(Self::ld_r8_r8), Some(Self::ld_r8_r8), Some(Self::ld_r8_r8), Some(Self::ld_r8_r8), Some(Self::ld_r8_r8), Some(Self::ld_r8_r8), Some(Self::ld_r8_r8), Some(Self::ld_r8_r8), Some(Self::ld_r8_r8), Some(Self::ld_r8_r8), Some(Self::ld_r8_r8), Some(Self::ld_r8_r8), Some(Self::ld_r8_r8), Some(Self::ld_r8_r8), Some(Self::ld_r8_r8),
        // 0x60-0x6f
        Some(Self::ld_r8_r8), Some(Self::ld_r8_r8), Some(Self::ld_r8_r8), Some(Self::ld_r8_r8), Some(Self::ld_r8_r8), Some(Self::ld_r8_r8), Some(Self::ld_r8_r8), Some(Self::ld_r8_r8), Some(Self::ld_r8_r8), Some(Self::ld_r8_r8), Some(Self::ld_r8_r8), Some(Self::ld_r8_r8), Some(Self::ld_r8_r8), Some(Self::ld_r8_r8), Some(Self::ld_r8_r8), Some(Self::ld_r8_r8),
        // 0x70-0x7f
        Some(Self::ld_r8_r8), Some(Self::ld_r8_r8), Some(Self::ld_r8_r8), Some(Self::ld_r8_r8), Some(Self::ld_r8_r8), Some(Self::ld_r8_r8), None, Some(Self::ld_r8_r8), Some(Self::ld_r8_r8), Some(Self::ld_r8_r8), Some(Self::ld_r8_r8), Some(Self::ld_r8_r8), Some(Self::ld_r8_r8), Some(Self::ld_r8_r8), Some(Self::ld_r8_r8), Some(Self::ld_r8_r8),
        // 0x80-0x8f
        Some(Self::add_a_r8), Some(Self::add_a_r8), Some(Self::add_a_r8), Some(Self::add_a_r8), Some(Self::add_a_r8), Some(Self::add_a_r8), Some(Self::add_a_r8), Some(Self::add_a_r8), Some(Self::add_a_r8), Some(Self::add_a_r8), Some(Self::add_a_r8), Some(Self::add_a_r8), Some(Self::add_a_r8), Some(Self::add_a_r8), Some(Self::add_a_r8), Some(Self::add_a_r8),
        // 0x90-0x9f
        Some(Self::sub_a_r8), Some(Self::sub_a_r8), Some(Self::sub_a_r8), Some(Self::sub_a_r8), Some(Self::sub_a_r8), Some(Self::sub_a_r8), Some(Self::sub_a_r8), Some(Self::sub_a_r8), Some(Self::sbc_a_r8), Some(Self::sbc_a_r8), Some(Self::sbc_a_r8), Some(Self::sbc_a_r8), Some(Self::sbc_a_r8), Some(Self::sbc_a_r8), Some(Self::sbc_a_r8), Some(Self::sbc_a_r8),
        // 0xa0-0xaf
        Some(Self::and_a_r8), Some(Self::and_a_r8), Some(Self::and_a_r8), Some(Self::and_a_r8), Some(Self::and_a_r8), Some(Self::and_a_r8), Some(Self::and_a_r8), Some(Self::and_a_r8), Some(Self::xor_a_r8), Some(Self::xor_a_r8), Some(Self::xor_a_r8), Some(Self::xor_a_r8), Some(Self::xor_a_r8), Some(Self::xor_a_r8), Some(Self::xor_a_r8), Some(Self::xor_a_r8),
        // 0xb0-0xbf
        Some(Self::or_a_r8), Some(Self::or_a_r8), Some(Self::or_a_r8), Some(Self::or_a_r8), Some(Self::or_a_r8), Some(Self::or_a_r8), Some(Self::or_a_r8), Some(Self::or_a_r8), Some(Self::cp_a_r8), Some(Self::cp_a_r8), Some(Self::cp_a_r8), Some(Self::cp_a_r8), Some(Self::cp_a_r8), Some(Self::cp_a_r8), Some(Self::cp_a_r8), Some(Self::cp_a_r8),
        // 0xc0-0xcf
        Some(Self::ret_cond), Some(Self::pop_r16stk), Some(Self::jp_cond_imm16), Some(Self::jp_imm16), Some(Self::call_cond_imm16), Some(Self::push_r16stk), Some(Self::add_a_imm8), Some(Self::rst_tgt3), Some(Self::ret_cond), Some(Self::ret), Some(Self::jp_cond_imm16), None, Some(Self::call_cond_imm16), Some(Self::call_imm16), Some(Self::adc_a_imm8), Some(Self::rst_tgt3),
        // 0xd0-0xdf
        Some(Self::ret_cond), Some(Self::pop_r16stk), Some(Self::jp_cond_imm16), None, Some(Self::call_cond_imm16), Some(Self::push_r16stk), Some(Self::sub_a_imm8), Some(Self::rst_tgt3), Some(Self::ret_cond), Some(Self::reti), Some(Self::jp_cond_imm16), None, Some(Self::call_cond_imm16), None, Some(Self::sbc_a_imm8), Some(Self::rst_tgt3),
        // 0xe0-0xef
        Some(Self::ldh_imm8mem_a), Some(Self::pop_r16stk), Some(Self::ldh_cmem_a), None, None, Some(Self::push_r16stk), Some(Self::and_a_imm8), Some(Self::rst_tgt3), Some(Self::add_sp_imm8), Some(Self::jp_hl), Some(Self::ld_imm16mem_a), None, None, None, Some(Self::xor_a_imm8), Some(Self::rst_tgt3),
        // 0xf0-0xff
        Some(Self::ldh_a_imm8mem), Some(Self::pop_r16stk), Some(Self::ldh_a_cmem), Some(Self::di), None, Some(Self::push_r16stk), Some(Self::or_a_imm8), Some(Self::rst_tgt3), Some(Self::ld_hl_spimm8), Some(Self::ld_sp_hl), Some(Self::ld_a_imm16mem), Some(Self::ei), None, None, Some(Self::cp_a_imm8), Some(Self::rst_tgt3),
    ];

    #[rustfmt::skip]
    const CB_OPCODES: [Option<OpcodeFn<'rom>>; 256] = [
        // 0x00-0x0f
        None, None, None, None, None, None, None, None, Some(Self::rr_r8), Some(Self::rr_r8), Some(Self::rr_r8), Some(Self::rr_r8), Some(Self::rr_r8), Some(Self::rr_r8), Some(Self::rr_r8), Some(Self::rr_r8),
        // 0x10-0x1f
        Some(Self::rl_r8), Some(Self::rl_r8), Some(Self::rl_r8), Some(Self::rl_r8), Some(Self::rl_r8), Some(Self::rl_r8), Some(Self::rl_r8), Some(Self::rl_r8), Some(Self::rr_r8), Some(Self::rr_r8), Some(Self::rr_r8), Some(Self::rr_r8), Some(Self::rr_r8), Some(Self::rr_r8), Some(Self::rr_r8), Some(Self::rr_r8),
        // 0x20-0x2f
        Some(Self::sla_r8), Some(Self::sla_r8), Some(Self::sla_r8), Some(Self::sla_r8), Some(Self::sla_r8), Some(Self::sla_r8), Some(Self::sla_r8), Some(Self::sla_r8), None, None, None, None, None, None, None, None,
        // 0x30-0x3f
        Some(Self::swap_r8), Some(Self::swap_r8), Some(Self::swap_r8), Some(Self::swap_r8), Some(Self::swap_r8), Some(Self::swap_r8), Some(Self::swap_r8), Some(Self::swap_r8), Some(Self::srl_r8), Some(Self::srl_r8), Some(Self::srl_r8), Some(Self::srl_r8), Some(Self::srl_r8), Some(Self::srl_r8), Some(Self::srl_r8), Some(Self::srl_r8),
        // 0x40-0x4f
        Some(Self::bit_b3_r8), Some(Self::bit_b3_r8), Some(Self::bit_b3_r8), Some(Self::bit_b3_r8), Some(Self::bit_b3_r8), Some(Self::bit_b3_r8), Some(Self::bit_b3_r8), Some(Self::bit_b3_r8), Some(Self::bit_b3_r8), Some(Self::bit_b3_r8), Some(Self::bit_b3_r8), Some(Self::bit_b3_r8), Some(Self::bit_b3_r8), Some(Self::bit_b3_r8), Some(Self::bit_b3_r8), Some(Self::bit_b3_r8),
        // 0x50-0x5f
        Some(Self::bit_b3_r8), Some(Self::bit_b3_r8), Some(Self::bit_b3_r8), Some(Self::bit_b3_r8), Some(Self::bit_b3_r8), Some(Self::bit_b3_r8), Some(Self::bit_b3_r8), Some(Self::bit_b3_r8), Some(Self::bit_b3_r8), Some(Self::bit_b3_r8), Some(Self::bit_b3_r8), Some(Self::bit_b3_r8), Some(Self::bit_b3_r8), Some(Self::bit_b3_r8), Some(Self::bit_b3_r8), Some(Self::bit_b3_r8),
        // 0x60-0x6f
        Some(Self::bit_b3_r8), Some(Self::bit_b3_r8), Some(Self::bit_b3_r8), Some(Self::bit_b3_r8), Some(Self::bit_b3_r8), Some(Self::bit_b3_r8), Some(Self::bit_b3_r8), Some(Self::bit_b3_r8), Some(Self::bit_b3_r8), Some(Self::bit_b3_r8), Some(Self::bit_b3_r8), Some(Self::bit_b3_r8), Some(Self::bit_b3_r8), Some(Self::bit_b3_r8), Some(Self::bit_b3_r8), Some(Self::bit_b3_r8),
        // 0x70-0x7f
        Some(Self::bit_b3_r8), Some(Self::bit_b3_r8), Some(Self::bit_b3_r8), Some(Self::bit_b3_r8), Some(Self::bit_b3_r8), Some(Self::bit_b3_r8), Some(Self::bit_b3_r8), Some(Self::bit_b3_r8), Some(Self::bit_b3_r8), Some(Self::bit_b3_r8), Some(Self::bit_b3_r8), Some(Self::bit_b3_r8), Some(Self::bit_b3_r8), Some(Self::bit_b3_r8), Some(Self::bit_b3_r8), Some(Self::bit_b3_r8),
        // 0x80-0x8f
        Some(Self::res_b3_r3), Some(Self::res_b3_r3), Some(Self::res_b3_r3), Some(Self::res_b3_r3), Some(Self::res_b3_r3), Some(Self::res_b3_r3), Some(Self::res_b3_r3), Some(Self::res_b3_r3), Some(Self::res_b3_r3), Some(Self::res_b3_r3), Some(Self::res_b3_r3), Some(Self::res_b3_r3), Some(Self::res_b3_r3), Some(Self::res_b3_r3), Some(Self::res_b3_r3), Some(Self::res_b3_r3),
        // 0x90-0x9f
        Some(Self::res_b3_r3), Some(Self::res_b3_r3), Some(Self::res_b3_r3), Some(Self::res_b3_r3), Some(Self::res_b3_r3), Some(Self::res_b3_r3), Some(Self::res_b3_r3), Some(Self::res_b3_r3), Some(Self::res_b3_r3), Some(Self::res_b3_r3), Some(Self::res_b3_r3), Some(Self::res_b3_r3), Some(Self::res_b3_r3), Some(Self::res_b3_r3), Some(Self::res_b3_r3), Some(Self::res_b3_r3),
        // 0xa0-0xaf
        Some(Self::res_b3_r3), Some(Self::res_b3_r3), Some(Self::res_b3_r3), Some(Self::res_b3_r3), Some(Self::res_b3_r3), Some(Self::res_b3_r3), Some(Self::res_b3_r3), Some(Self::res_b3_r3), Some(Self::res_b3_r3), Some(Self::res_b3_r3), Some(Self::res_b3_r3), Some(Self::res_b3_r3), Some(Self::res_b3_r3), Some(Self::res_b3_r3), Some(Self::res_b3_r3), Some(Self::res_b3_r3),
        // 0xb0-0xbf
        Some(Self::res_b3_r3), Some(Self::res_b3_r3), Some(Self::res_b3_r3), Some(Self::res_b3_r3), Some(Self::res_b3_r3), Some(Self::res_b3_r3), Some(Self::res_b3_r3), Some(Self::res_b3_r3), Some(Self::res_b3_r3), Some(Self::res_b3_r3), Some(Self::res_b3_r3), Some(Self::res_b3_r3), Some(Self::res_b3_r3), Some(Self::res_b3_r3), Some(Self::res_b3_r3), Some(Self::res_b3_r3),
        // 0xc0-0xcf
        Some(Self::set_b3_r3), Some(Self::set_b3_r3), Some(Self::set_b3_r3), Some(Self::set_b3_r3), Some(Self::set_b3_r3), Some(Self::set_b3_r3), Some(Self::set_b3_r3), Some(Self::set_b3_r3), Some(Self::set_b3_r3), Some(Self::set_b3_r3), Some(Self::set_b3_r3), Some(Self::set_b3_r3), Some(Self::set_b3_r3), Some(Self::set_b3_r3), Some(Self::set_b3_r3), Some(Self::set_b3_r3),
        // 0xd0-0xdf
        Some(Self::set_b3_r3), Some(Self::set_b3_r3), Some(Self::set_b3_r3), Some(Self::set_b3_r3), Some(Self::set_b3_r3), Some(Self::set_b3_r3), Some(Self::set_b3_r3), Some(Self::set_b3_r3), Some(Self::set_b3_r3), Some(Self::set_b3_r3), Some(Self::set_b3_r3), Some(Self::set_b3_r3), Some(Self::set_b3_r3), Some(Self::set_b3_r3), Some(Self::set_b3_r3), Some(Self::set_b3_r3),
        // 0xe0-0xef
        Some(Self::set_b3_r3), Some(Self::set_b3_r3), Some(Self::set_b3_r3), Some(Self::set_b3_r3), Some(Self::set_b3_r3), Some(Self::set_b3_r3), Some(Self::set_b3_r3), Some(Self::set_b3_r3), Some(Self::set_b3_r3), Some(Self::set_b3_r3), Some(Self::set_b3_r3), Some(Self::set_b3_r3), Some(Self::set_b3_r3), Some(Self::set_b3_r3), Some(Self::set_b3_r3), Some(Self::set_b3_r3),
        // 0xf0-0xff
        Some(Self::set_b3_r3), Some(Self::set_b3_r3), Some(Self::set_b3_r3), Some(Self::set_b3_r3), Some(Self::set_b3_r3), Some(Self::set_b3_r3), Some(Self::set_b3_r3), Some(Self::set_b3_r3), Some(Self::set_b3_r3), Some(Self::set_b3_r3), Some(Self::set_b3_r3), Some(Self::set_b3_r3), Some(Self::set_b3_r3), Some(Self::set_b3_r3), Some(Self::set_b3_r3), Some(Self::set_b3_r3),
    ];

    /*
     * The ordering of the opcode functions is inspired by
     * https://gbdev.io/pandocs/CPU_Instruction_Set.html
     */

    fn unimplemented_opcode(&mut self, opcode: u8, is_cb: bool) -> Result<usize> {
        if is_cb {
            warn!(
                "CB-prefixed opcode not yet implemented: {opcode:#x} (pc={:#x})",
                self.rf.pc
            );
        } else {
            warn!(
                "Opcode not yet implemented: {opcode:#x} (pc={:#x})",
                self.rf.pc
            );
        }
        Ok(1)
    }

    fn nop(&mut self, _opcode: u8) -> Result<usize> {
        trace!("NOP");
        Ok(1)
    }

    fn ld_r16_imm16(&mut self, opcode: u8) -> Result<usize> {
        let nn = self.consume_16bit_direct()?;
        trace!("LD {},{nn:#x}", Self::get_r16_name(opcode >> 4));
        self.set_r16(opcode >> 4, nn);
        Ok(3)
    }

    fn ld_r16mem_a(&mut self, opcode: u8) -> Result<usize> {
        trace!("LD ({}), A", Self::get_r16mem_name(opcode >> 4));
        self.set_r16mem(opcode >> 4, self.rf.a)?;
        Ok(2)
    }

    fn ld_a_r16mem(&mut self, opcode: u8) -> Result<usize> {
        trace!("LD A, ({})", Self::get_r16mem_name(opcode >> 4));
        self.rf.a = self.get_r16mem(opcode >> 4)?;
        Ok(2)
    }

    fn ld_imm16mem_sp(&mut self, _opcode: u8) -> Result<usize> {
        let mut nn = self.consume_16bit_direct()?;

        let [sp_msb, sp_lsb] = self.rf.sp.to_be_bytes();

        self.write(nn, sp_lsb)?;
        nn = nn.wrapping_add(1);
        self.write(nn, sp_msb)?;

        Ok(5)
    }

    fn inc_r16(&mut self, opcode: u8) -> Result<usize> {
        let reg = opcode >> 4;
        trace!("INC {}", Self::get_r16_name(reg));
        self.set_r16(reg, self.get_r16(reg).wrapping_add(1));
        Ok(2)
    }

    fn dec_r16(&mut self, opcode: u8) -> Result<usize> {
        let reg = opcode >> 4;
        trace!("DEC {}", Self::get_r16_name(reg));
        self.set_r16(reg, self.get_r16(reg).wrapping_sub(1));
        Ok(2)
    }

    fn add_hl_r16(&mut self, opcode: u8) -> Result<usize> {
        const HL_REG: u8 = 2;
        let reg = (opcode & 0b00110000) >> 4;
        trace!("ADD HL,{}", Self::get_r16_name(reg));

        let lhs = self.get_r16(HL_REG);
        let rhs = self.get_r16(reg);
        let (result, carry) = lhs.overflowing_add(rhs);
        self.set_r16(HL_REG, result);

        self.rf.f.remove(Flags::N);
        self.rf.f.set(
            Flags::H,
            (((result & 0xfff).wrapping_add(rhs & 0xfff)) & 0x1000) == 0x1000,
        );
        self.rf.f.set(Flags::C, carry);

        Ok(2)
    }

    fn inc_r8(&mut self, opcode: u8) -> Result<usize> {
        let reg = opcode >> 3;
        trace!("INC {}", Self::get_r8_name(reg));

        let n = self.get_r8(reg)?;
        let new_n = n.wrapping_add(1);
        self.set_r8(reg, new_n)?;

        self.rf.f.set(Flags::H, ((n ^ 1 ^ new_n) & 0x10) == 0x10);
        self.rf.f.remove(Flags::N);
        self.rf.f.set(Flags::Z, new_n == 0);

        if reg == 6 {
            // (HL)
            Ok(3)
        } else {
            Ok(1)
        }
    }

    fn dec_r8(&mut self, opcode: u8) -> Result<usize> {
        let reg = opcode >> 3;
        trace!("DEC {}", Self::get_r8_name(reg));

        let n = self.get_r8(reg)?;
        let new_n = n.wrapping_sub(1);
        self.set_r8(reg, new_n)?;

        self.rf
            .f
            .set(Flags::H, (((n & 0xf).wrapping_sub(1 & 0xf)) & 0x10) == 0x10);
        self.rf.f.remove(Flags::N);
        self.rf.f.set(Flags::Z, new_n == 0);

        if reg == 6 {
            // (HL)
            Ok(3)
        } else {
            Ok(1)
        }
    }

    fn ld_r8_imm8(&mut self, opcode: u8) -> Result<usize> {
        let n = self.read_pc_inc()?;
        let reg = opcode >> 3;
        trace!("LD {},{n:#x}", Self::get_r8_name(opcode >> 3));
        self.set_r8(reg, n)?;

        if reg == 6 {
            // (HL)
            Ok(3)
        } else {
            Ok(2)
        }
    }

    fn rlca(&mut self, _opcode: u8) -> Result<usize> {
        trace!("RLCA");
        let mut a = self.rf.a;

        let a7 = (a & 0b10000000) >> 7;
        a = a.rotate_left(1);

        self.rf.f.remove(Flags::Z);
        self.rf.f.remove(Flags::N);
        self.rf.f.remove(Flags::H);
        self.rf.f.set(Flags::C, a7 == 1);

        self.rf.a = a;

        Ok(1)
    }

    fn rla(&mut self, _opcode: u8) -> Result<usize> {
        trace!("RLA");
        let mut a = self.rf.a;

        let a7 = (a & 0b10000000) >> 7;
        let carry_bit: u8 = if self.rf.f.contains(Flags::C) { 1 } else { 0 };
        a = (a << 1) | carry_bit;

        self.rf.f.remove(Flags::Z);
        self.rf.f.remove(Flags::N);
        self.rf.f.remove(Flags::H);
        self.rf.f.set(Flags::C, a7 == 1);

        self.rf.a = a;

        Ok(1)
    }

    fn rra(&mut self, _opcode: u8) -> Result<usize> {
        trace!("RRA");

        let a = self.rf.a;
        let curr0 = a & 0b00000001;
        let carry_bit: u8 = if self.rf.f.contains(Flags::C) { 1 } else { 0 };
        self.rf.a = a >> 1 | (carry_bit << 7);

        self.rf.f.remove(Flags::Z);
        self.rf.f.remove(Flags::N);
        self.rf.f.remove(Flags::H);
        self.rf.f.set(Flags::C, curr0 == 1);

        Ok(1)
    }

    fn cpl(&mut self, _opcode: u8) -> Result<usize> {
        trace!("CPL");
        self.rf.a = !self.rf.a;
        self.rf.f.insert(Flags::N);
        self.rf.f.insert(Flags::H);
        Ok(1)
    }

    fn jr_imm8(&mut self, _opcode: u8) -> Result<usize> {
        let e = self.read_pc_inc()?.cast_signed();
        trace!("JR {e:#x}");
        self.rf.pc = self.rf.pc.wrapping_add_signed(i16::from(e));
        Ok(3)
    }

    fn jr_cond_imm8(&mut self, opcode: u8) -> Result<usize> {
        let c = (opcode & 0b00011000) >> 3;
        let e = self.read_pc_inc()?.cast_signed();
        trace!(
            "JR {},{e:#x}",
            match c {
                0 => "NZ",
                1 => "Z",
                2 => "NC",
                3 => "C",
                _ => unreachable!(),
            }
        );

        let cond = match c {
            0 => !self.rf.f.contains(Flags::Z),
            1 => self.rf.f.contains(Flags::Z),
            2 => !self.rf.f.contains(Flags::C),
            3 => self.rf.f.contains(Flags::C),
            _ => unreachable!(),
        };

        if cond {
            self.rf.pc = self.rf.pc.wrapping_add_signed(i16::from(e));
            Ok(3)
        } else {
            Ok(2)
        }
    }

    fn stop(&mut self, _opcode: u8) -> Result<usize> {
        trace!("STOP");
        Err(eyre!("STOP encountered"))
        // todo: don't increase DIV
        // todo: reset DIV
        // todo: 1 tick
    }

    fn ld_r8_r8(&mut self, opcode: u8) -> Result<usize> {
        let r_dst = (opcode & 0b00111000) >> 3;
        let r_src = opcode & 0b00000111;
        trace!(
            "LD {},{}",
            Self::get_r8_name(r_dst),
            Self::get_r8_name(r_src)
        );
        self.set_r8(r_dst, self.get_r8(r_src)?)?;
        if r_dst == 6 || r_src == 6 {
            // (HL)
            Ok(2)
        } else {
            Ok(1)
        }
    }

    fn add_a_r8(&mut self, opcode: u8) -> Result<usize> {
        let reg = opcode & 0x7;
        trace!("ADD A,{}", Self::get_r8_name(reg));
        let rhs = self.get_r8(reg)?;
        let (result, carry) = self.rf.a.overflowing_add(rhs);

        self.rf.a = result;

        self.rf.f.set(Flags::Z, result == 0);
        self.rf.f.remove(Flags::N);
        self.rf.f.set(
            Flags::H,
            (((self.rf.a & 0xf).wrapping_add(rhs & 0xf)) & 0x10) == 0x10,
        );
        self.rf.f.set(Flags::C, carry);

        if reg == 6 {
            // (HL)
            Ok(2)
        } else {
            Ok(1)
        }
    }

    fn sub_a_r8(&mut self, opcode: u8) -> Result<usize> {
        let reg = opcode & 0b00000111;
        trace!("SUB A,{}", Self::get_r8_name(reg));
        let rhs = self.get_r8(reg)?;
        let (result, carry) = self.rf.a.overflowing_sub(rhs);

        self.rf.a = result;

        self.rf.f.set(Flags::Z, result == 0);
        self.rf.f.insert(Flags::N);
        self.rf.f.set(
            Flags::H,
            (((self.rf.a & 0xf).wrapping_sub(rhs & 0xf)) & 0x10) == 0x10,
        );
        self.rf.f.set(Flags::C, carry);

        if reg == 6 {
            // (HL)
            Ok(2)
        } else {
            Ok(1)
        }
    }

    fn sbc_a_r8(&mut self, opcode: u8) -> Result<usize> {
        let reg = opcode & 0b00000111;
        trace!("SBC {}", Self::get_r8_name(reg));

        let mut a = self.rf.a;
        let carry1;
        let carry2;
        (a, carry1) = a.overflowing_sub(reg);
        (a, carry2) = a.overflowing_sub(if self.rf.f.contains(Flags::C) { 1 } else { 0 });
        self.rf.a = a;

        self.rf.f.set(Flags::Z, self.rf.a == 0);
        self.rf.f.remove(Flags::N);
        self.rf.f.set(Flags::H, false); // FIXME
        self.rf.f.set(Flags::C, carry1 || carry2);

        if reg == 6 {
            // (HL)
            Ok(2)
        } else {
            Ok(1)
        }
    }

    fn and_a_r8(&mut self, opcode: u8) -> Result<usize> {
        let reg = opcode & 0b00000111;
        trace!("AND {}", Self::get_r8_name(reg));
        self.rf.a &= self.get_r8(reg)?;
        self.rf.f.set(Flags::Z, self.rf.a == 0);
        self.rf.f.remove(Flags::N);
        self.rf.f.insert(Flags::H);
        self.rf.f.remove(Flags::C);

        if reg == 6 {
            // (HL)
            Ok(2)
        } else {
            Ok(1)
        }
    }

    fn xor_a_r8(&mut self, opcode: u8) -> Result<usize> {
        let reg = opcode & 0b00000111;
        trace!("XOR {}", Self::get_r8_name(reg));
        self.rf.a ^= self.get_r8(reg)?;
        self.rf.f.remove(Flags::C);
        self.rf.f.remove(Flags::H);
        self.rf.f.remove(Flags::N);
        self.rf.f.set(Flags::Z, self.rf.a == 0);

        if reg == 6 {
            // (HL)
            Ok(2)
        } else {
            Ok(1)
        }
    }

    fn or_a_r8(&mut self, opcode: u8) -> Result<usize> {
        let reg = opcode & 0b00000111;
        trace!("OR {}", Self::get_r8_name(reg));
        self.rf.a |= self.get_r8(reg)?;
        self.rf.f.remove(Flags::C);
        self.rf.f.remove(Flags::H);
        self.rf.f.remove(Flags::N);
        self.rf.f.set(Flags::Z, self.rf.a == 0);

        if reg == 6 {
            // (HL)
            Ok(2)
        } else {
            Ok(1)
        }
    }

    fn cp_a_r8(&mut self, opcode: u8) -> Result<usize> {
        let reg = opcode & 0b00000111;
        trace!("CP {}", Self::get_r8_name(reg));
        let rhs = self.get_r8(reg)?;
        let (result, carry) = self.rf.a.overflowing_sub(rhs);

        self.rf.f.set(Flags::Z, result == 0);
        self.rf.f.insert(Flags::N);
        self.rf.f.set(
            Flags::H,
            (((self.rf.a & 0xf).wrapping_sub(rhs & 0xf)) & 0x10) == 0x10,
        );
        self.rf.f.set(Flags::C, carry);


        if reg == 6 {
            // (HL)
            Ok(2)
        } else {
            Ok(1)
        }
    }

    fn add_a_imm8(&mut self, _opcode: u8) -> Result<usize> {
        let n = self.read_pc_inc()?;
        trace!("ADD {n:#x}");

        let carry;
        (self.rf.a, carry) = self.rf.a.overflowing_add(n);

        self.rf.f.set(Flags::Z, self.rf.a == 0);
        self.rf.f.remove(Flags::N);
        self.rf.f.set(
            Flags::H,
            (((self.rf.a & 0xf).wrapping_add(n & 0xf)) & 0x10) == 0x10,
        );
        self.rf.f.set(Flags::C, carry);

        Ok(2)
    }

    fn adc_a_imm8(&mut self, _opcode: u8) -> Result<usize> {
        let n = self.read_pc_inc()?;
        trace!("ADC {n:#x}");

        let mut a = self.rf.a;
        let carry1;
        let carry2;
        (a, carry1) = a.overflowing_add(n);
        (a, carry2) = a.overflowing_add(if self.rf.f.contains(Flags::C) { 1 } else { 0 });
        self.rf.a = a;

        self.rf.f.set(Flags::Z, self.rf.a == 0);
        self.rf.f.remove(Flags::N);
        self.rf.f.set(Flags::H, false); // FIXME
        self.rf.f.set(Flags::C, carry1 || carry2);

        Ok(2)
    }

    fn sub_a_imm8(&mut self, _opcode: u8) -> Result<usize> {
        let n = self.read_pc_inc()?;
        trace!("SUB {}", n);

        let (result, carry) = self.rf.a.overflowing_sub(n);
        self.rf.a = result;

        self.rf.f.set(Flags::Z, result == 0);
        self.rf.f.insert(Flags::N);
        self.rf.f.set(
            Flags::H,
            (((self.rf.a & 0xf).wrapping_sub(n & 0xf)) & 0x10) == 0x10,
        );
        self.rf.f.set(Flags::C, carry);
        Ok(2)
    }

    fn sbc_a_imm8(&mut self, _opcode: u8) -> Result<usize> {
        let n = self.read_pc_inc()?;
        trace!("SBC {n:#x}");

        let mut a = self.rf.a;
        let carry1;
        let carry2;
        (a, carry1) = a.overflowing_sub(n);
        (a, carry2) = a.overflowing_sub(if self.rf.f.contains(Flags::C) { 1 } else { 0 });
        self.rf.a = a;

        self.rf.f.set(Flags::Z, self.rf.a == 0);
        self.rf.f.remove(Flags::N);
        self.rf.f.set(Flags::H, false); // FIXME
        self.rf.f.set(Flags::C, carry1 || carry2);

        Ok(2)
    }

    fn and_a_imm8(&mut self, _opcode: u8) -> Result<usize> {
        let n = self.read_pc_inc()?;
        trace!("AND {}", n);
        self.rf.a &= n;
        self.rf.f.set(Flags::Z, self.rf.a == 0);
        self.rf.f.remove(Flags::N);
        self.rf.f.insert(Flags::H);
        self.rf.f.remove(Flags::C);
        Ok(2)
    }

    fn xor_a_imm8(&mut self, _opcode: u8) -> Result<usize> {
        let n = self.read_pc_inc()?;
        trace!("XOR {n}");
        self.rf.a ^= n;
        self.rf.f.remove(Flags::C);
        self.rf.f.remove(Flags::H);
        self.rf.f.remove(Flags::N);
        self.rf.f.set(Flags::Z, self.rf.a == 0);
        Ok(2)
    }

    fn or_a_imm8(&mut self, _opcode: u8) -> Result<usize> {
        let n = self.read_pc_inc()?;
        trace!("OR {}", n);
        self.rf.a |= n;
        self.rf.f.set(Flags::Z, self.rf.a == 0);
        self.rf.f.remove(Flags::N);
        self.rf.f.insert(Flags::H);
        self.rf.f.remove(Flags::C);
        Ok(2)
    }

    fn cp_a_imm8(&mut self, _opcode: u8) -> Result<usize> {
        let n = self.read_pc_inc()?;
        trace!("CP {n:#x}");
        let (result, carry) = self.rf.a.overflowing_sub(n);

        self.rf.f.set(Flags::Z, result == 0);
        self.rf.f.insert(Flags::N);
        self.rf.f.set(
            Flags::H,
            (((self.rf.a & 0xf).wrapping_sub(n & 0xf)) & 0x10) == 0x10,
        );
        self.rf.f.set(Flags::C, carry);

        Ok(2)
    }

    fn ret_cond(&mut self, opcode: u8) -> Result<usize> {
        let c = (opcode & 0b00011000) >> 3;

        trace!(
            "RET {}",
            match c {
                0 => "NZ",
                1 => "Z",
                2 => "NC",
                3 => "C",
                _ => unreachable!(),
            }
        );

        let cond = match c {
            0 => !self.rf.f.contains(Flags::Z),
            1 => self.rf.f.contains(Flags::Z),
            2 => !self.rf.f.contains(Flags::C),
            3 => self.rf.f.contains(Flags::C),
            _ => unreachable!(),
        };

        if cond {
            let nn_lsb = self.read(self.rf.sp)?;
            self.rf.sp = self.rf.sp.wrapping_add(1);
            let nn_msb = self.read(self.rf.sp)?;
            self.rf.sp = self.rf.sp.wrapping_add(1);
            self.rf.pc = u16::from_le_bytes([nn_lsb, nn_msb]);
            Ok(5)
        } else {
            Ok(2)
        }
    }

    fn ret(&mut self, _opcode: u8) -> Result<usize> {
        trace!("RET");
        let nn_lsb = self.read(self.rf.sp)?;
        self.rf.sp = self.rf.sp.wrapping_add(1);
        let nn_msb = self.read(self.rf.sp)?;
        self.rf.sp = self.rf.sp.wrapping_add(1);

        self.rf.pc = u16::from_le_bytes([nn_lsb, nn_msb]);
        Ok(4)
    }

    fn reti(&mut self, _opcode: u8) -> Result<usize> {
        trace!("RETI");
        let nn_lsb = self.read(self.rf.sp)?;
        self.rf.sp = self.rf.sp.wrapping_add(1);
        let nn_msb = self.read(self.rf.sp)?;
        self.rf.sp = self.rf.sp.wrapping_add(1);

        self.rf.pc = u16::from_le_bytes([nn_lsb, nn_msb]);
        self.ioreg.interrupts_enabled = true;
        Ok(4)
    }

    fn jp_cond_imm16(&mut self, opcode: u8) -> Result<usize> {
        let c = (opcode & 0b00011000) >> 3;
        let nn = self.consume_16bit_direct()?;
        trace!(
            "JP {},{nn:#x}",
            match c {
                0 => "NZ",
                1 => "Z",
                2 => "NC",
                3 => "C",
                _ => unreachable!(),
            }
        );

        let cond = match c {
            0 => !self.rf.f.contains(Flags::Z),
            1 => self.rf.f.contains(Flags::Z),
            2 => !self.rf.f.contains(Flags::C),
            3 => self.rf.f.contains(Flags::C),
            _ => unreachable!(),
        };

        if cond {
            self.rf.pc = nn;
            Ok(4)
        } else {
            Ok(3)
        }
    }

    fn jp_imm16(&mut self, _opcode: u8) -> Result<usize> {
        let nn = self.consume_16bit_direct()?;
        trace!("JP {nn:#x}");
        self.rf.pc = nn;
        Ok(4)
    }

    fn jp_hl(&mut self, _opcode: u8) -> Result<usize> {
        trace!("JP HL");
        let hl = self.get_r16(2); // 2 = HL
        self.rf.pc = hl;
        Ok(1)
    }

    fn call_cond_imm16(&mut self, opcode: u8) -> Result<usize> {
        let c = (opcode & 0b00011000) >> 3;
        let nn = self.consume_16bit_direct()?;
        trace!(
            "CALL {},{nn:#x}",
            match c {
                0 => "NZ",
                1 => "Z",
                2 => "NC",
                3 => "C",
                _ => unreachable!(),
            }
        );

        let cond = match c {
            0 => !self.rf.f.contains(Flags::Z),
            1 => self.rf.f.contains(Flags::Z),
            2 => !self.rf.f.contains(Flags::C),
            3 => self.rf.f.contains(Flags::C),
            _ => unreachable!(),
        };

        if cond {
            let [pc_msb, pc_lsb] = self.rf.pc.to_be_bytes();

            self.rf.sp = self.rf.sp.wrapping_sub(1);
            self.write(self.rf.sp, pc_msb)?;
            self.rf.sp = self.rf.sp.wrapping_sub(1);
            self.write(self.rf.sp, pc_lsb)?;

            self.rf.pc = nn;
            Ok(6)
        } else {
            Ok(3)
        }
    }

    fn call_imm16(&mut self, _opcode: u8) -> Result<usize> {
        let nn = self.consume_16bit_direct()?;
        trace!("CALL {nn:#x}");
        let [pc_msb, pc_lsb] = self.rf.pc.to_be_bytes();

        self.rf.sp = self.rf.sp.wrapping_sub(1);
        self.write(self.rf.sp, pc_msb)?;
        self.rf.sp = self.rf.sp.wrapping_sub(1);
        self.write(self.rf.sp, pc_lsb)?;

        self.rf.pc = nn;

        Ok(6)
    }

    fn rst_tgt3(&mut self, opcode: u8) -> Result<usize> {
        let tgt = ((opcode & 0b00111000) >> 3) * 8;
        trace!("RST {tgt:#x}");
        let [pc_msb, pc_lsb] = self.rf.pc.to_be_bytes();

        self.rf.sp = self.rf.sp.wrapping_sub(1);
        self.write(self.rf.sp, pc_msb)?;
        self.rf.sp = self.rf.sp.wrapping_sub(1);
        self.write(self.rf.sp, pc_lsb)?;

        self.rf.pc = u16::from_be_bytes([0x00, tgt]);

        Ok(4)
    }

    fn pop_r16stk(&mut self, opcode: u8) -> Result<usize> {
        let reg = opcode << 2 >> 6;
        trace!("POP {}", Self::get_r16stk_name(reg));

        let lsb = self.read(self.rf.sp)?;
        self.rf.sp = self.rf.sp.wrapping_add(1);
        let msb = self.read(self.rf.sp)?;
        self.rf.sp = self.rf.sp.wrapping_add(1);

        self.set_r16stk(reg, u16::from_be_bytes([msb, lsb]));
        Ok(3)
    }

    fn push_r16stk(&mut self, opcode: u8) -> Result<usize> {
        let reg = opcode << 2 >> 6;
        trace!("PUSH {}", Self::get_r16stk_name(reg));

        let [r_msb, r_lsb] = self.get_r16stk(reg).to_be_bytes();
        self.rf.sp = self.rf.sp.wrapping_sub(1);
        self.write(self.rf.sp, r_msb)?;
        self.rf.sp = self.rf.sp.wrapping_sub(1);
        self.write(self.rf.sp, r_lsb)?;
        Ok(4)
    }

    fn ldh_cmem_a(&mut self, _opcode: u8) -> Result<usize> {
        trace!("LDH (C),A");
        let address = u16::from_be_bytes([0xff, self.rf.c]);
        self.write(address, self.rf.a)?;
        Ok(2)
    }

    fn ldh_imm8mem_a(&mut self, _opcode: u8) -> Result<usize> {
        let n = self.read_pc_inc()?;
        trace!("LDH ({n:#x}),A");
        let address = u16::from_be_bytes([0xff, n]);
        self.write(address, self.rf.a)?;
        Ok(3)
    }

    fn ld_imm16mem_a(&mut self, _opcode: u8) -> Result<usize> {
        let nn = self.consume_16bit_direct()?;
        trace!("LD ({nn:#x}),A");
        self.write(nn, self.rf.a)?;
        Ok(4)
    }

    fn ldh_a_cmem(&mut self, _opcode: u8) -> Result<usize> {
        trace!("LDH A,(C)");
        let address = u16::from_be_bytes([0xff, self.rf.a]);
        self.write(address, self.rf.c)?;
        Ok(2)
    }

    fn ldh_a_imm8mem(&mut self, _opcode: u8) -> Result<usize> {
        let n = self.read_pc_inc()?;
        trace!("LDH A,({n:#x})");
        self.rf.a = self.read(u16::from_be_bytes([0xff, n]))?;
        Ok(3)
    }

    fn ld_a_imm16mem(&mut self, _opcode: u8) -> Result<usize> {
        let nn = self.consume_16bit_direct()?;
        trace!("LD A,({nn:#x})");
        self.rf.a = self.read(nn)?;
        Ok(4)
    }

    fn add_sp_imm8(&mut self, _opcode: u8) -> Result<usize> {
        let e = self.read_pc_inc()?.cast_signed();
        let (result, carry) = self.rf.sp.overflowing_add_signed(e.into());
        self.rf.sp = result;

        self.rf.f.remove(Flags::Z);
        self.rf.f.remove(Flags::N);
        self.rf.f.set(Flags::H, false); // FIXME
        self.rf.f.set(Flags::C, carry);
        Ok(4)
    }

    fn ld_hl_spimm8(&mut self, _opcode: u8) -> Result<usize> {
        let e = self.read_pc_inc()?.cast_signed();
        let (result, carry) = self.rf.sp.overflowing_add_signed(e.into());
        self.set_r16(2, result); // 2 = HL

        self.rf.f.remove(Flags::Z);
        self.rf.f.remove(Flags::N);
        self.rf.f.set(Flags::H, false); // FIXME
        self.rf.f.set(Flags::C, carry);

        Ok(3)
    }

    fn ld_sp_hl(&mut self, _opcode: u8) -> Result<usize> {
        self.rf.sp = self.get_r16(2); // 2 = HL
        Ok(2)
    }

    fn di(&mut self, _opcode: u8) -> Result<usize> {
        trace!("DI");
        self.ioreg.interrupts_enabled = false;
        Ok(1)
    }

    fn ei(&mut self, _opcode: u8) -> Result<usize> {
        trace!("EI");
        self.ioreg.interrupts_enabled = true;
        Ok(1)
    }

    /*
     * CB prefix opcodes
     */

    fn rl_r8(&mut self, opcode: u8) -> Result<usize> {
        let reg = opcode & !0x10;
        trace!("RL {}", Self::get_r8_name(reg));

        let mut curr = self.get_r8(reg)?;
        let curr7 = (curr & 0b10000000) >> 7;
        let carry_bit: u8 = if self.rf.f.contains(Flags::C) { 1 } else { 0 };
        curr = (curr << 1) | carry_bit;

        self.rf.f.set(Flags::Z, curr == 0);
        self.rf.f.remove(Flags::N);
        self.rf.f.remove(Flags::H);
        self.rf.f.set(Flags::C, curr7 == 1);

        self.set_r8(reg, curr)?;
        Ok(2)
    }

    fn rr_r8(&mut self, opcode: u8) -> Result<usize> {
        let reg = opcode & 0b00000111;
        trace!("RR {}", Self::get_r8_name(reg));

        let mut curr = self.get_r8(reg)?;
        let curr0 = curr & 0b00000001;
        let carry_bit: u8 = if self.rf.f.contains(Flags::C) { 1 } else { 0 };
        curr = curr >> 1 | (carry_bit << 7);

        self.rf.f.set(Flags::Z, curr == 0);
        self.rf.f.remove(Flags::N);
        self.rf.f.remove(Flags::H);
        self.rf.f.set(Flags::C, curr0 == 1);

        Ok(2)
    }

    fn sla_r8(&mut self, opcode: u8) -> Result<usize> {
        let reg = opcode & 0b00000111;
        trace!("SLA {}", Self::get_r8_name(reg));

        let mut r = self.get_r8(reg)?;
        let r7 = (r & 0b10000000) >> 7;
        r <<= 1;
        self.set_r8(reg, r)?;

        self.rf.f.set(Flags::Z, r == 0);
        self.rf.f.remove(Flags::N);
        self.rf.f.remove(Flags::H);
        self.rf.f.set(Flags::C, r7 == 1);

        Ok(2)
    }

    fn swap_r8(&mut self, opcode: u8) -> Result<usize> {
        let reg = opcode & 0b00000111;
        trace!("SWAP {}", Self::get_r8_name(reg));

        let r = self.get_r8(reg)?.rotate_right(4);
        self.set_r8(reg, r)?;

        self.rf.f.set(Flags::Z, r == 0);
        self.rf.f.remove(Flags::N);
        self.rf.f.remove(Flags::H);
        self.rf.f.remove(Flags::C);

        Ok(2)
    }

    fn srl_r8(&mut self, opcode: u8) -> Result<usize> {
        let reg = opcode & 0b00000111;

        let mut r = self.get_r8(reg)?;
        self.rf.f.set(Flags::C, r & 0x1 == 1);
        r >>= 1;
        self.rf.f.set(Flags::Z, r == 0);
        self.rf.f.remove(Flags::N);
        self.rf.f.remove(Flags::H);

        Ok(2)
    }

    fn bit_b3_r8(&mut self, opcode: u8) -> Result<usize> {
        let bit = opcode << 2 >> 5;
        let reg = opcode & !0xf8;

        trace!("BIT {bit},{}", Self::get_r8_name(reg));
        if self.get_r8(reg)? & (1 << bit) == 0 {
            self.rf.f.insert(Flags::Z);
        } else {
            self.rf.f.remove(Flags::Z);
        }

        self.rf.f.remove(Flags::N);
        self.rf.f.insert(Flags::H);
        Ok(2)
    }

    fn res_b3_r3(&mut self, opcode: u8) -> Result<usize> {
        let bit = opcode << 2 >> 5;
        let reg = opcode & !0xf8;
        trace!("RES {bit},{}", Self::get_r8_name(reg));

        let r = self.get_r8(reg)?;
        self.set_r8(reg, r & !(1 << bit))?;

        Ok(2)
    }

    fn set_b3_r3(&mut self, opcode: u8) -> Result<usize> {
        let bit = opcode << 2 >> 5;
        let reg = opcode & !0xf8;
        trace!("SET {bit},{}", Self::get_r8_name(reg));

        let hl = self.get_r16(2); // 2 = HL
        let data = self.read(hl)?;
        let result = data | (1 << bit);

        self.write(hl, result)?;

        Ok(4)
    }
}
