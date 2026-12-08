//! What the guest drew in its pointer's surface, which says where in it the
//! pointer's tip is ([`Images`]): the host need not guess which position a
//! placement was for.
//!
//! Each shape is kept as the guest drew it away from the screen's edges,
//! with its hotspot once learned. Against an edge the same picture stands
//! further across the surface, cut off at its border: how far is read from
//! the pixels.
use alloc::vec::Vec;

/// The shapes kept: a Mac's pointers, and an animated one's frames.
const SHAPES: usize = 48;

/// A pointer surface's pixels, row by row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Image {
    width: usize,
    pixels: Vec<u32>,
    /// The first and last column and row drawn in.
    columns: (i32, i32),
    rows: (i32, i32),
}

/// The first and last of `0..count` for which `any` holds.
fn span(count: usize, any: impl Fn(usize) -> bool) -> Option<(i32, i32)> {
    let first = (0..count).find(|&n| any(n))?;
    let last = (0..count).rev().find(|&n| any(n))?;
    Some((first as i32, last as i32))
}

impl Image {
    /// `pixels`, `width` a row; `None` when nothing is drawn.
    pub fn new(width: usize, pixels: Vec<u32>) -> Option<Self> {
        if width == 0 || !pixels.len().is_multiple_of(width) {
            return None;
        }
        let rows = span(pixels.len() / width, |y| {
            pixels[y * width..][..width].iter().any(|&p| p != 0)
        })?;
        let columns = span(width, |x| {
            pixels.iter().skip(x).step_by(width).any(|&p| p != 0)
        })?;
        Some(Self {
            width,
            pixels,
            columns,
            rows,
        })
    }

    /// Whether this is `whole` moved by `by`, cut off at the border.
    fn is_moved(&self, whole: &Self, by: (i32, i32)) -> bool {
        let width = self.width as i32;
        let height = (self.pixels.len() / self.width) as i32;
        (0..height).all(|y| {
            (0..width).all(|x| {
                let (fx, fy) = (x - by.0, y - by.1);
                let from = if (0..width).contains(&fx) && (0..height).contains(&fy) {
                    whole.pixels[(fy * width + fx) as usize]
                } else {
                    0
                };
                self.pixels[(y * width + x) as usize] == from
            })
        })
    }

    /// How far across the surface this is `whole` moved, on the axes
    /// `edges` allows; `None` when it is another picture.
    fn moved_from(&self, whole: &Self, edges: (bool, bool)) -> Option<(i32, i32)> {
        if (self.width, self.pixels.len()) != (whole.width, whole.pixels.len()) {
            return None;
        }
        // A side cut off at the border says nothing; its opposite does.
        let steps = |edge: bool, now: (i32, i32), then: (i32, i32)| {
            if edge {
                [now.0 - then.0, now.1 - then.1]
            } else {
                [0, 0]
            }
        };
        let down = steps(edges.1, self.rows, whole.rows);
        steps(edges.0, self.columns, whole.columns)
            .into_iter()
            .flat_map(|x| down.into_iter().map(move |y| (x, y)))
            .find(|&by| self.is_moved(whole, by))
    }
}

/// A shape the guest drew away from the edges.
#[derive(Debug)]
pub(super) struct Known {
    image: Image,
    /// Its hotspot in the surface, once learned, and the origin of the
    /// placement that last agreed; sure once one elsewhere agreed too.
    pub hotspot: Option<(i32, i32)>,
    pub agreed: Option<(i32, i32)>,
    pub sure: bool,
}

/// The shapes seen, the newest last.
#[derive(Debug, Default)]
pub(super) struct Images(Vec<Known>);

impl Images {
    /// The shape `image` away from the edges is, the newest from now on.
    pub fn whole(&mut self, image: Image) -> &mut Known {
        let known = match self.0.iter().rposition(|known| known.image == image) {
            Some(n) => self.0.remove(n),
            None => {
                if self.0.len() == SHAPES {
                    self.0.remove(0);
                }
                Known {
                    image,
                    hotspot: None,
                    agreed: None,
                    sure: false,
                }
            }
        };
        self.0.push(known);
        self.0.last_mut().expect("just added")
    }

    /// The newest shape.
    pub fn newest(&mut self) -> Option<&mut Known> {
        self.0.last_mut()
    }

    /// The tip in `image`, drawn against the `edges` (left or right, top or
    /// bottom), if it is a known shape.
    pub fn tip(&self, image: &Image, edges: (bool, bool)) -> Option<(i32, i32)> {
        self.0.iter().rev().find_map(|known| {
            let hotspot = known.hotspot?;
            let by = image.moved_from(&known.image, edges)?;
            Some((hotspot.0 + by.0, hotspot.1 + by.1))
        })
    }
}
