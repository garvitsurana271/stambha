//! The startup menu's page (`stela-boot`'s `choice`), the "Startup
//! Manager": the startup choices, the PC firmware's own entries and the
//! Wi-Fi page as big rounded tiles in a centred row under a small
//! "STAMBHA <version>", over a night sky with a few stars, with the
//! notices and the keys at the bottom. The chosen tile has a saffron edge
//! and glow, and its name is lit.
//!
//! The row shows as many tiles as fit across and moves along with the
//! choice ([`screen::window`](crate::screen::window)); a screen taller
//! than it is wide, such as the Steam Deck's, takes two rows.
use crate::{
    paint::{self, Area, Paint},
    screen::window,
};
use alloc::{format, string::String, vec::Vec};
use stela_loader::mount_interface::ChoiceKind;

/// A tile's drawing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Icon {
    /// Stambha's pillar: macOS.
    Pillar,
    /// A download arrow: Install macOS, or an update.
    Install,
    /// Four panes: another system's boot manager.
    Window,
    /// A disk: any other firmware entry or choice.
    Disk,
    /// Wi-Fi's arcs.
    Wifi,
}

/// One tile: its name, the line under it and its drawing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tile {
    pub name: String,
    pub detail: String,
    pub icon: Icon,
}

/// A startup choice's tile, named as `choices.cfg` names it.
pub fn choice_tile(name: &str, kind: ChoiceKind) -> Tile {
    let (detail, icon) = match kind {
        ChoiceKind::Mac => ("Installed on this PC", Icon::Pillar),
        ChoiceKind::Setup => ("Into free space", Icon::Install),
        ChoiceKind::Update => ("Updates macOS in place", Icon::Install),
        ChoiceKind::Other => ("Startup choice", Icon::Disk),
    };
    Tile {
        name: String::from(name),
        detail: String::from(detail),
        icon,
    }
}

/// Systems a firmware entry's description names, as the tile names them.
const SYSTEMS: [(&str, &str); 9] = [
    ("windows", "Windows"),
    ("ubuntu", "Ubuntu"),
    ("fedora", "Fedora"),
    ("debian", "Debian"),
    ("opensuse", "openSUSE"),
    ("manjaro", "Manjaro"),
    ("steamos", "SteamOS"),
    ("linux", "Linux"),
    ("grub", "Linux"),
];

/// A firmware entry's tile: the system its description names, with the
/// description under it, or the description alone.
pub fn firmware_tile(description: &str) -> Tile {
    let lower = description.to_ascii_lowercase();
    match SYSTEMS.iter().find(|(word, _)| lower.contains(word)) {
        Some(&(word, name)) => Tile {
            name: String::from(name),
            detail: String::from(description),
            icon: match word {
                "windows" => Icon::Window,
                _ => Icon::Disk,
            },
        },
        None => Tile {
            name: String::from(description),
            detail: String::from("Firmware entry"),
            icon: Icon::Disk,
        },
    }
}

/// The Wi-Fi tile, with the network this boot joins first or what else
/// there is to say.
pub fn wifi_tile(detail: &str) -> Tile {
    Tile {
        name: String::from("Wi-Fi"),
        detail: String::from(detail),
        icon: Icon::Wifi,
    }
}

/// What the page shows.
pub struct Page<'a> {
    /// Stambha's version, for the line at the top.
    pub version: &'a str,
    pub tiles: &'a [Tile],
    pub selected: usize,
    /// Lines over the keys, each in its colour, the last lowest; a line may
    /// hold several, split at its line breaks.
    pub lines: &'a [(String, u32)],
    /// `W` opens the Wi-Fi page, which the keys then name.
    pub wifi_key: bool,
}

/// A tile's square.
pub const TILE: usize = 150;
const RADIUS: usize = 34;
/// The column a tile, its name and its line take.
pub const SLOT: usize = 190;
const GAP: usize = 56;
const ROW_GAP: usize = 40;
/// From the tile's top to its name's, and from its name's to its line's.
const NAME_GAP: usize = 18;
const DETAIL_GAP: usize = 22;
/// A tile and the two lines under it.
pub const BLOCK: usize = TILE + NAME_GAP + DETAIL_GAP + 16;
const BRAND_TOP: usize = 36;
/// The rows over the tiles and under them, for the version line above and
/// the notices and keys below.
const TOP: usize = 72;
const BOTTOM: usize = 140;
/// Room at either side, beside room for the arrows saying more tiles are
/// off the row.
const MARGIN: usize = 24;
const ARROW: usize = 28;
/// The keys' line, and the lowest notice's, up from the bottom.
const KEYS: usize = 52;
const NOTICE: usize = 92;
const LINE_HEIGHT: usize = 24;

/// Where the tiles go.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Layout {
    /// Tiles a row holds.
    pub per_row: usize,
    /// Rows shown.
    pub rows: usize,
    /// The first tile shown, and how many are.
    pub first: usize,
    pub shown: usize,
    /// The first row's top.
    pub top: usize,
}

impl Layout {
    /// The top left of the `n`th tile shown's column, each row centred
    /// across `width`.
    pub fn slot(&self, width: usize, n: usize) -> (usize, usize) {
        let (row, column) = (n / self.per_row, n % self.per_row);
        let in_row = (self.shown - row * self.per_row).min(self.per_row);
        let row_width = in_row * SLOT + in_row.saturating_sub(1) * GAP;
        let left = width.saturating_sub(row_width) / 2;
        (
            left + column * (SLOT + GAP),
            self.top + row * (BLOCK + ROW_GAP),
        )
    }
}

/// The tiles' places on a page `width` by `height` units with `count`
/// tiles and tile `selected` chosen, which is always among those shown.
pub fn layout(width: usize, height: usize, count: usize, selected: usize) -> Layout {
    let usable = width.saturating_sub(2 * (MARGIN + ARROW));
    let per_row = ((usable + GAP) / (SLOT + GAP)).max(1);
    let room = height.saturating_sub(TOP + BOTTOM);
    let fit_rows = ((room + ROW_GAP) / (BLOCK + ROW_GAP)).max(1);
    let most_rows = if height > width { 2 } else { 1 };
    let all_rows = count.div_ceil(per_row).max(1);
    let rows = all_rows.min(fit_rows).min(most_rows);
    let selected = selected.min(count.saturating_sub(1));
    let (first, shown) = if count <= per_row * rows {
        (0, count)
    } else if rows == 1 {
        (window(selected, count, per_row), per_row)
    } else {
        let first = window(selected / per_row, all_rows, rows) * per_row;
        (first, (count - first).min(rows * per_row))
    };
    let block = rows * BLOCK + (rows - 1) * ROW_GAP;
    Layout {
        per_row,
        rows,
        first,
        shown,
        top: TOP + room.saturating_sub(block) / 2,
    }
}

/// The page, drawn on `paint`.
pub fn draw(paint: &mut Paint, page: &Page) {
    paint.backdrop();
    let (width, height) = paint.size();
    let brand = format!("STAMBHA {}", page.version.to_ascii_uppercase());
    let spacing = 4;
    let brand_width = paint.spaced_width(&brand, spacing);
    let brand_left = width.saturating_sub(brand_width) / 2;
    let layout = layout(width, height, page.tiles.len(), page.selected);
    let slots: Vec<(usize, usize)> = (0..layout.shown).map(|n| layout.slot(width, n)).collect();
    // No star near the text and tiles, nor the selected tile's glow.
    let mut keep_out: Vec<Area> = Vec::from([(brand_left, BRAND_TOP, brand_width, 16)]);
    keep_out.extend(slots.iter().map(|&(x, y)| {
        (
            x.saturating_sub(32),
            y.saturating_sub(24),
            SLOT + 64,
            BLOCK + 72,
        )
    }));
    paint.stars(&keep_out);
    paint.spaced(brand_left, BRAND_TOP, &brand, spacing, paint::DIM);
    for (n, &(x, y)) in slots.iter().enumerate() {
        let index = layout.first + n;
        draw_tile(paint, x, y, &page.tiles[index], index == page.selected);
    }
    // Arrows beside the row when tiles are off it.
    if let (Some(&(left, top)), Some(&(right, _))) = (slots.first(), slots.last()) {
        let middle = (top + TILE / 2) as i64;
        if layout.first > 0 {
            let x = left.saturating_sub(ARROW) as i64;
            paint.line((x + 8, middle - 12), (x, middle), 3, paint::DIM);
            paint.line((x, middle), (x + 8, middle + 12), 3, paint::DIM);
        }
        if layout.first + layout.shown < page.tiles.len() {
            let x = (right + SLOT + ARROW) as i64;
            paint.line((x - 8, middle - 12), (x, middle), 3, paint::DIM);
            paint.line((x, middle), (x - 8, middle + 12), 3, paint::DIM);
        }
    }
    let lines: Vec<(&str, u32)> = page
        .lines
        .iter()
        .flat_map(|(text, colour)| text.lines().map(move |line| (line, *colour)))
        .collect();
    for (n, (line, colour)) in lines.iter().enumerate() {
        let up = NOTICE + (lines.len() - 1 - n) * LINE_HEIGHT;
        let line = paint.fit(line, width.saturating_sub(2 * MARGIN), 1);
        paint.text_centred(width / 2, height.saturating_sub(up), &line, 1, *colour);
    }
    let arrows = match paint.has_glyph('\u{2190}') && paint.has_glyph('\u{2192}') {
        true => "\u{2190} \u{2192}",
        false => "< >",
    };
    let mut keys = Vec::from([(arrows, "choose"), ("Enter", "start")]);
    if page.wifi_key {
        keys.push(("W", "Wi-Fi"));
    }
    draw_keys(paint, &keys, height.saturating_sub(KEYS));
}

/// The keys centred on a line from row `top`, each in a small rounded
/// outline with what it does beside it.
fn draw_keys(paint: &mut Paint, keys: &[(&str, &str)], top: usize) {
    const PAD: usize = 8;
    const BESIDE: usize = 10;
    const BETWEEN: usize = 28;
    let (width, _) = paint.size();
    let total = keys
        .iter()
        .map(|(key, label)| {
            paint.text_width(key, 1) + 2 * PAD + BESIDE + paint.text_width(label, 1)
        })
        .sum::<usize>()
        + BETWEEN * keys.len().saturating_sub(1);
    let mut x = width.saturating_sub(total) / 2;
    for (key, label) in keys {
        let cap = paint.text_width(key, 1) + 2 * PAD;
        paint.outline((x, top, cap, 22), 5, 1, paint::LINE);
        paint.text_bold(x + PAD, top + 3, key, 1, paint::TEXT);
        x += cap + BESIDE;
        paint.text(x, top + 3, label, 1, paint::DIM);
        x += paint.text_width(label, 1) + BETWEEN;
    }
}

/// One tile with its column's top left at (`x`, `y`).
fn draw_tile(paint: &mut Paint, x: usize, y: usize, tile: &Tile, selected: bool) {
    let left = x + (SLOT - TILE) / 2;
    let square = (left, y, TILE, TILE);
    if selected {
        // A warm light under the tile, and a faint ring about it.
        paint.glow((left, y + 12, TILE, TILE), RADIUS, 44, paint::ORANGE, 96);
        paint.rounded(
            (
                left.saturating_sub(6),
                y.saturating_sub(6),
                TILE + 12,
                TILE + 12,
            ),
            RADIUS + 6,
            paint::ORANGE,
            46,
        );
    }
    paint.panel(left, y, TILE, TILE, RADIUS, paint::CARD);
    if selected {
        paint.outline(square, RADIUS, 2, paint::ORANGE);
    }
    icon(
        paint,
        tile.icon,
        (left + TILE / 2) as i64,
        (y + TILE / 2) as i64,
    );
    let middle = x + SLOT / 2;
    let name = paint.fit(&tile.name, SLOT, 1);
    let colour = if selected { paint::GLOW } else { paint::TEXT };
    paint.text_centred(middle, y + TILE + NAME_GAP, &name, 1, colour);
    let detail = paint.fit(&tile.detail, SLOT, 1);
    paint.text_centred(
        middle,
        y + TILE + NAME_GAP + DETAIL_GAP,
        &detail,
        1,
        paint::DIM,
    );
}

/// `icon` centred on (`cx`, `cy`).
fn icon(paint: &mut Paint, icon: Icon, cx: i64, cy: i64) {
    const STROKE: i64 = 5;
    match icon {
        Icon::Pillar => {
            // The pillar runs from 11% to 85% of the logo's square.
            let side = 104;
            paint.pillar(
                (cx - side / 2) as usize,
                (cy - side * 48 / 100) as usize,
                side as usize,
            );
        }
        Icon::Install => {
            paint.line((cx, cy - 26), (cx, cy + 6), STROKE, paint::TEXT);
            paint.line((cx - 14, cy - 8), (cx, cy + 6), STROKE, paint::TEXT);
            paint.line((cx + 14, cy - 8), (cx, cy + 6), STROKE, paint::TEXT);
            paint.line((cx - 22, cy + 22), (cx + 22, cy + 22), STROKE, paint::TEXT);
        }
        Icon::Window => {
            let pane = 21;
            let gap = 4;
            for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                let x = cx - pane - gap / 2 + dx * (pane + gap);
                let y = cy - pane - gap / 2 + dy * (pane + gap);
                paint.panel(
                    x as usize,
                    y as usize,
                    pane as usize,
                    pane as usize,
                    3,
                    0x7fb2ff,
                );
            }
        }
        Icon::Disk => {
            let area = ((cx - 30) as usize, (cy - 22) as usize, 60, 44);
            paint.outline(area, 9, 4, paint::TEXT);
            paint.line((cx - 28, cy + 6), (cx + 28, cy + 6), 3, paint::TEXT);
            paint.disc((cx + 16, cy + 14), 3, paint::TEXT);
        }
        Icon::Wifi => {
            let base = (cx, cy + 18);
            paint.disc(base, 5, paint::TEXT);
            for radius in [17, 29, 41] {
                paint.arc(base, radius, STROKE, paint::TEXT);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::psf::Font;

    static SPLEEN: &[u8] = include_bytes!("../../stela-boot/src/console/spleen-8x16.psfu");

    fn sample_tiles(long: bool) -> Vec<Tile> {
        let mut tiles = Vec::from([
            choice_tile("macOS", ChoiceKind::Mac),
            choice_tile("Install macOS", ChoiceKind::Setup),
            firmware_tile("Windows Boot Manager"),
            wifi_tile("Choose in macOS or here"),
        ]);
        if long {
            tiles.insert(
                2,
                choice_tile("macOS Tahoe beta on the second NVMe drive", ChoiceKind::Mac),
            );
            tiles.insert(4, firmware_tile("UEFI OS (Samsung SSD 990 PRO 2TB)"));
        }
        tiles
    }

    #[test]
    fn tiles_name_what_they_start() {
        let mac = choice_tile("macOS", ChoiceKind::Mac);
        assert_eq!(
            (mac.icon, mac.detail.as_str()),
            (Icon::Pillar, "Installed on this PC")
        );
        let install = choice_tile("Install macOS", ChoiceKind::Setup);
        assert_eq!(
            (install.icon, install.detail.as_str()),
            (Icon::Install, "Into free space")
        );
        let windows = firmware_tile("Windows Boot Manager");
        assert_eq!(
            (windows.name.as_str(), windows.detail.as_str(), windows.icon),
            ("Windows", "Windows Boot Manager", Icon::Window)
        );
        let ubuntu = firmware_tile("ubuntu");
        assert_eq!((ubuntu.name.as_str(), ubuntu.icon), ("Ubuntu", Icon::Disk));
        let other = firmware_tile("UEFI: PXE IPv4 Intel(R) Ethernet");
        assert_eq!(
            (other.name.as_str(), other.detail.as_str()),
            ("UEFI: PXE IPv4 Intel(R) Ethernet", "Firmware entry")
        );
    }

    #[test]
    fn a_row_holds_what_fits_and_keeps_the_choice_in_view() {
        // 1280x800: five tiles a row; four fit at once.
        let wide = layout(1280, 800, 4, 0);
        assert_eq!(
            (wide.per_row, wide.rows, wide.first, wide.shown),
            (5, 1, 0, 4)
        );
        // 800x600: three a row, so the row moves with the choice.
        for selected in 0..7 {
            let small = layout(800, 600, 7, selected);
            assert_eq!((small.per_row, small.rows, small.shown), (3, 1, 3));
            assert!((small.first..small.first + small.shown).contains(&selected));
        }
        // A portrait screen takes two rows, paged by row.
        let deck = layout(800, 1280, 7, 6);
        assert_eq!((deck.per_row, deck.rows), (3, 2));
        assert!((deck.first..deck.first + deck.shown).contains(&6));
        assert_eq!(deck.first % deck.per_row, 0);
        // Rows are centred and inside the page.
        for (width, height, count) in [
            (800, 600, 7),
            (1280, 800, 4),
            (1920, 1080, 6),
            (800, 1280, 7),
        ] {
            let layout = layout(width, height, count, 0);
            for n in 0..layout.shown {
                let (x, y) = layout.slot(width, n);
                assert!(
                    x + SLOT <= width && y + BLOCK + 40 <= height,
                    "{width}x{height} {n}"
                );
            }
        }
        // Nothing to show, and a page too small for a tile, still lay out.
        assert_eq!(layout(1280, 800, 0, 0).shown, 0);
        assert_eq!(layout(100, 100, 3, 2).per_row, 1);
    }

    /// The startup menu as the firmware draws it, at each of a few screen
    /// sizes; with `STELA_MENU_SHOTS=DIR` each is also written to `DIR` as
    /// `startup-<width>x<height>[-<case>].png`, to look at.
    #[test]
    fn the_startup_manager_renders_at_small_and_large_sizes() {
        let directory = std::env::var_os("STELA_MENU_SHOTS");
        let notice = [(
            String::from("Starting macOS in 5 s \u{b7} press any key to choose"),
            paint::WARN,
        )];
        let cases: [(usize, usize, &str, bool, usize); 7] = [
            (1280, 800, "", false, 0),
            (1920, 1080, "", false, 1),
            (1280, 800, "-long", true, 2),
            (1920, 1080, "-long", true, 2),
            (800, 600, "", true, 4),
            (2560, 1600, "", false, 0),
            (800, 1280, "-portrait", true, 5),
        ];
        for (width, height, case, long, selected) in cases {
            let tiles = sample_tiles(long);
            let font = Font::parse(SPLEEN).unwrap();
            let mut paint = Paint::new(font, width, height, paint::scale(height));
            draw(
                &mut paint,
                &Page {
                    version: "0.6.5",
                    tiles: &tiles,
                    selected,
                    lines: &notice,
                    wifi_key: true,
                },
            );
            let pixels = paint.pixels();
            // The chosen tile's saffron edge, its lit name and the notice
            // are all drawn.
            for colour in [paint::ORANGE, paint::GLOW, paint::WARN, paint::CARD] {
                assert!(
                    pixels.contains(&colour),
                    "{width}x{height}{case}: no {colour:06x}"
                );
            }
            if let Some(directory) = &directory {
                let path = std::path::Path::new(directory)
                    .join(format!("startup-{width}x{height}{case}.png"));
                std::fs::write(&path, crate::screen::png(width, pixels))
                    .expect("the screenshot is written");
            }
        }
    }
}
