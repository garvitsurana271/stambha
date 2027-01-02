//! A whole software update of a volume that has a policy, as the update brain
//! (26C62), `patchd` and libbootpolicy (26C91) send it: the prepare, the
//! commit under the owner's password, the update ramdisk and the first start.
//!
//! libbootpolicy names a policy file by its nonce's digest and looks it up by
//! the blessed (14) or proposed (11) one, so [`Volume`] keeps files that way.
//! `_unified_finalize` (+0x6848) does not fail without an ACM context: it
//! renews the policies, and leaves out the SiDP measurements (0x50) and their
//! seal (0x4d).
use super::*;
use alloc::collections::BTreeMap;
use stela_soc_data::sep::CurrentOs;

/// The group the brain makes the update ramdisk's policies for.
const SFR: [u8; UUID_BYTES] = [
    0x5f, 0x92, 0x34, 0xcf, 0xc7, 0xf4, 0x49, 0x6f, 0xb5, 0xf4, 0x64, 0x6c, 0xa2, 0x53, 0x71, 0x57,
];
/// The context a password verified after a restart gets.
const LATER: [u8; 16] = [0x77; 16];
const MEASURE: u32 = 0x50;
const FINALIZE: u32 = 0x4d;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    MacOs,
    Paired,
}

type Digest = [u8; DIGEST_BYTES];
/// A step's outcome, or the result that stopped it.
type Step = core::result::Result<(), u32>;

struct Volume {
    policy: BootPolicy,
    store: Nonces<Volatile>,
    files: BTreeMap<([u8; UUID_BYTES], Kind, Digest), Vec<u8>>,
    sent: Vec<u32>,
}

/// What the brain keeps of a prepared update.
struct Prepared {
    local: Digest,
    recovery: Digest,
    finalized: bool,
}

impl Volume {
    fn new() -> Self {
        Self::started(store(), BTreeMap::new())
    }

    fn started(
        store: Nonces<Volatile>,
        files: BTreeMap<([u8; UUID_BYTES], Kind, Digest), Vec<u8>>,
    ) -> Self {
        let mut policy = BootPolicy::default();
        policy.set_current_os(Some(CurrentOs::MacOs));
        Self {
            policy,
            store,
            files,
            sent: Vec::new(),
        }
    }

    /// The store read back, and a sepOS that verified no password yet.
    fn restart(self) -> Self {
        let roots = Roots::provisioned([7; 32], [8; 32], 0xbeef_0001).unwrap();
        let store = Nonces::open(&roots, self.store.into_backend()).unwrap();
        Self::started(store, self.files)
    }

    /// The result and what follows the header.
    fn send(&mut self, input: Vec<u8>) -> core::result::Result<Vec<u8>, u32> {
        self.sent
            .push(u32::from_le_bytes(input[4..8].try_into().unwrap()));
        let (reply, output) = ask(&mut self.policy, &mut self.store, input);
        let output = match reply {
            Ok(frame) => {
                assert_eq!(frame.data as usize, output.len());
                output
            }
            Err(refusal) => refusal.answer.unwrap().output,
        };
        match u32::from_le_bytes(output[4..8].try_into().unwrap()) {
            SUCCESS => Ok(output[HEADER_BYTES..].to_vec()),
            result => Err(result),
        }
    }

    fn digest(&mut self, command: u32) -> Digest {
        self.send(header(command)).unwrap().try_into().unwrap()
    }

    fn file(&self, group: [u8; UUID_BYTES], kind: Kind, nonce: Digest) -> Option<Vec<u8>> {
        self.files.get(&(group, kind, nonce)).cloned()
    }

    /// Send a creation or update and write its policy where its reply says.
    fn make(&mut self, group: [u8; UUID_BYTES], kind: Kind, input: Vec<u8>) -> Step {
        let body = self.send(input)?;
        let (file, nonce) = created(&[&reply_header(SUCCESS)[..], &body].concat());
        self.files.insert((group, kind, nonce), file);
        Ok(())
    }

    fn make_paired(&mut self, group: [u8; UUID_BYTES], manifest: &[u8], acm: &[u8]) -> Step {
        let request = encoded(
            CREATE_PAIRED,
            &[
                context(FORMAT as u8, &[1]),
                context(OS_MANIFEST as u8, manifest),
                context(VOLUME_GROUP as u8, &group),
                context(BOOT_POLICY as u8, &[1]),
                context(AUTHORIZATION as u8, acm),
            ],
        );
        self.make(group, Kind::Paired, request)
    }

    /// `bootpolicy_create_local_policy_ex2` after its paired policy.
    fn create(
        &mut self,
        group: [u8; UUID_BYTES],
        manifest: &[u8],
        splat: Option<&[u8]>,
        acm: &[u8],
    ) -> Step {
        self.make_paired(group, manifest, acm)?;
        let proposed = self.digest(11);
        let paired = self.file(group, Kind::Paired, proposed).unwrap();
        let mut fields = vec![
            context(FORMAT as u8, &[1]),
            context(OS_MANIFEST as u8, manifest),
        ];
        fields.extend(splat.map(|splat| context(SPLAT_MANIFEST as u8, splat)));
        fields.extend([
            context(PAIRED_POLICY as u8, &paired),
            context(VOLUME_GROUP as u8, &group),
            context(BOOT_POLICY as u8, &[1]),
            context(AUTHORIZATION as u8, acm),
        ]);
        let command = if splat.is_some() {
            CREATE_WITH_SPLAT
        } else {
            CREATE
        };
        self.make(group, Kind::MacOs, encoded(command, &fields))
    }

    /// `_create_or_update_local_bootpolicy_with_options` for a volume whose
    /// blessed policy is Full Security.
    fn update(&mut self, manifest: &[u8], splat: &[u8], acm: &[u8]) -> Step {
        self.make_paired(GROUP, manifest, acm)?;
        let blessed = self.digest(14);
        let current = self.file(GROUP, Kind::MacOs, blessed).unwrap();
        assert_eq!(self.send(mode_request(&current)), Ok(vec![1, 0, 0, 0]));
        // The probe must fail, or the splat update is left out.
        assert!(self.send(splat_update(&current, &[], &[])).is_err());
        let proposed = self.digest(11);
        let paired = self.file(GROUP, Kind::Paired, proposed).unwrap();
        let request = os_update(&current, manifest, &paired, acm);
        self.make(GROUP, Kind::MacOs, request)?;
        let moved = self.file(GROUP, Kind::MacOs, proposed).unwrap();
        self.make(GROUP, Kind::MacOs, splat_update(&moved, splat, acm))?;
        // No `auxp`, so no kcOS token is asked for.
        let made = self.file(GROUP, Kind::MacOs, proposed).unwrap();
        let read = self.send(read_request(READ_DIGEST, &made, *b"auxp"));
        assert_eq!(read, Err(TAG_ABSENT));
        Ok(())
    }

    fn measure(&mut self, file: &[u8], acm: &[u8]) -> Step {
        let request = encoded(
            MEASURE,
            &[
                context(5, acm),
                context(10, &[0]),
                context(11, &[1]),
                // The SFR ticket, a file the brain names.
                context(12, &[0xa5; 0x3000]),
                context(9, file),
                context(8, &[1]),
            ],
        );
        assert_eq!(self.send(request)?, [0; 4]);
        Ok(())
    }

    fn renew(&mut self, file: &[u8], acm: &[u8]) -> core::result::Result<Vec<u8>, u32> {
        let body = self.send(renewal(file, acm))?;
        Ok(renewed(&[&reply_header(SUCCESS)[..], &body].concat()))
    }

    /// `bootpolicy_update_local_policy_finalize_filesystem_and_sidp`.
    fn finalize(&mut self, acm: &[u8]) -> Step {
        // macOS, which makes any failure below fatal, and no linked manifest.
        assert_eq!(self.send(header(0x3e))?[0], CurrentOs::MacOs as u8);
        assert!(self.send(header(0x2d))?.iter().all(|&byte| byte == 0));
        let proposed = self.digest(11);
        for group in [SFR, GROUP] {
            let blessed = self.digest(14);
            for kind in [Kind::MacOs, Kind::Paired] {
                if let Some(file) = self.file(group, kind, blessed)
                    && !acm.is_empty()
                {
                    self.measure(&file, acm)?;
                }
            }
            let shown = |volume: &Self, kind| {
                volume
                    .file(group, kind, proposed)
                    .or_else(|| volume.file(group, kind, blessed))
                    .unwrap()
            };
            let macos = shown(self, Kind::MacOs);
            let macos = self.renew(&macos, acm)?;
            let paired = shown(self, Kind::Paired);
            let paired = self.renew(&paired, acm)?;
            for (kind, file) in [(Kind::Paired, paired), (Kind::MacOs, macos)] {
                if !acm.is_empty() {
                    self.measure(&file, acm)?;
                }
                self.files.insert((group, kind, proposed), file);
            }
        }
        if !acm.is_empty() {
            let mut request = mutation(FINALIZE);
            request[0x20..0x22].copy_from_slice(&(acm.len() as u16).to_le_bytes());
            request[0x22..0x22 + acm.len()].copy_from_slice(acm);
            self.send(request)?;
        }
        // `__remove_garbage_policies` keeps the blessed and proposed files.
        let _ = self.send(header(16));
        let _ = self.send(header(13));
        let kept = [self.digest(14), self.digest(11)];
        self.files.retain(|(_, _, nonce), _| kept.contains(nonce));
        Ok(())
    }

    /// Open both nonce updates, as every update does first.
    fn begin(&mut self) -> Prepared {
        for command in [2, 22, 8] {
            self.send(mutation(command)).unwrap();
        }
        Prepared {
            local: self.digest(11),
            recovery: self.digest(13),
            finalized: false,
        }
    }

    /// `_install_and_finalize_bootpolicies_for_update`: the nonces must still
    /// be the prepare's, and what is finalized is not done again.
    fn install(&mut self, prepared: &mut Prepared, new: &New, acm: &[u8]) -> Step {
        assert_eq!(self.digest(11), prepared.local);
        assert_eq!(self.digest(13), prepared.recovery);
        if prepared.finalized {
            return Ok(());
        }
        self.create(SFR, new.manifest, None, acm)?;
        self.update(new.manifest, new.splat, acm)?;
        self.finalize(acm)?;
        prepared.finalized = true;
        Ok(())
    }

    /// The suspend and apply before the restart.
    fn apply(&mut self, prepared: &Prepared, new: &New) {
        self.send(mutation(25)).unwrap();
        let file = self.file(GROUP, Kind::MacOs, prepared.local).unwrap();
        let staged = self.send(read_request(READ_DIGEST, &file, *b"nsih"));
        assert_eq!(staged.unwrap(), digest(new.manifest));
        self.send(mutation(9)).unwrap();
    }

    /// `patchd`'s danger zone, whose local commit `do_postupgrade_boot`
    /// leaves to the first start.
    fn ramdisk(&mut self, prepared: &Prepared, commit_local: bool) {
        assert_eq!(self.digest(13), prepared.recovery);
        self.send(mutation(9)).unwrap();
        assert_eq!(self.digest(11), prepared.local);
        if commit_local {
            self.send(mutation(3)).unwrap();
        }
    }

    /// What the new system reads of its blessed policy.
    fn first_start(&mut self, prepared: &Prepared, new: &New) {
        assert_eq!(self.digest(14), prepared.local);
        assert_eq!(self.digest(16), prepared.recovery);
        for group in [SFR, GROUP] {
            let file = self.file(group, Kind::MacOs, prepared.local).unwrap();
            let paired = self.file(group, Kind::Paired, prepared.local).unwrap();
            assert_eq!(self.send(mode_request(&file)), Ok(vec![1, 0, 0, 0]));
            let mut read = |tag| self.send(read_request(READ_DIGEST, &file, tag));
            assert_eq!(read(*b"nsih").unwrap(), digest(new.manifest));
            assert_eq!(read(*b"auxp"), Err(TAG_ABSENT));
            let splat = read(*b"spih");
            if group == GROUP {
                assert_eq!(splat.unwrap(), digest(new.splat));
            }
            let key = PolicyKey::derive(&self.store.policy_key_seed().unwrap()).unwrap();
            let shown = local_policy::verify(&file, key.public()).unwrap();
            assert_eq!(shown.volume_group, group);
            assert_eq!(shown.nonce, prepared.local);
            // Both were already bound to the proposed nonce, so the renewed
            // paired policy is still the one the macOS one names.
            assert_eq!(shown.paired, Some(digest(&paired)));
        }
        // `kernelmanagerd` finds no kcOS token.
        assert_eq!(self.send(mutation(0x25)), Err(NOT_SUPPORTED));
        // No update is left open.
        assert!(self.send(header(11)).is_err());
    }

    fn measured(&self) -> usize {
        self.sent.iter().filter(|&&sent| sent == MEASURE).count()
    }

    fn sealed(&self) -> usize {
        self.sent.iter().filter(|&&sent| sent == FINALIZE).count()
    }
}

/// The system an update installs.
struct New {
    manifest: &'static [u8],
    splat: &'static [u8],
}

const FIRST: New = New {
    manifest: b"27.3 manifest",
    splat: b"27.3 cryptexes",
};
const SECOND: New = New {
    manifest: b"27.3.1 manifest",
    splat: b"27.3.1 cryptexes",
};

/// A volume the create path gave its policies, as the update to 27.3 found it.
fn installed() -> Volume {
    let mut volume = Volume::new();
    volume.policy.set_owner_contexts(&[OWNER]);
    let mut prepared = volume.begin();
    volume.create(SFR, FIRST.manifest, None, &OWNER).unwrap();
    volume
        .create(GROUP, FIRST.manifest, Some(FIRST.splat), &OWNER)
        .unwrap();
    volume.finalize(&OWNER).unwrap();
    // Nothing was blessed: the two groups' new policies alone.
    assert_eq!((volume.measured(), volume.sealed()), (4, 1));
    prepared.finalized = true;
    volume.apply(&prepared, &FIRST);
    let mut volume = volume.restart();
    volume.ramdisk(&prepared, true);
    let mut volume = volume.restart();
    volume.first_start(&prepared, &FIRST);
    volume
}

/// Apply, run the ramdisk and start: the rest of every update. The local
/// nonce is committed in the ramdisk or, postponed, on the first start.
fn finish(mut volume: Volume, prepared: &Prepared) -> Volume {
    volume.apply(prepared, &SECOND);
    let mut volume = volume.restart();
    volume.ramdisk(prepared, false);
    let mut volume = volume.restart();
    volume.ramdisk(prepared, true);
    let mut volume = volume.restart();
    volume.first_start(prepared, &SECOND);
    volume
}

/// The password given before the prepare: everything is measured and sealed
/// there, and the commit sends no policy command.
#[test]
fn an_update_prepared_with_the_password_is_finalized_by_the_prepare() {
    for restarted in [false, true] {
        let mut volume = installed();
        volume.policy.set_owner_contexts(&[OWNER]);
        let mut prepared = volume.begin();
        volume.install(&mut prepared, &SECOND, &OWNER).unwrap();
        // The blessed and the proposed policies of both groups.
        assert_eq!((volume.measured(), volume.sealed()), (8, 1));
        if restarted {
            volume = volume.restart();
        }
        volume.sent.clear();
        volume.install(&mut prepared, &SECOND, &LATER).unwrap();
        assert_eq!(volume.sent, [11, 13]);
        finish(volume, &prepared);
    }
}

/// No password at the prepare: this SEP signs all the same, so the brain has
/// finalized and never measures. The next update takes the policy as well.
#[test]
fn an_update_prepared_without_a_password_is_finalized_unmeasured() {
    for restarted in [false, true] {
        let mut volume = installed();
        let mut prepared = volume.begin();
        volume.install(&mut prepared, &SECOND, &[]).unwrap();
        assert_eq!((volume.measured(), volume.sealed()), (0, 0));
        if restarted {
            volume = volume.restart();
        }
        volume.policy.set_owner_contexts(&[LATER]);
        volume.sent.clear();
        volume.install(&mut prepared, &SECOND, &LATER).unwrap();
        assert_eq!(volume.sent, [11, 13]);
        let mut volume = finish(volume, &prepared);
        volume.policy.set_owner_contexts(&[OWNER]);
        let mut next = volume.begin();
        volume.install(&mut next, &FIRST, &OWNER).unwrap();
    }
}

/// No password at the prepare, and a commit that does the whole policy update
/// again under one: it may, over the files the prepare left.
#[test]
fn a_commit_with_the_password_repeats_an_unauthorized_prepare() {
    for restarted in [false, true] {
        let mut volume = installed();
        let mut prepared = volume.begin();
        volume.install(&mut prepared, &SECOND, &[]).unwrap();
        prepared.finalized = false;
        if restarted {
            volume = volume.restart();
        }
        volume.policy.set_owner_contexts(&[LATER]);
        volume.install(&mut prepared, &SECOND, &LATER).unwrap();
        assert_eq!((volume.measured(), volume.sealed()), (8, 1));
        finish(volume, &prepared);
    }
}

/// A prepare under a context whose password this SEP did not verify, or
/// verified before a restart: the error the brain forgives, with nothing
/// signed. The commit under the password then does everything.
#[test]
fn a_prepare_under_an_unverified_context_is_left_to_the_commit() {
    for restarted in [false, true] {
        let mut volume = installed();
        let mut prepared = volume.begin();
        let files = volume.files.clone();
        let stopped = volume.install(&mut prepared, &SECOND, &OWNER);
        assert_eq!(stopped, Err(ACM_REFUSED));
        assert!(!prepared.finalized && volume.files == files);
        if restarted {
            volume = volume.restart();
        }
        volume.policy.set_owner_contexts(&[LATER]);
        volume.install(&mut prepared, &SECOND, &LATER).unwrap();
        assert_eq!((volume.measured(), volume.sealed()), (8, 1));
        finish(volume, &prepared);
    }
}
