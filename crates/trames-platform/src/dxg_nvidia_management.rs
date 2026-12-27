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
const DISPLAY: u32 = 0x73;
const DEVICE: u32 = 0x80;
const SUBDEVICE: u32 = 0x2080;
const USER_SHARED_DATA: u32 = 0xde;
const BINAPI: u32 = 0x2081;
const INFOROM: u32 = 0x90e7;
const GET_CLASSES: u32 = 0x800292;
const GET_HEADS: u32 = 0x730102;
const GET_OUTPUTS: u32 = 0x730107;
const GET_THERM_CHANNELS: u32 = 0x2080852a;
const GET_FANS: u32 = 0x2080852e;
const GET_CLOCK_EVENTS: u32 = 0x2080a080;
const GET_POWER_CHANNELS: u32 = 0x2080a612;

#[derive(Default)]
pub(crate) struct Clients(Mutex<Registry>);
#[derive(Default)]
struct Registry {
    next: u32,
    live: BTreeMap<u32, Arc<Mutex<Client>>>,
}
#[derive(Clone, Copy, Default)]
struct Object {
    owner: u32,
    class: u32,
    fan_mask: u32,
    channel_mask: u32,
    clock_event_mask: u32,
    power_mask: u32,
    display_heads: u32,
    output_mask: u32,
    has_inforom: bool,
}
impl Object {
    fn new(owner: u32, class: u32) -> Self {
        Self {
            owner,
            class,
            ..Self::default()
        }
    }

    // Discovery belongs to the queried RM object. A failed refresh, including
    // a vendor error inside a successful KMT call, invalidates the old result.
    fn refreshed(mut self, cmd: u32, body: &[u8], ok: bool) -> Option<Self> {
        let discovered = |at| if ok { word(body, at) } else { 0 };
        match cmd {
            GET_HEADS => self.display_heads = discovered(8),
            GET_OUTPUTS => self.output_mask = discovered(4),
            GET_FANS => self.fan_mask = discovered(4),
            GET_THERM_CHANNELS => self.channel_mask = discovered(4),
            GET_CLOCK_EVENTS => self.clock_event_mask = discovered(4),
            GET_POWER_CHANNELS => self.power_mask = discovered(8),
            GET_CLASSES => {
                let n = discovered(0) as usize;
                self.has_inforom = n <= (body.len() - 4) / 4
                    && body[4..]
                        .chunks_exact(4)
                        .take(n)
                        .any(|v| word(v, 0) == INFOROM);
            }
            _ => return None,
        }
        Some(self)
    }
}
struct Client {
    native: u32,
    // Child handles and discovered sensors are local to one RM client.
    objects: BTreeMap<u32, Object>,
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
                        objects: BTreeMap::from([(token, Object::new(token, ROOT))]),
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
        let &object = client.objects.get(&parent).ok_or(22u32)?;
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
                        (object.class, word(data, 60), size),
                        (ROOT, DEVICE, 56)
                            | (DEVICE, SUBDEVICE, 4)
                            | (DEVICE, DISPLAY, 0)
                            | (SUBDEVICE, USER_SHARED_DATA, 8)
                            | (SUBDEVICE, BINAPI, 4)
                            | (SUBDEVICE, INFOROM, 0)
                    )
                    || (word(data, 60) == INFOROM
                        && !client
                            .objects
                            .get(&object.owner)
                            .is_some_and(|gpu| gpu.has_inforom))
                {
                    return Err(1);
                }
            }
            FREE if data.len() == 64 && word(data, 60) == 0 => {
                if !client
                    .objects
                    .get(&key)
                    .is_some_and(|child| child.owner == parent)
                {
                    return Err(22);
                }
            }
            CONTROL
                if data.len() >= 68
                    && word(data, 64) == 0
                    && data.len() == 68 + word(data, 60) as usize
                    && client.control(object, key, &mut data[68..]) => {}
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
        if op == CONTROL {
            let ok = result.is_ok() && succeeded(data, 64);
            if let Some(updated) = object.refreshed(key, &data[68..], ok) {
                client.objects.insert(parent, updated);
            }
        }
        let result = result?;
        match op {
            ALLOC if succeeded(data, 68) => {
                client
                    .objects
                    .insert(key, Object::new(parent, word(data, 60)));
            }
            FREE if succeeded(data, 60) => {
                if key == id {
                    client.objects.clear();
                    self.0.lock().unwrap().live.remove(&id);
                } else {
                    client.remove_tree(key);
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
    fn remove_tree(&mut self, key: u32) {
        // An RM free also destroys nested descendants. Walk the intact
        // parent links before removing any name. ALLOC only admits a tree
        // of root -> device -> subdevice -> leaf.
        let dead: Vec<_> = self
            .objects
            .keys()
            .copied()
            .filter(|&child| {
                let mut current = child;
                while current != key {
                    let owner = self.objects[&current].owner;
                    if owner == current {
                        return false;
                    }
                    current = owner;
                }
                true
            })
            .collect();
        for id in dead {
            self.objects.remove(&id);
        }
    }

    fn control(&self, object: Object, cmd: u32, body: &mut [u8]) -> bool {
        match (object.class, cmd, body.len()) {
            (ROOT, 0x214, 384) => zero(body),
            // PCI info, drain-state query, attach/wait and ID info. The
            // optional nested name pointer and all output fields start zero.
            // GPUACCT_GET_ACCOUNTING_STATE (0xb02) requires pid == 0.
            // Neither process lists nor per-process records are exposed.
            (ROOT, 0x21b | 0x279 | 0xb02, 12) | (ROOT, 0x289 | 0x290, 4) | (ROOT, 0x202, 40) => {
                self.gpus.contains(&word(body, 0)) && zero(&body[4..])
            }
            (ROOT, 0x215, 132) => {
                self.gpus.contains(&word(body, 0)) && word(body, 4) == u32::MAX && zero(&body[8..])
            }
            (ROOT, 0x216, 128) => {
                word(body, 0) == 0xffff && word(body, 4) == u32::MAX && zero(&body[8..])
            }
            (DEVICE, 0x800289, 8)
            | (DEVICE, 0x80028e, 1)
            | (DEVICE, GET_CLASSES, 804)
            | (DEVICE, 0x800294, 4)
            // InfoROM can report only its most recent BBX flush time.
            | (INFOROM, 0x90e70113, 16)
            | (BINAPI, 0x20810108, 992) => zero(body),
            (DISPLAY, GET_HEADS | GET_OUTPUTS, 12) => zero(body),
            (DISPLAY, 0x730108, 16) => {
                let mask = word(body, 8);
                zero(&body[..8]) && mask != 0 && mask & !object.output_mask == 0 && zero(&body[12..])
            }
            // GET_ACTIVE uses a zero-based head index. NVML walks past
            // the first head when that output is inactive.
            (DISPLAY, 0x73010c, 16) => {
                word(body, 0) == 0
                    && word(body, 4) < object.display_heads
                    && word(body, 8) == 1
                    && zero(&body[12..])
            }
            (SUBDEVICE, 0x2080014b, 5) => {
                matches!(&body[..3], b"OBD" | b"PWR" | b"CFG" | b"EEN" | b"PBL") && zero(&body[3..])
            }
            (SUBDEVICE, 0x20800157, 0) | (SUBDEVICE, 0x20801357, 4) => zero(body),
            // GET_INFO_V2: the driver's two-word board identifier or a
            // single GPU_LOCAL_EGM_CAPABILITY selector, never EGM addresses.
            (SUBDEVICE, 0x20800102, 580) => {
                match (word(body, 0), word(body, 4)) {
                    (1, 0x3a) => zero(&body[8..]),
                    (2, 0x23) => word(body, 8) == 0 && word(body, 12) == 0x24 && zero(&body[16..]),
                    _ => false,
                }
            }
            (SUBDEVICE, 0x20800406, 264) => word(body, 0) == 0x501 && zero(&body[4..]),
            (SUBDEVICE, 0x2080014a, 268) => {
                word(body, 0) == 0 && matches!(word(body, 4), 0 | 2) && zero(&body[8..])
            }
            // Read-only NVML telemetry as issued by the Linux 610.88 library.
            // Only fixed inline layouts and specific counter selectors. No
            // mappings of USER_SHARED_DATA and no setters or process queries.
            (SUBDEVICE, 0x20800110, 68)
            | (SUBDEVICE, 0x2080013f, 136)
            | (SUBDEVICE, 0x20800156 | 0x208001a4, 16)
            | (SUBDEVICE, 0x208001a3, 56)
            | (SUBDEVICE, 0x20803083, 39)
            | (SUBDEVICE, 0x20803601, 72)
            | (SUBDEVICE, 0x20800131 | 0x208001b2 | 0x20802068, 4)
            // Aggregate encoder and frame-capture statistics only.
            | (SUBDEVICE, 0x2080016d | 0x2080017b, 12)
            // ECC counters, repair status and the inline retired VRAM list.
            | (SUBDEVICE, 0x20803400, 96)
            | (SUBDEVICE, 0x20803401, 40)
            | (SUBDEVICE, 0x20803404, 2)
            | (SUBDEVICE, 0x20801322, 2056)
            // NVML queries these even on hardware without the feature.
            // Preserve the RM result (including NV_ERR_NOT_SUPPORTED).
            | (SUBDEVICE, 0x2080012f, 1664)
            | (SUBDEVICE, 0x20809038, 4)
            | (SUBDEVICE, 0x2080a63c, 28)
            | (SUBDEVICE, 0x2080a0f2, 96)
            | (SUBDEVICE, 0x20801830, 4)
            // Remapped rows (8-byte header + 512 inline entries) and histogram.
            | (SUBDEVICE, 0x20801344, 6152)
            | (SUBDEVICE, 0x20801347, 20)
            // Supported clock tables and clock event metadata.
            | (SUBDEVICE, 0x2080a0a7, 17676)
            | (SUBDEVICE, 0x2080a0a4, 67396)
            | (SUBDEVICE, 0x2080a06e | 0x2080a014, 12)
            | (SUBDEVICE, 0x20809019, 12336)
            | (SUBDEVICE, 0x2080901a, 2052)
            | (SUBDEVICE, 0x208090b0, 1056)
            | (SUBDEVICE, GET_CLOCK_EVENTS, 52)
            | (SUBDEVICE, 0x20809009, 8)
            // Thermal channels, limits and cooling policy tables.
            | (SUBDEVICE, GET_THERM_CHANNELS, 1784)
            | (SUBDEVICE, 0x20808536, 25552)
            | (SUBDEVICE, 0x2080853a, 15352)
            | (SUBDEVICE, 0x20808542, 504)
            | (SUBDEVICE, GET_FANS, 1432)
            | (SUBDEVICE, 0x2080a60b, 1928)
            | (SUBDEVICE, 0x2080a618, 20000)
            | (SUBDEVICE, GET_POWER_CHANNELS, 54352) => zero(body),
            // Only the replay and RX/TX counter sets used by NVML.
            (SUBDEVICE, 0x20801813, 76) => matches!(word(body, 0), 2 | 4) && zero(&body[4..]),
            (SUBDEVICE, 0x20801819, 32) => matches!(word(body, 0), 1 | 2) && zero(&body[4..]),
            (SUBDEVICE, 0x20801829, 12) => word(body, 0) == 1 && zero(&body[4..]),
            (SUBDEVICE, 0x20802087, 12) => matches!(word(body, 0), 1..=4) && zero(&body[4..]),
            // GPUMON utilization samples V2 embeds a ring after its 16-byte
            // header. V1 takes a pointer and must never be forwarded here.
            (SUBDEVICE, 0x20802096, 55888) => {
                word(body, 0) == 2
                    && word(body, 4) as usize == body.len() - 16
                    && zero(&body[8..])
            }
            (SUBDEVICE, 0x20809040, 4808) => word(body, 0) == 3 && zero(&body[4..]),
            (SUBDEVICE, 0x2080a079, 83972) => {
                word(body, 0) == 1 && word(body, 4) == 0x2a && zero(&body[8..])
            }
            (SUBDEVICE, 0x20808546, 24) => {
                // NVML reuses the previous result while walking limit IDs.
                if !(9..=0x15).contains(&word(body, 0)) {
                    return false;
                }
                body[4..].fill(0);
                true
            }
            (SUBDEVICE, 0x20809064, 520) => {
                word(body, 0) == 0
                    && word(body, 4) == 1
                    && matches!(word(body, 8), 1 | 4 | 8)
                    && zero(&body[12..])
            }
            (SUBDEVICE, 0x2080a097, 1168) => {
                word(body, 0) == 2
                    && word(body, 4) == 1
                    && zero(&body[8..20])
                    && word(body, 20) == 16
                    && zero(&body[24..])
            }
            (SUBDEVICE, 0x2080852f, 844) => masked_output(body, 4, object.fan_mask),
            (SUBDEVICE, 0x2080852c, 1440) => masked_output(body, 8, object.channel_mask),
            (SUBDEVICE, 0x2080a081, 1872) => masked_output(body, 12, object.clock_event_mask),
            (SUBDEVICE, 0x2080a613, 79936) => masked_output(body, 4, object.power_mask),
            (SUBDEVICE, 0x2080a61a, 13840) => {
                zero(&body[..16]) && word(body, 16) == 4 && zero(&body[20..])
            }
            (SUBDEVICE, 0x2080a637, 96024) => {
                zero(&body[..20]) && word(body, 20) == 1 && zero(&body[24..])
            }
            (SUBDEVICE, 0x2080a61d, 12) => word(body, 0) == 0xfe01 && zero(&body[4..]),
            (SUBDEVICE, 0x2080a61f, 8) => word(body, 0) == 1 && zero(&body[4..]),
            _ => false,
        }
    }
}

// Only the discovered mask is input. NVML may leave stale result data
// elsewhere in this inline buffer. The driver returns the complete array.
fn masked_output(body: &mut [u8], at: usize, available: u32) -> bool {
    let mask = word(body, at);
    if mask == 0 || mask & !available != 0 {
        return false;
    }
    body.fill(0);
    put(body, at, mask);
    true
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
    fn telemetry_is_scoped_to_the_subdevice_and_removed_with_its_ancestors() {
        let clients = Clients::default();
        let id = open(&clients, 0xc1001212);
        let device = 10;
        let sub = 11;
        let leaf = 12;
        let shared = 13;
        let allocate = |parent, key, class, size| {
            packet(72 + size as usize, ALLOC, &[id, parent, key, class, size])
        };
        for (parent, key, class, size) in [
            (id, device, DEVICE, 56),
            (device, sub, SUBDEVICE, 4),
            (sub, leaf, BINAPI, 4),
            (sub, shared, USER_SHARED_DATA, 8),
        ] {
            clients
                .request(&mut allocate(parent, key, class, size), success)
                .unwrap();
        }
        let mut wrong = allocate(device, 20, BINAPI, 4);
        assert_eq!(clients.request(&mut wrong, |_| unreachable!()), Err(1));
        let mut bad = allocate(sub, 20, USER_SHARED_DATA, 8);
        put(&mut bad, 76, 1);
        assert_eq!(clients.request(&mut bad, |_| unreachable!()), Err(1));
        let query = |object| packet(1060, CONTROL, &[id, object, 0x20810108, 992]);
        for other in [id, device, sub, shared] {
            assert_eq!(
                clients.request(&mut query(other), |_| unreachable!()),
                Err(1)
            );
        }
        clients.request(&mut query(leaf), success).unwrap();
        let mut free = packet(64, FREE, &[id, id, device]);
        clients.request(&mut free, success).unwrap();
        for old in [device, sub, leaf, shared] {
            assert_eq!(
                clients.request(&mut query(old), |_| unreachable!()),
                Err(22)
            );
        }
        clients
            .request(&mut allocate(id, leaf, DEVICE, 56), success)
            .unwrap();
    }

    #[test]
    fn inforom_reads_require_the_parent_devices_advertised_class() {
        let clients = Clients::default();
        let id = open(&clients, 0xc1000002);
        let create = |parent, key, class, size| {
            packet(72 + size as usize, ALLOC, &[id, parent, key, class, size])
        };
        for dev in [10, 20] {
            clients
                .request(&mut create(id, dev, DEVICE, 56), success)
                .unwrap();
            clients
                .request(&mut create(dev, dev + 1, SUBDEVICE, 4), success)
                .unwrap();
        }
        let discover = |count| {
            let mut list = packet(872, CONTROL, &[id, 10, GET_CLASSES, 804]);
            clients
                .request(&mut list, |p| {
                    put(p, 68, count);
                    put(p, 76, INFOROM);
                    success(p)
                })
                .unwrap();
        };
        let rejected = |parent| {
            let mut child = create(parent, 12, INFOROM, 0);
            assert_eq!(clients.request(&mut child, |_| unreachable!()), Err(1));
        };
        rejected(11);
        for count in [1, 201, u32::MAX] {
            discover(count);
            rejected(11);
        }
        discover(2);
        rejected(10);
        rejected(21);
        clients
            .request(&mut create(11, 12, INFOROM, 0), success)
            .unwrap();
        let read = |key| packet(84, CONTROL, &[id, key, 0x90e70113, 16]);
        assert_eq!(clients.request(&mut read(11), |_| unreachable!()), Err(1));
        let mut query = read(12);
        clients
            .request(&mut query, |p| {
                // Preserve the actual vendor status, e.g. an unavailable flush time.
                put(p, 64, 0x56);
                success(p)
            })
            .unwrap();
        assert_eq!(word(&query, 64), 0x56);
        clients
            .request(&mut packet(64, FREE, &[id, 10, 11]), success)
            .unwrap();
        assert_eq!(clients.request(&mut read(12), |_| unreachable!()), Err(22));
    }

    #[test]
    fn sensor_and_clock_masks_are_per_object_and_expire_when_refresh_fails() {
        let clients = Clients::default();
        let id = open(&clients, 0xc1000003);
        clients
            .request(&mut packet(128, ALLOC, &[id, id, 10, DEVICE, 56]), success)
            .unwrap();
        for key in [11, 12] {
            clients
                .request(
                    &mut packet(76, ALLOC, &[id, 10, key, SUBDEVICE, 4]),
                    success,
                )
                .unwrap();
        }
        for (kind, size, discovered_at, query, len, offset) in [
            (GET_THERM_CHANNELS, 1784, 4, 0x2080852c, 1440, 8),
            (GET_CLOCK_EVENTS, 52, 4, 0x2080a081, 1872, 12),
            (GET_POWER_CHANNELS, 54352, 8, 0x2080a613, 79936, 4),
            (GET_FANS, 1432, 4, 0x2080852f, 844, 4),
        ] {
            let discover = || packet(68 + size as usize, CONTROL, &[id, 11, kind, size]);
            let data = |key, mask| {
                let mut p = packet(68 + len as usize, CONTROL, &[id, key, query, len]);
                p[68..].fill(0xcd);
                put(&mut p, 68 + offset, mask);
                p
            };
            let denied = |key, mask| {
                assert_eq!(
                    clients.request(&mut data(key, mask), |_| unreachable!()),
                    Err(1)
                )
            };
            denied(11, 1);
            clients
                .request(&mut discover(), |p| {
                    put(p, 68 + discovered_at, 5);
                    success(p)
                })
                .unwrap();
            denied(12, 1);
            denied(11, 0);
            denied(11, 3);
            let mut payload = data(11, 4);
            clients
                .request(&mut payload, |p| {
                    assert_eq!(word(p, 68 + offset), 4);
                    assert!(zero(&p[68..68 + offset]) && zero(&p[72 + offset..]));
                    p[68..].fill(0xad);
                    success(p)
                })
                .unwrap();
            assert!(payload[68..].iter().all(|v| *v == 0xad));
            clients
                .request(&mut discover(), |p| {
                    put(p, 68 + discovered_at, u32::MAX);
                    put(p, 64, 0x56);
                    success(p)
                })
                .unwrap();
            denied(11, 4);
        }
    }

    #[test]
    fn display_queries_use_only_the_current_objects_discovered_heads() {
        let clients = Clients::default();
        let id = open(&clients, 0xc1001000);
        let device = 8;
        let display = 9;
        let mut gpu = packet(128, ALLOC, &[id, id, device, DEVICE, 56]);
        clients.request(&mut gpu, success).unwrap();
        for key in [display, display + 1] {
            let mut child = packet(72, ALLOC, &[id, device, key, DISPLAY, 0]);
            clients.request(&mut child, success).unwrap();
        }
        let discover = || packet(80, CONTROL, &[id, display, 0x730102, 12]);
        let active = |key, head| packet(84, CONTROL, &[id, key, 0x73010c, 16, 0, 0, head, 1]);
        let rejected = |mut query: Vec<u8>| {
            assert_eq!(clients.request(&mut query, |_| unreachable!()), Err(1));
        };
        rejected(active(display, 0));
        clients
            .request(&mut discover(), |bytes| {
                put(bytes, 76, 4);
                success(bytes)
            })
            .unwrap();
        for i in 0..4 {
            clients.request(&mut active(display, i), success).unwrap();
        }
        rejected(active(display, 4));
        rejected(active(display, u32::MAX));
        rejected(active(display + 1, 0));
        for at in [68, 76, 80] {
            let mut query = active(display, 1);
            put(&mut query, at, 7);
            rejected(query);
        }
        assert_eq!(clients.request(&mut discover(), |_| Err(5)), Err(5));
        rejected(active(display, 0));
        let outputs = || packet(80, CONTROL, &[id, display, GET_OUTPUTS, 12]);
        let connected = |key, mask| packet(84, CONTROL, &[id, key, 0x730108, 16, 0, 0, 0, mask]);
        rejected(connected(display, 0x100));
        clients
            .request(&mut outputs(), |p| {
                put(p, 72, 0x7f00);
                success(p)
            })
            .unwrap();
        clients
            .request(&mut connected(display, 0x100), success)
            .unwrap();
        rejected(connected(display + 1, 0x100));
        rejected(connected(display, 0x8100));
        let mut forced = connected(display, 0x7f00);
        put(&mut forced, 72, 1);
        rejected(forced);
        assert_eq!(clients.request(&mut outputs(), |_| Err(5)), Err(5));
        rejected(connected(display, 0x100));
    }

    #[test]
    fn telemetry_validates_inline_queries_and_rebuilds_fan_output_storage() {
        let client = Client {
            native: 1,
            objects: BTreeMap::new(),
            gpus: vec![],
        };
        let mut subdevice = Object::new(2, SUBDEVICE);
        let device = Object::new(1, DEVICE);
        for (cmd, size, selectors) in [
            (0x20800131, 4, &[][..]),
            (0x20800102, 580, &[(0, 1), (4, 0x3a)]),
            (0x20800102, 580, &[(0, 2), (4, 0x23), (12, 0x24)]),
            (0x2080013f, 136, &[]),
            (0x20800156, 16, &[]),
            (0x208001a4, 16, &[]),
            (0x208001a3, 56, &[]),
            (0x20803083, 39, &[]),
            (0x20803601, 72, &[]),
            (0x2080016d, 12, &[]),
            (0x2080017b, 12, &[]),
            (0x20803400, 96, &[]),
            (0x20803401, 40, &[]),
            (0x20803404, 2, &[]),
            (0x2080012f, 1664, &[]),
            (0x20809038, 4, &[]),
            (0x2080a63c, 28, &[]),
            (0x2080a0f2, 96, &[]),
            (0x20801830, 4, &[]),
            (0x20801322, 2056, &[]),
            (0x20801813, 76, &[(0, 2)]),
            (0x20801819, 32, &[(0, 1)]),
            (0x20801829, 12, &[(0, 1)]),
            (0x20802087, 12, &[(0, 4)]),
            (0x20802096, 55888, &[(0, 2), (4, 55872)]),
            (0x20809040, 4808, &[(0, 3)]),
            (0x2080a0a4, 67396, &[]),
            (0x2080a60b, 1928, &[]),
            (0x2080a61a, 13840, &[(16, 4)]),
            (0x208001b2, 4, &[]),
            (0x20801344, 6152, &[]),
            (0x20801347, 20, &[]),
            (0x2080a0a7, 17676, &[]),
            (0x2080a06e, 12, &[]),
            (0x2080a014, 12, &[]),
            (0x20809019, 12336, &[]),
            (0x2080901a, 2052, &[]),
            (0x208090b0, 1056, &[]),
            (GET_CLOCK_EVENTS, 52, &[]),
            (0x2080a079, 83972, &[(0, 1), (4, 0x2a)]),
            (GET_THERM_CHANNELS, 1784, &[]),
            (0x20808536, 25552, &[]),
            (0x2080853a, 15352, &[]),
            (0x20808542, 504, &[]),
            (0x20802068, 4, &[]),
            (0x20809009, 8, &[]),
            (0x2080852e, 1432, &[]),
            (0x2080a618, 20000, &[]),
            (0x2080a612, 54352, &[]),
            (0x20809064, 520, &[(4, 1), (8, 4)]),
            (0x2080a097, 1168, &[(0, 2), (4, 1), (20, 16)]),
            (0x2080a637, 96024, &[(20, 1)]),
            (0x2080a61d, 12, &[(0, 0xfe01)]),
            (0x2080a61f, 8, &[(0, 1)]),
        ] {
            let mut body = vec![0; size];
            for &(at, value) in selectors {
                put(&mut body, at, value);
            }
            assert!(client.control(subdevice, cmd, &mut body));
            assert!(!client.control(device, cmd, &mut body));
            assert!(!client.control(subdevice, cmd, &mut body[..size - 1]));
            assert!(!client.control(subdevice, 0x7000208, &mut body));
            for &(at, value) in selectors {
                put(&mut body, at, u32::MAX);
                assert!(!client.control(subdevice, cmd, &mut body));
                put(&mut body, at, value);
            }
            body[size - 1] = 1;
            assert!(!client.control(subdevice, cmd, &mut body));
        }
        // Similar selectors for clearing counters, changing state, returning
        // process details or ECC injection must never reach the host.
        for (cmd, size) in [
            (0x20801814, 76),
            (0x20801820, 32),
            (0x2080016e, 12),
            (0x2080017c, 12),
            (0x20800130, 4),
            (0x20803403, 40),
        ] {
            assert!(!client.control(subdevice, cmd, &mut vec![0; size]));
        }
        for id in [8, 9, 0x15, 0x16, u32::MAX] {
            let mut limit = [0x5a; 24];
            put(&mut limit, 0, id);
            let accepted = client.control(subdevice, 0x20808546, &mut limit);
            assert_eq!(accepted, matches!(id, 9 | 0x15));
            if accepted {
                assert_eq!(word(&limit, 0), id);
                assert!(zero(&limit[4..]));
            }
        }
        let mut fan = [0xab; 844];
        put(&mut fan, 4, 3);
        assert!(!client.control(subdevice, 0x2080852f, &mut fan));
        subdevice.fan_mask = 3;
        assert!(client.control(subdevice, 0x2080852f, &mut fan));
        assert!(zero(&fan[..4]) && zero(&fan[8..]));
        assert_eq!(word(&fan, 4), 3);
        put(&mut fan, 4, 4);
        assert!(!client.control(subdevice, 0x2080852f, &mut fan));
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
        let account = |pid| packet(80, CONTROL, &[id, id, 0xb02, 12, 0, 0x100, pid]);
        clients.request(&mut account(0), success).unwrap();
        assert_eq!(clients.request(&mut account(9), |_| unreachable!()), Err(1));
        let mut list = packet(68 + 16012, CONTROL, &[id, id, 0xb04, 16012, 0, 0x100]);
        assert_eq!(clients.request(&mut list, |_| unreachable!()), Err(1));
    }
}
