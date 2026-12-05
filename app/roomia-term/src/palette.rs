//! Colors as `0xRRGGBB`: the 256-color table, the default foreground and background, and the
//! mapping from Alacritty's cell colors.

use alacritty_terminal::vte::ansi::{Color, NamedColor, Rgb};

/// xterm's first 16 colors.
pub const ANSI: [u32; 16] = [
    0x000000, 0xcd0000, 0x00cd00, 0xcdcd00, 0x5050ee, 0xcd00cd, 0x00cdcd, 0xe5e5e5, 0x777777,
    0xff5555, 0x55ff55, 0xffff55, 0x7777ff, 0xff55ff, 0x55ffff, 0xffffff,
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Palette {
    pub foreground: u32,
    pub background: u32,
    /// Cursor color; `None` uses the foreground of the cell under the cursor.
    pub cursor: Option<u32>,
    pub selection: u32,
    pub ansi: [u32; 16],
}

impl Default for Palette {
    fn default() -> Self {
        Self {
            foreground: 0xe5e5e5,
            background: 0x181818,
            cursor: None,
            selection: 0x3a4d6a,
            ansi: ANSI,
        }
    }
}

impl Palette {
    /// Entry `i` of the 256-color table: the 16 palette colors, the 6×6×6 cube, the gray ramp.
    pub fn indexed(&self, i: u8) -> u32 {
        match i {
            0..=15 => self.ansi[usize::from(i)],
            16..=231 => {
                let level = |n: u8| if n == 0 { 0 } else { 55 + 40 * u32::from(n) };
                let n = i - 16;
                (level(n / 36) << 16) | (level(n / 6 % 6) << 8) | level(n % 6)
            }
            _ => u32::from(8 + 10 * (i - 232)) * 0x010101,
        }
    }

    pub fn named(&self, color: NamedColor) -> u32 {
        let index = color as usize;
        let dim_black = NamedColor::DimBlack as usize;
        match color {
            NamedColor::Background => self.background,
            NamedColor::Cursor => self.cursor.unwrap_or(self.foreground),
            NamedColor::DimForeground => dim(self.foreground),
            _ if index < 16 => self.ansi[index],
            _ if (dim_black..dim_black + 8).contains(&index) => dim(self.ansi[index - dim_black]),
            _ => self.foreground,
        }
    }

    pub fn color(&self, color: Color) -> u32 {
        match color {
            Color::Spec(c) => u32::from_be_bytes([0, c.r, c.g, c.b]),
            Color::Indexed(i) => self.indexed(i),
            Color::Named(n) => self.named(n),
        }
    }

    /// The color a dynamic-color query (OSC 4/10/11/12) reports for `index` when the program
    /// has not set one: 0-255 the table, 256 the foreground, 257 the background, 258 the cursor.
    pub fn query(&self, index: usize) -> Rgb {
        let color = match index {
            0..=255 => self.indexed(index as u8),
            256 => self.foreground,
            257 => self.background,
            258 => self.cursor.unwrap_or(self.foreground),
            _ => self.foreground,
        };
        rgb(color)
    }
}

/// Two thirds of each channel, for SGR 2 (faint) text.
pub fn dim(color: u32) -> u32 {
    let [_, r, g, b] = color.to_be_bytes();
    let third = |c: u8| (u16::from(c) * 2 / 3) as u8;
    u32::from_be_bytes([0, third(r), third(g), third(b)])
}

pub fn rgb(color: u32) -> Rgb {
    let [_, r, g, b] = color.to_be_bytes();
    Rgb { r, g, b }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_and_named_colors() {
        let p = Palette::default();
        assert_eq!(p.indexed(1), 0xcd0000);
        assert_eq!(p.indexed(16), 0x000000);
        assert_eq!(p.indexed(231), 0xffffff);
        assert_eq!(p.indexed(232), 0x080808);
        assert_eq!(p.indexed(255), 0xeeeeee);
        assert_eq!(p.named(NamedColor::Red), 0xcd0000);
        assert_eq!(p.named(NamedColor::Background), 0x181818);
        assert_eq!(p.named(NamedColor::Foreground), 0xe5e5e5);
        assert_eq!(p.named(NamedColor::DimRed), dim(0xcd0000));
        assert_eq!(dim(0x969696), 0x646464);
        assert_eq!(p.query(257), rgb(0x181818));
    }
}
