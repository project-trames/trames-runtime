// SPDX-License-Identifier: GPL-3.0-or-later
//! NVIDIA Resource Manager clients used by the Linux NVML loader. The
//! adapter owns the handle space. Only a single client is locked while its
//! original RM objects are being used or freed. Device CUDA traffic is separate.
use super::{header, word};
use crate::dxg::Result;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

const ALLOC: u32 = 0x0500002a;
const CONTROL: u32 = 0x0500002b;
const FREE: u32 = 0x0500000c;
const ROOT: u32 = 0x41;
const DEVICE: u32 = 0x80;
const SUBDEVICE: u32 = 0x2080;

#[derive(Default)]
pub(crate) struct Clients(Mutex<Registry>);
#[derive(Default)]
struct Registry {
    next: u32,
    live: BTreeMap<u32, Arc<Mutex<Client>>>,
}
struct Client {
    native: u32,
    // Client-chosen object handle -> (parent, class).
    objects: BTreeMap<u32, (u32, u32)>,
    gpus: Vec<u32>,
}

fn put(data: &mut [u8], at: usize, value: u32) {
    data[at..at + 4].copy_from_slice(&value.to_le_bytes());
}
fn zero(data: &[u8]) -> bool {
    data.iter().all(|b| *b == 0)
}
fn succeeded(data: &[u8], status: usize) -> bool {
    word(data, 20) == 1 && word(data, 44) == 1 && word(data, status) == 0
}

impl Clients {
    pub(crate) fn request(
        &self,
        data: &mut [u8],
        kmt: impl FnOnce(&mut [u8]) -> Result<u32>,
    ) -> Result<u32> {
        if data.len() < 48 || !header(data, 0x10002) || !zero(&data[20..48]) {
            return Err(1);
        }
        let op = word(data, 16);
        // Inline framebuffer memory counts.
        if op == 0x01000012 && data.len() == 84 && zero(&data[48..]) {
            return kmt(data);
        }
        if data.len() < 64 {
            return Err(1);
        }
        let id = word(data, 48);
        let parent = word(data, 52);
        let key = word(data, 56);
        if op == ALLOC
            && data.len() == 76
            && zero(&data[48..60])
            && word(data, 60) == ROOT
            && word(data, 64) == 4
            && zero(&data[68..])
        {
            let token = {
                let mut table = self.0.lock().unwrap();
                table.next = table.next.checked_add(1).ok_or(24u32)?;
                table.next
            };
            let result = kmt(data)?;
            let native = word(data, 72);
            // Both output slots contain the same RM client. Never publish its
            // native name, including after a vendor-reported failure.
            let ok = succeeded(data, 68) && native != 0 && word(data, 56) == native;
            put(data, 56, 0);
            put(data, 72, 0);
            if ok {
                self.0.lock().unwrap().live.insert(
                    token,
                    Arc::new(Mutex::new(Client {
                        native,
                        objects: BTreeMap::from([(token, (token, ROOT))]),
                        gpus: Vec::new(),
                    })),
                );
                put(data, 56, token);
                put(data, 72, token);
            }
            return Ok(result);
        }

        let client = self.0.lock().unwrap().live.get(&id).cloned().ok_or(22u32)?;
        let mut client = client.lock().unwrap();
        let &(_, class) = client.objects.get(&parent).ok_or(22u32)?;
        let native = client.native;
        match op {
            ALLOC if data.len() >= 72 => {
                let size = word(data, 64);
                if data.len() != 72 + size as usize
                    || !zero(&data[68..])
                    || key == id
                    || key == native
                    || key == 0
                    || client.objects.contains_key(&key)
                    || !matches!(
                        (class, word(data, 60), size),
                        (ROOT, DEVICE, 56) | (DEVICE, SUBDEVICE, 4)
                    )
                {
                    return Err(1);
                }
            }
            FREE if data.len() == 64 && word(data, 60) == 0 => {
                if !client
                    .objects
                    .get(&key)
                    .is_some_and(|(owner, _)| *owner == parent)
                {
                    return Err(22);
                }
            }
            CONTROL
                if data.len() >= 68
                    && word(data, 64) == 0
                    && data.len() == 68 + word(data, 60) as usize
                    && client.control(class, key, &data[68..]) => {}
            _ => return Err(1),
        }

        // Only the outer client and references to that same root object need
        // translation. Child names belong to this private RM client.
        put(data, 48, native);
        if parent == id {
            put(data, 52, native);
        }
        if op == FREE && key == id {
            put(data, 56, native);
        }
        let result = kmt(data);
        put(data, 48, id);
        put(data, 52, parent);
        put(data, 56, key);
        let result = result?;
        match op {
            ALLOC if succeeded(data, 68) => {
                client.objects.insert(key, (parent, word(data, 60)));
            }
            FREE if succeeded(data, 60) => {
                if key == id {
                    client.objects.clear();
                    self.0.lock().unwrap().live.remove(&id);
                } else {
                    client
                        .objects
                        .retain(|&child, (owner, _)| child != key && *owner != key);
                }
            }
            CONTROL if key == 0x214 && succeeded(data, 64) => {
                // NV0000_CTRL_GPU_GET_PROBED_IDS_PARAMS starts with 32 IDs.
                client.gpus = data[68..196]
                    .chunks_exact(4)
                    .map(|b| word(b, 0))
                    .take_while(|v| *v != u32::MAX)
                    .collect();
            }
            CONTROL if key == 0x202 => {
                // NV0000_CTRL_GPU_GET_ID_INFO_PARAMS.szName is always NULL.
                data[84..92].fill(0);
            }
            _ => {}
        }
        Ok(result)
    }

    pub(crate) fn close(&mut self, mut release: impl FnMut(&mut [u8])) {
        // Includes process exit and cancelled user copyout. Free the root
        // (which owns its descendants) while the adapter is still open.
        for slot in self.0.get_mut().unwrap().live.values() {
            let native = slot.lock().unwrap().native;
            let mut data = [0; 64];
            for (at, value) in [
                (0, 0x4e564441),
                (4, 0x10002),
                (8, 64),
                (12, 0x4e562a2a),
                (16, FREE),
                (48, native),
                (52, native),
                (56, native),
            ] {
                put(&mut data, at, value);
            }
            release(&mut data);
        }
    }
}

impl Client {
    fn control(&self, class: u32, cmd: u32, body: &[u8]) -> bool {
        match (class, cmd, body.len()) {
            (ROOT, 0x214, 384) => zero(body),
            // PCI info, drain-state query, attach/wait and ID info. The
            // optional nested name pointer and all output fields start zero.
            (ROOT, 0x21b | 0x279, 12) | (ROOT, 0x289 | 0x290, 4) | (ROOT, 0x202, 40) => {
                self.gpus.contains(&word(body, 0)) && zero(&body[4..])
            }
            (ROOT, 0x215, 132) => {
                self.gpus.contains(&word(body, 0)) && word(body, 4) == u32::MAX && zero(&body[8..])
            }
            (ROOT, 0x216, 128) => {
                word(body, 0) == 0xffff && word(body, 4) == u32::MAX && zero(&body[8..])
            }
            (DEVICE, 0x800289, 8) => zero(body),
            (SUBDEVICE, 0x20800406, 264) => word(body, 0) == 0x501 && zero(&body[4..]),
            (SUBDEVICE, 0x2080014a, 268) => {
                word(body, 0) == 0 && matches!(word(body, 4), 0 | 2) && zero(&body[8..])
            }
            (SUBDEVICE, 0x20800110, 68) => zero(body),
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet(len: usize, op: u32, args: &[u32]) -> Vec<u8> {
        let mut data = vec![0; len];
        for (at, word) in [
            (0, 0x4e564441),
            (4, 0x10002),
            (8, len as u32),
            (12, 0x4e562a2a),
            (16, op),
        ] {
            put(&mut data, at, word);
        }
        for (i, word) in args.iter().enumerate() {
            put(&mut data, 48 + 4 * i, *word);
        }
        data
    }
    fn success(bytes: &mut [u8]) -> Result<u32> {
        put(bytes, 20, 1);
        put(bytes, 44, 1);
        Ok(0)
    }
    fn open(clients: &Clients, native: u32) -> u32 {
        let mut data = packet(76, ALLOC, &[0, 0, 0, ROOT, 4]);
        clients
            .request(&mut data, |data| {
                put(data, 56, native);
                put(data, 72, native);
                success(data)
            })
            .unwrap();
        assert_eq!(word(&data, 56), word(&data, 72));
        assert_ne!(word(&data, 56), native);
        word(&data, 56)
    }
    #[test]
    fn client_translation_is_scoped_and_orphans_are_freed_before_adapter_close() {
        let mut clients = Clients::default();
        let first = open(&clients, 0xc1001010);
        let second = open(&clients, 0xc1002222);
        let object = 0xa55a0010;
        let mut device = packet(128, ALLOC, &[first, first, object, DEVICE, 56]);
        clients
            .request(&mut device, |bytes| {
                assert_eq!(word(bytes, 48), 0xc1001010);
                assert_eq!(word(bytes, 52), 0xc1001010);
                success(bytes)
            })
            .unwrap();
        assert_eq!(word(&device, 48), first);
        assert_eq!(word(&device, 52), first);
        let mut wrong = packet(76, CONTROL, &[second, object, 0x800289, 8]);
        assert_eq!(clients.request(&mut wrong, |_| unreachable!()), Err(22));
        let mut destroy = packet(64, FREE, &[first, first, first]);
        clients
            .request(&mut destroy, |bytes| {
                assert_eq!(word(bytes, 56), 0xc1001010);
                success(bytes)
            })
            .unwrap();
        let mut stale = packet(76, CONTROL, &[first, object, 0x800289, 8]);
        assert_eq!(clients.request(&mut stale, |_| unreachable!()), Err(22));
        let mut freed = Vec::new();
        clients.close(|bytes| freed.push(word(bytes, 56)));
        assert_eq!(freed, [0xc1002222]);
    }

    #[test]
    fn control_accepts_only_probed_ids_and_never_translates_a_name_pointer() {
        let clients = Clients::default();
        let id = open(&clients, 0xc1001212);
        let info = || packet(108, CONTROL, &[id, id, 0x202, 40, 0, 0x100]);
        assert_eq!(clients.request(&mut info(), |_| unreachable!()), Err(1));
        let mut probe = packet(452, CONTROL, &[id, id, 0x214, 384]);
        clients
            .request(&mut probe, |bytes| {
                put(bytes, 68, 0x100);
                put(bytes, 72, u32::MAX);
                success(bytes)
            })
            .unwrap();
        for (i, v) in [
            (56, 0x203),
            (60, 48),
            (68, 0x101),
            (84, 0x1000),
            (88, 0x1234),
        ] {
            let mut altered = info();
            put(&mut altered, i, v);
            assert_eq!(clients.request(&mut altered, |_| unreachable!()), Err(1));
        }
        let mut valid = info();
        clients
            .request(&mut valid, |bytes| {
                assert!(zero(&bytes[84..92]));
                put(bytes, 84, 0x1234);
                success(bytes)
            })
            .unwrap();
        assert!(zero(&valid[84..92]));
    }
}
