//! Which of the code the update sites are known by is in a macOS build, by
//! hand: Apple's binaries are read where they are and never copied here.
//!
//! `STELA_UPDATE_BINARIES` names them, separated by `:`: an update asset's
//! `UpdateBrainLibrary.dylib`, its ramdisk's `patchd.ramrod`, a dyld subcache
//! or `libbootpolicy.dylib`, fat or thin. The functions that fail without
//! factory data are also looked for whole, as the engine does for a build
//! whose endings it does not know.
//!
//! A new build whose code changed needs new digests. With
//! `STELA_UPDATE_CODE=FILE:OFFSET:BYTES` (hexadecimal) as well, the test prints
//! those of the code there, up to and including the site's word.
use super::code::{Ending, Fields, PACIBSP, digest, ends_in};
use super::{ENDING_BYTES, eapfs, factory_data::FUNCTIONS, local_policy, reduced_security};
use std::{env, fs, println, string::String, vec::Vec};

/// Each ending the engine knows, and what the report calls it.
fn known() -> Vec<(String, Ending)> {
    let mut known = Vec::new();
    for site in eapfs::SITES {
        known.push((format!("eapfs, {}", site.build), site.ending));
    }
    for site in reduced_security::SITES {
        known.push((format!("reduced security, {}", site.build), site.ending));
    }
    for function in FUNCTIONS {
        for (index, ending) in function.known.iter().enumerate() {
            let name = format!("{} {}", function.image, function.name);
            known.push((format!("{name}, known ending {index}"), *ending));
        }
    }
    for callback in local_policy::KNOWN.callbacks {
        known.push((format!("LocalPolicy {}", callback.name), callback.ending));
    }
    known
}

#[test]
#[ignore = "oracle: STELA_UPDATE_BINARIES"]
fn update_sites_in_apple_binaries() {
    if let Ok(code) = env::var("STELA_UPDATE_CODE") {
        print_digests(&code);
    }
    let known = known();
    for path in env::var("STELA_UPDATE_BINARIES")
        .expect("STELA_UPDATE_BINARIES")
        .split(':')
    {
        let file = fs::read(path).unwrap_or_else(|error| panic!("{path}: {error}"));
        let mut endings = vec![0; known.len()];
        let mut whole = vec![0; FUNCTIONS.len()];
        for (at, word) in file.as_chunks::<4>().0.iter().enumerate() {
            let (at, word) = (at * 4, u32::from_le_bytes(*word));
            if ends_in(word) {
                let before = &file[(at + 4).saturating_sub(ENDING_BYTES)..at + 4];
                for ((_, ending), count) in known.iter().zip(&mut endings) {
                    *count += u32::from(ending.ends(before));
                }
            }
            if word == PACIBSP {
                for (function, count) in FUNCTIONS.iter().zip(&mut whole) {
                    let code = file.get(at..at + usize::from(function.bytes));
                    // Its ending first: digesting every function of a shared
                    // cache takes minutes.
                    *count += u32::from(code.is_some_and(|code| {
                        function
                            .tail
                            .ends(&code[..usize::from(function.retab_at) + 4])
                            && digest(code, Fields::Placed) == function.digest
                    }));
                }
            }
        }
        println!("{path}:");
        for ((name, _), count) in known.iter().zip(&endings) {
            if *count != 0 {
                println!("  {count} x {name}");
            }
        }
        for (function, count) in FUNCTIONS.iter().zip(&whole) {
            if *count != 0 {
                println!("  {count} x {} {}, whole", function.image, function.name);
            }
        }
        assert!(
            endings.iter().chain(&whole).any(|&count| count != 0),
            "{path}: none of the code the engine knows"
        );
    }
}

fn print_digests(code: &str) {
    const FORM: &str = "STELA_UPDATE_CODE is FILE:OFFSET:BYTES, hexadecimal";
    let mut parts = code.rsplitn(3, ':');
    let mut number = || usize::from_str_radix(parts.next().expect(FORM), 16).expect(FORM);
    let (bytes, offset) = (number(), number());
    let file = fs::read(parts.next().expect(FORM)).expect("the file");
    let code = &file[offset..offset + bytes];
    let digest: String = digest(code, Fields::Placed)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    println!("{bytes:#x} bytes at {offset:#x}: {digest}");
    if bytes <= ENDING_BYTES {
        println!("{:x?}", Ending::of(code, Fields::Placed));
        println!("{:x?}", Ending::of(code, Fields::Exact));
    }
}
