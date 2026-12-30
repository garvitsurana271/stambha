//! Stambha's pages drawn in memory, as `stela-boot`'s `ui::Canvas` shows
//! them on the firmware framebuffer: the night theme's colours, a sky that
//! is worked out once a page, rounded and smoothed shapes, the icons'
//! strokes, and text in the console's bitmap font ([`Font`]).
//!
//! Pages are laid out in units of [`scale`] screen pixels, so they keep
//! their proportions on any display. Shapes are smoothed by how much of each
//! screen pixel they cover, in 1/256 of a pixel.
use crate::psf::Font;
use alloc::{string::String, vec, vec::Vec};

pub use crate::screen::scale;

/// The night sky's top, and the plain background of pages drawn over
/// what the screen shows, such as the boot console.
pub const BACKGROUND: u32 = 0x0b0e2a;
/// The sky's lower part.
pub const SKY: u32 = 0x141a4c;
/// The warm glow low in the middle of the sky.
pub const HORIZON: u32 = 0x3a2a7a;
pub const CARD: u32 = 0x1b2260;
/// A card that is chosen or stands out from the cards about it.
pub const RAISED: u32 = 0x262f7a;
pub const LINE: u32 = 0x3a4290;
pub const TEXT: u32 = 0xffeed2;
pub const DIM: u32 = 0x8a92c2;
/// Saffron: what is chosen.
pub const ORANGE: u32 = 0xff7a1a;
/// The chosen entry's name.
pub const GLOW: u32 = 0xffc27a;
/// Notices and cautions.
pub const WARN: u32 = 0xffb45a;
/// What is new or done.
pub const BLUE: u32 = 0x5b9dff;
/// What failed.
pub const RED: u32 = 0xff5d5d;
const STAR: u32 = 0xffefd0;

/// Page units the header takes at the top.
pub const HEADER: usize = 88;
const LOGO: usize = 32;
#[cfg(feature = "hosted-reims-graphics")]
fn reims_logo(x: u32, y: u32, side: u32) -> Option<u32> {
    const ICON_SIDE: usize = 64;
    const ICON: &[u8; ICON_SIDE * ICON_SIDE * 4] = include_bytes!("../../stela-boot/src/reims-logo-64.rgba");

    let sx = x as usize * ICON_SIDE / side as usize;
    let sy = y as usize * ICON_SIDE / side as usize;
    let offset = (sy * ICON_SIDE + sx) * 4;
    let alpha = u32::from(ICON[offset + 3]);
    Some((0..3).fold(0, |pixel, channel| {
        let foreground = u32::from(ICON[offset + channel]);
        let background = (BACKGROUND >> (16 - 8 * channel)) & 0xff;
        let blended = (foreground * alpha + background * (255 - alpha) + 127) / 255;
        (pixel << 8) | blended
    }))
}

#[cfg(feature = "hosted-reims-graphics")]
const NAME: &str = "Reims";
#[cfg(not(feature = "hosted-reims-graphics"))]
const NAME: &str = "Stambha";

/// Full coverage of a screen pixel.
const SUB: i64 = 256;

/// How many stars the sky may hold; those over a page's text are left out.
const STARS: usize = 110;

/// A page drawn in memory.
pub struct Paint {
    font: Font,
    width: usize,
    height: usize,
    scale: usize,
    /// Pixels with blue in the low byte, row by row.
    pixels: Vec<u32>,
    /// The sky, once [`Self::backdrop`] worked it out.
    sky: Option<Vec<u32>>,
    /// The pillar wears the holidays' snow and star ([`crate::festive`]).
    festive: bool,
}

/// A rectangle in page units: left, top, width, height.
pub type Area = (usize, usize, usize, usize);

impl Paint {
    /// A page `width` by `height` screen pixels at `scale` pixels a unit,
    /// filled with [`BACKGROUND`].
    pub fn new(font: Font, width: usize, height: usize, scale: usize) -> Self {
        Self {
            font,
            width,
            height,
            scale: scale.max(1),
            pixels: vec![BACKGROUND; width * height],
            sky: None,
            festive: false,
        }
    }

    /// Whether the pillar wears the holidays' snow and star.
    pub fn set_festive(&mut self, festive: bool) {
        self.festive = festive;
    }

    pub fn festive(&self) -> bool {
        self.festive
    }

    /// Screen pixels a page unit takes.
    pub fn unit(&self) -> usize {
        self.scale
    }

    /// The pixel at `at` of [`Self::pixels`], if the page has it.
    pub(crate) fn set_pixel(&mut self, at: usize, pixel: u32) {
        if let Some(place) = self.pixels.get_mut(at) {
            *place = pixel;
        }
    }

    /// The page in units.
    pub fn size(&self) -> (usize, usize) {
        (self.width / self.scale, self.height / self.scale)
    }

    /// The page in screen pixels.
    pub fn resolution(&self) -> (usize, usize) {
        (self.width, self.height)
    }

    /// Pixels with blue in the low byte, row by row.
    pub fn pixels(&self) -> &[u32] {
        &self.pixels
    }

    /// The night sky over the whole page, worked out on the first call
    /// and copied on the others.
    pub fn backdrop(&mut self) {
        let sky = self
            .sky
            .get_or_insert_with(|| night_sky(self.width, self.height));
        self.pixels.copy_from_slice(sky);
    }

    /// Fill device pixels, cut to the page.
    fn device_fill(&mut self, x: usize, y: usize, width: usize, height: usize, colour: u32) {
        let right = (x + width).min(self.width);
        for row in y..(y + height).min(self.height) {
            if x < right {
                self.pixels[row * self.width + x..row * self.width + right].fill(colour);
            }
        }
    }

    /// `colour` over device pixel (`x`, `y`) by `alpha` of [`SUB`].
    pub(crate) fn blend(&mut self, x: usize, y: usize, colour: u32, alpha: i64) {
        if x >= self.width || y >= self.height || alpha <= 0 {
            return;
        }
        let at = y * self.width + x;
        self.pixels[at] = match alpha >= SUB {
            true => colour,
            false => crate::screen::mix(self.pixels[at], colour, alpha, SUB),
        };
    }

    pub fn fill(&mut self, x: usize, y: usize, width: usize, height: usize, colour: u32) {
        let s = self.scale;
        self.device_fill(x * s, y * s, width * s, height * s, colour);
    }

    /// Units in 1/[`SUB`] of a screen pixel.
    fn sub(&self, units: i64) -> i64 {
        units * self.scale as i64 * SUB
    }

    /// `colour` at `opacity` of [`SUB`] over the device pixels of `bounds`
    /// (left, top, right, bottom, in units), each as far as it is covered:
    /// `distance` is the signed distance from a pixel's centre to the
    /// shape's edge, negative inside, both in 1/[`SUB`] of a pixel.
    fn shape(
        &mut self,
        bounds: (i64, i64, i64, i64),
        colour: u32,
        opacity: i64,
        distance: impl Fn(i64, i64) -> i64,
    ) {
        let s = self.scale as i64;
        let clamp = |v: i64, limit: usize| v.clamp(0, limit as i64) as usize;
        let (left, right) = (
            clamp(bounds.0 * s, self.width),
            clamp(bounds.2 * s, self.width),
        );
        let (top, bottom) = (
            clamp(bounds.1 * s, self.height),
            clamp(bounds.3 * s, self.height),
        );
        for y in top..bottom {
            for x in left..right {
                let d = distance(x as i64 * SUB + SUB / 2, y as i64 * SUB + SUB / 2);
                let cover = (SUB / 2 - d).clamp(0, SUB);
                if cover > 0 {
                    self.blend(x, y, colour, cover * opacity / SUB);
                }
            }
        }
    }

    /// The signed distance of (`px`, `py`) from a rectangle of units with
    /// corners of `radius` rounded, all in 1/[`SUB`] of a pixel.
    fn rounded_distance(&self, (px, py): (i64, i64), area: Area, radius: usize) -> i64 {
        let (x, y, w, h) = (
            self.sub(area.0 as i64),
            self.sub(area.1 as i64),
            self.sub(area.2 as i64),
            self.sub(area.3 as i64),
        );
        let (hx, hy) = (w / 2, h / 2);
        let r = self.sub(radius as i64).min(hx).min(hy).max(0);
        let qx = (px - (x + hx)).abs() - (hx - r);
        let qy = (py - (y + hy)).abs() - (hy - r);
        length(qx.max(0), qy.max(0)) + qx.max(qy).min(0) - r
    }

    fn bounds(area: Area, margin: usize) -> (i64, i64, i64, i64) {
        let (x, y, w, h, m) = (
            area.0 as i64,
            area.1 as i64,
            area.2 as i64,
            area.3 as i64,
            margin as i64 + 1,
        );
        (x - m, y - m, x + w + m, y + h + m)
    }

    /// A rectangle with corners of `radius` rounded, at `opacity` of 256.
    pub fn rounded(&mut self, area: Area, radius: usize, colour: u32, opacity: i64) {
        self.shape_rounded(area, radius, colour, opacity, 0);
    }

    /// [`Self::rounded`]'s fill, or with `stroke` units its outline.
    fn shape_rounded(
        &mut self,
        area: Area,
        radius: usize,
        colour: u32,
        opacity: i64,
        stroke: usize,
    ) {
        let half = self.sub(stroke as i64) / 2;
        let edge = |paint: &Self, p| {
            let d = paint.rounded_distance(p, area, radius);
            match stroke {
                0 => d,
                _ => (d + half).abs() - half,
            }
        };
        let s = self.scale as i64;
        let clamp = |v: i64, limit: usize| v.clamp(0, limit as i64) as usize;
        let bounds = Self::bounds(area, 0);
        let (left, right) = (
            clamp(bounds.0 * s, self.width),
            clamp(bounds.2 * s, self.width),
        );
        let (top, bottom) = (
            clamp(bounds.1 * s, self.height),
            clamp(bounds.3 * s, self.height),
        );
        for y in top..bottom {
            for x in left..right {
                let d = edge(self, (x as i64 * SUB + SUB / 2, y as i64 * SUB + SUB / 2));
                let cover = (SUB / 2 - d).clamp(0, SUB);
                if cover > 0 {
                    self.blend(x, y, colour, cover * opacity / SUB);
                }
            }
        }
    }

    /// A rectangle with corners of `radius` rounded.
    pub fn panel(
        &mut self,
        x: usize,
        y: usize,
        width: usize,
        height: usize,
        radius: usize,
        colour: u32,
    ) {
        self.shape_rounded((x, y, width, height), radius, colour, SUB, 0);
    }

    /// The outline, `thickness` units wide inside its edge, of a rectangle
    /// with corners of `radius` rounded.
    pub fn outline(&mut self, area: Area, radius: usize, thickness: usize, colour: u32) {
        self.shape_rounded(area, radius, colour, SUB, thickness.max(1));
    }

    /// A soft light around a rounded rectangle, `strength` of 256 at its
    /// edge fading to nothing `spread` units out.
    pub fn glow(&mut self, area: Area, radius: usize, spread: usize, colour: u32, strength: i64) {
        let s = self.scale as i64;
        let clamp = |v: i64, limit: usize| v.clamp(0, limit as i64) as usize;
        let bounds = Self::bounds(area, spread);
        let (left, right) = (
            clamp(bounds.0 * s, self.width),
            clamp(bounds.2 * s, self.width),
        );
        let (top, bottom) = (
            clamp(bounds.1 * s, self.height),
            clamp(bounds.3 * s, self.height),
        );
        let reach = self.sub(spread.max(1) as i64);
        for y in top..bottom {
            for x in left..right {
                let p = (x as i64 * SUB + SUB / 2, y as i64 * SUB + SUB / 2);
                let d = self.rounded_distance(p, area, radius).max(0);
                if d < reach {
                    let f = reach - d;
                    self.blend(x, y, colour, strength * f / reach * f / reach);
                }
            }
        }
    }

    /// A stroke `thickness` units wide with round ends, from (`x0`, `y0`)
    /// to (`x1`, `y1`), in units.
    pub fn line(&mut self, from: (i64, i64), to: (i64, i64), thickness: i64, colour: u32) {
        let (a, b) = (
            (self.sub(from.0), self.sub(from.1)),
            (self.sub(to.0), self.sub(to.1)),
        );
        let half = self.sub(thickness) / 2;
        let m = thickness / 2 + 2;
        let bounds = (
            from.0.min(to.0) - m,
            from.1.min(to.1) - m,
            from.0.max(to.0) + m,
            from.1.max(to.1) + m,
        );
        self.shape(bounds, colour, SUB, |x, y| segment(a, b, (x, y)) - half);
    }

    /// A filled circle.
    pub fn disc(&mut self, centre: (i64, i64), radius: i64, colour: u32) {
        let c = (self.sub(centre.0), self.sub(centre.1));
        let r = self.sub(radius);
        let m = radius + 2;
        let bounds = (centre.0 - m, centre.1 - m, centre.0 + m, centre.1 + m);
        self.shape(bounds, colour, SUB, |x, y| length(x - c.0, y - c.1) - r);
    }

    /// The quarter of a circle's ring that opens upward, 45 degrees either
    /// side of straight up, `thickness` units wide with round ends.
    pub fn arc(&mut self, centre: (i64, i64), radius: i64, thickness: i64, colour: u32) {
        let c = (self.sub(centre.0), self.sub(centre.1));
        let r = self.sub(radius);
        let half = self.sub(thickness) / 2;
        // The ends, at 45 degrees: 181/256 is about 1/sqrt(2).
        let corner = r * 181 / 256;
        let ends = [(c.0 - corner, c.1 - corner), (c.0 + corner, c.1 - corner)];
        let m = radius + thickness + 2;
        let bounds = (centre.0 - m, centre.1 - m, centre.0 + m, centre.1 + 2);
        self.shape(bounds, colour, SUB, |x, y| {
            let (dx, dy) = (x - c.0, y - c.1);
            if dy < 0 && dx.abs() <= -dy {
                (length(dx, dy) - r).abs() - half
            } else {
                ends.iter()
                    .map(|&(ex, ey)| length(x - ex, y - ey))
                    .min()
                    .unwrap_or(0)
                    - half
            }
        });
    }

    /// Whether the font draws `character` itself, not as `?`.
    pub fn has_glyph(&self, character: char) -> bool {
        character == '?' || self.font.index(character) != usize::from(b'?')
    }

    /// One glyph a character ([`Font::index`]).
    pub fn text_width(&self, text: &str, size: usize) -> usize {
        text.chars().count() * self.font.width * size
    }

    /// `text` cut to `width` units at `size`, ending in an ellipsis when
    /// it was cut.
    pub fn fit(&self, text: &str, width: usize, size: usize) -> String {
        let glyph = (self.font.width * size).max(1);
        let room = width / glyph;
        if text.chars().count() <= room {
            return String::from(text);
        }
        let (ellipsis, length) = match self.has_glyph('\u{2026}') {
            true => ("\u{2026}", 1),
            false => ("...", 3),
        };
        let mut cut: String = text.chars().take(room.saturating_sub(length)).collect();
        while cut.ends_with(' ') {
            cut.pop();
        }
        cut.push_str(ellipsis);
        cut
    }

    /// `text` from device pixel (`left`, `top`) at `size` times the font.
    fn glyphs(&mut self, left: usize, top: usize, text: &str, size: usize, colour: u32) {
        let s = self.scale * size;
        let (glyph_width, glyph_height) = (self.font.width, self.font.height);
        for (index, character) in text.chars().enumerate() {
            let left = left + index * glyph_width * s;
            let glyph = self.font.index(character);
            for gy in 0..glyph_height {
                for gx in 0..glyph_width {
                    if self.font.set(glyph, gx, gy) {
                        self.device_fill(left + gx * s, top + gy * s, s, s, colour);
                    }
                }
            }
        }
    }

    /// `text` from (`x`, `y`) at `size` times the font.
    pub fn text(&mut self, x: usize, y: usize, text: &str, size: usize, colour: u32) {
        self.glyphs(x * self.scale, y * self.scale, text, size, colour);
    }

    /// [`Self::text`] made heavier by drawing it twice, a pixel apart.
    pub fn text_bold(&mut self, x: usize, y: usize, text: &str, size: usize, colour: u32) {
        let (left, top) = (x * self.scale, y * self.scale);
        self.glyphs(left, top, text, size, colour);
        let step = (self.scale * size / 2).max(1);
        self.glyphs(left + step, top, text, size, colour);
    }

    /// `text` ending at `right`.
    pub fn text_right(&mut self, right: usize, y: usize, text: &str, size: usize, colour: u32) {
        let width = self.text_width(text, size);
        self.text(right.saturating_sub(width), y, text, size, colour);
    }

    /// `text` centred on column `middle`.
    pub fn text_centred(&mut self, middle: usize, y: usize, text: &str, size: usize, colour: u32) {
        let width = self.text_width(text, size);
        self.text(middle.saturating_sub(width / 2), y, text, size, colour);
    }

    /// The width of `text` drawn by [`Self::spaced`].
    pub fn spaced_width(&self, text: &str, gap: usize) -> usize {
        let count = text.chars().count();
        count * self.font.width + count.saturating_sub(1) * gap
    }

    /// `text` with `gap` units between its characters.
    pub fn spaced(&mut self, x: usize, y: usize, text: &str, gap: usize, colour: u32) {
        let mut buffer = [0u8; 4];
        for (index, character) in text.chars().enumerate() {
            let left = x + index * (self.font.width + gap);
            self.text(left, y, character.encode_utf8(&mut buffer), 1, colour);
        }
    }

    /// A drawing `size` units square from (`x`, `y`) that `sample` gives
    /// the colour of at each of its `side` by `side` samples, `None`
    /// outside it, smoothed by sampling each pixel four by four over what
    /// the page shows.
    fn sampled(
        &mut self,
        x: usize,
        y: usize,
        size: usize,
        sample: impl Fn(u32, u32, u32) -> Option<u32>,
    ) {
        const SAMPLES: usize = 4;
        let side = size * self.scale;
        let (x, y) = (x * self.scale, y * self.scale);
        for py in 0..side {
            for px in 0..side {
                let mut sum = [0u32; 3];
                let mut covered = 0u32;
                for sy in 0..SAMPLES {
                    for sx in 0..SAMPLES {
                        let Some(colour) = sample(
                            (px * SAMPLES + sx) as u32,
                            (py * SAMPLES + sy) as u32,
                            (side * SAMPLES) as u32,
                        ) else {
                            continue;
                        };
                        covered += 1;
                        for (channel, total) in sum.iter_mut().enumerate() {
                            *total += (colour >> (16 - 8 * channel)) & 0xff;
                        }
                    }
                }
                if covered == 0 {
                    continue;
                }
                let colour = sum.iter().fold(0, |pixel, total| {
                    (pixel << 8) | ((total + covered / 2) / covered)
                });
                let alpha = i64::from(covered) * SUB / (SAMPLES * SAMPLES) as i64;
                self.blend(x + px, y + py, colour, alpha);
            }
        }
    }

    /// The logo, `size` units square from (`x`, `y`).
    pub fn logo(&mut self, x: usize, y: usize, size: usize) {
        match self.festive {
            true => self.sampled(x, y, size, crate::screen::festive_logo_pixel),
            #[cfg(feature = "hosted-reims-graphics")]
            false => self.sampled(x, y, size, reims_logo),
            #[cfg(not(feature = "hosted-reims-graphics"))]
            false => self.sampled(x, y, size, crate::screen::logo_pixel),
        }
    }

    /// The logo's pillar alone, `size` units square from (`x`, `y`).
    pub fn pillar(&mut self, x: usize, y: usize, size: usize) {
        match self.festive {
            true => self.sampled(x, y, size, crate::screen::festive_pillar_pixel),
            false => self.sampled(x, y, size, crate::screen::pillar_pixel),
        }
    }

    /// The first and last glyph rows any character of `text` sets.
    fn ink_rows(&self, text: &str) -> (usize, usize) {
        let set = |y: usize| {
            text.bytes()
                .any(|c| (0..self.font.width).any(|x| self.font.pixel(c, x, y)))
        };
        let rows = 0..self.font.height;
        let first = rows.clone().find(|&y| set(y)).unwrap_or(0);
        let last = rows.rev().find(|&y| set(y)).unwrap_or(self.font.height - 1);
        (first, last)
    }

    /// The logo and name, together centred at the top; the first unit row
    /// under them.
    pub fn header(&mut self) -> usize {
        let (width, _) = self.size();
        let gap = 12;
        let name = self.text_width(NAME, 2);
        let left = width.saturating_sub(LOGO + gap + name) / 2;
        let top = 28;
        self.logo(left, top, LOGO);
        // Centre the name's ink, not its glyph cells, on the logo.
        let (first, last) = self.ink_rows(NAME);
        self.text(
            left + LOGO + gap,
            (top + LOGO / 2).saturating_sub(first + last + 1),
            NAME,
            2,
            TEXT,
        );
        HEADER
    }

    /// A sparse field of small, faint stars over the sky's upper 70%, the
    /// same on every boot at a given size, none within a few units of
    /// `keep_out`, where the page's text and tiles are.
    pub fn stars(&mut self, keep_out: &[Area]) {
        let (width, height) = self.size();
        let sky = height * 7 / 10;
        if width == 0 || sky == 0 {
            return;
        }
        let mut seed: u32 = 0x5354_4d42;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        const CLEAR: usize = 4;
        for _ in 0..STARS {
            let x = next() as usize % width;
            let y = next() as usize % sky;
            let size = if next() % 5 == 0 { 2 } else { 1 };
            let alpha = 72 + i64::from(next() % 88);
            let near = keep_out.iter().any(|&(kx, ky, kw, kh)| {
                x + size + CLEAR > kx
                    && x < kx + kw + CLEAR
                    && y + size + CLEAR > ky
                    && y < ky + kh + CLEAR
            });
            if near {
                continue;
            }
            let side = size * self.scale;
            for dy in 0..side {
                for dx in 0..side {
                    self.blend(x * self.scale + dx, y * self.scale + dy, STAR, alpha);
                }
            }
        }
    }
}

/// The length of (`x`, `y`).
fn length(x: i64, y: i64) -> i64 {
    (x * x + y * y).unsigned_abs().isqrt() as i64
}

/// The distance of `p` from the segment `a` to `b`.
fn segment(a: (i64, i64), b: (i64, i64), p: (i64, i64)) -> i64 {
    let (abx, aby) = (b.0 - a.0, b.1 - a.1);
    let (apx, apy) = (p.0 - a.0, p.1 - a.1);
    let whole = abx * abx + aby * aby;
    if whole == 0 {
        return length(apx, apy);
    }
    let part = (apx * abx + apy * aby).clamp(0, whole);
    // The nearest point, `part / whole` along the segment.
    let (nx, ny) = (
        a.0 + (abx as i128 * part as i128 / whole as i128) as i64,
        a.1 + (aby as i128 * part as i128 / whole as i128) as i64,
    );
    length(p.0 - nx, p.1 - ny)
}

/// A colour's channels in sixteenths.
type Fine = [i64; 3];

fn fine(colour: u32) -> Fine {
    [16, 8, 0].map(|shift| i64::from((colour >> shift) & 0xff) * 16)
}

/// `from` toward `to` by `part` of `whole`.
fn toward(from: Fine, to: Fine, part: i64, whole: i64) -> Fine {
    let whole = whole.max(1);
    let part = part.clamp(0, whole);
    [0, 1, 2].map(|c| from[c] + (to[c] - from[c]) * part / whole)
}

/// The night sky `width` by `height` pixels: [`BACKGROUND`] at the top to
/// [`SKY`] lower down, darker toward the sides, with [`HORIZON`]'s glow
/// low in the middle. Each pixel is rounded by a 4 by 4 ordered dither, so
/// the slow change of colour shows no bands.
fn night_sky(width: usize, height: usize) -> Vec<u32> {
    #[rustfmt::skip]
    const BAYER: [[i64; 4]; 4] = [[0, 8, 2, 10], [12, 4, 14, 6], [3, 11, 1, 9], [15, 7, 13, 5]];
    let (w, h) = (width.max(1) as i64, height.max(1) as i64);
    let (top, sky, horizon) = (fine(BACKGROUND), fine(SKY), fine(HORIZON));
    // The glow: an ellipse centred under the bottom edge.
    let (gx, gy) = (w / 2, h + h / 8);
    let (rx, ry) = ((w * 45 / 100).max(1), (h * 55 / 100).max(1));
    const ONE: i64 = 4096;
    let mut pixels = Vec::with_capacity(width * height);
    for y in 0..h {
        let row = toward(top, sky, y, h * 4 / 5);
        let ty = (y - gy) * 64 / ry;
        for x in 0..w {
            // Darker toward the sides: up to 45% back to the top's colour.
            let side = (x - w / 2).abs() * 64 / (w / 2).max(1);
            let mut colour = toward(row, top, side * side * 45 / 100, 64 * 64);
            let tx = (x - gx) * 64 / rx;
            let q = tx * tx + ty * ty;
            if q < ONE {
                let f = ONE - q;
                colour = toward(colour, horizon, f * f / ONE * 80 / 100, ONE);
            }
            let dither = BAYER[(y & 3) as usize][(x & 3) as usize];
            pixels.push(colour.iter().fold(0u32, |pixel, &channel| {
                (pixel << 8) | ((channel + dither) / 16).clamp(0, 255) as u32
            }));
        }
    }
    pixels
}

#[cfg(test)]
mod tests {
    use super::*;

    static SPLEEN: &[u8] = include_bytes!("../../stela-boot/src/console/spleen-8x16.psfu");

    pub(crate) fn font() -> Font {
        Font::parse(SPLEEN).unwrap()
    }

    fn channels(pixel: u32) -> [u32; 3] {
        [pixel >> 16 & 0xff, pixel >> 8 & 0xff, pixel & 0xff]
    }

    #[test]
    fn the_sky_runs_from_the_top_colour_to_a_warm_glow_low_in_the_middle() {
        let sky = night_sky(1280, 800);
        let at = |x: usize, y: usize| channels(sky[y * 1280 + x]);
        // The top is the background, within the dither.
        for (got, want) in at(640, 0).iter().zip(channels(BACKGROUND)) {
            assert!(got.abs_diff(want) <= 1, "{:?}", at(640, 0));
        }
        // Low in the middle is warmer (more red) than low at the side.
        assert!(at(640, 790)[0] > at(20, 790)[0] + 10);
        // The middle is lighter than the corners.
        assert!(at(640, 500)[2] > at(5, 5)[2]);
    }

    #[test]
    fn the_backdrop_is_worked_out_once_and_copied_after() {
        let mut paint = Paint::new(font(), 64, 48, 1);
        paint.backdrop();
        let first = paint.pixels().to_vec();
        paint.fill(0, 0, 64, 48, RED);
        paint.backdrop();
        assert_eq!(paint.pixels(), &first[..]);
    }

    #[test]
    fn a_long_text_is_cut_with_an_ellipsis_to_fit() {
        let paint = Paint::new(font(), 8, 8, 1);
        assert_eq!(paint.fit("macOS", 80, 1), "macOS");
        let cut = paint.fit("A very long startup choice name indeed", 80, 1);
        assert_eq!(cut.chars().count(), 10);
        assert!(cut.ends_with('\u{2026}'), "{cut}");
        assert!(paint.has_glyph('\u{2026}'));
    }

    #[test]
    fn rounded_shapes_cover_their_inside_and_smooth_their_edge() {
        let mut paint = Paint::new(font(), 40, 40, 1);
        paint.panel(5, 5, 30, 30, 8, CARD);
        let at = |x: usize, y: usize| paint.pixels()[y * 40 + x];
        assert_eq!(at(20, 20), CARD);
        // The rounded corner leaves the very corner alone.
        assert_eq!(at(5, 5), BACKGROUND);
        // Somewhere along the corner's curve is part covered.
        assert!((5..14).any(|i| ![CARD, BACKGROUND].contains(&at(i, i))));
    }

    #[test]
    fn stars_stay_in_the_upper_sky_and_clear_of_what_is_kept_out() {
        let (width, height) = (1280, 800);
        let mut plain = Paint::new(font(), width, height, 1);
        plain.backdrop();
        let mut starry = Paint::new(font(), width, height, 1);
        starry.backdrop();
        let keep_out = [(400, 100, 480, 300)];
        starry.stars(&keep_out);
        let mut lit = 0;
        for (index, (a, b)) in plain.pixels().iter().zip(starry.pixels()).enumerate() {
            if a == b {
                continue;
            }
            lit += 1;
            let (x, y) = (index % width, index / width);
            assert!(y < height * 7 / 10, "a star at ({x}, {y})");
            assert!(!(400..880).contains(&x) || !(100..400).contains(&y));
        }
        assert!(lit > 40, "{lit} star pixels");
    }
}
