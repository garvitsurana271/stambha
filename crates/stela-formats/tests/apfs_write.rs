// SPDX-License-Identifier: GPL-2.0-only
//! The copy-on-write APFS writer (`stela_formats::apfs::write`) on real
//! images: the Preboot fixture `hdiutil` made, and, when `STELA_MKAPFS`
//! names apfsprogs' `mkapfs`, larger images made at test time. When
//! `STELA_APFSCK` names apfsprogs' `apfsck`, every image a test writes is
//! checked with it as well. Without them, those parts are skipped and the
//! run says so on stderr; to run everything:
//!
//! ```sh
//! STELA_APFSCK=.../apfsck/apfsck STELA_MKAPFS=.../mkapfs/mkapfs \
//!     cargo test -p stela-formats --features apfs-write
//! ```
use std::cmp::Ordering;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Once;
use stela_formats::apfs::{
    ApfsError, Container, FileKind,
    object::fletcher64,
    volume::APFS_VOL_ROLE_PREBOOT,
    write::{self, WriteError, Writer},
};
use stela_formats::payload::{ReadAt, WriteAt};

/// The volume group of the Preboot fixture.
const GROUP: &str = "A304C51B-D22F-4CDD-829D-3E30CB5BD87B";
const NOW: u64 = 1_764_758_400_000_000_000;

#[derive(Clone)]
struct Memory(Vec<u8>);

impl ReadAt for Memory {
    type Error = &'static str;
    fn len(&self) -> u64 {
        self.0.len() as u64
    }
    fn read_at(&mut self, offset: u64, buffer: &mut [u8]) -> Result<(), Self::Error> {
        let start = offset as usize;
        buffer.copy_from_slice(self.0.get(start..start + buffer.len()).ok_or("past end")?);
        Ok(())
    }
}

impl WriteAt for Memory {
    fn write_at(&mut self, offset: u64, bytes: &[u8]) -> Result<(), Self::Error> {
        let start = offset as usize;
        self.0
            .get_mut(start..start + bytes.len())
            .ok_or("past end")?
            .copy_from_slice(bytes);
        Ok(())
    }
    fn flush(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
}

/// A device that fails every write after the first `budget`.
struct Failing {
    inner: Memory,
    budget: usize,
}

impl ReadAt for Failing {
    type Error = &'static str;
    fn len(&self) -> u64 {
        self.inner.len()
    }
    fn read_at(&mut self, offset: u64, buffer: &mut [u8]) -> Result<(), Self::Error> {
        self.inner.read_at(offset, buffer)
    }
}

impl WriteAt for Failing {
    fn write_at(&mut self, offset: u64, bytes: &[u8]) -> Result<(), Self::Error> {
        if self.budget == 0 {
            return Err("injected write failure");
        }
        self.budget -= 1;
        self.inner.write_at(offset, bytes)
    }
    fn flush(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
}

/// A device that flips one bit of its `at`-th write and, with
/// `block_zero`, of byte `zero_byte` of every write to block zero, as a
/// device that silently garbles a write would.
struct Garbling {
    inner: Memory,
    at: usize,
    block_zero: bool,
    zero_byte: usize,
    writes: usize,
}

impl ReadAt for Garbling {
    type Error = &'static str;
    fn len(&self) -> u64 {
        self.inner.len()
    }
    fn read_at(&mut self, offset: u64, buffer: &mut [u8]) -> Result<(), Self::Error> {
        self.inner.read_at(offset, buffer)
    }
}

impl WriteAt for Garbling {
    fn write_at(&mut self, offset: u64, bytes: &[u8]) -> Result<(), Self::Error> {
        let index = self.writes;
        self.writes += 1;
        if index != self.at && !(self.block_zero && offset == 0) {
            return self.inner.write_at(offset, bytes);
        }
        let mut garbled = bytes.to_vec();
        let byte = if index == self.at {
            bytes.len() / 2
        } else {
            self.zero_byte
        };
        garbled[byte] ^= 0x40;
        self.inner.write_at(offset, &garbled)
    }
    fn flush(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
}

fn gunzip(data: &[u8]) -> Vec<u8> {
    assert_eq!(&data[..3], &[0x1f, 0x8b, 8]);
    let mut start = 10;
    if data[3] & 0x08 != 0 {
        start += data[start..].iter().position(|&b| b == 0).unwrap() + 1;
    }
    miniz_oxide::inflate::decompress_to_vec(&data[start..data.len() - 8]).unwrap()
}

fn fixture() -> Memory {
    Memory(gunzip(include_bytes!("fixtures/apfs/preboot.img.gz")))
}

fn sealed_fixture() -> Memory {
    Memory(gunzip(include_bytes!("fixtures/apfs/sealed.img.gz")))
}

/// The apfsprogs tool the environment variable `variable` names, if it
/// exists.
fn tool(variable: &str) -> Option<PathBuf> {
    std::env::var_os(variable)
        .map(PathBuf::from)
        .filter(|path| path.exists())
}

/// Say that `what` was skipped for want of `variable`, straight to stderr:
/// the test harness captures `eprintln!` of a test that passes.
fn skipped(what: &str, variable: &str) {
    let _ = writeln!(
        std::io::stderr(),
        "apfs_write: {what} skipped: {variable} is unset or names no file (apfsprogs)"
    );
}

fn scratch(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("apfs-write");
    std::fs::create_dir_all(&dir).unwrap();
    dir.join(name)
}

/// Run apfsck, when there is one, on `image`; `flags` as apfsck takes them.
fn apfsck(image: &Memory, name: &str, flags: &str) {
    let Some(apfsck) = tool("STELA_APFSCK") else {
        static SAID: Once = Once::new();
        SAID.call_once(|| skipped("every apfsck check", "STELA_APFSCK"));
        return;
    };
    let path = scratch(name);
    std::fs::write(&path, &image.0).unwrap();
    let output = Command::new(apfsck).arg(flags).arg(&path).output().unwrap();
    assert!(
        output.status.success(),
        "apfsck {flags} {name}: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn preboot(image: &mut Memory) -> stela_formats::apfs::Volume {
    Container::open(&mut *image, 0)
        .unwrap()
        .volume_with_role(APFS_VOL_ROLE_PREBOOT)
        .unwrap()
}

fn read_file(image: &mut Memory, path: &str) -> Vec<u8> {
    let mut container = Container::open(&mut *image, 0).unwrap();
    let volume = container.volume_with_role(APFS_VOL_ROLE_PREBOOT).unwrap();
    let inode = volume.lookup(&mut container.device, path, false).unwrap();
    volume.read(&mut container.device, &inode).unwrap()
}

fn names(image: &mut Memory, path: &str) -> Vec<String> {
    let mut container = Container::open(&mut *image, 0).unwrap();
    let volume = container.volume_with_role(APFS_VOL_ROLE_PREBOOT).unwrap();
    let dir = volume.lookup(&mut container.device, path, false).unwrap();
    let mut names: Vec<String> = volume
        .entries(&mut container.device, dir.oid)
        .unwrap()
        .into_iter()
        .map(|e| e.name)
        .collect();
    names.sort();
    names
}

/// A Cryptex1 like the one a software update leaves: `current` and the
/// update's `proposed`, with different contents.
fn cryptex_files(which: &str) -> Vec<(&'static str, Vec<u8>)> {
    let version = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist version=\"1.0\"><dict>\
         <key>ProductVersion</key><string>{which}</string></dict></plist>\n"
    );
    let image: Vec<u8> = (0..40_000u32)
        .map(|i| (i * 31 + which.len() as u32) as u8)
        .collect();
    vec![
        ("SystemVersion.plist", version.into_bytes()),
        ("os.dmg", image),
        (".root_hash", which.as_bytes().repeat(3)),
    ]
}

fn populate_cryptex(image: &mut Memory, group: &str) {
    let volume = preboot(image);
    let mut writer = Writer::open(&mut *image, 0, &volume).unwrap();
    writer.create_dir(group, "cryptex1", NOW).unwrap();
    let cryptex = format!("{group}/cryptex1");
    for which in ["current", "proposed"] {
        writer.create_dir(&cryptex, which, NOW).unwrap();
        let dir = format!("{cryptex}/{which}");
        for (name, data) in cryptex_files(which) {
            writer.create_file(&dir, name, &data, NOW).unwrap();
        }
        writer.create_dir(&dir, "usr", NOW).unwrap();
    }
    writer.commit(NOW).unwrap();
}

fn assert_cryptex(image: &mut Memory, group: &str, current: &str, proposed: &str) {
    for (dir, which) in [("current", current), ("proposed", proposed)] {
        for (name, data) in cryptex_files(which) {
            let path = format!("{group}/cryptex1/{dir}/{name}");
            assert_eq!(read_file(image, &path), data, "{path}");
        }
        let entries = names(image, &format!("{group}/cryptex1/{dir}"));
        assert_eq!(
            entries,
            [".root_hash", "SystemVersion.plist", "os.dmg", "usr"]
        );
    }
}

#[test]
fn swaps_current_and_proposed_on_the_preboot_fixture() {
    let mut image = fixture();
    apfsck(&image, "fixture-before.img", "-cw");
    populate_cryptex(&mut image, GROUP);
    apfsck(&image, "fixture-populated.img", "-cw");
    assert_cryptex(&mut image, GROUP, "current", "proposed");
    // Everything the fixture held before still reads back.
    assert_eq!(read_file(&mut image, "pattern.bin").len(), 300_000);

    let volume = preboot(&mut image);
    let cryptex = format!("{GROUP}/cryptex1");
    write::swap_entries(
        &mut image,
        0,
        &volume,
        &cryptex,
        "current",
        "proposed",
        NOW + 1,
    )
    .unwrap();
    apfsck(&image, "fixture-swapped.img", "-cw");
    assert_cryptex(&mut image, GROUP, "proposed", "current");

    // The inodes now carry their new names, and the volume's history
    // names the writer.
    let mut container = Container::open(&mut image, 0).unwrap();
    let volume = container.volume_with_role(APFS_VOL_ROLE_PREBOOT).unwrap();
    let device = &mut container.device;
    let current = volume
        .lookup(device, &format!("{cryptex}/current"), false)
        .unwrap();
    assert_eq!(current.name.as_deref(), Some("current"));
    assert_eq!(current.kind, FileKind::Directory);
    let proposed = volume
        .lookup(device, &format!("{cryptex}/Proposed"), false)
        .unwrap();
    assert_eq!(proposed.name.as_deref(), Some("proposed"));
    assert_ne!(current.oid, proposed.oid);
    // `apfs_modified_by[0]`: the writer's name, padded to 32 bytes, then
    // the time and the transaction of the swap.
    let vsb = &image.0[volume.paddr as usize * 4096..][..4096];
    let entry = &vsb[0x140..0x140 + 48];
    let id = b"stela (linux-apfs-rw port)";
    assert_eq!(&entry[..id.len()], id);
    assert!(entry[id.len()..32].iter().all(|&byte| byte == 0));
    assert_eq!(u64_at(entry, 32), NOW + 1);
    assert_eq!(u64_at(entry, 40), u64_at(vsb, 16));

    // Swapping back restores the first layout.
    let volume = preboot(&mut image);
    write::swap_entries(
        &mut image,
        0,
        &volume,
        &cryptex,
        "proposed",
        "current",
        NOW + 2,
    )
    .unwrap();
    apfsck(&image, "fixture-swapped-back.img", "-cw");
    assert_cryptex(&mut image, GROUP, "current", "proposed");
}

#[test]
fn refusals_leave_the_device_unchanged() {
    let mut image = fixture();
    populate_cryptex(&mut image, GROUP);
    let cryptex = format!("{GROUP}/cryptex1");
    let original = image.clone();
    let volume = preboot(&mut image);
    let swap = |image: &mut Memory, dir: &str, a: &str, b: &str| {
        write::swap_entries(&mut *image, 0, &volume, dir, a, b, NOW).map(|_| ())
    };

    assert!(matches!(
        swap(&mut image, &cryptex, "current", "missing"),
        Err(WriteError::NotFound(_))
    ));
    assert!(matches!(
        swap(&mut image, "nowhere", "current", "proposed"),
        Err(WriteError::NotFound(_))
    ));
    // Entries of different directories cannot be named in one swap.
    assert!(matches!(
        swap(&mut image, &cryptex, "current", "proposed/usr"),
        Err(WriteError::Refused(_))
    ));
    assert!(matches!(
        swap(&mut image, &cryptex, "current", "current"),
        Err(WriteError::Refused(_))
    ));
    assert!(matches!(
        swap(&mut image, &cryptex, "current", "CURRENT"),
        Err(WriteError::Refused(_))
    ));
    // `current` in the group's directory is a symbolic link.
    assert!(matches!(
        swap(&mut image, &format!("{GROUP}/current"), "a", "b"),
        Err(WriteError::Refused(_))
    ));
    assert_eq!(image.0, original.0);

    // A volume read from an older state of the container.
    let stale = preboot(&mut image);
    let mut later = image.clone();
    write::swap_entries(&mut later, 0, &stale, &cryptex, "current", "proposed", NOW).unwrap();
    let before = later.clone();
    assert!(matches!(
        write::swap_entries(&mut later, 0, &stale, &cryptex, "current", "proposed", NOW),
        Err(WriteError::Refused(_))
    ));
    assert_eq!(later.0, before.0);

    let block_size = 4096;
    let checksum = |block: &mut [u8]| {
        let sum = fletcher64(block);
        block[..8].copy_from_slice(&sum.to_le_bytes());
    };
    let volume_block = |image: &mut Memory| preboot(image).paddr as usize * block_size;

    // An encrypted volume, one with snapshots, a sealed one, one with an
    // unknown incompatible feature; the extent-preallocation flag is known.
    for (offset, bit) in [
        (0x108, None),
        (0xd8, Some(1u64)),
        (0x38, Some(0x20)),
        (0x38, Some(0x200)),
        (0x38, Some(0x80)),
    ] {
        let mut changed = image.clone();
        let at = volume_block(&mut changed);
        let block = &mut changed.0[at..at + block_size];
        let field = u64::from_le_bytes(block[offset..offset + 8].try_into().unwrap());
        let field = match bit {
            Some(bit) => field | bit,
            None => field & !1,
        };
        block[offset..offset + 8].copy_from_slice(&field.to_le_bytes());
        checksum(block);
        let volume = Container::open(&mut changed, 0)
            .unwrap()
            .volumes()
            .unwrap()
            .remove(0);
        let before = changed.clone();
        let result = write::swap_entries(
            &mut changed,
            0,
            &volume,
            &cryptex,
            "current",
            "proposed",
            NOW,
        );
        if bit == Some(0x80) {
            assert!(matches!(
                result,
                Ok(write::Committed {
                    block_zero_error: None,
                    ..
                })
            ));
            continue;
        }
        assert!(
            matches!(result, Err(WriteError::Refused(_))),
            "{offset:#x}: {result:?}"
        );
        assert_eq!(changed.0, before.0);
    }

    // Block zero newer than every checkpoint of the descriptor area.
    let mut dirty = image.clone();
    let xid = u64::from_le_bytes(dirty.0[16..24].try_into().unwrap());
    dirty.0[16..24].copy_from_slice(&(xid + 5).to_le_bytes());
    checksum(&mut dirty.0[..block_size]);
    let volume = preboot(&mut dirty);
    let before = dirty.clone();
    assert!(matches!(
        write::swap_entries(&mut dirty, 0, &volume, &cryptex, "current", "proposed", NOW),
        Err(WriteError::Refused(_))
    ));
    assert_eq!(dirty.0, before.0);

    // A sealed volume made by Apple's sealer.
    let mut sealed = sealed_fixture();
    let volume = Container::open(&mut sealed, 0)
        .unwrap()
        .volumes()
        .unwrap()
        .remove(0);
    let before = sealed.clone();
    assert!(matches!(
        Writer::open(&mut sealed, 0, &volume).err(),
        Some(WriteError::Refused(_))
    ));
    assert_eq!(sealed.0, before.0);
}

#[test]
fn an_interrupted_commit_keeps_the_previous_checkpoint() {
    let mut image = fixture();
    populate_cryptex(&mut image, GROUP);
    let cryptex = format!("{GROUP}/cryptex1");
    let volume = preboot(&mut image);
    // Count the writes of a whole commit.
    let mut counting = Failing {
        inner: image.clone(),
        budget: usize::MAX,
    };
    write::swap_entries(
        &mut counting,
        0,
        &volume,
        &cryptex,
        "current",
        "proposed",
        NOW,
    )
    .unwrap();
    let writes = usize::MAX - counting.budget;
    assert!(writes > 4, "{writes} writes");
    for budget in 0..writes {
        let mut failing = Failing {
            inner: image.clone(),
            budget,
        };
        let result = write::swap_entries(
            &mut failing,
            0,
            &volume,
            &cryptex,
            "current",
            "proposed",
            NOW,
        )
        .map(|committed| committed.block_zero_error);
        // The last two writes are the new checkpoint's superblock in the
        // ring, then block zero. A failure before the superblock did not
        // commit; one of the superblock itself may have; one of block zero
        // comes after the commit took effect.
        match (budget + 2).cmp(&writes) {
            Ordering::Less => assert!(
                matches!(result, Err(WriteError::Io(_))),
                "{budget}: {result:?}"
            ),
            Ordering::Equal => assert!(
                matches!(result, Err(WriteError::Uncertain(_))),
                "{budget}: {result:?}"
            ),
            Ordering::Greater => assert!(matches!(result, Ok(Some(_))), "{budget}: {result:?}"),
        }
        let mut after = failing.inner;
        // Before the new checkpoint's superblock lands, the container is
        // as it was; after it, the swap is complete.
        let swapped = budget + 1 >= writes;
        let (current, proposed) = if swapped {
            ("proposed", "current")
        } else {
            ("current", "proposed")
        };
        assert_cryptex(&mut after, GROUP, current, proposed);
        if budget % 7 == 0 || budget + 2 >= writes {
            let flags = if swapped { "-w" } else { "-cw" };
            apfsck(&after, &format!("interrupted-{budget}.img"), flags);
        }
        // Only block zero is stale after the last write fails: the next
        // transaction starts from the new checkpoint and swaps back. Before
        // that, every interrupted commit left block zero current.
        let volume = preboot(&mut after);
        let mut writer = Writer::open(&mut after, 0, &volume).unwrap();
        assert_eq!(writer.recovered_from_unclean_unmount(), swapped, "{budget}");
        writer
            .swap_entries(&cryptex, "current", "proposed", NOW + 1)
            .unwrap();
        writer.commit(NOW + 1).unwrap();
        assert!(block_zero_is_current(&mut after));
        assert_cryptex(&mut after, GROUP, proposed, current);
        if swapped {
            apfsck(&after, &format!("interrupted-{budget}-next.img"), "-cw");
        }
    }
}

/// Every block a commit writes is read back before the next write: a write
/// the device garbles fails the commit at that block, and until the new
/// checkpoint's superblock the checkpoint from before the commit is still
/// the current one. A garbled block zero is written again.
#[test]
fn a_write_that_reads_back_different_fails_the_commit_there() {
    let mut image = fixture();
    populate_cryptex(&mut image, GROUP);
    let cryptex = format!("{GROUP}/cryptex1");
    let volume = preboot(&mut image);
    let mut counting = Failing {
        inner: image.clone(),
        budget: usize::MAX,
    };
    write::swap_entries(
        &mut counting,
        0,
        &volume,
        &cryptex,
        "current",
        "proposed",
        NOW,
    )
    .unwrap();
    let writes = usize::MAX - counting.budget;
    for at in 0..writes {
        let mut garbling = Garbling {
            inner: image.clone(),
            at,
            block_zero: false,
            zero_byte: 2048,
            writes: 0,
        };
        let result = write::swap_entries(
            &mut garbling,
            0,
            &volume,
            &cryptex,
            "current",
            "proposed",
            NOW,
        )
        .map(|committed| committed.block_zero_error);
        let mut after = garbling.inner;
        if at + 1 == writes {
            // Block zero: written again, and the commit is whole.
            assert_eq!(result, Ok(None), "{at}");
            assert_eq!(garbling.writes, at + 2, "block zero is written twice");
            assert!(block_zero_is_current(&mut after));
            assert_cryptex(&mut after, GROUP, "proposed", "current");
            apfsck(&after, "garbled-block-zero.img", "-cw");
            continue;
        }
        if at + 2 == writes {
            assert!(
                matches!(&result, Err(WriteError::Uncertain(what)) if what.contains("reads back different")),
                "{at}: {result:?}"
            );
        } else {
            assert!(
                matches!(&result, Err(WriteError::Io(what)) if what.contains("reads back different")),
                "{at}: {result:?}"
            );
        }
        assert_eq!(garbling.writes, at + 1, "no write after the garbled one");
        assert_cryptex(&mut after, GROUP, "current", "proposed");
    }
}

/// A block zero the device keeps garbling leaves a committed transaction
/// behind a copy that fails its checksum. The reader and the writer open
/// the container from the newest checkpoint of the ring all the same, and
/// the next commit writes block zero again.
#[test]
fn a_garbled_block_zero_opens_from_the_ring_until_the_next_commit_repairs_it() {
    let mut image = fixture();
    populate_cryptex(&mut image, GROUP);
    let cryptex = format!("{GROUP}/cryptex1");
    let volume = preboot(&mut image);
    let mut garbling = Garbling {
        inner: image,
        at: usize::MAX,
        block_zero: true,
        zero_byte: 2048,
        writes: 0,
    };
    let result = write::swap_entries(
        &mut garbling,
        0,
        &volume,
        &cryptex,
        "current",
        "proposed",
        NOW,
    )
    .map(|committed| (committed.block_zero_error, committed.opens));
    assert!(
        matches!(&result, Ok((Some(what), true)) if what.contains("reads back different")),
        "{result:?}"
    );
    let mut image = garbling.inner;
    assert!(!block_zero_is_current(&mut image));
    assert_ne!(fletcher64(&image.0[..4096]).to_le_bytes(), image.0[..8]);
    assert_cryptex(&mut image, GROUP, "proposed", "current");

    let volume = preboot(&mut image);
    let mut writer = Writer::open(&mut image, 0, &volume).unwrap();
    assert!(writer.recovered_from_unclean_unmount());
    writer
        .swap_entries(&cryptex, "current", "proposed", NOW + 1)
        .unwrap();
    let committed = writer.commit(NOW + 1).unwrap();
    assert_eq!((committed.block_zero_error, committed.opens), (None, true));
    assert!(block_zero_is_current(&mut image));
    apfsck(&image, "garbled-zero-repaired.img", "-cw");
    assert_cryptex(&mut image, GROUP, "current", "proposed");
}

/// A block zero the device garbles where every reader finds the ring, its
/// magic here, leaves a committed transaction in a container that does not
/// open. The commit says so, and block zero restored from the superblock it
/// returns opens the container from the new checkpoint.
#[test]
fn a_block_zero_garbled_past_reading_is_reported_and_restored() {
    let mut image = fixture();
    populate_cryptex(&mut image, GROUP);
    let cryptex = format!("{GROUP}/cryptex1");
    let volume = preboot(&mut image);
    let mut garbling = Garbling {
        inner: image,
        at: usize::MAX,
        block_zero: true,
        zero_byte: 32,
        writes: 0,
    };
    let committed = write::swap_entries(
        &mut garbling,
        0,
        &volume,
        &cryptex,
        "current",
        "proposed",
        NOW,
    )
    .unwrap();
    assert!(committed.block_zero_error.is_some(), "{committed:?}");
    assert!(!committed.opens, "{committed:?}");
    let superblock = committed.superblock;
    let mut image = garbling.inner;
    assert!(Container::open(&mut image, 0).is_err());

    // Only a container superblock is written there.
    let before = image.clone();
    assert!(matches!(
        write::restore_block_zero(&mut image, 0, &[0; 4096]),
        Err(WriteError::Refused(_))
    ));
    assert_eq!(image.0, before.0);
    // Nor one that passes as a container superblock but for its object
    // type, which the reader would refuse only after the write.
    let mut wrong = superblock.to_vec();
    wrong[24..26].copy_from_slice(&0x0du16.to_le_bytes());
    let sum = fletcher64(&wrong);
    wrong[..8].copy_from_slice(&sum.to_le_bytes());
    assert!(matches!(
        write::restore_block_zero(&mut image, 0, &wrong),
        Err(WriteError::Refused(_))
    ));
    assert_eq!(image.0, before.0);

    write::restore_block_zero(&mut image, 0, &superblock).unwrap();
    assert!(block_zero_is_current(&mut image));
    apfsck(&image, "garbled-zero-restored.img", "-cw");
    assert_cryptex(&mut image, GROUP, "proposed", "current");
}

/// A container `mkapfs` makes, with `blocks` blocks of 4 KiB; `None`, said
/// on stderr, without `mkapfs`.
fn mkapfs(name: &str, blocks: u64, flags: &[&str]) -> Option<Memory> {
    let Some(mkapfs) = tool("STELA_MKAPFS") else {
        skipped(&format!("the test on {name}"), "STELA_MKAPFS");
        return None;
    };
    let path = scratch(name);
    let file = std::fs::File::create(&path).unwrap();
    file.set_len(blocks * 4096).unwrap();
    drop(file);
    let status = Command::new(mkapfs)
        .args(flags)
        .arg(&path)
        .status()
        .unwrap();
    assert!(status.success());
    Some(Memory(std::fs::read(&path).unwrap()))
}

fn any_volume(image: &mut Memory) -> stela_formats::apfs::Volume {
    Container::open(&mut *image, 0)
        .unwrap()
        .volumes()
        .unwrap()
        .remove(0)
}

fn read_any(image: &mut Memory, path: &str) -> Result<Vec<u8>, ApfsError> {
    let mut container = Container::open(&mut *image, 0)?;
    let volume = container.volumes()?.remove(0);
    let inode = volume.lookup(&mut container.device, path, false)?;
    volume.read(&mut container.device, &inode)
}

#[test]
fn grows_and_swaps_on_mkapfs_images() {
    for (name, flags) in [
        ("ci", &[][..]),
        ("cs", &["-s"][..]),
        ("cs-ns", &["-s", "-z"][..]),
    ] {
        let Some(mut image) = mkapfs(&format!("mkapfs-{name}.img"), 16384, flags) else {
            return;
        };
        apfsck(&image, &format!("mkapfs-{name}-fresh.img"), "-cuw");
        let group = "5F0B7C4E-1D2A-4E3F-9A8B-7C6D5E4F3A2B";
        // Enough entries to split the file-system tree and its object map
        // over several levels, over a few transactions.
        for round in 0..3 {
            let volume = any_volume(&mut image);
            let mut writer = Writer::open(&mut image, 0, &volume).unwrap();
            if round == 0 {
                writer.create_dir("/", group, NOW).unwrap();
                writer.create_dir(group, "cryptex1", NOW).unwrap();
                for which in ["current", "proposed"] {
                    let dir = format!("{group}/cryptex1");
                    writer.create_dir(&dir, which, NOW).unwrap();
                    for (file, data) in cryptex_files(which) {
                        writer
                            .create_file(&format!("{dir}/{which}"), file, &data, NOW)
                            .unwrap();
                    }
                }
                writer.create_dir("/", "doomed", NOW).unwrap();
                for i in 0..600 {
                    let data = format!("doomed {i}");
                    writer
                        .create_file("doomed", &format!("Item-{i:04}.txt"), data.as_bytes(), NOW)
                        .unwrap();
                }
            }
            writer
                .create_dir("/", &format!("bulk{round}"), NOW)
                .unwrap();
            for i in 0..700 {
                let data = format!("file {round}/{i}").repeat(i % 5 + 1);
                writer
                    .create_file(
                        &format!("bulk{round}"),
                        &format!("Item-{i:04}.txt"),
                        data.as_bytes(),
                        NOW,
                    )
                    .unwrap();
            }
            writer.commit(NOW + round).unwrap();
            apfsck(&image, &format!("mkapfs-{name}-round{round}.img"), "-cuw");
        }
        let volume = any_volume(&mut image);
        write::swap_entries(
            &mut image,
            0,
            &volume,
            &format!("{group}/cryptex1"),
            "current",
            "proposed",
            NOW,
        )
        .unwrap();
        apfsck(&image, &format!("mkapfs-{name}-swapped.img"), "-cuw");
        for (dir, which) in [("current", "proposed"), ("proposed", "current")] {
            for (file, data) in cryptex_files(which) {
                let path = format!("{group}/cryptex1/{dir}/{file}");
                assert_eq!(read_any(&mut image, &path).unwrap(), data, "{name}: {path}");
            }
        }
        assert_eq!(
            read_any(&mut image, "bulk2/Item-0699.txt").unwrap(),
            "file 2/699".repeat(5).as_bytes()
        );

        // Every other one-block file: the freed blocks are not adjacent, so
        // the free queue spans several nodes, which the next transaction
        // flushes back into the bitmaps.
        let volume = any_volume(&mut image);
        let mut writer = Writer::open(&mut image, 0, &volume).unwrap();
        for i in (0..600).step_by(2) {
            writer
                .remove_tree("doomed", &format!("Item-{i:04}.txt"), NOW + 10)
                .unwrap();
        }
        writer.commit(NOW + 10).unwrap();
        apfsck(&image, &format!("mkapfs-{name}-removed-half.img"), "-cuw");
        assert!(read_any(&mut image, "doomed/Item-0000.txt").is_err());
        assert_eq!(
            read_any(&mut image, "doomed/Item-0001.txt").unwrap(),
            b"doomed 1"
        );
        let volume = any_volume(&mut image);
        let mut writer = Writer::open(&mut image, 0, &volume).unwrap();
        assert!(
            writer.free_queue_nodes()[1] > 1,
            "{:?}",
            writer.free_queue_nodes()
        );
        writer.remove_tree("/", "doomed", NOW + 10).unwrap();
        writer.commit(NOW + 10).unwrap();
        apfsck(&image, &format!("mkapfs-{name}-removed.img"), "-cuw");
        let mut container = Container::open(&mut image, 0).unwrap();
        let volume = container.volumes().unwrap().remove(0);
        let doomed = volume.lookup(&mut container.device, "doomed", false);
        assert!(
            matches!(doomed, Err(ApfsError::NotFound(_))),
            "{name}: {:?}",
            doomed.map(|inode| inode.oid)
        );
        let volume = any_volume(&mut image);
        let mut writer = Writer::open(&mut image, 0, &volume).unwrap();
        writer
            .remove_tree(&format!("{group}/cryptex1"), "proposed", NOW + 11)
            .unwrap();
        writer.commit(NOW + 11).unwrap();
        apfsck(&image, &format!("mkapfs-{name}-removed-old.img"), "-cuw");
        assert_eq!(
            read_any(&mut image, &format!("{group}/cryptex1/current/os.dmg")).unwrap(),
            cryptex_files("proposed")[1].1
        );
        // 700 files at once: their blocks merge into a few queue records.
        let volume = any_volume(&mut image);
        write::remove_tree(&mut image, 0, &volume, "/", "bulk0", NOW + 12).unwrap();
        apfsck(&image, &format!("mkapfs-{name}-removed-bulk.img"), "-cuw");
        assert!(read_any(&mut image, "bulk0/Item-0001.txt").is_err());
        assert_eq!(
            read_any(&mut image, "bulk1/Item-0001.txt").unwrap(),
            "file 1/1".repeat(2).as_bytes()
        );
    }
}

fn long_name(i: usize) -> String {
    format!("{}{i:02}", "L".repeat(240))
}

#[test]
fn swaps_that_grow_inodes_split_their_leaves() {
    // Short-named files first, then long-named ones: their inodes sit in
    // different leaves, so moving the long names onto the first leaf's
    // inodes overflows it and splits it while the records are replaced.
    let mut image = fixture();
    let volume = preboot(&mut image);
    let mut writer = Writer::open(&mut image, 0, &volume).unwrap();
    writer.create_dir("/", "split", NOW).unwrap();
    let short: Vec<u64> = (0..24)
        .map(|i| {
            writer
                .create_file("split", &format!("s{i:02}"), b"short", NOW)
                .unwrap()
        })
        .collect();
    let long: Vec<u64> = (0..24)
        .map(|i| {
            writer
                .create_file("split", &long_name(i), b"long", NOW)
                .unwrap()
        })
        .collect();
    writer.create_dir("split", "dir", NOW).unwrap();
    writer.commit(NOW).unwrap();
    apfsck(&image, "split-populated.img", "-cw");

    let volume = preboot(&mut image);
    let mut writer = Writer::open(&mut image, 0, &volume).unwrap();
    let leaf = writer.fs_leaf_of_inode(short[0]).unwrap();
    for &ino in &long {
        assert_ne!(writer.fs_leaf_of_inode(ino).unwrap(), leaf, "{ino}");
    }
    let nodes = writer.fs_tree_nodes().unwrap();
    for i in 0..24 {
        writer
            .swap_entries("split", &format!("s{i:02}"), &long_name(i), NOW + 1)
            .unwrap();
    }
    // The short inodes, renamed long, no longer fit in their leaves.
    let grown = writer.fs_tree_nodes().unwrap();
    assert!(grown > nodes, "{nodes} nodes, then {grown}");
    // A file and a directory exchange places too.
    writer.swap_entries("split", "s00", "dir", NOW + 1).unwrap();
    writer.commit(NOW + 1).unwrap();
    apfsck(&image, "split-swapped.img", "-cw");

    for i in 1..24 {
        assert_eq!(read_file(&mut image, &format!("split/s{i:02}")), b"long");
        assert_eq!(
            read_file(&mut image, &format!("split/{}", long_name(i))),
            b"short"
        );
    }
    assert_eq!(read_file(&mut image, "split/dir"), b"long");
    assert_eq!(
        read_file(&mut image, &format!("split/{}", long_name(0))),
        b"short"
    );
    let mut container = Container::open(&mut image, 0).unwrap();
    let volume = container.volume_with_role(APFS_VOL_ROLE_PREBOOT).unwrap();
    let moved = volume
        .lookup(&mut container.device, "split/s00", false)
        .unwrap();
    assert_eq!(moved.kind, FileKind::Directory);
    assert_eq!(moved.name.as_deref(), Some("s00"));
    let long = volume
        .lookup(&mut container.device, "split/s05", false)
        .unwrap();
    assert_eq!(long.name.as_deref(), Some("s05"));
}

#[test]
fn removes_the_old_cryptex_after_the_swap() {
    let mut image = fixture();
    populate_cryptex(&mut image, GROUP);
    let cryptex = format!("{GROUP}/cryptex1");
    let volume = preboot(&mut image);
    write::swap_entries(&mut image, 0, &volume, &cryptex, "current", "proposed", NOW).unwrap();
    let volume = preboot(&mut image);
    write::remove_tree(&mut image, 0, &volume, &cryptex, "proposed", NOW + 1).unwrap();
    apfsck(&image, "remove-proposed.img", "-cw");
    assert_eq!(names(&mut image, &cryptex), ["current"]);
    for (name, data) in cryptex_files("proposed") {
        assert_eq!(
            read_file(&mut image, &format!("{cryptex}/current/{name}")),
            data
        );
    }
    // The next transaction returns the freed blocks to the bitmaps.
    let volume = preboot(&mut image);
    let mut writer = Writer::open(&mut image, 0, &volume).unwrap();
    writer.create_dir(&cryptex, "proposed", NOW + 2).unwrap();
    writer.commit(NOW + 2).unwrap();
    apfsck(&image, "remove-proposed-next.img", "-cw");
    assert_eq!(names(&mut image, &cryptex), ["current", "proposed"]);

    // Removing what is not there changes nothing.
    let before = image.clone();
    let volume = preboot(&mut image);
    assert!(matches!(
        write::remove_tree(&mut image, 0, &volume, &cryptex, "missing", NOW),
        Err(WriteError::NotFound(_))
    ));
    assert_eq!(image.0, before.0);
}

fn u32_at(block: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(block[at..at + 4].try_into().unwrap())
}

fn u64_at(block: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(block[at..at + 8].try_into().unwrap())
}

/// The ephemeral objects of the newest checkpoint: each mapping of its
/// (single) checkpoint-map block with the object's blocks, in map order.
fn checkpoint_objects(image: &mut Memory) -> Vec<(Vec<u8>, Vec<u8>)> {
    let (paddr, map) = newest_checkpoint(image);
    let nx = image.0[paddr as usize * 4096..][..4096].to_vec();
    assert_eq!(u32_at(&nx, 0x8c), 2, "one checkpoint-map block");
    let (data_base, data_blocks) = (u64_at(&nx, 0x78), u64::from(u32_at(&nx, 0x6c)));
    let map = &image.0[map as usize * 4096..][..4096];
    (0..u32_at(map, 36) as usize)
        .map(|i| {
            let entry = map[40 + i * 40..][..40].to_vec();
            let start = u64_at(&entry, 32) - data_base;
            let data = (0..u64::from(u32_at(&entry, 8)) / 4096)
                .flat_map(|b| {
                    let paddr = data_base + (start + b) % data_blocks;
                    image.0[paddr as usize * 4096..][..4096].to_vec()
                })
                .collect();
            (entry, data)
        })
        .collect()
}

/// Lay `objects` out again in the newest checkpoint, in this order, from
/// where its first object was: the format leaves the order to the writer.
fn set_checkpoint_objects(image: &mut Memory, objects: &mut [(Vec<u8>, Vec<u8>)]) {
    let (paddr, map) = newest_checkpoint(image);
    let nx = image.0[paddr as usize * 4096..][..4096].to_vec();
    let (data_base, data_blocks) = (u64_at(&nx, 0x78), u64::from(u32_at(&nx, 0x6c)));
    let at = map as usize * 4096;
    let mut next = u64_at(&image.0[at + 40..], 32) - data_base;
    for (i, (entry, data)) in objects.iter_mut().enumerate() {
        entry[32..40].copy_from_slice(&(data_base + next % data_blocks).to_le_bytes());
        image.0[at + 40 + i * 40..][..40].copy_from_slice(entry);
        for chunk in data.as_chunks::<4096>().0 {
            let paddr = data_base + next % data_blocks;
            image.0[paddr as usize * 4096..][..4096].copy_from_slice(chunk);
            next += 1;
        }
    }
    let block = &mut image.0[at..][..4096];
    let sum = fletcher64(block);
    block[..8].copy_from_slice(&sum.to_le_bytes());
}

fn is_spaceman(entry: &[u8]) -> bool {
    const OBJECT_TYPE_SPACEMAN: u32 = 0x05;
    u32_at(entry, 0) & 0xffff == OBJECT_TYPE_SPACEMAN
}

/// Set the main free queue's node limit (`sfq_tree_node_limit`) of the
/// newest checkpoint's space manager; returns the old one.
fn set_main_queue_node_limit(image: &mut Memory, limit: u16) -> u16 {
    const LIMIT: usize = 0xc8 + 0x28 + 0x18;
    let mut objects = checkpoint_objects(image);
    let (_, spaceman) = objects
        .iter_mut()
        .find(|(entry, _)| is_spaceman(entry))
        .unwrap();
    let old = u16::from_le_bytes(spaceman[LIMIT..LIMIT + 2].try_into().unwrap());
    spaceman[LIMIT..LIMIT + 2].copy_from_slice(&limit.to_le_bytes());
    let sum = fletcher64(spaceman);
    spaceman[..8].copy_from_slice(&sum.to_le_bytes());
    set_checkpoint_objects(image, &mut objects);
    old
}

/// The space manager is looked up by its identifier: a checkpoint map may
/// list it after free-queue nodes, which a flush deletes, shifting the
/// ephemeral objects after them.
#[test]
fn the_space_manager_is_found_after_queue_nodes_before_it_are_deleted() {
    const FILES: usize = 600;
    let mut image = fixture();
    let volume = preboot(&mut image);
    let mut writer = Writer::open(&mut image, 0, &volume).unwrap();
    writer.create_dir("/", "queue", NOW).unwrap();
    for i in 0..FILES {
        writer
            .create_file("queue", &format!("f{i:04}"), b"x", NOW)
            .unwrap();
    }
    writer.commit(NOW).unwrap();
    // The fixture's main free queue holds a single node; let it grow.
    let limit = set_main_queue_node_limit(&mut image, 64);
    // Every other one-block file: the freed blocks are not adjacent, so the
    // main free queue spans several nodes.
    let volume = preboot(&mut image);
    let mut writer = Writer::open(&mut image, 0, &volume).unwrap();
    for i in (0..FILES).step_by(2) {
        writer
            .remove_tree("queue", &format!("f{i:04}"), NOW + 1)
            .unwrap();
    }
    writer.commit(NOW + 1).unwrap();
    let mut objects = checkpoint_objects(&mut image);
    let spaceman = objects
        .iter()
        .position(|(entry, _)| is_spaceman(entry))
        .unwrap();
    assert!(spaceman + 1 < objects.len());
    objects[spaceman..].rotate_left(1);
    set_checkpoint_objects(&mut image, &mut objects);

    // Opening flushes the queue, which deletes its emptied nodes: ephemeral
    // objects now listed before the space manager.
    let volume = preboot(&mut image);
    let mut writer = Writer::open(&mut image, 0, &volume).unwrap();
    assert!(
        writer.free_queue_nodes()[1] > 1,
        "{:?}",
        writer.free_queue_nodes()
    );
    writer.create_dir("/", "after", NOW + 2).unwrap();
    writer.commit(NOW + 2).unwrap();
    set_main_queue_node_limit(&mut image, limit);
    apfsck(&image, "spaceman-last-flushed.img", "-cw");
    assert!(names(&mut image, "/").iter().any(|name| name == "after"));
    assert_eq!(read_file(&mut image, "queue/f0001"), b"x");
}

#[test]
fn removes_what_apple_wrote() {
    // Files hdiutil's APFS wrote: extents and physical extent records of
    // Apple's making, a sparse file, an extended attribute, a symbolic
    // link and a directory tree.
    let mut image = fixture();
    let removals = [
        ("/", "pattern.bin"),
        ("/", "sparse"),
        ("/", "empty"),
        (GROUP, "current"),
        (GROUP, "boot"),
    ];
    for (step, (dir, name)) in (0u64..).zip(removals) {
        let volume = preboot(&mut image);
        write::remove_tree(&mut image, 0, &volume, dir, name, NOW + step).unwrap();
        apfsck(&image, &format!("remove-apple-{step}.img"), "-cw");
    }
    assert!(
        !names(&mut image, "/")
            .iter()
            .any(|n| n == "pattern.bin" || n == "sparse" || n == "empty")
    );
    assert_eq!(names(&mut image, GROUP), ["System"]);
    let plist = read_file(
        &mut image,
        &format!("{GROUP}/System/Library/CoreServices/SystemVersion.plist"),
    );
    assert!(plist.windows(7).any(|w| w == b"FIXTURE"));
    // A later transaction flushes the queued blocks.
    populate_cryptex(&mut image, GROUP);
    apfsck(&image, "remove-apple-after.img", "-cw");
    assert_cryptex(&mut image, GROUP, "current", "proposed");
}

#[test]
fn files_created_and_removed_in_one_transaction_leave_nothing_behind() {
    let mut image = fixture();
    let volume = preboot(&mut image);
    let mut writer = Writer::open(&mut image, 0, &volume).unwrap();
    writer.create_dir("/", "brief", NOW).unwrap();
    writer
        .create_file("brief", "data", &[5; 3 * 4096 + 1], NOW)
        .unwrap();
    writer.create_file("/", "kept", b"kept", NOW).unwrap();
    writer.remove_tree("/", "brief", NOW).unwrap();
    writer.commit(NOW).unwrap();
    apfsck(&image, "created-and-removed.img", "-cw");
    let names = names(&mut image, "/");
    assert!(!names.iter().any(|name| name == "brief"), "{names:?}");
    assert_eq!(read_file(&mut image, "kept"), b"kept");
}

/// The newest checkpoint's superblock in the descriptor area and the
/// address of its first checkpoint-map block, as the reader finds them.
fn newest_checkpoint(image: &mut Memory) -> (u64, u64) {
    let superblock = Container::open(&mut *image, 0).unwrap().superblock;
    let paddr = if superblock.paddr == 0 {
        // Block zero is current: its own fields name the descriptor slot.
        let block = &image.0[..4096];
        let field = |at: usize| u32::from_le_bytes(block[at..at + 4].try_into().unwrap());
        let base = u64::from_le_bytes(block[0x70..0x78].try_into().unwrap());
        base + u64::from((field(0x88) + field(0x8c) - 1) % field(0x68))
    } else {
        superblock.paddr
    };
    let block = &image.0[paddr as usize * 4096..][..4096];
    let field = |at: usize| u32::from_le_bytes(block[at..at + 4].try_into().unwrap());
    let base = u64::from_le_bytes(block[0x70..0x78].try_into().unwrap());
    (paddr, base + u64::from(field(0x88)))
}

/// Block zero as the newest checkpoint left it, compared as apfsck does.
fn block_zero_is_current(image: &mut Memory) -> bool {
    let (paddr, _) = newest_checkpoint(image);
    let checkpoint = &image.0[paddr as usize * 4096..][..4096];
    checkpoint == &image.0[..4096]
}

/// `image` after a committed transaction whose block zero never landed, as
/// a hard stop leaves it.
fn lagging(mut image: Memory, group: &str) -> Memory {
    let old_zero = image.0[..4096].to_vec();
    let volume = preboot(&mut image);
    let mut writer = Writer::open(&mut image, 0, &volume).unwrap();
    writer.create_dir(group, "after-crash", NOW).unwrap();
    writer.commit(NOW).unwrap();
    image.0[..4096].copy_from_slice(&old_zero);
    assert!(!block_zero_is_current(&mut image));
    image
}

#[test]
fn writes_after_an_unclean_unmount() {
    let mut clean = fixture();
    populate_cryptex(&mut clean, GROUP);
    let cryptex = format!("{GROUP}/cryptex1");
    let mut image = lagging(clean, GROUP);
    // apfsck reads such a container as Apple's driver does, as a crash.
    apfsck(&image, "unclean-before.img", "-w");

    let volume = preboot(&mut image);
    let mut writer = Writer::open(&mut image, 0, &volume).unwrap();
    assert!(writer.recovered_from_unclean_unmount());
    writer
        .swap_entries(&cryptex, "current", "proposed", NOW + 1)
        .unwrap();
    writer.commit(NOW + 1).unwrap();
    apfsck(&image, "unclean-swapped.img", "-cw");
    assert!(block_zero_is_current(&mut image));
    assert_cryptex(&mut image, GROUP, "proposed", "current");
    assert_eq!(
        names(&mut image, GROUP)
            .iter()
            .filter(|n| *n == "after-crash")
            .count(),
        1
    );

    // The next transaction starts from a clean container.
    let volume = preboot(&mut image);
    let writer = Writer::open(&mut image, 0, &volume).unwrap();
    assert!(!writer.recovered_from_unclean_unmount());
}

#[test]
fn an_unclean_container_with_a_corrupt_checkpoint_map_is_refused() {
    let mut clean = fixture();
    populate_cryptex(&mut clean, GROUP);
    let cryptex = format!("{GROUP}/cryptex1");
    let mut image = lagging(clean, GROUP);
    let (_, map) = newest_checkpoint(&mut image);
    image.0[map as usize * 4096 + 100] ^= 0x40;
    let before = image.clone();
    let volume = preboot(&mut image);
    let result = write::swap_entries(&mut image, 0, &volume, &cryptex, "current", "proposed", NOW);
    assert!(
        matches!(&result, Err(WriteError::Refused(why)) if why.contains("checkpoint-map")),
        "{result:?}"
    );
    assert_eq!(image.0, before.0);

    // An ephemeral object of that checkpoint under an older transaction id
    // is refused the same way.
    let mut image = lagging(fixture(), GROUP);
    let (_, map) = newest_checkpoint(&mut image);
    let block = &image.0[map as usize * 4096..][..4096];
    let object = u64::from_le_bytes(block[40 + 32..40 + 40].try_into().unwrap()) as usize;
    let object = &mut image.0[object * 4096..][..4096];
    let xid = u64::from_le_bytes(object[16..24].try_into().unwrap());
    object[16..24].copy_from_slice(&(xid - 1).to_le_bytes());
    let sum = fletcher64(object);
    object[..8].copy_from_slice(&sum.to_le_bytes());
    let before = image.clone();
    let volume = preboot(&mut image);
    let result = Writer::open(&mut image, 0, &volume).err();
    assert!(
        matches!(&result, Some(WriteError::Refused(why)) if why.contains("ephemeral")),
        "{result:?}"
    );
    assert_eq!(image.0, before.0);
}

/// Set the newest checkpoint superblock's `nx_xp_data_index` and
/// `nx_xp_data_len`, with `nx_xp_data_next` after them.
fn set_data_window(image: &mut Memory, index: u32, len: u32) {
    let (paddr, _) = newest_checkpoint(image);
    let nx = &mut image.0[paddr as usize * 4096..][..4096];
    let blocks = u32_at(nx, 0x6c);
    nx[0x84..0x88].copy_from_slice(&((index + len) % blocks).to_le_bytes());
    nx[0x90..0x94].copy_from_slice(&index.to_le_bytes());
    nx[0x94..0x98].copy_from_slice(&len.to_le_bytes());
    let sum = fletcher64(nx);
    nx[..8].copy_from_slice(&sum.to_le_bytes());
}

/// The ephemeral objects of the checkpoint a transaction follows lie in
/// that checkpoint's part of the data ring, which the commit leaves alone;
/// that part may wrap round the end of the ring.
#[test]
fn ephemeral_objects_outside_their_checkpoints_data_blocks_are_malformed() {
    let mut image = lagging(fixture(), GROUP);
    let (paddr, map) = newest_checkpoint(&mut image);
    let nx = image.0[paddr as usize * 4096..][..4096].to_vec();
    let (data_base, blocks) = (u64_at(&nx, 0x78), u32_at(&nx, 0x6c));
    let (index, len) = (u32_at(&nx, 0x90), u32_at(&nx, 0x94));
    assert!(len > 1 && len < blocks, "{len} of {blocks}");

    // The part made to start a block later: the first object is outside.
    let mut shrunk = image.clone();
    set_data_window(&mut shrunk, (index + 1) % blocks, len - 1);
    let volume = preboot(&mut shrunk);
    let result = Writer::open(&mut shrunk, 0, &volume).err();
    assert!(
        matches!(result, Some(WriteError::Apfs(ApfsError::Malformed(_)))),
        "{result:?}"
    );

    // The objects laid out again from the ring's last block, round its end.
    let mut objects = checkpoint_objects(&mut image);
    let last = blocks - 1;
    let first = map as usize * 4096 + 40 + 32;
    image.0[first..first + 8].copy_from_slice(&(data_base + u64::from(last)).to_le_bytes());
    set_checkpoint_objects(&mut image, &mut objects);
    set_data_window(&mut image, last, len);
    let volume = preboot(&mut image);
    let mut writer = Writer::open(&mut image, 0, &volume).unwrap();
    assert!(writer.recovered_from_unclean_unmount());
    writer.create_dir("/", "wrapped", NOW + 1).unwrap();
    writer.commit(NOW + 1).unwrap();
    apfsck(&image, "ephemeral-wrapped.img", "-cw");
    assert!(names(&mut image, "/").iter().any(|name| name == "wrapped"));
}

#[test]
fn a_checkpoint_without_descriptor_blocks_is_malformed() {
    let mut image = lagging(fixture(), GROUP);
    let (paddr, _) = newest_checkpoint(&mut image);
    let nx = &mut image.0[paddr as usize * 4096..][..4096];
    // nx_xp_desc_next, nx_xp_desc_index and nx_xp_desc_len.
    nx[0x80..0x84].fill(0);
    nx[0x88..0x90].fill(0);
    let sum = fletcher64(nx);
    nx[..8].copy_from_slice(&sum.to_le_bytes());
    let volume = preboot(&mut image);
    let result = Writer::open(&mut image, 0, &volume).err();
    assert!(
        matches!(result, Some(WriteError::Apfs(ApfsError::Malformed(_)))),
        "{result:?}"
    );
}

/// A data ring laid over the descriptor ring would have the commit write
/// its first new object onto the checkpoint map it follows, before the new
/// superblock exists; such rings are refused at open, with nothing written.
#[test]
fn checkpoint_rings_that_overlap_are_malformed() {
    let mut image = lagging(fixture(), GROUP);
    let (paddr, _) = newest_checkpoint(&mut image);
    let nx = &mut image.0[paddr as usize * 4096..][..4096];
    let desc_base = u64_at(nx, 0x70);
    let (data_base, index, len) = (u64_at(nx, 0x78), u32_at(nx, 0x90), u32_at(nx, 0x94));
    // The same active data blocks, in a data ring that starts at the
    // descriptor ring and ends with them, so that its next block wraps to
    // the descriptor ring's first.
    let index = u32::try_from(data_base + u64::from(index) - desc_base).unwrap();
    let blocks = index + len;
    nx[0x6c..0x70].copy_from_slice(&blocks.to_le_bytes());
    nx[0x78..0x80].copy_from_slice(&desc_base.to_le_bytes());
    nx[0x84..0x88].copy_from_slice(&((index + len) % blocks).to_le_bytes());
    nx[0x90..0x94].copy_from_slice(&index.to_le_bytes());
    let sum = fletcher64(nx);
    nx[..8].copy_from_slice(&sum.to_le_bytes());
    let before = image.clone();
    let volume = preboot(&mut image);
    let result = Writer::open(&mut image, 0, &volume).err();
    assert!(
        matches!(result, Some(WriteError::Apfs(ApfsError::Malformed(why))) if why.contains("descriptor and data areas overlap")),
        "{result:?}"
    );
    assert_eq!(image.0, before.0);
}

/// A checkpoint map that names one object twice is refused before the
/// second copy is read: repeated mappings would otherwise each be loaded,
/// and kept, in full.
#[test]
fn ephemeral_mappings_that_share_blocks_are_malformed() {
    let mut image = lagging(fixture(), GROUP);
    let (_, map) = newest_checkpoint(&mut image);
    let block = &mut image.0[map as usize * 4096..][..4096];
    let count = u32_at(block, 36) as usize;
    let first = block[40..80].to_vec();
    block[40 + count * 40..][..40].copy_from_slice(&first);
    block[36..40].copy_from_slice(&(count as u32 + 1).to_le_bytes());
    let sum = fletcher64(block);
    block[..8].copy_from_slice(&sum.to_le_bytes());
    let volume = preboot(&mut image);
    let result = Writer::open(&mut image, 0, &volume).err();
    assert!(
        matches!(result, Some(WriteError::Apfs(ApfsError::Malformed(why))) if why.contains("share a block")),
        "{result:?}"
    );
}

/// Ephemeral objects are found by identifier alone: of two in different
/// blocks under one identifier, only the first would ever be read or
/// written again, so such a checkpoint is refused at open.
#[test]
fn ephemeral_objects_that_share_an_identifier_are_malformed() {
    let mut image = lagging(fixture(), GROUP);
    let mut objects = checkpoint_objects(&mut image);
    assert!(objects.len() > 1, "{} ephemeral objects", objects.len());
    // The second object takes the first one's identifier, in its mapping
    // and its header, under a valid checksum.
    let oid = u64_at(&objects[0].0, 24);
    let (entry, data) = &mut objects[1];
    entry[24..32].copy_from_slice(&oid.to_le_bytes());
    data[8..16].copy_from_slice(&oid.to_le_bytes());
    let sum = fletcher64(data);
    data[..8].copy_from_slice(&sum.to_le_bytes());
    set_checkpoint_objects(&mut image, &mut objects);
    let volume = preboot(&mut image);
    let result = Writer::open(&mut image, 0, &volume).err();
    assert!(
        matches!(result, Some(WriteError::Apfs(ApfsError::Malformed(why))) if why.contains("share an identifier")),
        "{result:?}"
    );
}

/// Two `nx_fs_oid` entries that reach one volume superblock: the commit
/// would free its block while the other entry still maps it.
#[test]
fn volumes_that_share_a_superblock_are_malformed() {
    let mut image = lagging(fixture(), GROUP);
    let (paddr, _) = newest_checkpoint(&mut image);
    let nx = &mut image.0[paddr as usize * 4096..][..4096];
    // The fixture's container holds one volume (`nx_max_file_systems`);
    // room for two, the second slot of `nx_fs_oid` naming the first's.
    assert_eq!(u64_at(nx, 0xc0), 0);
    nx[0xb4..0xb8].copy_from_slice(&2u32.to_le_bytes());
    let first = u64_at(nx, 0xb8);
    nx[0xc0..0xc8].copy_from_slice(&first.to_le_bytes());
    let sum = fletcher64(nx);
    nx[..8].copy_from_slice(&sum.to_le_bytes());
    let before = image.clone();
    let volume = preboot(&mut image);
    let result = Writer::open(&mut image, 0, &volume).err();
    assert!(
        matches!(result, Some(WriteError::Apfs(ApfsError::Malformed(why))) if why.contains("share a superblock")),
        "{result:?}"
    );
    assert_eq!(image.0, before.0);
}

fn checksum(block: &mut [u8]) {
    let sum = fletcher64(block);
    block[..8].copy_from_slice(&sum.to_le_bytes());
}

fn block(image: &mut Memory, paddr: u64) -> &mut [u8] {
    &mut image.0[paddr as usize * 4096..][..4096]
}

/// The main device's chunk-info blocks of the newest checkpoint.
fn chunk_info_blocks(image: &mut Memory) -> Vec<u64> {
    let objects = checkpoint_objects(image);
    let (_, spaceman) = objects
        .iter()
        .find(|(entry, _)| is_spaceman(entry))
        .unwrap();
    // `sm_dev[SD_MAIN]`: `sm_cib_count` and `sm_addr_offset`.
    let (count, at) = (u32_at(spaceman, 0x30 + 0x10), u32_at(spaceman, 0x30 + 0x20));
    (0..count as usize)
        .map(|i| u64_at(spaceman, at as usize + 8 * i))
        .collect()
}

/// `count` blocks the fixture's only chunk bitmap marks free, from its
/// last block down, well away from what a writer hands out first.
fn free_fixture_blocks(image: &mut Memory, count: usize) -> Vec<u64> {
    let cib = chunk_info_blocks(image)[0];
    let cib = block(image, cib).to_vec();
    assert_eq!(u32_at(&cib, 36), 1, "one chunk");
    let (blocks, bitmap) = (u64::from(u32_at(&cib, 40 + 16)), u64_at(&cib, 40 + 24));
    let bitmap = block(image, bitmap).to_vec();
    (0..blocks)
        .rev()
        .filter(|&b| bitmap[b as usize / 8] & (1 << (b % 8)) == 0)
        .take(count)
        .collect()
}

/// A second volume in the fixture's container: a copy of the Preboot
/// volume's superblock at a free block, under a new identifier mapped in
/// the container object map; `edit` changes the copy before its checksum.
/// Returns the Preboot volume as the reader saw it before.
fn add_volume(
    image: &mut Memory,
    edit: impl FnOnce(&mut Memory, &mut [u8]),
) -> stela_formats::apfs::Volume {
    let volume = preboot(image);
    let (nx_paddr, _) = newest_checkpoint(image);
    let nx = block(image, nx_paddr).to_vec();
    let oid = u64_at(&nx, 0x58);
    let at = free_fixture_blocks(image, 1)[0];
    // The container object map's tree: a single leaf of fixed-size
    // entries, with room in its table for a second one.
    let leaf = u64_at(block(image, u64_at(&nx, 0xa0)), 0x30);
    let node = block(image, leaf);
    assert_eq!(
        (u16::from_le_bytes([node[32], node[33]]), u32_at(node, 36)),
        (7, 1)
    );
    let field = |node: &[u8], at: usize| usize::from(u16::from_le_bytes([node[at], node[at + 1]]));
    let (table, free, free_len) = (field(node, 42), field(node, 44), field(node, 46));
    assert!(table >= 8 && free_len >= 32 && field(node, 56) == 0 && field(node, 58) == 16);
    let keys = 56 + table;
    let values = 4096 - 40;
    let first = u64_at(node, keys);
    assert!(first < oid && u64_at(node, values - 8) == volume.paddr);
    node[60..64].copy_from_slice(&[free as u8, 0, 32, 0]);
    node[keys + free..][..8].copy_from_slice(&oid.to_le_bytes());
    let xid = u64_at(node, keys + 8);
    node[keys + free + 8..][..8].copy_from_slice(&xid.to_le_bytes());
    node.copy_within(values - 16..values - 8, values - 32);
    node[values - 24..values - 16].copy_from_slice(&at.to_le_bytes());
    node[36..40].copy_from_slice(&2u32.to_le_bytes());
    node[44..46].copy_from_slice(&(free as u16 + 16).to_le_bytes());
    node[46..48].copy_from_slice(&(free_len as u16 - 32).to_le_bytes());
    let count = u64_at(node, values + 24) + 1;
    node[values + 24..values + 32].copy_from_slice(&count.to_le_bytes());
    checksum(node);

    let mut copy = block(image, volume.paddr).to_vec();
    copy[8..16].copy_from_slice(&oid.to_le_bytes());
    copy[0xf0] ^= 0xff;
    edit(image, &mut copy);
    checksum(&mut copy);
    block(image, at).copy_from_slice(&copy);

    let nx = block(image, nx_paddr);
    assert_eq!(u64_at(nx, 0xc0), 0);
    nx[0x58..0x60].copy_from_slice(&(oid + 1).to_le_bytes());
    nx[0xb4..0xb8].copy_from_slice(&2u32.to_le_bytes());
    nx[0xc0..0xc8].copy_from_slice(&oid.to_le_bytes());
    checksum(nx);
    volume
}

/// A copy at a free block of the physical object at `paddr`, with its
/// identifier set to where it now is; `edit` changes it first.
fn copy_object(image: &mut Memory, paddr: u64, at: u64, edit: impl FnOnce(&mut [u8])) {
    let mut copy = block(image, paddr).to_vec();
    copy[8..16].copy_from_slice(&at.to_le_bytes());
    edit(&mut copy);
    checksum(&mut copy);
    block(image, at).copy_from_slice(&copy);
}

/// A second volume that uses the Preboot volume's object map, the root of
/// that map's tree or its extent-reference tree root: the transaction
/// would free the block the other volume still uses. A volume with its
/// own copies of all three opens.
#[test]
fn volumes_that_share_an_object_map_or_tree_root_are_malformed() {
    const OMAP: usize = 0x80;
    const EXTENTREF: usize = 0x90;
    for case in [
        "object map",
        "object map tree",
        "extent-reference tree",
        "none",
    ] {
        let mut image = lagging(fixture(), GROUP);
        let volume = add_volume(&mut image, |image, copy| {
            // The first free block holds the new volume superblock.
            let blocks = free_fixture_blocks(image, 4);
            let (omap, tree, extentref) = (blocks[1], blocks[2], blocks[3]);
            let old_omap = u64_at(copy, OMAP);
            let old_tree = u64_at(block(image, old_omap), 0x30);
            let old_extentref = u64_at(copy, EXTENTREF);
            if case != "object map" {
                let tree = if case == "object map tree" {
                    old_tree
                } else {
                    copy_object(image, old_tree, tree, |_| ());
                    tree
                };
                copy_object(image, old_omap, omap, |map| {
                    map[0x30..0x38].copy_from_slice(&tree.to_le_bytes());
                });
                copy[OMAP..OMAP + 8].copy_from_slice(&omap.to_le_bytes());
            }
            if case != "extent-reference tree" {
                copy_object(image, old_extentref, extentref, |_| ());
                copy[EXTENTREF..EXTENTREF + 8].copy_from_slice(&extentref.to_le_bytes());
            }
        });
        let before = image.clone();
        let result = Writer::open(&mut image, 0, &volume).err();
        if case == "none" {
            assert!(result.is_none(), "{result:?}");
        } else {
            assert!(
                matches!(&result, Some(WriteError::Apfs(ApfsError::Malformed(why)))
                    if why.contains("share an object map or tree root")),
                "{case}: {result:?}"
            );
            assert_eq!(image.0, before.0, "{case}");
        }
    }
}

/// A chunk whose bitmap is a block another chunk, or a chunk-info block,
/// already uses: changing one chunk frees the old bitmap while the other
/// still names it.
#[test]
fn chunks_that_share_a_bitmap_are_malformed() {
    let refused = |image: &mut Memory, what: &str| {
        let before = image.clone();
        let volume = any_volume(image);
        let result = Writer::open(&mut *image, 0, &volume).err();
        assert!(
            matches!(&result, Some(WriteError::Apfs(ApfsError::Malformed(why)))
                if why.contains("share a chunk-info block or bitmap")),
            "{what}: {result:?}"
        );
        assert_eq!(image.0, before.0, "{what}");
    };

    // The fixture's only chunk names its own chunk-info block.
    let mut image = fixture();
    let cib = chunk_info_blocks(&mut image)[0];
    let info = block(&mut image, cib);
    info[40 + 24..40 + 32].copy_from_slice(&cib.to_le_bytes());
    checksum(info);
    refused(&mut image, "a chunk-info block");

    // The second chunk of a larger container names the first's bitmap.
    let Some(mut image) = mkapfs("mkapfs-two-chunks.img", 32768 + 4096, &[]) else {
        return;
    };
    let cibs = chunk_info_blocks(&mut image);
    let info = block(&mut image, cibs[0]);
    assert_eq!(u32_at(info, 36), 2, "two chunks");
    let first = u64_at(info, 40 + 24);
    assert_ne!(first, 0);
    info[40 + 32 + 24..40 + 32 + 32].copy_from_slice(&first.to_le_bytes());
    checksum(info);
    refused(&mut image, "two chunks");
}

/// A chunk bitmap or chunk-info block that the internal pool's bitmap
/// marks free: the pool would hand it out and the commit write over it
/// before the new checkpoint exists.
#[test]
fn a_chunk_info_block_or_bitmap_the_internal_pool_marks_free_is_malformed() {
    let mut image = fixture();
    let cib = chunk_info_blocks(&mut image)[0];
    let bitmap = u64_at(block(&mut image, cib), 40 + 24);
    let objects = checkpoint_objects(&mut image);
    let (_, spaceman) = objects
        .iter()
        .find(|(entry, _)| is_spaceman(entry))
        .unwrap();
    // `sm_ip_base`, `sm_ip_block_count` and the pool's only bitmap, at its
    // slot of `sm_ip_bm_base`.
    let (base, blocks) = (u64_at(spaceman, 0xb0), u64_at(spaceman, 0x98));
    assert!(blocks <= 8 * 4096, "one pool bitmap");
    let slots = u32_at(spaceman, 0x148) as usize;
    let slot = u16::from_le_bytes(spaceman[slots..slots + 2].try_into().unwrap());
    let pool_bitmap = u64_at(spaceman, 0xa8) + u64::from(slot);
    for (what, paddr) in [("chunk-info block", cib), ("chunk bitmap", bitmap)] {
        assert!(paddr >= base && paddr < base + blocks, "{what} in the pool");
        let bit = paddr - base;
        let mut changed = image.clone();
        let byte = &mut block(&mut changed, pool_bitmap)[bit as usize / 8];
        assert_ne!(*byte & (1 << (bit % 8)), 0, "{what} used");
        *byte &= !(1 << (bit % 8));
        let before = changed.clone();
        let volume = preboot(&mut changed);
        let result = Writer::open(&mut changed, 0, &volume).err();
        assert!(
            matches!(&result, Some(WriteError::Apfs(ApfsError::Malformed(why)))
                if why.contains("marks a chunk-info block or bitmap free")),
            "{what}: {result:?}"
        );
        assert_eq!(changed.0, before.0, "{what}");
    }
}

#[test]
fn writes_after_an_unclean_unmount_on_mkapfs_images() {
    let Some(mut image) = mkapfs("mkapfs-unclean.img", 16384, &[]) else {
        return;
    };
    let volume = any_volume(&mut image);
    let mut writer = Writer::open(&mut image, 0, &volume).unwrap();
    for name in ["a", "b"] {
        writer.create_dir("/", name, NOW).unwrap();
        writer
            .create_file(name, "which", name.as_bytes(), NOW)
            .unwrap();
    }
    writer.commit(NOW).unwrap();
    let old_zero = image.0[..4096].to_vec();
    let volume = any_volume(&mut image);
    let mut writer = Writer::open(&mut image, 0, &volume).unwrap();
    writer.create_dir("/", "c", NOW).unwrap();
    writer.commit(NOW).unwrap();
    image.0[..4096].copy_from_slice(&old_zero);
    assert!(!block_zero_is_current(&mut image));

    let volume = any_volume(&mut image);
    let mut writer = Writer::open(&mut image, 0, &volume).unwrap();
    assert!(writer.recovered_from_unclean_unmount());
    writer.swap_entries("/", "a", "b", NOW + 1).unwrap();
    writer.commit(NOW + 1).unwrap();
    apfsck(&image, "mkapfs-unclean-swapped.img", "-cuw");
    assert!(block_zero_is_current(&mut image));
    assert_eq!(read_any(&mut image, "a/which").unwrap(), b"b");
    assert_eq!(read_any(&mut image, "b/which").unwrap(), b"a");
    // The transaction block zero missed is kept.
    let mut container = Container::open(&mut image, 0).unwrap();
    let volume = container.volumes().unwrap().remove(0);
    let dir = volume.lookup(&mut container.device, "c", false).unwrap();
    assert_eq!(dir.kind, FileKind::Directory);
}

/// A chunk bitmap that marks a block of a checkpoint ring, the internal
/// pool or the pool's bitmap ring free is malformed. The writer would
/// otherwise copy the volume superblock over a block the checkpoint it
/// follows still uses, before the new superblock exists, and commit.
/// Nothing is written.
#[test]
fn a_chunk_bitmap_that_frees_a_checkpoint_or_internal_pool_block_is_malformed() {
    let mut image = fixture();
    let (_, map) = newest_checkpoint(&mut image);
    let objects = checkpoint_objects(&mut image);
    let (entry, spaceman) = objects
        .iter()
        .find(|(entry, _)| is_spaceman(entry))
        .unwrap();
    // `sm_dev[SD_MAIN].sm_addr_offset`, then the main device's only
    // chunk-info block and its first chunk's bitmap.
    let cib = u64_at(spaceman, u32_at(spaceman, 0x30 + 0x20) as usize) as usize;
    let cib = &image.0[cib * 4096..][..4096];
    assert_eq!((u32_at(cib, 36), u64_at(cib, 40 + 8)), (1, 0), "one chunk");
    let bitmap = u64_at(cib, 40 + 24);
    let free = |image: &Memory, block: u64| {
        image.0[bitmap as usize * 4096 + block as usize / 8] & (1 << (block % 8)) == 0
    };
    let first_free = (0..8 * 4096).find(|&block| free(&image, block)).unwrap();
    // `sm_ip_bm_base` and the slot of the pool's first bitmap there.
    let slots = u32_at(spaceman, 0x148) as usize;
    let slot = u16::from_le_bytes(spaceman[slots..slots + 2].try_into().unwrap());
    let pool_bitmap = u64_at(spaceman, 0xa8) + u64::from(slot);
    for (what, block) in [
        ("checkpoint map", map),
        ("space manager", u64_at(entry, 32)),
        ("chunk bitmap", bitmap),
        ("pool bitmap", pool_bitmap),
    ] {
        // The lowest free block, so the first one handed out.
        assert!(block < first_free && !free(&image, block), "{what}");
        let mut changed = image.clone();
        changed.0[bitmap as usize * 4096 + block as usize / 8] &= !(1 << (block % 8));
        let before = changed.clone();
        let volume = preboot(&mut changed);
        let result = Writer::open(&mut changed, 0, &volume).err();
        assert!(
            matches!(&result, Some(WriteError::Apfs(ApfsError::Malformed(why)))
                if why.contains("checkpoint or internal pool block free")),
            "{what} at {block:#x}: {result:?}"
        );
        assert_eq!(changed.0, before.0, "{what}");
    }
}
