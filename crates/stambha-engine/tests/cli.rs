use std::{ffi::OsStr, fs, process::Command};

fn json_output(argument: &str) -> serde_json::Value {
    run_json([OsStr::new(argument)])
}

fn run_json(arguments: impl IntoIterator<Item = impl AsRef<OsStr>>) -> serde_json::Value {
    let output = Command::new(env!("CARGO_BIN_EXE_stambha-engine"))
        .args(arguments)
        .output()
        .expect("start hosted engine");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("one JSON reply")
}

#[test]
fn reports_host_capabilities() {
    let info = json_output("info");
    assert_eq!(info["runtime_kind"], "stambha-hosted");
    assert_eq!(info["runtime_api"], "0.1.0");
    assert_eq!(info["host_os"], std::env::consts::OS);
    assert_eq!(info["host_arch"], std::env::consts::ARCH);
    assert_eq!(info["capabilities"]["macos_boot"], false);
}

#[cfg(all(
    target_arch = "x86_64",
    any(windows, target_os = "linux", target_os = "macos")
))]
#[test]
fn executes_two_translated_arm64_blocks() {
    assert_eq!(
        json_output("info")["capabilities"]["native_arm64_self_test"],
        true
    );
    let report = json_output("self-test");
    assert_eq!(report["runtime_api"], "0.1.0");
    assert_eq!(report["guest_arch"], "arm64");
    assert_eq!(report["blocks_compiled"], 2);
    assert_eq!(report["blocks_executed"], 2);
    assert_eq!(report["result"], 42);
}

#[test]
fn boot_plan_uses_file_media_and_keeps_existing_firmware_variables() {
    let temp = tempfile::tempdir().unwrap();
    let qemu = temp.path().join("qemu");
    let code = temp.path().join("code.fd");
    let template = temp.path().join("vars.fd");
    let image = temp.path().join("test, disk.img");
    let vm = temp.path().join("test vm");
    for path in [&qemu, &code, &template, &image] {
        fs::write(path, b"template").unwrap();
    }
    let plan = || {
        run_json([
            OsStr::new("boot-plan"),
            OsStr::new("--qemu"),
            qemu.as_os_str(),
            OsStr::new("--firmware-code"),
            code.as_os_str(),
            OsStr::new("--firmware-vars"),
            template.as_os_str(),
            OsStr::new("--vm-dir"),
            vm.as_os_str(),
            OsStr::new("--usb-image"),
            image.as_os_str(),
        ])
    };
    let reply = plan();
    let args = reply["args"].as_array().unwrap();
    assert!(args.iter().any(|argument| {
        argument.as_str().is_some_and(|argument| {
            argument.contains("format=raw,snapshot=on,file=")
                && argument.ends_with("test,, disk.img")
        })
    }));
    let variables = vm.join("uefi-vars.fd");
    assert_eq!(fs::read(&variables).unwrap(), b"template");
    fs::write(&variables, b"memorize").unwrap();
    plan();
    assert_eq!(fs::read(&variables).unwrap(), b"memorize");
}
