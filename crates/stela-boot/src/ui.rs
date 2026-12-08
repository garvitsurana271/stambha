//! Stambha's look on the firmware framebuffer, shared by the startup menu,
//! the disk picker, the Wi-Fi page and the boot console: the night theme
//! of `stela_boot_core::paint`, deep indigo pages with saffron for what is
//! chosen and blue for what is new or done.
//!
//! Pages are laid out in units of [`scale`] screen pixels, so they keep
//! their proportions on any display, and drawn in memory
//! ([`stela_boot_core::paint::Paint`]) before they are shown at once.
use crate::console::{Framebuffer, font::Font};
use alloc::vec;
use core::ops::{Deref, DerefMut};
use stela_boot_core::paint::Paint;

pub use stela_boot_core::paint::{
    BACKGROUND, BLUE, CARD, DIM, HEADER, LINE, ORANGE, RAISED, RED, TEXT, WARN, scale,
};

/// A page drawn in memory and shown at once.
pub struct Canvas {
    screen: Framebuffer,
    paint: Paint,
}

impl Canvas {
    /// The whole screen.
    pub fn new(screen: Framebuffer, font: Font) -> Self {
        let height = screen.resolution().1;
        Self::rows(screen, font, height)
    }

    /// Only the header, over whatever the screen shows under it.
    pub fn header_band(screen: Framebuffer, font: Font) -> Self {
        let rows = HEADER * scale(screen.resolution().1);
        Self::rows(screen, font, rows)
    }

    fn rows(screen: Framebuffer, font: Font, height: usize) -> Self {
        let (width, rows) = screen.resolution();
        Self {
            screen,
            paint: Paint::new(font, width, height.min(rows), scale(rows)),
        }
    }

    pub fn show(&self) {
        let (width, height) = self.paint.resolution();
        let pixels = self.paint.pixels();
        let mut row = vec![0u8; width * 4];
        for y in 0..height {
            for (out, pixel) in row
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(&pixels[y * width..(y + 1) * width])
            {
                *out = pixel.to_le_bytes();
            }
            self.screen.show_row(y, &row);
        }
    }
}

impl Deref for Canvas {
    type Target = Paint;

    fn deref(&self) -> &Paint {
        &self.paint
    }
}

impl DerefMut for Canvas {
    fn deref_mut(&mut self) -> &mut Paint {
        &mut self.paint
    }
}
