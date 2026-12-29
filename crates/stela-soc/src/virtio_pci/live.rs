//! Split virtqueue in translated guest memory. Descriptor, available, used
//! and data buffers may occupy separate mappings. No guest pointers escape.
use super::{Backend, Error, Function, READY, Result, address, dword, word};
use core::ops::Range;
use sha2::{Digest, Sha256};
use stela_contracts::dma::Port;

pub(crate) struct Identity(pub Option<u64>);

impl Backend for Identity {
    fn exchange(&mut self, req: &[u8], reply: &mut [u8]) -> Result<usize> {
        // Local, versioned discovery only. No signing, certificates or
        // provisioning responses. Unknown requests complete with zero bytes.
        let Some(id) = self.0.filter(|id| *id != 0) else {
            return Ok(0);
        };
        if req != b"SVID\x01\0\0\0" || reply.len() < 40 {
            return Ok(0);
        }
        let digest = Sha256::new()
            .chain_update(b"stambha/local-platform/v1\0")
            .chain_update(id.to_le_bytes())
            .finalize();
        reply[..8].copy_from_slice(req);
        reply[8..40].copy_from_slice(&digest);
        Ok(40)
    }
}

fn range(addr: u64, len: usize, align: u64) -> Result<Range<u64>> {
    if len == 0 || addr % align != 0 {
        return Err(Error::Queue);
    }
    Ok(addr..addr.checked_add(len as u64).ok_or(Error::Dma)?)
}
fn overlap(a: &Range<u64>, b: &Range<u64>) -> bool {
    a.start < b.end && b.start < a.end
}
fn fetch<const N: usize>(p: &mut Port<'_, '_>, addr: u64) -> Result<[u8; N]> {
    let mut bytes = [0; N];
    p.read(addr, &mut bytes).map_err(|_| Error::Dma)?;
    Ok(bytes)
}
impl Function {
    pub(crate) fn service_dma(
        &mut self,
        p: &mut Port<'_, '_>,
        backend: &mut impl Backend,
    ) -> Result<u16> {
        if self.common[20] != READY || self.config[4] & 6 != 6 {
            return Err(Error::State);
        }
        let limit = if self.config[..4] == 0x1a00106bu32.to_le_bytes() { (128 << 10) + 16 } else { 4096 };
        let n = word(&self.common, 24);
        let ring = |i, len, align| range(address(&self.common, i), len, align);
        let desc = ring(32, 16 * n as usize, 16)?;
        let avail = ring(40, 6 + 2 * n as usize, 2)?;
        let used = ring(48, 6 + 8 * n as usize, 4)?;
        if overlap(&desc, &avail) || overlap(&desc, &used) || overlap(&avail, &used) {
            return Err(Error::Queue);
        }
        let header = fetch::<4>(p, avail.start)?;
        let count = word(&header, 2).wrapping_sub(self.consumed);
        if count > n {
            return Err(Error::Queue);
        }
        for _ in 0..count {
            let slot = u64::from(self.consumed % n);
            let head = u16::from_le_bytes(fetch(p, avail.start + 4 + 2 * slot)?);
            let mut id = head;
            let mut request = alloc::vec::Vec::new();
            let mut output = alloc::vec::Vec::new();
            let mut capacity = 0;
            let mut buffers = alloc::vec::Vec::new();
            loop {
                if id >= n || buffers.len() >= n as usize {
                    return Err(Error::Queue);
                }
                let d = fetch::<16>(p, desc.start + 16 * u64::from(id))?;
                let flags = word(&d, 12);
                let len = dword(&d, 8) as usize;
                if flags & !3 != 0 || len > limit {
                    return Err(Error::Queue);
                }
                let buf = range(address(&d, 0), len, 1)?;
                if [&desc, &avail, &used]
                    .into_iter()
                    .chain(buffers.iter())
                    .any(|r| overlap(r, &buf))
                {
                    return Err(Error::Queue);
                }
                if flags & 2 != 0 {
                    capacity += len;
                    if capacity > limit {
                        return Err(Error::Queue);
                    }
                    p.check(buf.start, len, true).map_err(|_| Error::Dma)?;
                    output.push((buf.start, len));
                } else {
                    let start = request.len();
                    if capacity != 0 || start + len > limit {
                        return Err(Error::Queue);
                    }
                    request.resize(start + len, 0);
                    p.read(buf.start, &mut request[start..])
                        .map_err(|_| Error::Dma)?;
                }
                buffers.push(buf);
                if flags & 1 == 0 {
                    break;
                }
                id = word(&d, 14);
            }
            let entry = used.start + 4 + slot * 8;
            p.check(entry, 8, true).map_err(|_| Error::Dma)?;
            p.check(used.start + 2, 2, true).map_err(|_| Error::Dma)?;
            let mut reply = vec![0; capacity];
            let size = backend.exchange(&request, &mut reply)?;
            if size > capacity {
                return Err(Error::Backend);
            }
            let mut written = 0;
            for (addr, len) in output {
                if written == size {
                    break;
                }
                let end = (written + len).min(size);
                p.write(addr, &reply[written..end])
                    .map_err(|_| Error::Dma)?;
                written = end;
            }
            let item = u64::from(head) | ((size as u64) << 32);
            p.write(entry, &item.to_le_bytes())
                .map_err(|_| Error::Dma)?;
            let next = self.consumed.wrapping_add(1);
            core::sync::atomic::fence(core::sync::atomic::Ordering::Release);
            p.write(used.start + 2, &next.to_le_bytes())
                .map_err(|_| Error::Dma)?;
            self.consumed = next;
            if word(&header, 0) & 1 == 0 {
                self.isr |= 1;
            }
        }
        Ok(count)
    }
}
