//! Link the hasvk archive members the generated entrypoint table only names
//! weakly.
//!
//! Mesa's generated `anv_device_entrypoints`/`gfx75_device_entrypoints` tables
//! take each generation's entry points through `VK_ENTRY_WEAK`. A weak
//! reference does not pull an archive member, so Gen7.5's query object never
//! reached the image and `vkGetDeviceProcAddr(VK_NULL_HANDLE, "vkCreateQueryPool")`
//! returned null (macOS's Metal layer then panicked in ash). Name one of the
//! object's entry points strongly here; the rest of the object comes with it.
//!
//! The strong reference is emitted only when the selected hasvk archive
//! actually contains the Gen7.5 query object: builds without the Haswell
//! driver have no such member to pull, and forcing the symbol would break
//! their link.

use std::path::PathBuf;

fn archive_has_symbol(path: &std::path::Path, symbol: &str) -> bool {
    // The symbol name appears verbatim in the containing object's string
    // table, so a byte search of the archive is enough to tell whether
    // the member was pulled into the selected archive set.
    let Ok(bytes) = std::fs::read(path) else {
        return false;
    };
    let needle = symbol.as_bytes();
    needle.len() <= bytes.len() && bytes.windows(needle.len()).any(|w| w == needle)
}

fn main() {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let archive = manifest.join("../../target/gpu/nvk/libstela-nvk.a");
    println!("cargo:rerun-if-changed={}", archive.display());
    // The forced reference needs a defining object in the close: only an
    // `nvk` build links the Mesa archive that holds it, however stale an
    // archive on disk from an earlier GPU build may be.
    let nvk = std::env::var_os("CARGO_FEATURE_NVK").is_some();
    if nvk && archive_has_symbol(&archive, "gfx75_CreateQueryPool") {
        println!("cargo:rustc-link-arg-bins=/include:gfx75_CreateQueryPool");
    } else {
        println!(
            "cargo:warning=Haswell query object not in {}, \
             not forcing gfx75_CreateQueryPool",
            archive.display()
        );
    }
}
