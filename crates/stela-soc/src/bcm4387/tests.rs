//! A small brcmfmac-style host driving the model through its BARs and host
//! memory: identification, firmware download and boot, the common rings,
//! an ioctl, a scan, a join and frames each way.
use super::msgbuf::SHARED_VERSION;
use super::*;

const MAC: [u8; 6] = [0x02, 0x11, 0x22, 0x33, 0x44, 0x55];
const HOST: u64 = 0x1_0000_0000;
/// The ARM core's wrapper (`ChipWrapperID` 2 in `kBCOM4387ChipWrappers`),
/// which `writeARMMasterWrapperReg32` (0xfffffe0008f352d8) maps.
const ARM_WRAPPER: u32 = 0x1813_0000;
/// The NVRAM size token the host leaves in RAM's last word.
const TOKEN: u32 = 0xffe4_001b;

/// Host memory at I/O addresses from [`HOST`].
struct Memory(Vec<u8>);

impl HostMemory for Memory {
    fn read(&mut self, iova: u64, buffer: &mut [u8]) -> Result<(), Refusal> {
        let at = (iova - HOST) as usize;
        buffer.copy_from_slice(&self.0[at..at + buffer.len()]);
        Ok(())
    }
    fn write(&mut self, iova: u64, data: &[u8]) -> Result<(), Refusal> {
        let at = (iova - HOST) as usize;
        self.0[at..at + data.len()].copy_from_slice(data);
        Ok(())
    }
}

/// Host memory layout of the test host.
const H2D_W: u64 = HOST;
const H2D_R: u64 = HOST + 0x100;
const D2H_W: u64 = HOST + 0x200;
const D2H_R: u64 = HOST + 0x300;
const RINGS: [u64; 5] = [
    HOST + 0x1000,
    HOST + 0x3000,
    HOST + 0x13000,
    HOST + 0x15000,
    HOST + 0x20000,
];
/// The rings as Apple's driver sizes them (`createStaticRings`).
const ITEMS: [(u16, u16); 5] = [(128, 40), (256, 32), (128, 24), (256, 24), (256, 40)];
const IOCTL_IN: u64 = HOST + 0x40000;
const IOCTL_OUT: u64 = HOST + 0x41000;
const EVENTS: u64 = HOST + 0x42000;
const RX: u64 = HOST + 0x50000;
const FLOW: u64 = HOST + 0x60000;
const TX_DATA: u64 = HOST + 0x70000;

struct Host {
    chip: Bcm4387,
    memory: Memory,
    h2d_write: [u16; 8],
    d2h_read: [u16; 8],
    /// The phase bit each completion ring's next item has, as Apple's
    /// `AppleBCMWLANPCIeCompletionRing` keeps it.
    d2h_phase: [u8; 8],
    request: u32,
}

impl Host {
    fn new() -> Self {
        Self {
            chip: Bcm4387::new(MAC),
            memory: Memory(vec![0; 0x80000]),
            h2d_write: [0; 8],
            d2h_read: [0; 8],
            d2h_phase: [0x80; 8],
            request: 0x100,
        }
    }
    fn window(&mut self, register: u16, base: u32) {
        self.chip.config_mut().write(register, Width::Word, base);
    }
    fn r0(&mut self, offset: u64) -> u32 {
        self.chip.bar_read(0, offset, Width::Word).unwrap() as u32
    }
    fn w0(&mut self, offset: u64, value: u32) {
        self.chip
            .bar_write(0, offset, Width::Word, u64::from(value))
            .unwrap()
    }
    fn r2(&mut self, offset: u32) -> u32 {
        self.chip
            .bar_read(2, u64::from(offset), Width::Word)
            .unwrap() as u32
    }
    fn w2(&mut self, offset: u32, value: u32) {
        self.chip
            .bar_write(2, u64::from(offset), Width::Word, u64::from(value))
            .unwrap()
    }
    fn w2_64(&mut self, offset: u32, value: u64) {
        self.w2(offset, value as u32);
        self.w2(offset + 4, (value >> 32) as u32);
    }
    fn host32(&mut self, iova: u64) -> u32 {
        let mut word = [0; 4];
        self.memory.read(iova, &mut word).unwrap();
        u32::from_le_bytes(word)
    }
    fn put(&mut self, iova: u64, data: &[u8]) {
        self.memory.write(iova, data).unwrap();
    }

    /// A write to the ARM core's wrapper register `offset`.
    fn arm(&mut self, offset: u64, value: u32) {
        self.window(0x70, ARM_WRAPPER);
        self.w0(0x1000 + offset, value);
    }

    /// The ARM core in reset, then clocked and halted (`loadChipImage`,
    /// 0xfffffe0008f4f470..0x...8f4f518).
    fn halt(&mut self) {
        self.arm(0x800, 1);
        self.arm(0x408, 0x23);
        self.arm(0x800, 0);
        self.arm(0x408, 0x21);
    }

    /// The image at RAM's start, the space above it cleared and the NVRAM
    /// token in RAM's last word, read back as `loadImage` does.
    fn download(&mut self) {
        for offset in (0..0x2_0000).step_by(4) {
            self.w2(RAM_BASE + offset, 0xdead_0000 | offset);
        }
        for offset in (0x2_0000..0x2_4000).step_by(4) {
            self.w2(RAM_BASE + offset, 0);
        }
        self.w2(SHARED_WORD, TOKEN);
        assert_eq!(self.r2(SHARED_WORD), TOKEN, "the token reads back");
    }

    /// The ARM core runs (0x...8f4f7d8..0x...8f4f808); returns RAM's last
    /// word.
    fn run(&mut self) -> u32 {
        self.arm(0x408, 0x3);
        self.arm(0x800, 0);
        self.arm(0x408, 0x1);
        self.r2(SHARED_WORD)
    }

    /// Identification, `checkHardware`, firmware download and boot; returns
    /// the shared structure's address.
    fn boot(&mut self) -> u32 {
        self.window(0x80, 0x1800_0000);
        assert_eq!(self.r0(0) & 0xffff, 0x4387);
        assert_eq!(self.r0(0) >> 16 & 0xf, CHIP_REVISION);
        // `checkHardware` 0xfffffe0008f30184 on core 6.
        self.window(0x80, 0x1801_0000);
        self.w0(0x40, 4);
        assert_eq!(self.r0(0x40), 4);
        assert_eq!(self.r0(0x204) & 1 << 14, 0);
        self.halt();
        self.download();
        let shared = self.run();
        assert_ne!(shared, TOKEN, "the firmware answered");
        shared
    }

    /// Give the rings their sizes and memory (`fillRingEndpointMemory`) and
    /// the index arrays their addresses (`initRingInfo`).
    fn rings(&mut self, shared: u32) {
        let info = self.r2(shared + 0x30);
        let memory = self.r2(info);
        for (index, base) in RINGS.into_iter().enumerate() {
            let at = memory + index as u32 * 16;
            let (items, bytes) = ITEMS[index];
            self.w2(at + 4, u32::from(items) | u32::from(bytes) << 16);
            self.w2_64(at + 8, base);
        }
        self.w2_64(info + 0x14, H2D_W);
        self.w2_64(info + 0x1c, H2D_R);
        self.w2_64(info + 0x24, D2H_W);
        self.w2_64(info + 0x2c, D2H_R);
        // Unmask the doorbells.
        self.w0(0x2c34, u32::MAX);
    }

    fn submit(&mut self, ring: usize, base: u64, items: u16, bytes: u16, message: &[u8]) {
        let index = self.h2d_write[ring];
        let mut item = message.to_vec();
        item.resize(usize::from(bytes), 0);
        self.put(base + u64::from(index) * u64::from(bytes), &item);
        self.h2d_write[ring] = (index + 1) % items;
        let value = u32::from(self.h2d_write[ring]);
        self.put(H2D_W + 4 * ring as u64, &value.to_le_bytes());
    }

    fn control(&mut self, message: &[u8]) {
        self.submit(0, RINGS[0], ITEMS[0].0, ITEMS[0].1, message);
    }

    fn doorbell(&mut self) {
        self.w0(0x2a20, 0);
        assert!(self.chip.pending());
        self.chip.service(&mut self.memory).unwrap();
    }

    /// Completions the dongle wrote on D2H ring `index` since the last call.
    fn completions(&mut self, index: usize) -> Vec<Vec<u8>> {
        self.completions_up_to(index, usize::MAX)
    }

    /// The first `most` of them, the rest left on the ring.
    fn completions_up_to(&mut self, index: usize, most: usize) -> Vec<Vec<u8>> {
        let (items, bytes) = ITEMS[2 + index];
        let write = self.host32(D2H_W + 4 * index as u64) as u16;
        assert!(write < items, "Apple's driver panics: Invalid index");
        let mut out = Vec::new();
        while self.d2h_read[index] != write && out.len() < most {
            let mut item = vec![0u8; usize::from(bytes)];
            let at = RINGS[2 + index] + u64::from(self.d2h_read[index]) * u64::from(bytes);
            self.memory.read(at, &mut item).unwrap();
            assert_eq!(
                item[2] & 0x80,
                self.d2h_phase[index],
                "phase bit out of sync"
            );
            out.push(item);
            self.d2h_read[index] = (self.d2h_read[index] + 1) % items;
            if self.d2h_read[index] == 0 {
                self.d2h_phase[index] ^= 0x80;
            }
        }
        let value = u32::from(self.d2h_read[index]);
        self.put(D2H_R + 4 * index as u64, &value.to_le_bytes());
        out
    }

    fn post(&mut self, kind: u8, id: u32, address: u64, bytes: u16) {
        let mut message = vec![0u8; 40];
        message[0] = kind;
        message[4..8].copy_from_slice(&id.to_le_bytes());
        message[8..10].copy_from_slice(&bytes.to_le_bytes());
        message[16..24].copy_from_slice(&address.to_le_bytes());
        self.control(&message);
    }

    /// An ioctl through the control ring: its status and answer.
    /// One command's status and answer. A status Apple's driver dumps the
    /// chip for (`processCompletedCommand`) is never one.
    fn ioctl(&mut self, command: u32, input: &[u8], output: u16) -> (i16, Vec<u8>) {
        let (status, answer) = self.answered(command, input, output);
        let tolerated = matches!((status, command), (0 | -23, _) | (-17, 23))
            || status == -21 && command == 262 && input.starts_with(b"sta_info\0");
        assert!(tolerated, "ioctl {command} answered {status}");
        (status, answer)
    }

    fn answered(&mut self, command: u32, input: &[u8], output: u16) -> (i16, Vec<u8>) {
        self.put(IOCTL_IN, input);
        self.request += 1;
        self.post(0x0b, 0x9000 + self.request, IOCTL_OUT, 0x1000);
        let mut message = vec![0u8; 40];
        message[0] = 0x09;
        message[4..8].copy_from_slice(&self.request.to_le_bytes());
        message[8..12].copy_from_slice(&command.to_le_bytes());
        message[12..14].copy_from_slice(&7u16.to_le_bytes());
        message[14..16].copy_from_slice(&(input.len() as u16).to_le_bytes());
        message[16..18].copy_from_slice(&output.to_le_bytes());
        message[24..32].copy_from_slice(&IOCTL_IN.to_le_bytes());
        self.control(&message);
        self.doorbell();
        let completions = self.completions(0);
        assert_eq!(completions[0][0], 0x0a, "IOCTLPTR_REQ_ACK first");
        let done = completions
            .iter()
            .find(|item| item[0] == 0x0c)
            .expect("an IOCTL_CMPLT");
        assert_eq!(
            u32::from_le_bytes(done[4..8].try_into().unwrap()),
            0x9000 + self.request
        );
        let status = i16::from_le_bytes([done[8], done[9]]);
        let length = usize::from(u16::from_le_bytes([done[12], done[13]]));
        let mut answer = vec![0u8; length];
        self.memory.read(IOCTL_OUT, &mut answer).unwrap();
        (status, answer)
    }
}

#[test]
fn the_chip_identifies_takes_its_firmware_and_publishes_its_shared_structure() {
    let mut host = Host::new();
    let shared = host.boot();
    assert_eq!(host.r2(shared) & 0xff, SHARED_VERSION);
    assert_ne!(host.r2(shared) & 0x1_0000, 0, "DMA'd indices");
    assert_eq!(
        host.r2(shared) & 0x6000_0000,
        0x6000_0000,
        "device wake in band: no M2 Mac has its GPIO"
    );
    assert!(host.chip.take_message(), "the boot message");
    assert!(!host.chip.take_message());
    // The firmware image stays where it was written.
    assert_eq!(host.r2(RAM_BASE + 0x100), 0xdead_0100);
}

/// macOS's driver writes the image to the firmware's RAM at 0x74_0000 and
/// the NVRAM token to its last word, reads the token back, lets the ARM
/// core run, and then wants the shared structure's address in that word,
/// inside the RAM with room for its 0x78 bytes (`createFirmwarePCIeIPC`,
/// 0xfffffe0008f51ac4..0x...8f51b20). Nothing answers before the core runs.
#[test]
fn the_firmware_starts_when_the_arm_core_runs_and_answers_in_rams_last_word() {
    let mut host = Host::new();
    host.halt();
    host.download();
    assert_eq!(host.r2(SHARED_WORD), TOKEN, "a halted core answers nothing");
    assert!(!host.chip.pending());
    let shared = host.run();
    assert_ne!(shared, TOKEN, "the firmware answered");
    assert!(
        (RAM_BASE..RAM_BASE + RAM_BYTES - 0x78).contains(&shared) && shared.is_multiple_of(4),
        "{shared:#x}"
    );
    assert_eq!(host.r2(shared) & 0xfe, 6, "IPC version 6 or 7");
    // The structures sit in the space the host cleared, not over its image.
    assert_eq!(shared, RAM_BASE + 0x2_0000);
    assert_eq!(host.r2(RAM_BASE + 0x1_fffc), 0xdead_0000 | 0x1_fffc);
    // Reading the word again starts nothing new.
    assert_eq!(host.run(), shared);
}

/// Halting the ARM core again, as the driver's next `loadChipImage` does
/// when its process restarts, stops the firmware: the old rings get no
/// more DMA, however the host rings; the next run starts it anew.
#[test]
fn halting_the_arm_core_stops_the_firmware_and_the_next_run_starts_it_anew() {
    let mut host = Host::new();
    let shared = host.boot();
    host.rings(shared);
    assert_eq!(host.ioctl(262, b"cur_etheraddr\0", 6).0, 0);
    host.halt();
    host.w0(0x2a20, 0);
    assert!(!host.chip.pending(), "no firmware, no DMA");
    host.download();
    assert!(!host.chip.pending(), "the download rings nothing");
    let again = host.run();
    assert_ne!(again, TOKEN, "the firmware answered again");
    assert_eq!(host.r2(again) & 0xff, SHARED_VERSION);
    let log = host.chip.take_trace().concat();
    assert!(log.contains("WLAN chip firmware stopped"), "{log}");
    assert_eq!(log.matches("WLAN chip booted").count(), 2, "{log}");
    // The new firmware's rings answer as the first's did, the restarted
    // host's indices starting from zero.
    host.h2d_write = [0; 8];
    host.d2h_read = [0; 8];
    host.d2h_phase = [0x80; 8];
    host.memory.0[..0x400].fill(0);
    host.rings(again);
    assert_eq!(host.ioctl(262, b"cur_etheraddr\0", 6), (0, MAC.to_vec()));
}

/// The rings have the sizes the host wrote, and each completion the phase
/// of its ring's lap, over several laps of both control rings.
#[test]
fn the_rings_wrap_where_the_host_ends_them_and_change_phase_there() {
    let mut host = Host::new();
    let shared = host.boot();
    host.rings(shared);
    for _ in 0..3 * ITEMS[0].0 {
        assert_eq!(host.ioctl(262, b"cur_etheraddr\0", 6), (0, MAC.to_vec()));
    }
    assert!(host.chip.active(), "{:?}", host.chip.fallback());
}

/// What `AppleBCMWLANCore::setupFirmware` ends on when the firmware refuses
/// it (0xfffffe0009008ad8): the `mpc` state it reads before it sets it, the
/// country and the list of countries, the interface and its radio; and the
/// channels macOS may scan.
#[test]
fn the_drivers_firmware_setup_gets_what_it_ends_without() {
    let mut host = Host::new();
    let shared = host.boot();
    host.rings(shared);
    assert_eq!(host.ioctl(262, b"mpc\0", 4), (0, vec![1, 0, 0, 0]));
    assert_eq!(host.ioctl(263, b"mpc\0\0\0\0\0", 0).0, 0);
    assert_eq!(host.ioctl(262, b"mpc\0", 4), (0, vec![0; 4]));
    assert_eq!(host.ioctl(83, &[], 4), (0, b"US\0\0".to_vec()));
    assert_eq!(
        host.ioctl(263, b"country\0IN\0\0\xff\xff\xff\xffIN\0\0", 0)
            .0,
        0
    );
    assert_eq!(host.ioctl(83, &[], 4), (0, b"IN\0\0".to_vec()));
    let (status, list) = host.ioctl(261, &[0x10, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0], 0x410);
    assert_eq!((status, &list[..4]), (0, &[0x10, 4, 0, 0][..]));
    let count = u32::from_le_bytes(list[12..16].try_into().unwrap()) as usize;
    assert_eq!(list.len(), 0x410, "the whole buffer");
    assert!(
        list[16..16 + 4 * count]
            .chunks(4)
            .any(|country| country == b"IN\0\0")
    );
    for setter in [2, 38, 47, 116] {
        assert_eq!(host.ioctl(setter, &[0; 4], 0).0, 0, "ioctl {setter}");
    }
    let (status, list) = host.ioctl(262, b"chanspecs\0", 0x5f4);
    let words: Vec<u32> = list
        .chunks(4)
        .map(|word| u32::from_le_bytes(word.try_into().unwrap()))
        .collect();
    let count = words[0] as usize;
    assert_eq!((status, words[1], words[count]), (0, 0x1001, 0xd0a5));
    // Boot 45: the driver takes the name from the answer's length and wants
    // 10 bytes of `txcapver` or more; 14 were answered, 5 left.
    let name = b"txcapver\0";
    let (status, answer) = host.ioctl(262, name, 9 + 0x200);
    assert_eq!((status, answer.len() - name.len()), (0, 0x200));
}

/// Every kind of command Apple's driver sends from the firmware's start to
/// its first scan, in boot 51's order: `get` or `set` and the iovar, or an
/// ioctl's number, the bytes in and out, and the status it goes on with. Two
/// sets follow `sta_info` once the firmware has it; the last four rows are
/// what it may ask while not joined.
#[rustfmt::skip]
const SETUP: &[(&str, &str, usize, u16, i16)] = &[
    ("get", "ver", 4, 260, 0),
    ("get", "wlc_ver", 8, 24, -23),
    ("get", "event_log_max_sets", 19, 24, -23),
    ("set", "clmload", 1432, 1432, 0),
    ("get", "clmload_status", 15, 20, 0),
    ("get", "clmver", 7, 520, 0),
    ("set", "txcapload", 898, 898, 0),
    ("get", "txcapload_status", 17, 24, 0),
    ("get", "txcapver", 9, 524, 0),
    ("set", "rte_timesync", 17, 17, 0),
    ("", "1", 0, 4, 0),
    ("get", "dngl:capext", 12, 1036, -23),
    ("get", "cap", 4, 1028, 0),
    ("get", "wlfc_mode", 10, 16, -23),
    ("get", "mpc", 8, 8, 0),
    ("set", "mpc", 8, 8, 0),
    ("", "39", 0, 4, 0),
    ("get", "rxstreams", 10, 16, 0),
    ("get", "bw_cap", 15, 12, 0),
    ("get", "ampdu_rx_density", 17, 24, 0),
    ("get", "ampdu_rx_factor", 16, 20, 0),
    ("get", "sgi_rx", 7, 12, 0),
    ("get", "ldpc_cap", 9, 16, 0),
    ("set", "pm2_refresh_badiv", 22, 22, 0),
    ("", "261", 1040, 1040, 0),
    ("", "83", 0, 4, 0),
    ("set", "autocountry_default", 24, 24, 0),
    ("set", "autocountry", 16, 16, 0),
    ("set", "ccode_pr_2g", 16, 16, 0),
    ("get", "chanspecs", 1540, 1536, 0),
    ("set", "scan_force_active", 22, 22, 0),
    ("set", "vlan_mode", 14, 14, 0),
    ("get", "per_chan_info", 18, 20, -23),
    ("", "2", 0, 0, 0),
    ("", "38", 4, 4, 0),
    ("", "162", 0, 4, 0),
    ("set", "bus:h2dindx_w_d2hdma", 25, 25, 0),
    ("set", "bus:fl_prio_map", 20, 20, 0),
    ("set", "rssi_event", 30, 30, 0),
    ("set", "chq_event", 126, 126, 0),
    ("set", "event_msgs_ext", 83, 83, 0),
    ("set", "lq_wa_params", 37, 37, 0),
    ("set", "scan_passive_time", 22, 22, 0),
    ("set", "bcn_timeout", 16, 16, 0),
    ("set", "bcn_to_dly", 15, 15, 0),
    ("set", "join_pref", 18, 18, 0),
    ("set", "recreate_bi_timeout", 24, 24, 0),
    ("set", "pm2_md_sleep_ext", 21, 21, 0),
    ("set", "bcn_li_bcn", 15, 15, 0),
    ("set", "pm2_radio_shutoff_dly", 26, 26, 0),
    ("set", "pm2_bcn_sleep_ret", 22, 22, 0),
    ("set", "sleep_between_ps_resend", 28, 28, 0),
    ("set", "roam_conf_aggressive", 25, 25, 0),
    ("set", "sup_wpa", 12, 12, 0),
    ("set", "sup_wpa2_eapver", 20, 20, 0),
    ("set", "sup_m3sec_ok", 17, 17, 0),
    ("set", "buf_key_b4_m4", 18, 18, 0),
    ("set", "pkt_filter_mode", 20, 20, 0),
    ("set", "assoc_listen", 17, 17, 0),
    ("set", "assoc_retry_max", 20, 20, 0),
    ("set", "intol40", 12, 12, 0),
    ("set", "rssi_win", 13, 13, 0),
    ("set", "snr_win", 12, 12, 0),
    ("set", "btc_params", 19, 19, 0),
    ("get", "sta_info", 15, 276, -21),
    ("set", "lq_rssi_delta", 18, 18, 0),
    ("set", "lq_max_bcn_thresh", 22, 22, 0),
    ("get", "roam_cache", 17, 268, -23),
    ("get", "cca_get_stats_ext", 90, 92, -23),
    ("set", "pm_bcmc_moredata_wait", 26, 26, 0),
    ("set", "pm_bcmc_wait", 17, 17, 0),
    ("set", "ampdu_tid", 12, 12, 0),
    ("set", "scan_unassoc_time", 22, 22, 0),
    ("set", "event_log_set_init", 27, 27, 0),
    ("set", "event_log_set_expand", 29, 29, 0),
    ("set", "event_log_tag_control", 26, 26, 0),
    ("set", "ecounters", 28, 28, 0),
    ("set", "cur_etheraddr", 20, 20, 0),
    ("", "98", 0, 352, 0),
    ("set", "nolinkup", 13, 13, 0),
    ("set", "allmulti", 13, 13, 0),
    ("set", "pfn", 8, 8, 0),
    ("", "86", 4, 4, 0),
    ("set", "roam_prof", 34, 34, 0),
    ("set", "roam_off", 13, 13, 0),
    ("set", "scan_home_away_time", 24, 24, 0),
    ("get", "chanspec", 9, 28, 0),
    ("get", "vndr_ie", 8, 1864, 0),
    ("", "127", 10, 10, 0),
    ("", "23", 0, 8, -17),
    ("", "136", 4, 1932, -23),
    ("", "106", 4, 4, 0),
];

/// The whole setup before any join: each status is one the driver goes on
/// with, and each answer has the length it asked for.
#[test]
fn the_drivers_setup_passes_from_the_firmwares_start_to_its_first_scan() {
    let mut host = Host::new();
    let shared = host.boot();
    host.rings(shared);
    for &(verb, name, bytes, output, expected) in SETUP {
        let mut input = match verb {
            "" => Vec::new(),
            _ => [name.as_bytes(), &[0]].concat(),
        };
        input.resize(bytes, 0);
        let command = match verb {
            "get" => 262,
            "set" => 263,
            _ => name.parse().unwrap(),
        };
        let (status, answer) = host.ioctl(command, &input, output);
        assert_eq!(status, expected, "{verb} {name}");
        if status == 0 {
            assert_eq!(answer.len(), usize::from(output), "{verb} {name}");
        }
    }
    assert!(host.chip.active());
}

/// What Apple's driver sends beyond brcmfmac's messages is answered: D3
/// inform as mailbox data, the deletion of dynamic rings and its time
/// synchronization.
#[test]
fn mailbox_data_ring_deletion_and_time_sync_are_answered() {
    let mut host = Host::new();
    let shared = host.boot();
    host.rings(shared);
    let send = |host: &mut Host, kind: u8, request: u32, word: u32| {
        let mut message = vec![0u8; 40];
        message[0] = kind;
        message[4..8].copy_from_slice(&request.to_le_bytes());
        message[8..12].copy_from_slice(&word.to_le_bytes());
        host.control(&message);
        host.doorbell();
        host.completions(0)
    };
    let word = |item: &[u8], at: usize| u32::from_le_bytes(item[at..at + 4].try_into().unwrap());
    let ack = send(&mut host, 0x23, 0, 1);
    assert_eq!((ack.len(), ack[0][0], word(&ack[0], 12)), (1, 0x24, 1));
    assert!(send(&mut host, 0x23, 0, 0x40).is_empty(), "device wake");
    for (request, done) in [(0x2b, 0x2d), (0x2c, 0x2e)] {
        let items = send(&mut host, request, 0x77_0012, 45);
        assert_eq!(items.len(), 1);
        assert_eq!((items[0][0], word(&items[0], 4)), (done, 0x77_0012));
        assert_eq!(word(&items[0], 8), 45 << 16, "status 0, the ring's ID");
    }
    assert!(send(&mut host, 0x25, 0x13, 0x800).is_empty());
    let stamp = send(&mut host, 0x26, 0x14, 0);
    assert_eq!(
        (stamp.len(), stamp[0][0], word(&stamp[0], 4)),
        (1, 0x27, 0x14)
    );
    assert!(host.chip.active(), "{:?}", host.chip.fallback());
    assert_eq!(host.ioctl(262, b"cur_etheraddr\0", 6), (0, MAC.to_vec()));
}

#[test]
fn the_otp_names_the_module_macos_has_nvram_for() {
    let mut host = Host::new();
    host.window(0x80, 0x1801_1000);
    let word = host.r0(0x13c);
    assert_eq!(word & 0xff, 0x15, "system vendor tuple");
    let mut bytes = Vec::new();
    for offset in (0x13c..0x13c + 0x40).step_by(4) {
        bytes.extend_from_slice(&host.r0(offset).to_le_bytes());
    }
    let text = String::from_utf8_lossy(&bytes).into_owned();
    assert!(text.contains("s=C2\0M=TPHN V=u m=4.7"), "{text:?}");
    // `readOTP` copies the region 16 bits at a time.
    let halves: Vec<u8> = (0x13c..0x13c + 0x40)
        .step_by(2)
        .flat_map(|offset| {
            let half = host.chip.bar_read(0, offset, Width::Half).unwrap() as u16;
            half.to_le_bytes()
        })
        .collect();
    assert_eq!(halves, bytes);
    // The log has where the run started and its length, not each read.
    let _ = host.r0(0x13c);
    let log = host.chip.take_trace().concat();
    assert_eq!(
        log.matches("reads from 0x0013c bp=0x1801113c").count(),
        1,
        "{log}"
    );
    assert!(log.contains("WLAN bar0 32 narrow reads"), "{log}");
}

/// Each core and wrapper base the driver maps (`kBCOM4387ChipCores`,
/// `kBCOM4387ChipWrappers`) reads back from the window register it is
/// written to, and none resets the chip: the PCI Express capability, whose
/// device control initiates a Function Level Reset, sits clear of them.
#[test]
fn every_backplane_window_holds_the_base_it_is_given() {
    let mut host = Host::new();
    for register in [0x70, 0x74, 0x78, 0x80] {
        for base in [
            0x1800_0000,
            0x1800_1000,
            0x1801_1000,
            0x1810_9000,
            0x1813_0000,
            0x1813_7000,
            0x1813_9000,
            0x1813_b000,
            0x1813_d000,
            0x1c00_0000,
        ] {
            assert!(
                !host
                    .chip
                    .config()
                    .initiates_flr(register, Width::Word, base)
            );
            host.window(register, base);
            assert_eq!(host.chip.config().read32(register), base, "{register:#x}");
        }
    }
}

#[test]
fn an_iovar_is_answered_through_the_control_rings() {
    let mut host = Host::new();
    let shared = host.boot();
    host.rings(shared);
    let (status, answer) = host.ioctl(262, b"cur_etheraddr\0", 6);
    assert_eq!(status, 0);
    assert_eq!(answer, MAC);
    let (status, answer) = host.ioctl(262, b"ver\0", 128);
    assert_eq!(status, 0);
    assert!(String::from_utf8_lossy(&answer).starts_with("wl0:"));
    let (status, answer) = host.ioctl(262, b"cap\0", 256);
    assert_eq!(status, 0);
    let cap = String::from_utf8_lossy(&answer).into_owned();
    assert!(
        cap.contains(" sae sae_h2e") && !cap.contains("awdl"),
        "{cap}"
    );
    let (status, _) = host.ioctl(262, b"awdl_if\0", 16);
    assert_eq!(status, -23, "unknown iovars are unsupported");
    let (status, _) = host.ioctl(263, b"mpc\0\x00\x00\x00\x00", 0);
    assert_eq!(status, 0);
    let (status, answer) = host.ioctl(262, b"mpc\0", 4);
    assert_eq!(
        (status, answer),
        (0, vec![0, 0, 0, 0]),
        "set iovars read back"
    );
    // The mask as `createFirmwarePCIeIPC` sets it; the status is never
    // cleared, and each answer still interrupts.
    host.w0(0x2c34, 0);
    let _ = host.chip.take_message();
    assert_eq!(host.ioctl(262, b"mpc\0", 4).0, 0);
    assert!(!host.chip.take_message(), "masked");
    host.w0(0x2c34, 0x1_0100);
    for _ in 0..2 {
        assert_eq!(host.ioctl(262, b"mpc\0", 4).0, 0);
        assert!(host.chip.take_message(), "completions ring the host");
    }
}

#[test]
fn a_scan_is_asked_of_the_host_and_its_results_come_back_as_events() {
    let mut host = Host::new();
    let shared = host.boot();
    host.rings(shared);
    for index in 0..4 {
        host.post(
            0x0d,
            0x7000 + index,
            EVENTS + u64::from(index) * 0x800,
            0x800,
        );
    }
    let mut escan = vec![0u8; 64];
    escan[..6].copy_from_slice(b"escan\0");
    escan[6 + 6..6 + 8].copy_from_slice(&0x42u16.to_le_bytes());
    let (status, _) = host.ioctl(263, &escan, 0);
    assert_eq!(status, 0);
    assert_eq!(
        host.chip.take_request(),
        Some(Request::Scan { sync_id: 0x42 })
    );
    let bss = Bss {
        bssid: [0xa0, 1, 2, 3, 4, 5],
        ssid: b"Home".to_vec(),
        band: Band::Ghz2,
        channel: 6,
        rssi: -48,
        capability: 0x0431,
        beacon_period: 100,
        ies: vec![0, 4, b'H', b'o', b'm', b'e'],
    };
    host.chip.scan_result(0x42, &bss);
    host.chip.scan_done(0x42);
    assert!(host.chip.pending());
    host.chip.service(&mut host.memory).unwrap();
    let events: Vec<Vec<u8>> = host
        .completions(0)
        .into_iter()
        .filter(|item| item[0] == 0x0e)
        .collect();
    assert_eq!(events.len(), 2);
    let mut packet = vec![0u8; 0x200];
    host.memory.read(EVENTS, &mut packet).unwrap();
    assert_eq!(&packet[12..14], &[0x88, 0x6c]);
    // `brcmf_event_msg_be` after the 14-byte Ethernet and 10-byte bcmeth
    // headers: event type 69, status partial.
    assert_eq!(u32::from_be_bytes(packet[28..32].try_into().unwrap()), 69);
    assert_eq!(u32::from_be_bytes(packet[32..36].try_into().unwrap()), 8);
    let result = &packet[24 + 48..];
    assert_eq!(u16::from_le_bytes([result[8], result[9]]), 0x42);
    let info = &result[12..];
    assert_eq!(&info[8..14], &bss.bssid);
    assert_eq!(&info[19..23], b"Home");
    assert_eq!(u16::from_le_bytes([info[72], info[73]]), 6 | 0x1000);
}

#[test]
fn frames_flow_both_ways_once_joined() {
    let mut host = Host::new();
    let shared = host.boot();
    host.rings(shared);
    for index in 0..4 {
        host.post(
            0x0d,
            0x7000 + index,
            EVENTS + u64::from(index) * 0x800,
            0x800,
        );
    }
    let mut ssid = vec![0u8; 36];
    ssid[..4].copy_from_slice(&4u32.to_le_bytes());
    ssid[4..8].copy_from_slice(b"Home");
    let mut pmk = vec![0u8; 68];
    pmk[..2].copy_from_slice(&32u16.to_le_bytes());
    pmk[4..36].fill(0x5a);
    // WPA2-PSK: wsec AES, wpa_auth WPA2_AUTH_PSK, then the PMK.
    assert_eq!(host.ioctl(134, &4u32.to_le_bytes(), 0).0, 0);
    assert_eq!(host.ioctl(165, &0x80u32.to_le_bytes(), 0).0, 0);
    assert_eq!(host.ioctl(268, &pmk, 0).0, 0);
    assert_eq!(host.ioctl(26, &ssid, 0).0, 0);
    assert_eq!(
        host.chip.take_request(),
        Some(Request::Join {
            ssid: b"Home".to_vec(),
            bssid: [0; 6],
            credential: host::Credential::Pmk(zeroize::Zeroizing::new([0x5a; 32])),
        })
    );
    host.chip.joined(Some(&Bss {
        bssid: [0xa0, 1, 2, 3, 4, 5],
        ssid: b"Home".to_vec(),
        band: Band::Ghz5,
        channel: 36,
        rssi: -50,
        capability: 0x11,
        beacon_period: 100,
        ies: Vec::new(),
    }));
    assert!(host.chip.linked());
    // A flow ring and one transmitted frame.
    let mut create = vec![0u8; 40];
    create[0] = 0x03;
    create[22..24].copy_from_slice(&2u16.to_le_bytes());
    create[28..30].copy_from_slice(&16u16.to_le_bytes());
    create[30..32].copy_from_slice(&48u16.to_le_bytes());
    create[32..40].copy_from_slice(&FLOW.to_le_bytes());
    host.control(&create);
    host.doorbell();
    assert!(host.completions(0).iter().any(|item| item[0] == 0x04));
    let payload = b"hello, network";
    host.put(TX_DATA, payload);
    let mut post = vec![0u8; 48];
    post[0] = 0x0f;
    post[4..8].copy_from_slice(&77u32.to_le_bytes());
    post[8..14].copy_from_slice(&[0xa0, 1, 2, 3, 4, 5]);
    post[14..20].copy_from_slice(&MAC);
    post[20..22].copy_from_slice(&[0x08, 0x00]);
    post[32..40].copy_from_slice(&TX_DATA.to_le_bytes());
    post[42..44].copy_from_slice(&(payload.len() as u16).to_le_bytes());
    host.submit(2, FLOW, 16, 48, &post);
    host.doorbell();
    let frame = host.chip.take_frame().unwrap();
    assert_eq!(&frame[..6], &[0xa0, 1, 2, 3, 4, 5]);
    assert_eq!(&frame[14..], payload);
    let status = host.completions(1);
    assert_eq!(status[0][0], 0x10);
    assert_eq!(u32::from_le_bytes(status[0][4..8].try_into().unwrap()), 77);
    // A received frame lands in a posted receive buffer.
    let mut post = vec![0u8; 32];
    post[0] = 0x11;
    post[4..8].copy_from_slice(&5u32.to_le_bytes());
    post[10..12].copy_from_slice(&2048u16.to_le_bytes());
    post[24..32].copy_from_slice(&RX.to_le_bytes());
    host.submit(1, RINGS[1], 512, 32, &post);
    host.doorbell();
    let incoming = [
        MAC.as_slice(),
        &[0xa0, 1, 2, 3, 4, 5],
        &[0x08, 0x00],
        b"reply",
    ]
    .concat();
    assert!(host.chip.deliver(&incoming));
    host.chip.service(&mut host.memory).unwrap();
    let rx = host.completions(2);
    assert_eq!(rx[0][0], 0x12);
    assert_eq!(
        usize::from(u16::from_le_bytes([rx[0][14], rx[0][15]])),
        incoming.len()
    );
    let mut landed = vec![0u8; incoming.len()];
    host.memory.read(RX, &mut landed).unwrap();
    assert_eq!(landed, incoming);
}

mod fallback;
mod guest;

/// Interrupt moderation: within 1 ms of an interrupt the chip's work
/// waits, and what came in meanwhile goes out under the next one.
#[test]
fn completions_within_a_millisecond_share_one_interrupt() {
    let mut host = Host::new();
    let shared = host.boot();
    host.rings(shared);
    let mut ssid = vec![0u8; 36];
    ssid[..4].copy_from_slice(&4u32.to_le_bytes());
    ssid[4..8].copy_from_slice(b"Home");
    let mut pmk = vec![0u8; 68];
    pmk[..2].copy_from_slice(&32u16.to_le_bytes());
    pmk[4..36].fill(0x5a);
    assert_eq!(host.ioctl(134, &4u32.to_le_bytes(), 0).0, 0);
    assert_eq!(host.ioctl(165, &0x80u32.to_le_bytes(), 0).0, 0);
    assert_eq!(host.ioctl(268, &pmk, 0).0, 0);
    assert_eq!(host.ioctl(26, &ssid, 0).0, 0);
    let _ = host.chip.take_request();
    host.chip.joined(Some(&Bss {
        bssid: [0xa0, 1, 2, 3, 4, 5],
        ssid: b"Home".to_vec(),
        band: Band::Ghz5,
        channel: 36,
        rssi: -50,
        capability: 0x11,
        beacon_period: 100,
        ies: Vec::new(),
    }));
    for id in 0..4u32 {
        let mut post = vec![0u8; 32];
        post[0] = 0x11;
        post[4..8].copy_from_slice(&(5 + id).to_le_bytes());
        post[10..12].copy_from_slice(&2048u16.to_le_bytes());
        post[24..32].copy_from_slice(&(RX + u64::from(id) * 0x800).to_le_bytes());
        host.submit(1, RINGS[1], 512, 32, &post);
    }
    host.doorbell();
    let _ = host.chip.take_message();
    let incoming = [
        MAC.as_slice(),
        &[0xa0, 1, 2, 3, 4, 5],
        &[0x08, 0x00],
        b"reply",
    ]
    .concat();
    let ms = crate::counter::FREQUENCY_HZ / 1000;
    let start = 1_000 * ms;
    // A frame at a quiet time goes out at once, with its interrupt.
    host.chip.note_time(start);
    assert!(host.chip.deliver(&incoming));
    assert!(host.chip.pending());
    host.chip.service(&mut host.memory).unwrap();
    assert!(host.chip.take_message());
    assert_eq!(host.completions(2).len(), 1);
    // Two more within the millisecond wait for it to pass.
    host.chip.note_time(start + ms / 4);
    assert!(host.chip.deliver(&incoming));
    assert!(host.chip.deliver(&incoming));
    assert!(!host.chip.pending());
    host.chip.note_time(start + ms);
    assert!(host.chip.pending());
    host.chip.service(&mut host.memory).unwrap();
    assert!(host.chip.take_message());
    assert!(!host.chip.take_message());
    assert_eq!(host.completions(2).len(), 2);
}
