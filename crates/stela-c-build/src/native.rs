//! Target ABI, compiler and sanitizer settings shared by native C consumers.
use crate::{rust_archiver, selected};
use std::env;

/// LP64 COFF with the Win64 calling convention; see `configure`.
pub const NATIVE_TARGET: &str = "x86_64-pc-cygwin";

/// Stela's own C is held to these as errors. Upstream code builds from system
/// include directories and keeps its own warning profile.
const WARNINGS: [&str; 4] = ["-Wall", "-Wextra", "-Wconversion", "-Wsign-conversion"];

/// The port's sources compiled for Cargo's target, freestanding as the mount
/// runs them.
pub fn configure() -> cc::Build {
    assert_eq!(
        env::var("CARGO_CFG_TARGET_ARCH").as_deref(),
        Ok("x86_64"),
        "the native C backends currently target x86-64"
    );
    let mut build = compiler();
    build.flag("-ffreestanding");
    for flag in crate::UNHARDENED {
        build.flag(flag);
    }
    build.flag("-mno-red-zone").flag("-mgeneral-regs-only");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("uefi") {
        // Native Linux code assumes LP64, as on Linux. Cygwin's target keeps
        // that data model while emitting COFF with the UEFI Win64 C ABI;
        // clang uses this last target over the one cc derives. Its large
        // frames must not call Cygwin's ___chkstk_ms, which the mount lacks,
        // and its objects carry no incremental-linker timestamps.
        build
            .flag(format!("--target={NATIVE_TARGET}"))
            .flag("-mno-stack-arg-probe")
            .flag("-mno-incremental-linker-compatible");
        if !selected("AR") {
            build.archiver(rust_archiver());
        }
    }
    build
}

/// The same sources compiled for this machine with sanitizers, for the C test
/// programs. `None` when Cargo cross-compiles: the programs cannot run then.
pub fn hosted() -> Option<cc::Build> {
    if env::var("TARGET").ok() != env::var("HOST").ok() {
        return None;
    }
    let mut build = compiler();
    build
        .cargo_metadata(false)
        .debug(true)
        .flag("-fsanitize=address,undefined")
        .flag("-fno-sanitize-recover=all")
        .flag("-fno-omit-frame-pointer");
    // A clang built for its distribution's own triple looks for its runtime
    // libraries under that triple's directory; when Cargo's TARGET differs
    // (as on Fedora, whose clang ships its runtime under x86_64-redhat-linux-gnu
    // while TARGET is x86_64-unknown-linux-gnu), the sanitizer's runtime is not
    // found. Build for the triple the compiler itself reports, so its runtime
    // is found beside it.
    if let Some(triple) = compiler_triple() {
        build.target(&triple);
    }
    Some(build)
}

/// The target triple the chosen compiler reports for itself, queried once.
/// `None` when the compiler cannot be queried, leaving the build to Cargo's
/// TARGET as before.
fn compiler_triple() -> Option<String> {
    let clang = crate::clang();
    let output = std::process::Command::new(&clang)
        .arg("-dumpmachine")
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let triple = String::from_utf8(output.stdout).ok()?.trim().to_string();
    (!triple.is_empty()).then_some(triple)
}

/// Clang for every target, unless the caller chose a compiler: the
/// upstream sources' warning profile (`-Wno-everything`) is clang's, and
/// GCC holds their headers to Stela's warnings. [`crate::clang`] names it.
pub fn compiler() -> cc::Build {
    let mut build = cc::Build::new();
    if !selected("CC") {
        build.compiler(crate::clang());
    }
    build.std("gnu11").warnings_into_errors(true);
    for warning in WARNINGS {
        build.flag(warning);
    }
    build
}
