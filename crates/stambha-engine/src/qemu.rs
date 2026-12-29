use anyhow::{Context, Result, ensure};
use clap::Args;
use serde::Serialize;
use std::{
    fs::{self, File},
    io,
    path::{Path, PathBuf},
};

use crate::RUNTIME_API;

#[derive(Args)]
pub(crate) struct BootOptions {
    /// QEMU x86-64 executable.
    #[arg(long)]
    qemu: PathBuf,
    /// Read-only EDK2 code image.
    #[arg(long)]
    firmware_code: PathBuf,
    /// EDK2 variables template, copied on first launch.
    #[arg(long)]
    firmware_vars: PathBuf,
    /// Directory that holds persistent firmware variables and the serial log.
    #[arg(long)]
    vm_dir: PathBuf,
    /// Directory containing EFI/BOOT/BOOTX64.EFI and EFI/stela/stela.cfg.
    #[arg(
        long,
        conflicts_with = "usb_image",
        required_unless_present = "usb_image"
    )]
    boot_volume: Option<PathBuf>,
    /// Raw Stambha USB disk image. Writes go to a temporary overlay by default.
    #[arg(long)]
    usb_image: Option<PathBuf>,
    /// USB serial used by the boot medium's Stambha configuration.
    #[arg(long, default_value = "STELAUSBIMAGE", value_parser = usb_serial)]
    usb_serial: String,
    /// Persist changes to the USB image.
    #[arg(long, requires = "usb_image")]
    write_usb: bool,
    /// Optional writable raw file attached as an NVMe disk with serial STELAANS.
    #[arg(long)]
    disk: Option<PathBuf>,
    #[arg(long, default_value_t = 8192, value_parser = clap::value_parser!(u32).range(1024..))]
    memory_mib: u32,
    #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u8).range(1..=64))]
    cpus: u8,
    /// Open an SDL display with a virtual keyboard and tablet.
    #[arg(long)]
    display: bool,
}

#[derive(Serialize)]
pub(crate) struct BootPlan {
    runtime_api: &'static str,
    exe_path: PathBuf,
    args: Vec<String>,
    work_dir: PathBuf,
    serial_log: PathBuf,
}

impl BootOptions {
    pub(crate) fn prepare(self) -> Result<BootPlan> {
        let qemu = file(&self.qemu)?;
        let firmware_code = file(&self.firmware_code)?;
        let firmware_vars = file(&self.firmware_vars)?;
        let vm_dir = absolute(&self.vm_dir)?;
        let serial_log = vm_dir.join("serial.log");
        let vars = vm_dir.join("uefi-vars.fd");

        let mut args: Vec<String> = [
            "-accel",
            "tcg,thread=multi",
            "-cpu",
            "max,vendor=GenuineIntel",
            "-nodefaults",
            "-no-reboot",
            "-monitor",
            "none",
            "-nic",
            "none",
            "-device",
            "isa-debug-exit,iobase=0xf4,iosize=4",
            "-serial",
            "chardev:uart",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let i8042 = if self.usb_image.is_some() {
            "on"
        } else {
            "off"
        };
        option(
            &mut args,
            "-machine",
            format!("q35,smm=off,sata=off,usb=off,smbus=off,hpet=off,i8042={i8042},vmport=off",),
        );
        option(&mut args, "-m", format!("{}M", self.memory_mib));
        option(
            &mut args,
            "-smp",
            format!("cpus={},sockets=1,cores={},threads=1", self.cpus, self.cpus),
        );
        option(
            &mut args,
            "-display",
            if self.display { "sdl" } else { "none" },
        );
        if self.display {
            for device in ["VGA", "virtio-keyboard-pci", "virtio-tablet-pci"] {
                option(&mut args, "-device", device);
            }
        }
        option(
            &mut args,
            "-chardev",
            format!("file,id=uart,path={},append=on", qemu_path(&serial_log)?),
        );
        option(
            &mut args,
            "-drive",
            format!(
                "if=pflash,format=raw,readonly=on,file={}",
                qemu_path(&firmware_code)?
            ),
        );
        option(
            &mut args,
            "-drive",
            format!("if=pflash,format=raw,file={}", qemu_path(&vars)?),
        );

        match (self.boot_volume, self.usb_image) {
            (Some(volume), None) => {
                let volume = absolute(&volume)?;
                file(&volume.join("EFI/BOOT/BOOTX64.EFI"))?;
                file(&volume.join("EFI/stela/stela.cfg"))?;
                option(
                    &mut args,
                    "-drive",
                    format!(
                        "if=none,id=volume,format=raw,readonly=on,file=fat:{}",
                        qemu_path(&volume)?
                    ),
                );
                option(&mut args, "-device", "virtio-blk-pci,drive=volume");
            }
            (None, Some(image)) => {
                let image = file(&image)?;
                let snapshot = if self.write_usb { "off" } else { "on" };
                option(
                    &mut args,
                    "-drive",
                    format!(
                        "if=none,id=volume,format=raw,snapshot={snapshot},file={}",
                        qemu_path(&image)?
                    ),
                );
                option(&mut args, "-device", "qemu-xhci,id=host-usb,p2=8,p3=0");
                option(
                    &mut args,
                    "-device",
                    format!(
                        "usb-storage,drive=volume,serial={},bus=host-usb.0,bootindex=0",
                        self.usb_serial
                    ),
                );
            }
            _ => anyhow::bail!("provide exactly one boot medium"),
        }
        if let Some(disk) = self.disk {
            option(
                &mut args,
                "-drive",
                format!(
                    "if=none,id=guest,format=raw,file={}",
                    qemu_path(&file(&disk)?)?
                ),
            );
            option(&mut args, "-device", "nvme,drive=guest,serial=STELAANS");
        }

        fs::create_dir_all(&vm_dir).with_context(|| format!("create {}", vm_dir.display()))?;
        prepare_vars(&firmware_vars, &vars)?;
        Ok(BootPlan {
            runtime_api: RUNTIME_API,
            exe_path: qemu,
            args,
            work_dir: vm_dir,
            serial_log,
        })
    }
}

fn option(args: &mut Vec<String>, flag: &str, value: impl Into<String>) {
    args.extend([flag.to_owned(), value.into()]);
}

fn usb_serial(value: &str) -> Result<String, &'static str> {
    if !value.is_empty()
        && value.len() <= 32
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))
    {
        Ok(value.to_owned())
    } else {
        Err("use 1 to 32 letters, digits, dashes or underscores for the USB serial")
    }
}

fn absolute(path: &Path) -> Result<PathBuf> {
    let path = std::path::absolute(path)?;
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        ensure!(
            matches!(path.components().next(), Some(Component::Prefix(prefix))
                if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::UNC(_, _))),
            "expected a filesystem path: {}",
            path.display()
        );
    }
    Ok(path)
}

fn file(path: &Path) -> Result<PathBuf> {
    let path = absolute(path)?;
    let metadata = fs::metadata(&path).with_context(|| format!("open {}", path.display()))?;
    ensure!(
        metadata.is_file() && metadata.len() != 0,
        "expected a nonempty file: {}",
        path.display()
    );
    Ok(path)
}

fn qemu_path(path: &Path) -> Result<String> {
    Ok(path
        .to_str()
        .context("QEMU paths must be valid Unicode")?
        .replace(',', ",,"))
}

fn prepare_vars(template: &Path, destination: &Path) -> Result<()> {
    if !destination.try_exists()? {
        let parent = destination.parent().context("missing NVRAM directory")?;
        let mut staging = tempfile::NamedTempFile::new_in(parent)?;
        io::copy(&mut File::open(template)?, &mut staging)?;
        staging.as_file().sync_all()?;
        match staging.persist_noclobber(destination) {
            Ok(_) => {}
            Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.error.into()),
        }
    }
    let actual = fs::symlink_metadata(destination)?;
    ensure!(
        actual.is_file() && actual.len() == fs::metadata(template)?.len(),
        "UEFI variable store differs in size from its template: {}",
        destination.display()
    );
    Ok(())
}
