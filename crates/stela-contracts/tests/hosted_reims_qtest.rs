//! A manual integration fixture for a realized, paused x86 QEMU Reims device.
#![cfg(feature = "std")]

use std::{
    env,
    io::{BufRead, BufReader, Write},
    net::{SocketAddr, TcpStream},
    time::{Duration, Instant},
};
use stela_contracts::{
    Refusal,
    bus::{Access, Bus, Width},
    interrupt::InterruptLatch,
    reims_hosted::{self, Apertures, Bar, Transport},
};

struct Qtest {
    stream: BufReader<TcpStream>,
    bases: [u64; 3],
}

impl Qtest {
    fn address(&self, bar: Bar, offset: u64) -> Result<u64, Refusal> {
        let index = match bar {
            Bar::Registers => 0,
            Bar::Region => 1,
            Bar::Doorbells => 2,
        };
        self.bases[index]
            .checked_add(offset)
            .ok_or_else(|| Refusal::new("QTest address overflow"))
    }

    fn request(&mut self, command: &str) -> Result<Option<u64>, Refusal> {
        writeln!(self.stream.get_mut(), "{command}")
            .map_err(|_| Refusal::new("could not write QTest command"))?;
        let mut line = String::new();
        loop {
            line.clear();
            if self.stream.read_line(&mut line).map_err(|_| Refusal::new("QTest response failed"))? == 0
            {
                return Err(Refusal::new("QTest connection closed"));
            }
            let mut words = line.split_whitespace();
            match words.next() {
                Some("IRQ") => continue,
                Some("OK") => {
                    return words
                        .next()
                        .map(|word| {
                            u64::from_str_radix(word.trim_start_matches("0x"), 16)
                                .map_err(|_| Refusal::new("invalid QTest value"))
                        })
                        .transpose();
                }
                _ => return Err(stela_contracts::refuse!("QTest rejected the request", command, line)),
            }
        }
    }
}

fn suffix(width: Width) -> &'static str {
    match width {
        Width::Byte => "b",
        Width::Half => "w",
        Width::Word => "l",
        Width::Double => "q",
    }
}

impl Transport for Qtest {
    fn read(&mut self, bar: Bar, offset: u64, width: Width) -> Result<u64, Refusal> {
        let addr = self.address(bar, offset)?;
        self.request(&format!("read{} {addr:#x}", suffix(width)))?
            .ok_or_else(|| Refusal::new("QTest read returned no value"))
    }

    fn write(&mut self, bar: Bar, offset: u64, width: Width, value: u64) -> Result<(), Refusal> {
        let addr = self.address(bar, offset)?;
        self.request(&format!("write{} {addr:#x} {value:#x}", suffix(width))).map(drop)
    }
}

fn hex_env(name: &str) -> u64 {
    u64::from_str_radix(env::var(name).unwrap().trim_start_matches("0x"), 16).unwrap()
}

#[test]
#[ignore = "requires a paused hosted Reims QEMU fixture"]
fn arm_guest_apertures_carry_a_display_query_to_reims() {
    let addr: SocketAddr = env::var("STELA_REIMS_QTEST").unwrap().parse().unwrap();
    assert!(addr.ip().is_loopback());
    let stream = TcpStream::connect_timeout(&addr, Duration::from_secs(3)).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    stream.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut host = Qtest {
        stream: BufReader::new(stream),
        bases: [
            hex_env("STELA_REIMS_PCI_BAR0"),
            hex_env("STELA_REIMS_PCI_BAR2"),
            hex_env("STELA_REIMS_PCI_BAR4"),
        ],
    };
    let pci_config = 0x8000_2000u32;
    host.request(&format!("outl 0xcf8 {pci_config:#x}")).unwrap();
    assert_eq!(host.request("inl 0xcfc").unwrap(), Some(0x5247_1234));
    let [bar0, bar2, bar4] = host.bases;
    for (offset, value) in [(0x10, bar0), (0x18, bar2 & 0xffff_ffff), (0x1c, bar2 >> 32), (0x20, bar4)] {
        host.request(&format!("outl 0xcf8 {:#x}", pci_config + offset)).unwrap();
        host.request(&format!("outl 0xcfc {value:#x}")).unwrap();
    }
    host.request(&format!("outl 0xcf8 {:#x}", pci_config + 4)).unwrap();
    host.request("outw 0xcfc 0x2").unwrap();
    // These ARM physical addresses are intentionally different from the host's BARs.
    let arm = Apertures {
        registers: 0x2000_0000,
        region: 0x4000_0000,
        doorbells: 0x8040_0000,
    };
    let mut bus = Bus::new();
    reims_hosted::install(&mut bus, arm, host).unwrap();
    let mut interrupts = InterruptLatch::new();
    let mut access = Access::new(0, 0, &mut interrupts);
    assert_eq!(bus.read(arm.registers, Width::Word, &mut access).unwrap(), 1481000786);
    assert_eq!(
        bus.read(arm.registers + 4, Width::Word, &mut access).unwrap(),
        reims_hosted::INNER_VERSION
    );
    assert!(bus.read(arm.registers + 2048, Width::Word, &mut access).is_err());
    assert_eq!(bus.read(arm.doorbells, Width::Word, &mut access).unwrap(), 0);

    // Wire v2 and v3 share the 16-byte GET_DISPLAYS header, then publish its ring producer.
    let submit = arm.region + 256;
    let complete = arm.region + 65536;
    assert_eq!(bus.read(complete, Width::Double, &mut access).unwrap(), 0);
    bus.write(arm.registers + 16, Width::Word, 1, &mut access).unwrap();
    bus.write(submit, Width::Word, 1, &mut access).unwrap();
    bus.write(submit + 4, Width::Word, 16, &mut access).unwrap();
    bus.write(submit + 8, Width::Double, 1, &mut access).unwrap();
    bus.write(arm.region, Width::Double, 16, &mut access).unwrap();
    bus.write(arm.registers + 32, Width::Word, 0, &mut access).unwrap();
    let until = Instant::now() + Duration::from_secs(5);
    while bus.read(complete, Width::Double, &mut access).unwrap() == 0 {
        assert!(Instant::now() < until, "Reims did not reply to GET_DISPLAYS");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(bus.read(complete + 256, Width::Word, &mut access).unwrap(), 257);
    assert_eq!(bus.read(complete + 264, Width::Double, &mut access).unwrap(), 1);
    assert_eq!(bus.read(complete + 272, Width::Word, &mut access).unwrap(), 1);
    println!("ARM guest addresses carried GET_DISPLAYS to the hosted device and received one display");
}
