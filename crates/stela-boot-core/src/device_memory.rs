//! Which physical ranges a Linux driver may map as device memory
//! (`ioremap`), and the boot log's words for one it may not.
use alloc::vec::Vec;
use core::{fmt, ops::Range};

/// An `ioremap` outside the ranges Linux may map.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Refusal {
    physical: u64,
    bytes: u64,
    ranges: Vec<Range<u64>>,
}

/// Admit `bytes` at `physical` if one of `ranges` holds all of them.
pub fn admit(ranges: &[Range<u64>], physical: u64, bytes: u64) -> Result<(), Refusal> {
    let held = physical.checked_add(bytes).is_some_and(|end| {
        ranges
            .iter()
            .any(|range| range.start <= physical && end <= range.end)
    });
    if held {
        return Ok(());
    }
    Err(Refusal {
        physical,
        bytes,
        ranges: ranges.to_vec(),
    })
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Some(end) = self.physical.checked_add(self.bytes) else {
            return write!(
                f,
                "ioremap of {:#x} bytes at {:#x} refused: it passes the top of the address space",
                self.bytes, self.physical
            );
        };
        write!(
            f,
            "ioremap of {:#x}..{end:#x} refused: no BAR or reserved graphics memory of a claimed \
             GPU holds it (",
            self.physical
        )?;
        for (index, range) in self.ranges.iter().enumerate() {
            let comma = if index == 0 { "" } else { ", " };
            write!(f, "{comma}{:#x}..{:#x}", range.start, range.end)?;
        }
        f.write_str(")")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::ToString;

    /// The BARs of an Arrow Lake GPU (8086:7d51).
    const BARS: [Range<u64>; 2] = [
        0x80_1000_0000..0x80_1100_0000,
        0x80_0000_0000..0x80_1000_0000,
    ];
    const TABLE: Range<u64> = 0x7000_0000..0x7080_0000;

    #[test]
    fn a_page_table_in_reserved_memory_is_admitted_only_with_its_range() {
        let refused = admit(&BARS, TABLE.start, 0x80_0000).unwrap_err();
        assert_eq!(
            refused.to_string(),
            "ioremap of 0x70000000..0x70800000 refused: no BAR or reserved graphics memory of a \
             claimed GPU holds it (0x8010000000..0x8011000000, 0x8000000000..0x8010000000)"
        );
        let [registers, aperture] = BARS;
        let ranges = [registers, aperture, TABLE];
        assert_eq!(admit(&ranges, TABLE.start, 0x80_0000), Ok(()));
        // Not a page past it.
        assert!(admit(&ranges, TABLE.start, 0x80_1000).is_err());
        assert!(admit(&ranges, TABLE.start - 0x1000, 0x2000).is_err());
    }

    #[test]
    fn a_range_past_the_address_space_is_refused() {
        assert_eq!(
            admit(&BARS, u64::MAX - 0xfff, 0x2000)
                .unwrap_err()
                .to_string(),
            "ioremap of 0x2000 bytes at 0xfffffffffffff000 refused: it passes the top of the \
             address space"
        );
    }
}
