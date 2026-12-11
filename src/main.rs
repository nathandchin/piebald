mod display;

use display::{Display, SCANLINES_PER_FRAME};

use std::{
    collections::HashMap,
    fs::File,
    io::{Read, Write},
    time::{Duration, Instant},
};

use bitflags::bitflags;
use clap::Parser;
use eyre::{Context, OptionExt, Result, eyre};
use log::{debug, trace, warn};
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
        if self.cycles_since_tima_inc > m_cycles_tac {
            for _ in 0..self.cycles_since_tima_inc / m_cycles_tac {
                if let Some(new_tima) = self[IoRegisterOffset::TIMA].checked_add(1) {
                    self[IoRegisterOffset::TIMA] = new_tima;
                } else {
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
struct Gameboy {
    cpu: SimpleDmg,
    display: Display,
}

impl Gameboy {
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

            frame += 1;

            self.display.draw(frame, &self.cpu.ioreg)?;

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
struct SimpleDmg {
    rf: RegisterFile,

    // This is used in test mode to test opcodes without any memory mapping or IO registers. If this
    // is not None, then the below memory regions are used.
    //
    // TODO: extract this into a MemoryMap trait that has different implementations for test and for
    // normal use.
    //
    // We use a HashMap here instead of a flat array because, although the tests supposedly require
    // 64K of memory, most of the test cases just rely a handful of spots in memory, so 64K per test
    // per opcode would be insanely wasteful.
    flat_ram: Option<HashMap<u16, u8>>,

    vram: Vec<u8>,
    oam: Vec<u8>,
    ram: Vec<u8>, // stores both WRAM banks as well as HRAM
    rom: Vec<u8>,
    wom: Vec<u8>, // WOM :)
    boot_rom: Vec<u8>,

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

type OpcodeFn = fn(&mut SimpleDmg, opcode: u8) -> Result<usize, eyre::ErrReport>;

impl SimpleDmg {
    pub fn new_with_bootrom(boot_rom: &[u8], rom: &[u8], serial: Option<File>) -> Self {
        let ram = vec![0; WRAM_SIZE + HRAM_SIZE];

        Self {
            rf: RegisterFile::default(),
            flat_ram: None,
            ram,
            vram: vec![0; VRAM_SIZE],
            oam: vec![0; OAM_SIZE],
            rom: rom.to_vec(),
            wom: vec![],
            boot_rom: boot_rom.to_vec(),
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
        if let Some(map) = &self.flat_ram {
            let res = map.get(&address).unwrap_or(&0);
            return Ok(*res);
        }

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
        if let Some(map) = &mut self.flat_ram {
            map.insert(address, data);
            return Ok(());
        }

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
            check_cycles!(self.step_m_cycle()?);
        }

        Ok(cycles)
    }

    fn step_m_cycle(&mut self) -> Result<usize> {
        // Get next opcode
        let mut cb_prefixed = false;
        let mut opcode = self.read_pc_inc()?;
        debug!("pc:{:#x}, opcode:{:#x}", self.rf.pc, opcode);
        if opcode == 0xcb {
            cb_prefixed = true;
            opcode = self.read_pc_inc()?;
            debug!("pc:{:#x}, opcode:{:#x}", self.rf.pc, opcode);
        }

        if cb_prefixed {
            Self::CB_OPCODES[usize::from(opcode)](self, opcode)
        } else {
            Self::OPCODES[usize::from(opcode)](self, opcode)
        }
    }

    #[rustfmt::skip]
    const OPCODES: [OpcodeFn; 256] = [
        // 0x00-0x0f
        Self::nop, Self::ld_r16_imm16, Self::ld_r16mem_a, Self::inc_r16, Self::inc_r8, Self::dec_r8, Self::ld_r8_imm8, Self::rlca, Self::ld_imm16mem_sp, Self::add_hl_r16, Self::ld_a_r16mem, Self::dec_r16, Self::inc_r8, Self::dec_r8, Self::ld_r8_imm8, Self::rrca,
        // 0x10-0x1f
        Self::stop, Self::ld_r16_imm16, Self::ld_r16mem_a, Self::inc_r16, Self::inc_r8, Self::dec_r8, Self::ld_r8_imm8, Self::rla, Self::jr_imm8, Self::add_hl_r16, Self::ld_a_r16mem, Self::dec_r16, Self::inc_r8, Self::dec_r8, Self::ld_r8_imm8, Self::rra,
        // 0x20-0x2f
        Self::jr_cond_imm8, Self::ld_r16_imm16, Self::ld_r16mem_a, Self::inc_r16, Self::inc_r8, Self::dec_r8, Self::ld_r8_imm8, Self::daa, Self::jr_cond_imm8, Self::add_hl_r16, Self::ld_a_r16mem, Self::dec_r16, Self::inc_r8, Self::dec_r8, Self::ld_r8_imm8, Self::cpl,
        // 0x30-0x3f
        Self::jr_cond_imm8, Self::ld_r16_imm16, Self::ld_r16mem_a, Self::inc_r16, Self::inc_r8, Self::dec_r8, Self::ld_r8_imm8, Self::scf, Self::jr_cond_imm8, Self::add_hl_r16, Self::ld_a_r16mem, Self::dec_r16, Self::inc_r8, Self::dec_r8, Self::ld_r8_imm8, Self::ccf,
        // 0x40-0x4f
        Self::ld_r8_r8, Self::ld_r8_r8, Self::ld_r8_r8, Self::ld_r8_r8, Self::ld_r8_r8, Self::ld_r8_r8, Self::ld_r8_r8, Self::ld_r8_r8, Self::ld_r8_r8, Self::ld_r8_r8, Self::ld_r8_r8, Self::ld_r8_r8, Self::ld_r8_r8, Self::ld_r8_r8, Self::ld_r8_r8, Self::ld_r8_r8,
        // 0x50-0x5f
        Self::ld_r8_r8, Self::ld_r8_r8, Self::ld_r8_r8, Self::ld_r8_r8, Self::ld_r8_r8, Self::ld_r8_r8, Self::ld_r8_r8, Self::ld_r8_r8, Self::ld_r8_r8, Self::ld_r8_r8, Self::ld_r8_r8, Self::ld_r8_r8, Self::ld_r8_r8, Self::ld_r8_r8, Self::ld_r8_r8, Self::ld_r8_r8,
        // 0x60-0x6f
        Self::ld_r8_r8, Self::ld_r8_r8, Self::ld_r8_r8, Self::ld_r8_r8, Self::ld_r8_r8, Self::ld_r8_r8, Self::ld_r8_r8, Self::ld_r8_r8, Self::ld_r8_r8, Self::ld_r8_r8, Self::ld_r8_r8, Self::ld_r8_r8, Self::ld_r8_r8, Self::ld_r8_r8, Self::ld_r8_r8, Self::ld_r8_r8,
        // 0x70-0x7f
        Self::ld_r8_r8, Self::ld_r8_r8, Self::ld_r8_r8, Self::ld_r8_r8, Self::ld_r8_r8, Self::ld_r8_r8, Self::halt, Self::ld_r8_r8, Self::ld_r8_r8, Self::ld_r8_r8, Self::ld_r8_r8, Self::ld_r8_r8, Self::ld_r8_r8, Self::ld_r8_r8, Self::ld_r8_r8, Self::ld_r8_r8,
        // 0x80-0x8f
        Self::add_a_r8, Self::add_a_r8, Self::add_a_r8, Self::add_a_r8, Self::add_a_r8, Self::add_a_r8, Self::add_a_r8, Self::add_a_r8, Self::adc_a_r8, Self::adc_a_r8, Self::adc_a_r8, Self::adc_a_r8, Self::adc_a_r8, Self::adc_a_r8, Self::adc_a_r8, Self::adc_a_r8,
        // 0x90-0x9f
        Self::sub_a_r8, Self::sub_a_r8, Self::sub_a_r8, Self::sub_a_r8, Self::sub_a_r8, Self::sub_a_r8, Self::sub_a_r8, Self::sub_a_r8, Self::sbc_a_r8, Self::sbc_a_r8, Self::sbc_a_r8, Self::sbc_a_r8, Self::sbc_a_r8, Self::sbc_a_r8, Self::sbc_a_r8, Self::sbc_a_r8,
        // 0xa0-0xaf
        Self::and_a_r8, Self::and_a_r8, Self::and_a_r8, Self::and_a_r8, Self::and_a_r8, Self::and_a_r8, Self::and_a_r8, Self::and_a_r8, Self::xor_a_r8, Self::xor_a_r8, Self::xor_a_r8, Self::xor_a_r8, Self::xor_a_r8, Self::xor_a_r8, Self::xor_a_r8, Self::xor_a_r8,
        // 0xb0-0xbf
        Self::or_a_r8, Self::or_a_r8, Self::or_a_r8, Self::or_a_r8, Self::or_a_r8, Self::or_a_r8, Self::or_a_r8, Self::or_a_r8, Self::cp_a_r8, Self::cp_a_r8, Self::cp_a_r8, Self::cp_a_r8, Self::cp_a_r8, Self::cp_a_r8, Self::cp_a_r8, Self::cp_a_r8,
        // 0xc0-0xcf
        Self::ret_cond, Self::pop_r16stk, Self::jp_cond_imm16, Self::jp_imm16, Self::call_cond_imm16, Self::push_r16stk, Self::add_a_imm8, Self::rst_tgt3, Self::ret_cond, Self::ret, Self::jp_cond_imm16, Self::illegal, Self::call_cond_imm16, Self::call_imm16, Self::adc_a_imm8, Self::rst_tgt3,
        // 0xd0-0xdf
        Self::ret_cond, Self::pop_r16stk, Self::jp_cond_imm16, Self::illegal, Self::call_cond_imm16, Self::push_r16stk, Self::sub_a_imm8, Self::rst_tgt3, Self::ret_cond, Self::reti, Self::jp_cond_imm16, Self::illegal, Self::call_cond_imm16, Self::illegal, Self::sbc_a_imm8, Self::rst_tgt3,
        // 0xe0-0xef
        Self::ldh_imm8mem_a, Self::pop_r16stk, Self::ldh_cmem_a, Self::illegal, Self::illegal, Self::push_r16stk, Self::and_a_imm8, Self::rst_tgt3, Self::add_sp_imm8, Self::jp_hl, Self::ld_imm16mem_a, Self::illegal, Self::illegal, Self::illegal, Self::xor_a_imm8, Self::rst_tgt3,
        // 0xf0-0xff
        Self::ldh_a_imm8mem, Self::pop_r16stk, Self::ldh_a_cmem, Self::di, Self::illegal, Self::push_r16stk, Self::or_a_imm8, Self::rst_tgt3, Self::ld_hl_spimm8, Self::ld_sp_hl, Self::ld_a_imm16mem, Self::ei, Self::illegal, Self::illegal, Self::cp_a_imm8, Self::rst_tgt3,
    ];

    #[rustfmt::skip]
    const CB_OPCODES: [OpcodeFn; 256] = [
        // 0x00-0x0f
        Self::rlc_r8, Self::rlc_r8, Self::rlc_r8, Self::rlc_r8, Self::rlc_r8, Self::rlc_r8, Self::rlc_r8, Self::rlc_r8, Self::rrc_r8, Self::rrc_r8, Self::rrc_r8, Self::rrc_r8, Self::rrc_r8, Self::rrc_r8, Self::rrc_r8, Self::rrc_r8,
        // 0x10-0x1f
        Self::rl_r8, Self::rl_r8, Self::rl_r8, Self::rl_r8, Self::rl_r8, Self::rl_r8, Self::rl_r8, Self::rl_r8, Self::rr_r8, Self::rr_r8, Self::rr_r8, Self::rr_r8, Self::rr_r8, Self::rr_r8, Self::rr_r8, Self::rr_r8,
        // 0x20-0x2f
        Self::sla_r8, Self::sla_r8, Self::sla_r8, Self::sla_r8, Self::sla_r8, Self::sla_r8, Self::sla_r8, Self::sla_r8, Self::sra_r8, Self::sra_r8, Self::sra_r8, Self::sra_r8, Self::sra_r8, Self::sra_r8, Self::sra_r8, Self::sra_r8,
        // 0x30-0x3f
        Self::swap_r8, Self::swap_r8, Self::swap_r8, Self::swap_r8, Self::swap_r8, Self::swap_r8, Self::swap_r8, Self::swap_r8, Self::srl_r8, Self::srl_r8, Self::srl_r8, Self::srl_r8, Self::srl_r8, Self::srl_r8, Self::srl_r8, Self::srl_r8,
        // 0x40-0x4f
        Self::bit_b3_r8, Self::bit_b3_r8, Self::bit_b3_r8, Self::bit_b3_r8, Self::bit_b3_r8, Self::bit_b3_r8, Self::bit_b3_r8, Self::bit_b3_r8, Self::bit_b3_r8, Self::bit_b3_r8, Self::bit_b3_r8, Self::bit_b3_r8, Self::bit_b3_r8, Self::bit_b3_r8, Self::bit_b3_r8, Self::bit_b3_r8,
        // 0x50-0x5f
        Self::bit_b3_r8, Self::bit_b3_r8, Self::bit_b3_r8, Self::bit_b3_r8, Self::bit_b3_r8, Self::bit_b3_r8, Self::bit_b3_r8, Self::bit_b3_r8, Self::bit_b3_r8, Self::bit_b3_r8, Self::bit_b3_r8, Self::bit_b3_r8, Self::bit_b3_r8, Self::bit_b3_r8, Self::bit_b3_r8, Self::bit_b3_r8,
        // 0x60-0x6f
        Self::bit_b3_r8, Self::bit_b3_r8, Self::bit_b3_r8, Self::bit_b3_r8, Self::bit_b3_r8, Self::bit_b3_r8, Self::bit_b3_r8, Self::bit_b3_r8, Self::bit_b3_r8, Self::bit_b3_r8, Self::bit_b3_r8, Self::bit_b3_r8, Self::bit_b3_r8, Self::bit_b3_r8, Self::bit_b3_r8, Self::bit_b3_r8,
        // 0x70-0x7f
        Self::bit_b3_r8, Self::bit_b3_r8, Self::bit_b3_r8, Self::bit_b3_r8, Self::bit_b3_r8, Self::bit_b3_r8, Self::bit_b3_r8, Self::bit_b3_r8, Self::bit_b3_r8, Self::bit_b3_r8, Self::bit_b3_r8, Self::bit_b3_r8, Self::bit_b3_r8, Self::bit_b3_r8, Self::bit_b3_r8, Self::bit_b3_r8,
        // 0x80-0x8f
        Self::res_b3_r3, Self::res_b3_r3, Self::res_b3_r3, Self::res_b3_r3, Self::res_b3_r3, Self::res_b3_r3, Self::res_b3_r3, Self::res_b3_r3, Self::res_b3_r3, Self::res_b3_r3, Self::res_b3_r3, Self::res_b3_r3, Self::res_b3_r3, Self::res_b3_r3, Self::res_b3_r3, Self::res_b3_r3,
        // 0x90-0x9f
        Self::res_b3_r3, Self::res_b3_r3, Self::res_b3_r3, Self::res_b3_r3, Self::res_b3_r3, Self::res_b3_r3, Self::res_b3_r3, Self::res_b3_r3, Self::res_b3_r3, Self::res_b3_r3, Self::res_b3_r3, Self::res_b3_r3, Self::res_b3_r3, Self::res_b3_r3, Self::res_b3_r3, Self::res_b3_r3,
        // 0xa0-0xaf
        Self::res_b3_r3, Self::res_b3_r3, Self::res_b3_r3, Self::res_b3_r3, Self::res_b3_r3, Self::res_b3_r3, Self::res_b3_r3, Self::res_b3_r3, Self::res_b3_r3, Self::res_b3_r3, Self::res_b3_r3, Self::res_b3_r3, Self::res_b3_r3, Self::res_b3_r3, Self::res_b3_r3, Self::res_b3_r3,
        // 0xb0-0xbf
        Self::res_b3_r3, Self::res_b3_r3, Self::res_b3_r3, Self::res_b3_r3, Self::res_b3_r3, Self::res_b3_r3, Self::res_b3_r3, Self::res_b3_r3, Self::res_b3_r3, Self::res_b3_r3, Self::res_b3_r3, Self::res_b3_r3, Self::res_b3_r3, Self::res_b3_r3, Self::res_b3_r3, Self::res_b3_r3,
        // 0xc0-0xcf
        Self::set_b3_r3, Self::set_b3_r3, Self::set_b3_r3, Self::set_b3_r3, Self::set_b3_r3, Self::set_b3_r3, Self::set_b3_r3, Self::set_b3_r3, Self::set_b3_r3, Self::set_b3_r3, Self::set_b3_r3, Self::set_b3_r3, Self::set_b3_r3, Self::set_b3_r3, Self::set_b3_r3, Self::set_b3_r3,
        // 0xd0-0xdf
        Self::set_b3_r3, Self::set_b3_r3, Self::set_b3_r3, Self::set_b3_r3, Self::set_b3_r3, Self::set_b3_r3, Self::set_b3_r3, Self::set_b3_r3, Self::set_b3_r3, Self::set_b3_r3, Self::set_b3_r3, Self::set_b3_r3, Self::set_b3_r3, Self::set_b3_r3, Self::set_b3_r3, Self::set_b3_r3,
        // 0xe0-0xef
        Self::set_b3_r3, Self::set_b3_r3, Self::set_b3_r3, Self::set_b3_r3, Self::set_b3_r3, Self::set_b3_r3, Self::set_b3_r3, Self::set_b3_r3, Self::set_b3_r3, Self::set_b3_r3, Self::set_b3_r3, Self::set_b3_r3, Self::set_b3_r3, Self::set_b3_r3, Self::set_b3_r3, Self::set_b3_r3,
        // 0xf0-0xff
        Self::set_b3_r3, Self::set_b3_r3, Self::set_b3_r3, Self::set_b3_r3, Self::set_b3_r3, Self::set_b3_r3, Self::set_b3_r3, Self::set_b3_r3, Self::set_b3_r3, Self::set_b3_r3, Self::set_b3_r3, Self::set_b3_r3, Self::set_b3_r3, Self::set_b3_r3, Self::set_b3_r3, Self::set_b3_r3,
    ];

    /*
     * The ordering of the opcode functions is inspired by
     * https://gbdev.io/pandocs/CPU_Instruction_Set.html
     */

    fn illegal(&mut self, opcode: u8) -> Result<usize> {
        warn!(
            "Illegal opcode: {opcode:#x} (pc={:#x})",
            self.rf.pc
        );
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
            (((lhs & 0xfff).wrapping_add(rhs & 0xfff)) & 0x1000) == 0x1000,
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
        self.rf.f.insert(Flags::N);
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

    fn rrca(&mut self, _opcode: u8) -> Result<usize> {
        trace!("RRCA");
        let b0 = self.rf.a & 1;
        self.rf.a = (b0 << 7) | (self.rf.a >> 1);

        self.rf.f.remove(Flags::Z);
        self.rf.f.remove(Flags::N);
        self.rf.f.remove(Flags::H);
        self.rf.f.set(Flags::C, b0 == 1);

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

    fn daa(&mut self, _opcode: u8) -> Result<usize> {
        // This implementation is adapted from https://blog.ollien.com/posts/gb-daa/

        trace!("DAA");
        let mut offset: u8 = 0;

        let a = self.rf.a;
        let sub = self.rf.f.contains(Flags::N);

        if (!sub && a & 0xF > 0x09) || self.rf.f.contains(Flags::H) {
            offset |= 0x06;
        }

        if (!sub && a > 0x99) || self.rf.f.contains(Flags::C) {
            offset |= 0x60;
            self.rf.f.insert(Flags::C);
        } else {
            self.rf.f.remove(Flags::C);
        }

        self.rf.a = if sub {
            a.wrapping_sub(offset)
        } else {
            a.wrapping_add(offset)
        };

        self.rf.f.set(Flags::Z, self.rf.a == 0);
        self.rf.f.remove(Flags::H);

        Ok(1)
    }

    fn cpl(&mut self, _opcode: u8) -> Result<usize> {
        trace!("CPL");
        self.rf.a = !self.rf.a;
        self.rf.f.insert(Flags::N);
        self.rf.f.insert(Flags::H);
        Ok(1)
    }

    fn scf(&mut self, _opcode: u8) -> Result<usize> {
        self.rf.f.remove(Flags::N);
        self.rf.f.remove(Flags::H);
        self.rf.f.insert(Flags::C);
        Ok(1)
    }

    fn ccf(&mut self, _opcode: u8) -> Result<usize> {
        self.rf.f.remove(Flags::N);
        self.rf.f.remove(Flags::H);
        self.rf.f.set(Flags::C, !self.rf.f.contains(Flags::C));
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

    fn halt(&mut self, _opcode: u8) -> Result<usize> {
        Ok(1)
    }

    fn add_a_r8(&mut self, opcode: u8) -> Result<usize> {
        let reg = opcode & 0x7;
        trace!("ADD A,{}", Self::get_r8_name(reg));
        let rhs = self.get_r8(reg)?;
        let (result, carry) = self.rf.a.overflowing_add(rhs);

        self.rf.f.set(
            Flags::H,
            (((self.rf.a & 0xf).wrapping_add(rhs & 0xf)) & 0x10) == 0x10,
        );

        self.rf.a = result;

        self.rf.f.set(Flags::Z, result == 0);
        self.rf.f.remove(Flags::N);
        self.rf.f.set(Flags::C, carry);

        if reg == 6 {
            // (HL)
            Ok(2)
        } else {
            Ok(1)
        }
    }

    fn adc_a_r8(&mut self, opcode: u8) -> Result<usize> {
        let reg = opcode & 0b00000111;
        trace!("ADC {}", Self::get_r8_name(reg));

        let rhs1 = self.get_r8(reg)?;
        let (a1, carry1) = self.rf.a.overflowing_add(rhs1);
        let hc1 = ((self.rf.a & 0xf).wrapping_add(rhs1 & 0xf) & 0x10) == 0x10;

        let rhs2 = if self.rf.f.contains(Flags::C) { 1 } else { 0 };
        let (a2, carry2) = a1.overflowing_add(rhs2);
        let hc2 = ((a1 & 0xf).wrapping_add(rhs2 & 0xf) & 0x10) == 0x10;

        self.rf.a = a2;

        self.rf.f.set(Flags::Z, self.rf.a == 0);
        self.rf.f.remove(Flags::N);
        self.rf.f.set(Flags::H, hc1 || hc2);
        self.rf.f.set(Flags::C, carry1 || carry2);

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

        self.rf.f.set(
            Flags::H,
            (((self.rf.a & 0xf).wrapping_sub(rhs & 0xf)) & 0x10) == 0x10,
        );

        self.rf.a = result;

        self.rf.f.set(Flags::Z, result == 0);
        self.rf.f.insert(Flags::N);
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

        let rhs1 = self.get_r8(reg)?;
        let (a1, carry1) = self.rf.a.overflowing_sub(rhs1);
        let hc1 = ((self.rf.a & 0xf).wrapping_sub(rhs1 & 0xf) & 0x10) == 0x10;

        let rhs2 = if self.rf.f.contains(Flags::C) { 1 } else { 0 };
        let (a2, carry2) = a1.overflowing_sub(rhs2);
        let hc2 = ((a1 & 0xf).wrapping_sub(rhs2 & 0xf) & 0x10) == 0x10;

        self.rf.a = a2;

        self.rf.f.set(Flags::Z, self.rf.a == 0);
        self.rf.f.insert(Flags::N);
        self.rf.f.set(Flags::H, hc1 || hc2);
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

        let (result, carry) = self.rf.a.overflowing_add(n);

        self.rf.f.set(Flags::Z, result == 0);
        self.rf.f.remove(Flags::N);
        self.rf.f.set(
            Flags::H,
            (((self.rf.a & 0xf).wrapping_add(n & 0xf)) & 0x10) == 0x10,
        );
        self.rf.f.set(Flags::C, carry);

        self.rf.a = result;

        Ok(2)
    }

    fn adc_a_imm8(&mut self, _opcode: u8) -> Result<usize> {
        let n = self.read_pc_inc()?;
        trace!("ADC {n:#x}");

        let rhs1 = n;
        let (a1, carry1) = self.rf.a.overflowing_add(rhs1);
        let hc1 = ((self.rf.a & 0xf).wrapping_add(rhs1 & 0xf) & 0x10) == 0x10;

        let rhs2 = if self.rf.f.contains(Flags::C) { 1 } else { 0 };
        let (a2, carry2) = a1.overflowing_add(rhs2);
        let hc2 = ((a1 & 0xf).wrapping_add(rhs2 & 0xf) & 0x10) == 0x10;

        self.rf.a = a2;

        self.rf.f.set(Flags::Z, self.rf.a == 0);
        self.rf.f.remove(Flags::N);
        self.rf.f.set(Flags::H, hc1 || hc2);
        self.rf.f.set(Flags::C, carry1 || carry2);

        Ok(2)
    }

    fn sub_a_imm8(&mut self, _opcode: u8) -> Result<usize> {
        let n = self.read_pc_inc()?;
        trace!("SUB {}", n);

        let (result, carry) = self.rf.a.overflowing_sub(n);

        self.rf.f.set(Flags::Z, result == 0);
        self.rf.f.insert(Flags::N);
        self.rf.f.set(
            Flags::H,
            (((self.rf.a & 0xf).wrapping_sub(n & 0xf)) & 0x10) == 0x10,
        );
        self.rf.f.set(Flags::C, carry);

        self.rf.a = result;

        Ok(2)
    }

    fn sbc_a_imm8(&mut self, _opcode: u8) -> Result<usize> {
        let n = self.read_pc_inc()?;
        trace!("SBC {n:#x}");

        let rhs1 = n;
        let (a1, carry1) = self.rf.a.overflowing_sub(rhs1);
        let hc1 = ((self.rf.a & 0xf).wrapping_sub(rhs1 & 0xf) & 0x10) == 0x10;

        let rhs2 = if self.rf.f.contains(Flags::C) { 1 } else { 0 };
        let (a2, carry2) = a1.overflowing_sub(rhs2);
        let hc2 = ((a1 & 0xf).wrapping_sub(rhs2 & 0xf) & 0x10) == 0x10;

        self.rf.a = a2;

        self.rf.f.set(Flags::Z, self.rf.a == 0);
        self.rf.f.insert(Flags::N);
        self.rf.f.set(Flags::H, hc1 || hc2);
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
        self.rf.f.remove(Flags::H);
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
        let address = u16::from_be_bytes([0xff, self.rf.c]);
        self.rf.a = self.read(address)?;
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
        let sp = self.rf.sp;
        let sp_u8 = u8::try_from(sp & 0xff).unwrap(); // Err is impossible
        let e_unsigned = self.read_pc_inc()?;
        let e_signed = e_unsigned.cast_signed();

        trace!("ADD SP,{e_signed:#x}");

        // The carry and half-carry flags are computer from an unsigned 8-bit addition of SP and e,
        // despite SP being 16-bit and e being unsigned.
        let result = sp.wrapping_add_signed(e_signed.into());
        let (_, carry) = sp_u8.overflowing_add(e_unsigned);
        let hc = (sp_u8 & 0xf).wrapping_add(e_unsigned & 0xf) & 0x10 == 0x10;
        self.rf.sp = result;

        self.rf.f.remove(Flags::Z);
        self.rf.f.remove(Flags::N);
        self.rf.f.set(Flags::H, hc); // FIXME
        self.rf.f.set(Flags::C, carry);

        Ok(4)
    }

    fn ld_hl_spimm8(&mut self, _opcode: u8) -> Result<usize> {
        let e_unsigned = self.read_pc_inc()?;
        let e_signed = e_unsigned.cast_signed();
        let sp = self.rf.sp;
        let sp_u8 = u8::try_from(sp & 0xff).unwrap(); // Err is impossible

        trace!("LD HL,SP+{e_signed:#x}");

        // Same dealio as add_sp_imm8
        let result = sp.wrapping_add_signed(e_signed.into());
        let (_, carry) = sp_u8.overflowing_add(e_unsigned);
        let hc = (sp_u8 & 0xf).wrapping_add(e_unsigned & 0xf) & 0x10 == 0x10;
        self.set_r16(2, result); // 2 = HL

        self.rf.f.remove(Flags::Z);
        self.rf.f.remove(Flags::N);
        self.rf.f.set(Flags::H, hc); // FIXME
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

    fn rlc_r8(&mut self, opcode: u8) -> Result<usize> {
        let reg = opcode & 0b00000111;
        trace!("RRC {}", Self::get_r8_name(reg));

        let curr = self.get_r8(reg)?;
        let curr7 = curr & 0b10000000;
        let result = (curr7 >> 7) | (curr << 1);

        self.set_r8(reg, result)?;

        self.rf.f.set(Flags::Z, result == 0);
        self.rf.f.remove(Flags::N);
        self.rf.f.remove(Flags::H);
        self.rf.f.set(Flags::C, curr7 != 0);

        if reg == 6 {
            // (HL)
            Ok(4)
        } else {
            Ok(2)
        }
    }

    fn rrc_r8(&mut self, opcode: u8) -> Result<usize> {
        let reg = opcode & 0b00000111;
        trace!("RRC {}", Self::get_r8_name(reg));

        let curr = self.get_r8(reg)?;
        let curr0 = curr & 1;
        let result = (curr0 << 7) | (curr >> 1);

        self.set_r8(reg, result)?;

        self.rf.f.set(Flags::Z, result == 0);
        self.rf.f.remove(Flags::N);
        self.rf.f.remove(Flags::H);
        self.rf.f.set(Flags::C, curr0 != 0);

        if reg == 6 {
            // (HL)
            Ok(4)
        } else {
            Ok(2)
        }
    }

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

        if reg == 6 {
            // (HL)
            Ok(4)
        } else {
            Ok(2)
        }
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

        self.set_r8(reg, curr)?;

        if reg == 6 {
            // (HL)
            Ok(4)
        } else {
            Ok(2)
        }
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

        if reg == 6 {
            // (HL)
            Ok(4)
        } else {
            Ok(2)
        }
    }

    fn sra_r8(&mut self, opcode: u8) -> Result<usize> {
        let reg = opcode & 0b00000111;
        trace!("SRA {}", Self::get_r8_name(reg));

        let mut r = self.get_r8(reg)?;
        let r7 = r & 0b10000000;
        let r0 = r & 1;
        r >>= 1;
        r |= r7;
        self.set_r8(reg, r)?;

        self.rf.f.set(Flags::Z, r == 0);
        self.rf.f.remove(Flags::N);
        self.rf.f.remove(Flags::H);
        self.rf.f.set(Flags::C, r0 == 1);

        if reg == 6 {
            // (HL)
            Ok(4)
        } else {
            Ok(2)
        }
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

        if reg == 6 {
            // (HL)
            Ok(4)
        } else {
            Ok(2)
        }
    }

    fn srl_r8(&mut self, opcode: u8) -> Result<usize> {
        let reg = opcode & 0b00000111;

        let mut r = self.get_r8(reg)?;
        self.rf.f.set(Flags::C, r & 0x1 == 1);
        r >>= 1;
        self.rf.f.set(Flags::Z, r == 0);
        self.rf.f.remove(Flags::N);
        self.rf.f.remove(Flags::H);

        self.set_r8(reg, r)?;

        if reg == 6 {
            // (HL)
            Ok(4)
        } else {
            Ok(2)
        }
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

        if reg == 6 {
            // (HL)
            Ok(3)
        } else {
            Ok(2)
        }
    }

    fn res_b3_r3(&mut self, opcode: u8) -> Result<usize> {
        let bit = opcode << 2 >> 5;
        let reg = opcode & !0xf8;
        trace!("RES {bit},{}", Self::get_r8_name(reg));

        let r = self.get_r8(reg)?;
        self.set_r8(reg, r & !(1 << bit))?;

        if reg == 6 {
            // (HL)
            Ok(4)
        } else {
            Ok(2)
        }
    }

    fn set_b3_r3(&mut self, opcode: u8) -> Result<usize> {
        let bit = opcode << 2 >> 5;
        let reg = opcode & !0xf8;
        trace!("SET {bit},{}", Self::get_r8_name(reg));

        let r = self.get_r8(reg)?;
        self.set_r8(reg, r | (1 << bit))?;

        if reg == 6 {
            // (HL)
            Ok(4)
        } else {
            Ok(2)
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use serde_json::Value;

    fn get_test_dmg() -> SimpleDmg {
        SimpleDmg {
            rf: RegisterFile::default(),
            flat_ram: Some(HashMap::new()),
            vram: vec![],
            oam: vec![],
            ram: vec![],
            rom: vec![],
            wom: vec![],
            boot_rom: vec![],
            ioreg: IoRegisters::new(),
            oam_dma_triggered: None,
            serial: None,
        }
    }

    fn populate_initial(dmg: &mut SimpleDmg, v: &Value) {
        dmg.rf.pc = u16::try_from(v["pc"].as_u64().unwrap()).unwrap();
        dmg.rf.pc = u16::try_from(v["pc"].as_u64().unwrap()).unwrap();
        dmg.rf.sp = u16::try_from(v["sp"].as_u64().unwrap()).unwrap();
        dmg.rf.a = u8::try_from(v["a"].as_u64().unwrap()).unwrap();
        dmg.rf.b = u8::try_from(v["b"].as_u64().unwrap()).unwrap();
        dmg.rf.c = u8::try_from(v["c"].as_u64().unwrap()).unwrap();
        dmg.rf.d = u8::try_from(v["d"].as_u64().unwrap()).unwrap();
        dmg.rf.e = u8::try_from(v["e"].as_u64().unwrap()).unwrap();
        dmg.rf.f = Flags::from_bits_retain(u8::try_from(v["f"].as_u64().unwrap()).unwrap());
        dmg.rf.h = u8::try_from(v["h"].as_u64().unwrap()).unwrap();
        dmg.rf.l = u8::try_from(v["l"].as_u64().unwrap()).unwrap();

        for pair in v["ram"].as_array().unwrap() {
            let idx = u16::try_from(pair[0].as_u64().unwrap()).unwrap();
            let val = u8::try_from(pair[1].as_u64().unwrap()).unwrap();
            dmg.write(idx, val).unwrap();
        }
    }

    fn check(dmg: &SimpleDmg, v: &Value) {
        assert_eq!(dmg.rf.pc, v["pc"], "pc");
        assert_eq!(dmg.rf.sp, v["sp"], "sp");
        assert_eq!(dmg.rf.a, v["a"], "a");
        assert_eq!(dmg.rf.b, v["b"], "b");
        assert_eq!(dmg.rf.c, v["c"], "c");
        assert_eq!(dmg.rf.d, v["d"], "d");
        assert_eq!(dmg.rf.e, v["e"], "e");

        // Do this conversion for better nicer displaying in the case of an error
        assert_eq!(
            dmg.rf.f,
            Flags::from_bits_retain(u8::try_from(v["f"].as_u64().unwrap()).unwrap()),
            "flags"
        );

        assert_eq!(dmg.rf.h, v["h"], "h");
        assert_eq!(dmg.rf.l, v["l"], "l");

        // IME and IE are not checked, per test suite's README

        for pair in v["ram"].as_array().unwrap() {
            let idx = u16::try_from(pair[0].as_u64().unwrap()).unwrap();
            let val = u8::try_from(pair[1].as_u64().unwrap()).unwrap();
            assert_eq!(dmg.read(idx).unwrap(), val, "RAM[{idx:#x}]");
        }
    }

    use std::sync::Once;

    static INIT: Once = Once::new();

    fn init() {
        INIT.call_once(|| {
            env_logger::builder().is_test(true).init();
            if !std::fs::exists("tests/jsmoo/00.json").unwrap() {
                std::process::Command::new("tar")
                    .args(["-xf", "tests/jsmoo/tests.tar.gz", "-C", "tests/jsmoo"])
                    .output()
                    .unwrap();
            }
        });
    }

    macro_rules! opcode_test_case {
        ($name:ident, $opcode:expr) => {
            #[test]
            fn $name() -> Result<()> {
                init();
                let json = std::fs::read_to_string(concat!("tests/jsmoo/", $opcode, ".json"))?;
                let test_array: Value = serde_json::from_str(&json).unwrap();
                for test_case in test_array.as_array().unwrap() {
                    let mut dmg = get_test_dmg();
                    populate_initial(&mut dmg, &test_case["initial"]);
                    dmg.step_m_cycle()?;
                    check(&dmg, &test_case["final"]);
                }

                Ok(())
            }
        };
    }

    opcode_test_case!(instr_00, "00");
    opcode_test_case!(instr_01, "01");
    opcode_test_case!(instr_02, "02");
    opcode_test_case!(instr_03, "03");
    opcode_test_case!(instr_04, "04");
    opcode_test_case!(instr_05, "05");
    opcode_test_case!(instr_06, "06");
    opcode_test_case!(instr_07, "07");
    opcode_test_case!(instr_08, "08");
    opcode_test_case!(instr_09, "09");
    opcode_test_case!(instr_0a, "0a");
    opcode_test_case!(instr_0b, "0b");
    opcode_test_case!(instr_0c, "0c");
    opcode_test_case!(instr_0d, "0d");
    opcode_test_case!(instr_0e, "0e");
    opcode_test_case!(instr_0f, "0f");
    opcode_test_case!(instr_10, "10");
    opcode_test_case!(instr_11, "11");
    opcode_test_case!(instr_12, "12");
    opcode_test_case!(instr_13, "13");
    opcode_test_case!(instr_14, "14");
    opcode_test_case!(instr_15, "15");
    opcode_test_case!(instr_16, "16");
    opcode_test_case!(instr_17, "17");
    opcode_test_case!(instr_18, "18");
    opcode_test_case!(instr_19, "19");
    opcode_test_case!(instr_1a, "1a");
    opcode_test_case!(instr_1b, "1b");
    opcode_test_case!(instr_1c, "1c");
    opcode_test_case!(instr_1d, "1d");
    opcode_test_case!(instr_1e, "1e");
    opcode_test_case!(instr_1f, "1f");
    opcode_test_case!(instr_20, "20");
    opcode_test_case!(instr_21, "21");
    opcode_test_case!(instr_22, "22");
    opcode_test_case!(instr_23, "23");
    opcode_test_case!(instr_24, "24");
    opcode_test_case!(instr_25, "25");
    opcode_test_case!(instr_26, "26");
    opcode_test_case!(instr_27, "27");
    opcode_test_case!(instr_28, "28");
    opcode_test_case!(instr_29, "29");
    opcode_test_case!(instr_2a, "2a");
    opcode_test_case!(instr_2b, "2b");
    opcode_test_case!(instr_2c, "2c");
    opcode_test_case!(instr_2d, "2d");
    opcode_test_case!(instr_2e, "2e");
    opcode_test_case!(instr_2f, "2f");
    opcode_test_case!(instr_30, "30");
    opcode_test_case!(instr_31, "31");
    opcode_test_case!(instr_32, "32");
    opcode_test_case!(instr_33, "33");
    opcode_test_case!(instr_34, "34");
    opcode_test_case!(instr_35, "35");
    opcode_test_case!(instr_36, "36");
    opcode_test_case!(instr_37, "37");
    opcode_test_case!(instr_38, "38");
    opcode_test_case!(instr_39, "39");
    opcode_test_case!(instr_3a, "3a");
    opcode_test_case!(instr_3b, "3b");
    opcode_test_case!(instr_3c, "3c");
    opcode_test_case!(instr_3d, "3d");
    opcode_test_case!(instr_3e, "3e");
    opcode_test_case!(instr_3f, "3f");
    opcode_test_case!(instr_40, "40");
    opcode_test_case!(instr_41, "41");
    opcode_test_case!(instr_42, "42");
    opcode_test_case!(instr_43, "43");
    opcode_test_case!(instr_44, "44");
    opcode_test_case!(instr_45, "45");
    opcode_test_case!(instr_46, "46");
    opcode_test_case!(instr_47, "47");
    opcode_test_case!(instr_48, "48");
    opcode_test_case!(instr_49, "49");
    opcode_test_case!(instr_4a, "4a");
    opcode_test_case!(instr_4b, "4b");
    opcode_test_case!(instr_4c, "4c");
    opcode_test_case!(instr_4d, "4d");
    opcode_test_case!(instr_4e, "4e");
    opcode_test_case!(instr_4f, "4f");
    opcode_test_case!(instr_50, "50");
    opcode_test_case!(instr_51, "51");
    opcode_test_case!(instr_52, "52");
    opcode_test_case!(instr_53, "53");
    opcode_test_case!(instr_54, "54");
    opcode_test_case!(instr_55, "55");
    opcode_test_case!(instr_56, "56");
    opcode_test_case!(instr_57, "57");
    opcode_test_case!(instr_58, "58");
    opcode_test_case!(instr_59, "59");
    opcode_test_case!(instr_5a, "5a");
    opcode_test_case!(instr_5b, "5b");
    opcode_test_case!(instr_5c, "5c");
    opcode_test_case!(instr_5d, "5d");
    opcode_test_case!(instr_5e, "5e");
    opcode_test_case!(instr_5f, "5f");
    opcode_test_case!(instr_60, "60");
    opcode_test_case!(instr_61, "61");
    opcode_test_case!(instr_62, "62");
    opcode_test_case!(instr_63, "63");
    opcode_test_case!(instr_64, "64");
    opcode_test_case!(instr_65, "65");
    opcode_test_case!(instr_66, "66");
    opcode_test_case!(instr_67, "67");
    opcode_test_case!(instr_68, "68");
    opcode_test_case!(instr_69, "69");
    opcode_test_case!(instr_6a, "6a");
    opcode_test_case!(instr_6b, "6b");
    opcode_test_case!(instr_6c, "6c");
    opcode_test_case!(instr_6d, "6d");
    opcode_test_case!(instr_6e, "6e");
    opcode_test_case!(instr_6f, "6f");
    opcode_test_case!(instr_70, "70");
    opcode_test_case!(instr_71, "71");
    opcode_test_case!(instr_72, "72");
    opcode_test_case!(instr_73, "73");
    opcode_test_case!(instr_74, "74");
    opcode_test_case!(instr_75, "75");
    opcode_test_case!(instr_76, "76");
    opcode_test_case!(instr_77, "77");
    opcode_test_case!(instr_78, "78");
    opcode_test_case!(instr_79, "79");
    opcode_test_case!(instr_7a, "7a");
    opcode_test_case!(instr_7b, "7b");
    opcode_test_case!(instr_7c, "7c");
    opcode_test_case!(instr_7d, "7d");
    opcode_test_case!(instr_7e, "7e");
    opcode_test_case!(instr_7f, "7f");
    opcode_test_case!(instr_80, "80");
    opcode_test_case!(instr_81, "81");
    opcode_test_case!(instr_82, "82");
    opcode_test_case!(instr_83, "83");
    opcode_test_case!(instr_84, "84");
    opcode_test_case!(instr_85, "85");
    opcode_test_case!(instr_86, "86");
    opcode_test_case!(instr_87, "87");
    opcode_test_case!(instr_88, "88");
    opcode_test_case!(instr_89, "89");
    opcode_test_case!(instr_8a, "8a");
    opcode_test_case!(instr_8b, "8b");
    opcode_test_case!(instr_8c, "8c");
    opcode_test_case!(instr_8d, "8d");
    opcode_test_case!(instr_8e, "8e");
    opcode_test_case!(instr_8f, "8f");
    opcode_test_case!(instr_90, "90");
    opcode_test_case!(instr_91, "91");
    opcode_test_case!(instr_92, "92");
    opcode_test_case!(instr_93, "93");
    opcode_test_case!(instr_94, "94");
    opcode_test_case!(instr_95, "95");
    opcode_test_case!(instr_96, "96");
    opcode_test_case!(instr_97, "97");
    opcode_test_case!(instr_98, "98");
    opcode_test_case!(instr_99, "99");
    opcode_test_case!(instr_9a, "9a");
    opcode_test_case!(instr_9b, "9b");
    opcode_test_case!(instr_9c, "9c");
    opcode_test_case!(instr_9d, "9d");
    opcode_test_case!(instr_9e, "9e");
    opcode_test_case!(instr_9f, "9f");
    opcode_test_case!(instr_a0, "a0");
    opcode_test_case!(instr_a1, "a1");
    opcode_test_case!(instr_a2, "a2");
    opcode_test_case!(instr_a3, "a3");
    opcode_test_case!(instr_a4, "a4");
    opcode_test_case!(instr_a5, "a5");
    opcode_test_case!(instr_a6, "a6");
    opcode_test_case!(instr_a7, "a7");
    opcode_test_case!(instr_a8, "a8");
    opcode_test_case!(instr_a9, "a9");
    opcode_test_case!(instr_aa, "aa");
    opcode_test_case!(instr_ab, "ab");
    opcode_test_case!(instr_ac, "ac");
    opcode_test_case!(instr_ad, "ad");
    opcode_test_case!(instr_ae, "ae");
    opcode_test_case!(instr_af, "af");
    opcode_test_case!(instr_b0, "b0");
    opcode_test_case!(instr_b1, "b1");
    opcode_test_case!(instr_b2, "b2");
    opcode_test_case!(instr_b3, "b3");
    opcode_test_case!(instr_b4, "b4");
    opcode_test_case!(instr_b5, "b5");
    opcode_test_case!(instr_b6, "b6");
    opcode_test_case!(instr_b7, "b7");
    opcode_test_case!(instr_b8, "b8");
    opcode_test_case!(instr_b9, "b9");
    opcode_test_case!(instr_ba, "ba");
    opcode_test_case!(instr_bb, "bb");
    opcode_test_case!(instr_bc, "bc");
    opcode_test_case!(instr_bd, "bd");
    opcode_test_case!(instr_be, "be");
    opcode_test_case!(instr_bf, "bf");
    opcode_test_case!(instr_c0, "c0");
    opcode_test_case!(instr_c1, "c1");
    opcode_test_case!(instr_c2, "c2");
    opcode_test_case!(instr_c3, "c3");
    opcode_test_case!(instr_c4, "c4");
    opcode_test_case!(instr_c5, "c5");
    opcode_test_case!(instr_c6, "c6");
    opcode_test_case!(instr_c7, "c7");
    opcode_test_case!(instr_c8, "c8");
    opcode_test_case!(instr_c9, "c9");
    opcode_test_case!(instr_ca, "ca");
    // CB reserved
    opcode_test_case!(instr_cc, "cc");
    opcode_test_case!(instr_cd, "cd");
    opcode_test_case!(instr_ce, "ce");
    opcode_test_case!(instr_cf, "cf");
    opcode_test_case!(instr_d0, "d0");
    opcode_test_case!(instr_d1, "d1");
    opcode_test_case!(instr_d2, "d2");
    // D3 illegal
    opcode_test_case!(instr_d4, "d4");
    opcode_test_case!(instr_d5, "d5");
    opcode_test_case!(instr_d6, "d6");
    opcode_test_case!(instr_d7, "d7");
    opcode_test_case!(instr_d8, "d8");
    opcode_test_case!(instr_d9, "d9");
    opcode_test_case!(instr_da, "da");
    // DB illegal
    opcode_test_case!(instr_dc, "dc");
    // DD illegal
    opcode_test_case!(instr_de, "de");
    opcode_test_case!(instr_df, "df");
    opcode_test_case!(instr_e0, "e0");
    opcode_test_case!(instr_e1, "e1");
    opcode_test_case!(instr_e2, "e2");
    // E3 illegal
    // E4 illegal
    opcode_test_case!(instr_e5, "e5");
    opcode_test_case!(instr_e6, "e6");
    opcode_test_case!(instr_e7, "e7");
    opcode_test_case!(instr_e8, "e8");
    opcode_test_case!(instr_e9, "e9");
    opcode_test_case!(instr_ea, "ea");
    // EB illegal
    // EC illegal
    // ED illegal
    opcode_test_case!(instr_ee, "ee");
    opcode_test_case!(instr_ef, "ef");
    opcode_test_case!(instr_f0, "f0");
    opcode_test_case!(instr_f1, "f1");
    opcode_test_case!(instr_f2, "f2");
    opcode_test_case!(instr_f3, "f3");
    // F4 illegal
    opcode_test_case!(instr_f5, "f5");
    opcode_test_case!(instr_f6, "f6");
    opcode_test_case!(instr_f7, "f7");
    opcode_test_case!(instr_f8, "f8");
    opcode_test_case!(instr_f9, "f9");
    opcode_test_case!(instr_fa, "fa");
    opcode_test_case!(instr_fb, "fb");
    // FC illegal
    // FD illegal
    opcode_test_case!(instr_fe, "fe");
    opcode_test_case!(instr_ff, "ff");

    opcode_test_case!(instr_cb_00, "cb 00");
    opcode_test_case!(instr_cb_01, "cb 01");
    opcode_test_case!(instr_cb_02, "cb 02");
    opcode_test_case!(instr_cb_03, "cb 03");
    opcode_test_case!(instr_cb_04, "cb 04");
    opcode_test_case!(instr_cb_05, "cb 05");
    opcode_test_case!(instr_cb_06, "cb 06");
    opcode_test_case!(instr_cb_07, "cb 07");
    opcode_test_case!(instr_cb_08, "cb 08");
    opcode_test_case!(instr_cb_09, "cb 09");
    opcode_test_case!(instr_cb_0a, "cb 0a");
    opcode_test_case!(instr_cb_0b, "cb 0b");
    opcode_test_case!(instr_cb_0c, "cb 0c");
    opcode_test_case!(instr_cb_0d, "cb 0d");
    opcode_test_case!(instr_cb_0e, "cb 0e");
    opcode_test_case!(instr_cb_0f, "cb 0f");
    opcode_test_case!(instr_cb_10, "cb 10");
    opcode_test_case!(instr_cb_11, "cb 11");
    opcode_test_case!(instr_cb_12, "cb 12");
    opcode_test_case!(instr_cb_13, "cb 13");
    opcode_test_case!(instr_cb_14, "cb 14");
    opcode_test_case!(instr_cb_15, "cb 15");
    opcode_test_case!(instr_cb_16, "cb 16");
    opcode_test_case!(instr_cb_17, "cb 17");
    opcode_test_case!(instr_cb_18, "cb 18");
    opcode_test_case!(instr_cb_19, "cb 19");
    opcode_test_case!(instr_cb_1a, "cb 1a");
    opcode_test_case!(instr_cb_1b, "cb 1b");
    opcode_test_case!(instr_cb_1c, "cb 1c");
    opcode_test_case!(instr_cb_1d, "cb 1d");
    opcode_test_case!(instr_cb_1e, "cb 1e");
    opcode_test_case!(instr_cb_1f, "cb 1f");
    opcode_test_case!(instr_cb_20, "cb 20");
    opcode_test_case!(instr_cb_21, "cb 21");
    opcode_test_case!(instr_cb_22, "cb 22");
    opcode_test_case!(instr_cb_23, "cb 23");
    opcode_test_case!(instr_cb_24, "cb 24");
    opcode_test_case!(instr_cb_25, "cb 25");
    opcode_test_case!(instr_cb_26, "cb 26");
    opcode_test_case!(instr_cb_27, "cb 27");
    opcode_test_case!(instr_cb_28, "cb 28");
    opcode_test_case!(instr_cb_29, "cb 29");
    opcode_test_case!(instr_cb_2a, "cb 2a");
    opcode_test_case!(instr_cb_2b, "cb 2b");
    opcode_test_case!(instr_cb_2c, "cb 2c");
    opcode_test_case!(instr_cb_2d, "cb 2d");
    opcode_test_case!(instr_cb_2e, "cb 2e");
    opcode_test_case!(instr_cb_2f, "cb 2f");
    opcode_test_case!(instr_cb_30, "cb 30");
    opcode_test_case!(instr_cb_31, "cb 31");
    opcode_test_case!(instr_cb_32, "cb 32");
    opcode_test_case!(instr_cb_33, "cb 33");
    opcode_test_case!(instr_cb_34, "cb 34");
    opcode_test_case!(instr_cb_35, "cb 35");
    opcode_test_case!(instr_cb_36, "cb 36");
    opcode_test_case!(instr_cb_37, "cb 37");
    opcode_test_case!(instr_cb_38, "cb 38");
    opcode_test_case!(instr_cb_39, "cb 39");
    opcode_test_case!(instr_cb_3a, "cb 3a");
    opcode_test_case!(instr_cb_3b, "cb 3b");
    opcode_test_case!(instr_cb_3c, "cb 3c");
    opcode_test_case!(instr_cb_3d, "cb 3d");
    opcode_test_case!(instr_cb_3e, "cb 3e");
    opcode_test_case!(instr_cb_3f, "cb 3f");
    opcode_test_case!(instr_cb_40, "cb 40");
    opcode_test_case!(instr_cb_41, "cb 41");
    opcode_test_case!(instr_cb_42, "cb 42");
    opcode_test_case!(instr_cb_43, "cb 43");
    opcode_test_case!(instr_cb_44, "cb 44");
    opcode_test_case!(instr_cb_45, "cb 45");
    opcode_test_case!(instr_cb_46, "cb 46");
    opcode_test_case!(instr_cb_47, "cb 47");
    opcode_test_case!(instr_cb_48, "cb 48");
    opcode_test_case!(instr_cb_49, "cb 49");
    opcode_test_case!(instr_cb_4a, "cb 4a");
    opcode_test_case!(instr_cb_4b, "cb 4b");
    opcode_test_case!(instr_cb_4c, "cb 4c");
    opcode_test_case!(instr_cb_4d, "cb 4d");
    opcode_test_case!(instr_cb_4e, "cb 4e");
    opcode_test_case!(instr_cb_4f, "cb 4f");
    opcode_test_case!(instr_cb_50, "cb 50");
    opcode_test_case!(instr_cb_51, "cb 51");
    opcode_test_case!(instr_cb_52, "cb 52");
    opcode_test_case!(instr_cb_53, "cb 53");
    opcode_test_case!(instr_cb_54, "cb 54");
    opcode_test_case!(instr_cb_55, "cb 55");
    opcode_test_case!(instr_cb_56, "cb 56");
    opcode_test_case!(instr_cb_57, "cb 57");
    opcode_test_case!(instr_cb_58, "cb 58");
    opcode_test_case!(instr_cb_59, "cb 59");
    opcode_test_case!(instr_cb_5a, "cb 5a");
    opcode_test_case!(instr_cb_5b, "cb 5b");
    opcode_test_case!(instr_cb_5c, "cb 5c");
    opcode_test_case!(instr_cb_5d, "cb 5d");
    opcode_test_case!(instr_cb_5e, "cb 5e");
    opcode_test_case!(instr_cb_5f, "cb 5f");
    opcode_test_case!(instr_cb_60, "cb 60");
    opcode_test_case!(instr_cb_61, "cb 61");
    opcode_test_case!(instr_cb_62, "cb 62");
    opcode_test_case!(instr_cb_63, "cb 63");
    opcode_test_case!(instr_cb_64, "cb 64");
    opcode_test_case!(instr_cb_65, "cb 65");
    opcode_test_case!(instr_cb_66, "cb 66");
    opcode_test_case!(instr_cb_67, "cb 67");
    opcode_test_case!(instr_cb_68, "cb 68");
    opcode_test_case!(instr_cb_69, "cb 69");
    opcode_test_case!(instr_cb_6a, "cb 6a");
    opcode_test_case!(instr_cb_6b, "cb 6b");
    opcode_test_case!(instr_cb_6c, "cb 6c");
    opcode_test_case!(instr_cb_6d, "cb 6d");
    opcode_test_case!(instr_cb_6e, "cb 6e");
    opcode_test_case!(instr_cb_6f, "cb 6f");
    opcode_test_case!(instr_cb_70, "cb 70");
    opcode_test_case!(instr_cb_71, "cb 71");
    opcode_test_case!(instr_cb_72, "cb 72");
    opcode_test_case!(instr_cb_73, "cb 73");
    opcode_test_case!(instr_cb_74, "cb 74");
    opcode_test_case!(instr_cb_75, "cb 75");
    opcode_test_case!(instr_cb_76, "cb 76");
    opcode_test_case!(instr_cb_77, "cb 77");
    opcode_test_case!(instr_cb_78, "cb 78");
    opcode_test_case!(instr_cb_79, "cb 79");
    opcode_test_case!(instr_cb_7a, "cb 7a");
    opcode_test_case!(instr_cb_7b, "cb 7b");
    opcode_test_case!(instr_cb_7c, "cb 7c");
    opcode_test_case!(instr_cb_7d, "cb 7d");
    opcode_test_case!(instr_cb_7e, "cb 7e");
    opcode_test_case!(instr_cb_7f, "cb 7f");
    opcode_test_case!(instr_cb_80, "cb 80");
    opcode_test_case!(instr_cb_81, "cb 81");
    opcode_test_case!(instr_cb_82, "cb 82");
    opcode_test_case!(instr_cb_83, "cb 83");
    opcode_test_case!(instr_cb_84, "cb 84");
    opcode_test_case!(instr_cb_85, "cb 85");
    opcode_test_case!(instr_cb_86, "cb 86");
    opcode_test_case!(instr_cb_87, "cb 87");
    opcode_test_case!(instr_cb_88, "cb 88");
    opcode_test_case!(instr_cb_89, "cb 89");
    opcode_test_case!(instr_cb_8a, "cb 8a");
    opcode_test_case!(instr_cb_8b, "cb 8b");
    opcode_test_case!(instr_cb_8c, "cb 8c");
    opcode_test_case!(instr_cb_8d, "cb 8d");
    opcode_test_case!(instr_cb_8e, "cb 8e");
    opcode_test_case!(instr_cb_8f, "cb 8f");
    opcode_test_case!(instr_cb_90, "cb 90");
    opcode_test_case!(instr_cb_91, "cb 91");
    opcode_test_case!(instr_cb_92, "cb 92");
    opcode_test_case!(instr_cb_93, "cb 93");
    opcode_test_case!(instr_cb_94, "cb 94");
    opcode_test_case!(instr_cb_95, "cb 95");
    opcode_test_case!(instr_cb_96, "cb 96");
    opcode_test_case!(instr_cb_97, "cb 97");
    opcode_test_case!(instr_cb_98, "cb 98");
    opcode_test_case!(instr_cb_99, "cb 99");
    opcode_test_case!(instr_cb_9a, "cb 9a");
    opcode_test_case!(instr_cb_9b, "cb 9b");
    opcode_test_case!(instr_cb_9c, "cb 9c");
    opcode_test_case!(instr_cb_9d, "cb 9d");
    opcode_test_case!(instr_cb_9e, "cb 9e");
    opcode_test_case!(instr_cb_9f, "cb 9f");
    opcode_test_case!(instr_cb_a0, "cb a0");
    opcode_test_case!(instr_cb_a1, "cb a1");
    opcode_test_case!(instr_cb_a2, "cb a2");
    opcode_test_case!(instr_cb_a3, "cb a3");
    opcode_test_case!(instr_cb_a4, "cb a4");
    opcode_test_case!(instr_cb_a5, "cb a5");
    opcode_test_case!(instr_cb_a6, "cb a6");
    opcode_test_case!(instr_cb_a7, "cb a7");
    opcode_test_case!(instr_cb_a8, "cb a8");
    opcode_test_case!(instr_cb_a9, "cb a9");
    opcode_test_case!(instr_cb_aa, "cb aa");
    opcode_test_case!(instr_cb_ab, "cb ab");
    opcode_test_case!(instr_cb_ac, "cb ac");
    opcode_test_case!(instr_cb_ad, "cb ad");
    opcode_test_case!(instr_cb_ae, "cb ae");
    opcode_test_case!(instr_cb_af, "cb af");
    opcode_test_case!(instr_cb_b0, "cb b0");
    opcode_test_case!(instr_cb_b1, "cb b1");
    opcode_test_case!(instr_cb_b2, "cb b2");
    opcode_test_case!(instr_cb_b3, "cb b3");
    opcode_test_case!(instr_cb_b4, "cb b4");
    opcode_test_case!(instr_cb_b5, "cb b5");
    opcode_test_case!(instr_cb_b6, "cb b6");
    opcode_test_case!(instr_cb_b7, "cb b7");
    opcode_test_case!(instr_cb_b8, "cb b8");
    opcode_test_case!(instr_cb_b9, "cb b9");
    opcode_test_case!(instr_cb_ba, "cb ba");
    opcode_test_case!(instr_cb_bb, "cb bb");
    opcode_test_case!(instr_cb_bc, "cb bc");
    opcode_test_case!(instr_cb_bd, "cb bd");
    opcode_test_case!(instr_cb_be, "cb be");
    opcode_test_case!(instr_cb_bf, "cb bf");
    opcode_test_case!(instr_cb_c0, "cb c0");
    opcode_test_case!(instr_cb_c1, "cb c1");
    opcode_test_case!(instr_cb_c2, "cb c2");
    opcode_test_case!(instr_cb_c3, "cb c3");
    opcode_test_case!(instr_cb_c4, "cb c4");
    opcode_test_case!(instr_cb_c5, "cb c5");
    opcode_test_case!(instr_cb_c6, "cb c6");
    opcode_test_case!(instr_cb_c7, "cb c7");
    opcode_test_case!(instr_cb_c8, "cb c8");
    opcode_test_case!(instr_cb_c9, "cb c9");
    opcode_test_case!(instr_cb_ca, "cb ca");
    opcode_test_case!(instr_cb_cb, "cb cb");
    opcode_test_case!(instr_cb_cc, "cb cc");
    opcode_test_case!(instr_cb_cd, "cb cd");
    opcode_test_case!(instr_cb_ce, "cb ce");
    opcode_test_case!(instr_cb_cf, "cb cf");
    opcode_test_case!(instr_cb_d0, "cb d0");
    opcode_test_case!(instr_cb_d1, "cb d1");
    opcode_test_case!(instr_cb_d2, "cb d2");
    opcode_test_case!(instr_cb_d3, "cb d3");
    opcode_test_case!(instr_cb_d4, "cb d4");
    opcode_test_case!(instr_cb_d5, "cb d5");
    opcode_test_case!(instr_cb_d6, "cb d6");
    opcode_test_case!(instr_cb_d7, "cb d7");
    opcode_test_case!(instr_cb_d8, "cb d8");
    opcode_test_case!(instr_cb_d9, "cb d9");
    opcode_test_case!(instr_cb_da, "cb da");
    opcode_test_case!(instr_cb_db, "cb db");
    opcode_test_case!(instr_cb_dc, "cb dc");
    opcode_test_case!(instr_cb_dd, "cb dd");
    opcode_test_case!(instr_cb_de, "cb de");
    opcode_test_case!(instr_cb_df, "cb df");
    opcode_test_case!(instr_cb_e0, "cb e0");
    opcode_test_case!(instr_cb_e1, "cb e1");
    opcode_test_case!(instr_cb_e2, "cb e2");
    opcode_test_case!(instr_cb_e3, "cb e3");
    opcode_test_case!(instr_cb_e4, "cb e4");
    opcode_test_case!(instr_cb_e5, "cb e5");
    opcode_test_case!(instr_cb_e6, "cb e6");
    opcode_test_case!(instr_cb_e7, "cb e7");
    opcode_test_case!(instr_cb_e8, "cb e8");
    opcode_test_case!(instr_cb_e9, "cb e9");
    opcode_test_case!(instr_cb_ea, "cb ea");
    opcode_test_case!(instr_cb_eb, "cb eb");
    opcode_test_case!(instr_cb_ec, "cb ec");
    opcode_test_case!(instr_cb_ed, "cb ed");
    opcode_test_case!(instr_cb_ee, "cb ee");
    opcode_test_case!(instr_cb_ef, "cb ef");
    opcode_test_case!(instr_cb_f0, "cb f0");
    opcode_test_case!(instr_cb_f1, "cb f1");
    opcode_test_case!(instr_cb_f2, "cb f2");
    opcode_test_case!(instr_cb_f3, "cb f3");
    opcode_test_case!(instr_cb_f4, "cb f4");
    opcode_test_case!(instr_cb_f5, "cb f5");
    opcode_test_case!(instr_cb_f6, "cb f6");
    opcode_test_case!(instr_cb_f7, "cb f7");
    opcode_test_case!(instr_cb_f8, "cb f8");
    opcode_test_case!(instr_cb_f9, "cb f9");
    opcode_test_case!(instr_cb_fa, "cb fa");
    opcode_test_case!(instr_cb_fb, "cb fb");
    opcode_test_case!(instr_cb_fc, "cb fc");
    opcode_test_case!(instr_cb_fd, "cb fd");
    opcode_test_case!(instr_cb_fe, "cb fe");
    opcode_test_case!(instr_cb_ff, "cb ff");
}
