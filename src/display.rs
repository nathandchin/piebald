use std::ops::Range;

use eyre::Result;
use raylib::prelude::*;

use crate::{
    InputState, IoRegisterOffset, IoRegisters, VRAM_START_ADDRESS, VRAM_TILE_MAP1_SIZE,
    VRAM_TILE_MAP1_START_ADDRESS, VRAM_TILE_MAP2_SIZE, VRAM_TILE_MAP2_START_ADDRESS,
};

// Gameboy generic
const BYTES_PER_TILE: usize = 16;
const PIXELS_PER_TILE: usize = 8;
const PIXELS_PER_FULL_SCREEN_ROW: usize = 256;
const PIXELS_PER_FULL_SCREEN_COL: usize = 256;
const PIXELS_PER_VISIBLE_ROW: usize = 160;
const PIXELS_PER_VISIBLE_COL: usize = 144;
pub const SCANLINES_PER_FRAME: usize = 154;
const TILES_PER_ROW: usize = PIXELS_PER_FULL_SCREEN_COL / PIXELS_PER_TILE;

// Specific to this implementation
const PIXEL_FORMAT: PixelFormat = PixelFormat::PIXELFORMAT_UNCOMPRESSED_GRAYSCALE;
const BYTES_PER_PIXEL: usize = 1;
pub const SCALE_FACTOR: f32 = 3.0;

#[derive(Debug)]
pub struct Display {
    pixels: PixelBuffer,
    rl: RaylibHandle,
    rt: RaylibThread,
    texture: WeakTexture2D,
}

type PixelBuffer = [u8; PIXELS_PER_FULL_SCREEN_ROW * PIXELS_PER_FULL_SCREEN_COL * BYTES_PER_PIXEL];
type LayerOffset = (u8, u8);

#[allow(unused)]
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum TileIdType {
    Object,
    BackgroundWindow,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum TileMapAddressingMode {
    Unsigned,
    Signed,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum GraphicsLayer {
    Background,
    Window,
}

struct LcdControl(u8);

// From https://gbdev.io/pandocs/LCDC.html
#[allow(unused)]
impl LcdControl {
    const MAP1_RANGE: Range<usize> = VRAM_TILE_MAP1_START_ADDRESS - VRAM_START_ADDRESS
        ..VRAM_TILE_MAP1_START_ADDRESS - VRAM_START_ADDRESS + VRAM_TILE_MAP1_SIZE;
    const MAP2_RANGE: Range<usize> = VRAM_TILE_MAP2_START_ADDRESS - VRAM_START_ADDRESS
        ..VRAM_TILE_MAP2_START_ADDRESS - VRAM_START_ADDRESS + VRAM_TILE_MAP2_SIZE;

    fn is_lcd_on(&self) -> bool {
        self.0 & (1 << 7) == (1 << 7)
    }

    fn window_tile_map(&self) -> Range<usize> {
        if self.0 & (1 << 6) == (1 << 6) {
            Self::MAP2_RANGE
        } else {
            Self::MAP1_RANGE
        }
    }

    fn is_window_enabled(&self) -> bool {
        self.0 & (1 << 5) == (1 << 5)
    }

    fn bg_window_address_mode(&self) -> TileMapAddressingMode {
        if self.0 & (1 << 4) == (1 << 4) {
            TileMapAddressingMode::Unsigned
        } else {
            TileMapAddressingMode::Signed
        }
    }

    fn bg_tile_map(&self) -> Range<usize> {
        if self.0 & (1 << 3) == (1 << 3) {
            Self::MAP2_RANGE
        } else {
            Self::MAP1_RANGE
        }
    }

    fn obj_stacked(&self) -> bool {
        self.0 & (1 << 2) == (1 << 2)
    }

    fn obj_enabled(&self) -> bool {
        self.0 & (1 << 1) == (1 << 1)
    }

    fn bg_window_enable(&self) -> bool {
        self.0 & 1 == 1
    }
}

#[derive(Debug)]
struct ObjectAttribute {
    pos_y: u8,
    pos_x: u8,
    tile_idx: u8,
    flags: u8,
}

// TODO: https://gbdev.io/pandocs/OAM.html#object-priority-and-conflicts
impl From<[u8; 4]> for ObjectAttribute {
    fn from(bs: [u8; 4]) -> Self {
        Self {
            pos_y: bs[0],
            pos_x: bs[1],
            tile_idx: bs[2],
            flags: bs[3],
        }
    }
}

impl Drop for Display {
    fn drop(&mut self) {
        // Not sure about this - investigate more
        unsafe {
            self.rl.unload_texture(&self.rt, self.texture.clone());
        }
    }
}

impl Display {
    const PALETTE: [u8; 4] = [0xff, 0x6e, 0xb0, 0x00];
    pub fn new() -> Result<Self> {
        let (mut rl, thread) = raylib::init()
            .size(
                i32::try_from(PIXELS_PER_FULL_SCREEN_COL)? * SCALE_FACTOR as i32,
                i32::try_from(PIXELS_PER_FULL_SCREEN_ROW)? * SCALE_FACTOR as i32,
            )
            .highdpi()
            .log_level(TraceLogLevel::LOG_WARNING)
            .build();
        let mut image = Image::gen_image_color(
            PIXELS_PER_FULL_SCREEN_COL as i32,
            PIXELS_PER_FULL_SCREEN_ROW as i32,
            Color::WHITE,
        );
        image.set_format(PIXEL_FORMAT);
        let texture = rl.load_texture_from_image(&thread, &image)?;
        let texture = unsafe { texture.make_weak() };
        Ok(Self {
            rl,
            rt: thread,
            pixels: [0xff; _],
            texture,
        })
    }

    pub fn get_inputs(&self) -> InputState {
        let mut res = InputState::default();

        /*
         * Hardware
         */
        if self.rl.is_key_down(KeyboardKey::KEY_D) {
            res.right = true;
        }
        if self.rl.is_key_down(KeyboardKey::KEY_A) {
            res.left = true;
        }
        if self.rl.is_key_down(KeyboardKey::KEY_W) {
            res.up = true;
        }
        if self.rl.is_key_down(KeyboardKey::KEY_S) {
            res.down = true;
        }
        if self.rl.is_key_down(KeyboardKey::KEY_L) {
            res.a = true;
        }
        if self.rl.is_key_down(KeyboardKey::KEY_K) {
            res.b = true;
        }
        if self.rl.is_key_down(KeyboardKey::KEY_J) {
            res.select = true;
        }
        if self.rl.is_key_down(KeyboardKey::KEY_H) {
            res.start = true;
        }

        /*
         * Emulator
         */
        if self.rl.is_key_down(KeyboardKey::KEY_SPACE) {
            res.warp = true;
        }
        if self.rl.is_key_down(KeyboardKey::KEY_ESCAPE) {
            res.end = true;
        }

        res
    }

    pub fn draw(&mut self, frame: usize, ioreg: &IoRegisters) -> Result<()> {
        let mut d = self.rl.begin_drawing(&self.rt);
        let lcdc = LcdControl(ioreg.get_reg(IoRegisterOffset::LCDC));

        if lcdc.is_lcd_on() {
            self.texture.update_texture(&self.pixels)?;
        } else {
            let blank: PixelBuffer = [0; _];
            self.texture.update_texture(&blank)?;
        }

        d.draw_texture_ex(
            &self.texture,
            Vector2::zero(),
            0.0,
            SCALE_FACTOR,
            Color::WHITE,
        );

        d.draw_rectangle_lines(
            0,
            0,
            PIXELS_PER_VISIBLE_ROW as i32 * SCALE_FACTOR as i32,
            PIXELS_PER_VISIBLE_COL as i32 * SCALE_FACTOR as i32,
            Color::BLACK,
        );

        if cfg!(debug_assertions) {
            d.draw_text(&format!("Frame: {frame}"), 10, 10, 20, Color::RED);
            let fps = 1.0 / d.get_frame_time();
            d.draw_text(&format!("{fps:.1} FPS"), 10, 35, 20, Color::RED);
        }

        Ok(())
    }

    pub fn update_scanline(
        &mut self,
        scanline: usize,
        vram: &[u8],
        oam: &[u8],
        ioreg: &IoRegisters,
    ) {
        let lcdc = LcdControl(ioreg.get_reg(IoRegisterOffset::LCDC));
        let addressing_mode = lcdc.bg_window_address_mode();

        // If we're at the end of the frame, then we compute all the non-visible
        // scanlines for debugging.
        let scanlines = if scanline == PIXELS_PER_VISIBLE_COL {
            scanline..PIXELS_PER_FULL_SCREEN_COL
        } else {
            scanline..scanline + 1
        };

        // Draw Background layer
        if lcdc.bg_window_enable() {
            let offset: LayerOffset = (
                ioreg.get_reg(IoRegisterOffset::SCX),
                ioreg.get_reg(IoRegisterOffset::SCY),
            );
            if offset.0 != 0 {
                todo!("BG scrolling with SCX");
            }

            self.update_scanline_layer(
                scanlines.clone(),
                vram,
                addressing_mode,
                &vram[lcdc.bg_tile_map()],
                offset,
                GraphicsLayer::Background,
            );

            // Draw Window layer
            if lcdc.is_window_enabled() {
                let offset: LayerOffset = (
                    ioreg.get_reg(IoRegisterOffset::WX),
                    ioreg.get_reg(IoRegisterOffset::WY),
                );
                if offset != (0, 0) {
                    todo!("Window scrolling wtih WX and WY");
                }

                self.update_scanline_layer(
                    scanlines.clone(),
                    vram,
                    addressing_mode,
                    &vram[lcdc.window_tile_map()],
                    offset,
                    GraphicsLayer::Window,
                );
            }
        }

        // Draw objects
        if lcdc.obj_enabled() {
            if lcdc.obj_stacked() {
                // 8x16
                todo!()
            } else {
                // 8x8
                let (chunks, remainder) = oam.as_chunks::<4>();

                debug_assert_eq!(chunks.len(), 40);
                debug_assert!(remainder.is_empty());

                for scanline in scanlines {
                    for chunk in chunks {
                        let oa = ObjectAttribute::from(*chunk);

                        // TODO: this check is probably bogus but saves time
                        if chunk == &[0, 0, 0, 0] {
                            continue;
                        }

                        // We are only concerned with the tiles that are on the current scanline
                        if scanline < usize::from(oa.pos_y) || scanline > usize::from(oa.pos_y) + 8
                        {
                            continue;
                        }

                        let tile = Tile::from_map_index(
                            oa.tile_idx,
                            vram,
                            TileIdType::Object,
                            TileMapAddressingMode::Unsigned,
                        );

                        // TODO: deduplicate with update_scanline_layer()
                        let y = scanline.wrapping_sub(16) % PIXELS_PER_FULL_SCREEN_ROW;
                        for (pixel_idx, &pixel) in tile
                            .get_line_pixels(scanline % PIXELS_PER_TILE)
                            .iter()
                            .enumerate()
                        {
                            let x = (usize::from(oa.pos_x) + pixel_idx).wrapping_sub(8)
                                % PIXELS_PER_FULL_SCREEN_COL;
                            let color = Self::PALETTE[usize::from(pixel)];
                            let idx = (x + y * PIXELS_PER_FULL_SCREEN_ROW) * BYTES_PER_PIXEL;
                            self.pixels[idx] = color;
                        }
                    }
                }
            }
        }
    }

    fn update_scanline_layer(
        &mut self,
        scanlines: Range<usize>,
        vram: &[u8],
        addressing_mode: TileMapAddressingMode,
        tile_map: &[u8],
        offset: (u8, u8),
        layer: GraphicsLayer,
    ) {
        for scanline in scanlines {
            // We are only concerned with the tiles that are on the current scanline
            let tile_map = {
                let start = scanline / PIXELS_PER_TILE * TILES_PER_ROW;
                let end = start + TILES_PER_ROW;
                &tile_map[start..end]
            };

            tile_map
                .iter()
                // Map list of tile indices -> list of tile structs
                .map(|&tile_idx| {
                    Tile::from_map_index(
                        tile_idx,
                        vram,
                        TileIdType::BackgroundWindow,
                        addressing_mode,
                    )
                })
                .enumerate()
                .for_each(|(tile_idx, tile)| {
                    let y = ((scanline).wrapping_sub(usize::from(offset.1)))
                        % PIXELS_PER_FULL_SCREEN_ROW;
                    for (pixel_idx, &pixel) in tile
                        .get_line_pixels(scanline % PIXELS_PER_TILE)
                        .iter()
                        .enumerate()
                    {
                        if layer != GraphicsLayer::Background && pixel == 0 {
                            continue;
                        }
                        let x = pixel_idx + (tile_idx * PIXELS_PER_TILE);
                        let color = Self::PALETTE[usize::from(pixel)];

                        // This is dependent on the chosen PIXEL_FORMAT
                        let idx = (x + y * PIXELS_PER_FULL_SCREEN_ROW) * BYTES_PER_PIXEL;
                        self.pixels[idx] = color;
                    }
                });
        }
    }
}

#[derive(Debug)]
struct Tile {
    bytes: [u8; BYTES_PER_TILE],
}

impl Tile {
    fn from_map_index(
        map_index: u8,
        memory: &[u8],
        tile_type: TileIdType,
        mode: TileMapAddressingMode,
    ) -> Self {
        let start =
            if mode == TileMapAddressingMode::Signed && tile_type == TileIdType::BackgroundWindow {
                if map_index < 0x80 {
                    0x9000 - VRAM_START_ADDRESS + usize::from(map_index) * BYTES_PER_TILE
                } else {
                    0x8800 - VRAM_START_ADDRESS + usize::from(map_index - 128) * BYTES_PER_TILE
                }
            } else {
                0x8000 - VRAM_START_ADDRESS + usize::from(map_index) * BYTES_PER_TILE
            };
        let mut bytes = [0; BYTES_PER_TILE];
        bytes.copy_from_slice(&memory[start..start + BYTES_PER_TILE]);

        Self { bytes }
    }

    fn get_line_pixels(&self, line: usize) -> [u8; 8] {
        debug_assert!(line * 2 + 1 < BYTES_PER_TILE);
        let lsb = self.bytes[line * 2];
        let msb = self.bytes[line * 2 + 1];

        [
            (lsb & 0b10000000) >> 7 | ((msb & 0b10000000) >> 7) << 1,
            (lsb & 0b01000000) >> 6 | ((msb & 0b01000000) >> 6) << 1,
            (lsb & 0b00100000) >> 5 | ((msb & 0b00100000) >> 5) << 1,
            (lsb & 0b00010000) >> 4 | ((msb & 0b00010000) >> 4) << 1,
            (lsb & 0b00001000) >> 3 | ((msb & 0b00001000) >> 3) << 1,
            (lsb & 0b00000100) >> 2 | ((msb & 0b00000100) >> 2) << 1,
            (lsb & 0b00000010) >> 1 | ((msb & 0b00000010) >> 1) << 1,
            (lsb & 0b00000001) | (msb & 0b00000001) << 1,
        ]
    }
}
