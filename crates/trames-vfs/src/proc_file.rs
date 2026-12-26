// SPDX-License-Identifier: GPL-3.0-or-later
//! Accepted proc files retain original PID/mm resources, never a Files table.
//! Render from the opener’s namespace and a call-local observation, with the live reader for access checks.
use super::*;
use trames_shared::sync::Mutex;

pub(super) struct ProcFile {
    path: Vec<u8>,
    mount: Option<Arc<mounts::MountData>>,
    source: Arc<dyn ProcSource>,
    target: Option<Arc<dyn ProcTask>>,
    memory: Option<trames_memory::MemoryReport>,
    memory_target: trames_shared::Published<trames_memory::TransferTarget>,
    saved: Option<Vec<u8>>,
    map_root: Option<trames_memory::MappingRoot>,
    payload: Option<Payload>,
    readers: Mutex<Readers>,
    mapping_stream: Mutex<MappingStream>,
    renderer: Renderer,
}

// No open file table, task root, directory ownership or mutable render state.
// Only credentials used to display ids belong to the opener.
pub(super) struct Renderer {
    pub(super) pid: u32,
    pub(super) namespace: PidNamespace,
    pub(super) credentials: Credentials,
    pub(super) uts: UtsNamespace,
    pub(super) network: trames_net::Network,
    pub(super) cgroups: Arc<cgroup::Membership>,
    pub(super) cgroup_namespace: Arc<linux_namespace::CgroupNamespace>,
    pub(super) fs: FsHandle,
    pub(super) boot_id: Arc<trames_shared::Published<Result<Vec<u8>>>>,
    pub(super) video_device: Arc<core::sync::atomic::AtomicBool>,
    pub(super) memory_pressure:
        Arc<trames_shared::state::Slot<Option<Arc<trames_memory::MemoryPressure>>>>,
    pub(super) live: bool,
}

// The type-erased source preserves the existing ProcFile capability boundary;
// its original publication has no Files root. PID bindings and fdinfo retain
// only their existing weak task/open capabilities.
pub(super) struct PublishedGlobal(pub(super) Arc<MetadataCell<pseudo::PseudoFs>>);
impl ProcSource for PublishedGlobal {
    fn observe(&self, query: ProcQuery<'_>) -> RuntimeInfo {
        // Do not hold the original publication lock across provider callbacks.
        let source = self.0.borrow().source.clone();
        if let Some(source) = source.filter(|s| s.available(query.demand)) {
            source.observe(query)
        } else {
            self.0.borrow().runtime.clone()
        }
    }
}
#[derive(Clone, Copy)]
enum Payload {
    Memory,
    CommandLine,
    Environment,
}
#[derive(Default)]
struct Readers {
    memory: Option<trames_memory::MemoryReport>,
    pages: BTreeMap<u64, trames_memory::MemoryRead>,
}
#[derive(Default)]
struct MappingStream {
    pending: Option<Arc<trames_memory::SmapsRead>>,
    bytes: Option<Arc<[u8]>>,
}
pub(super) enum ProcRead {
    Complete(Result<Vec<u8>>),
    Waiting(Vec<ProcWait>),
}
#[derive(Clone)]
pub(super) enum ProcWait {
    Page(trames_memory::MemoryRead),
    Smaps(Arc<trames_memory::SmapsRead>),
}
impl ProcWait {
    pub fn ready(&self) -> bool {
        match self {
            Self::Page(p) => p.ready(),
            Self::Smaps(r) => r.result().is_some(),
        }
    }
    pub fn subscribe(&self, s: &Arc<IoSignal>) -> IoSubscription {
        match self {
            Self::Page(p) => p.subscribe(s),
            Self::Smaps(r) => r.subscribe(s),
        }
    }
}
pub(super) fn memory_path(path: &[u8]) -> bool {
    let Some(prefix) = path
        .strip_suffix(b"/mem")
        .and_then(|p| p.strip_prefix(b"/proc/"))
    else {
        return false;
    };
    let mut parts = prefix.split(|b| *b == b'/');
    parts.next().and_then(proc_task_id).is_some()
        && match parts.next() {
            None => true,
            Some(b"task") => {
                parts.next().and_then(proc_task_id).is_some() && parts.next().is_none()
            }
            _ => false,
        }
}
impl ProcFile {
    pub fn live_payload(&self) -> bool {
        self.payload.is_some() || self.is_smaps()
    }
    pub(super) fn is_memory(&self) -> bool {
        matches!(self.payload, Some(Payload::Memory))
    }
    pub(super) fn check_memory_open(&self, credentials: &Credentials, group: u32) -> Result<()> {
        let task = self.target.as_ref().ok_or(Errno(3))?;
        let memory = self.memory.as_ref().ok_or(Errno(3))?;
        if let Some(target) = task.open_memory(credentials, group, memory)? {
            let _ = self.memory_target.set(target);
        }
        Ok(())
    }
    pub(super) fn memory_target(&self) -> Option<trames_memory::TransferTarget> {
        self.memory_target.get().cloned()
    }
    pub(super) fn local_memory(&self, caller: &impl trames_memory::CpuMemory) -> bool {
        self.memory
            .as_ref()
            .is_some_and(|m| caller.proc_address_space() == Some(m.identity()))
    }
    pub(super) fn memory_alive(&self) -> bool {
        self.memory.as_ref().is_some_and(|m| m.alive())
    }
    fn is_smaps(&self) -> bool {
        self.path.ends_with(b"/smaps") || self.path.ends_with(b"/smaps_rollup")
    }
    fn read_smaps(&self, offset: u64, count: usize) -> ProcRead {
        let Some(mm) = self.memory.as_ref().filter(|m| m.alive()) else {
            return ProcRead::Complete(Ok(Vec::new()));
        };
        if count == 0 {
            return ProcRead::Complete(Ok(Vec::new()));
        }
        let mut stream = self.mapping_stream.lock().unwrap();
        if offset == 0 || stream.bytes.is_none() {
            let read = stream.pending.get_or_insert_with(|| {
                mm.request_smaps_at_root(
                    self.path.ends_with(b"/smaps_rollup"),
                    self.map_root.clone(),
                )
            });
            let Some(result) = read.result().cloned() else {
                return ProcRead::Waiting(vec![ProcWait::Smaps(read.clone())]);
            };
            stream.pending = None;
            match result {
                Ok(data) => stream.bytes = Some(data),
                Err(_) => return ProcRead::Complete(Err(Errno(5))),
            }
        }
        let data = stream.bytes.as_ref().expect("completed mapping statistics");
        let start = offset.min(data.len() as u64) as usize;
        ProcRead::Complete(Ok(
            data[start..data.len().min(start.saturating_add(count))].to_vec()
        ))
    }
    pub(super) fn write_local(
        &self,
        address: u64,
        bytes: &[u8],
        caller: &mut impl trames_memory::CpuMemory,
    ) -> Result<u64> {
        let mm = self.memory.as_ref().ok_or(Errno(3))?;
        if !mm.alive() || bytes.is_empty() {
            return Ok(0);
        }
        if caller.proc_address_space() != Some(mm.identity()) {
            return Err(Errno(95));
        }
        let mut done = 0;
        while done < bytes.len() {
            let at = address + done as u64;
            let end = bytes
                .len()
                .min(done + (trames_memory::PAGE_SIZE - at % trames_memory::PAGE_SIZE) as usize);
            if at >= 1 << 56 || caller.write(at, &bytes[done..end]).is_err() {
                return if done == 0 {
                    Err(Errno(5))
                } else {
                    Ok(done as u64)
                };
            }
            done = end;
        }
        Ok(done as u64)
    }
    fn payload_memory(&self) -> Result<Option<trames_memory::MemoryReport>> {
        match self.payload {
            Some(Payload::Environment | Payload::Memory) => Ok(self.memory.clone()),
            Some(Payload::CommandLine) => {
                let target = self.target.as_ref().unwrap();
                if !target.present() {
                    return Err(Errno(3));
                }
                Ok(target.memory_report())
            }
            None => unreachable!("image payload only"),
        }
    }
    fn image_read(
        &self,
        memory: &trames_memory::MemoryReport,
        offset: u64,
        count: usize,
        read: impl FnMut(u64, &mut [u8]) -> Option<usize>,
    ) -> Option<Vec<u8>> {
        let image = || memory.image_ranges().map(crate::ProcImage);
        match self.payload.unwrap() {
            Payload::Memory => {
                // File offsets are untagged guest addresses. Bound work and page pins per read.
                if offset >= 1 << 56 {
                    Some(Vec::new())
                } else {
                    let remaining = (1u64 << 56) - offset;
                    crate::proc_image::read_range(
                        offset,
                        count.min(64 * 1024).min(remaining as usize),
                        read,
                    )
                }
            }
            Payload::CommandLine => image()?.command_line(offset, count, read),
            Payload::Environment => image()?.environment(offset, count, read),
        }
    }
    fn read_result(&self, bytes: Vec<u8>, count: usize) -> Result<Vec<u8>> {
        if self.is_memory()
            && count != 0
            && bytes.is_empty()
            && self.memory.as_ref().is_some_and(|mm| mm.alive())
        {
            return Err(Errno(5));
        }
        Ok(bytes)
    }
    pub fn read_local(
        &self,
        offset: u64,
        count: usize,
        caller: &impl trames_memory::CpuMemory,
    ) -> Option<Result<Vec<u8>>> {
        self.payload?;
        let memory = match self.payload_memory() {
            Ok(memory) => memory,
            Err(error) => return Some(Err(error)),
        };
        let Some(memory) = memory.filter(|m| m.alive()) else {
            return Some(Ok(Vec::new()));
        };
        if caller.proc_address_space() != Some(memory.identity()) {
            return None;
        }
        self.image_read(&memory, offset, count, |a, out| {
            crate::ProcImage::local_reader(caller, a, out)
        })
        .map(|bytes| self.read_result(bytes, count))
    }
    pub fn read_payload(&self, offset: u64, count: usize) -> ProcRead {
        if self.is_smaps() {
            return self.read_smaps(offset, count);
        }
        let memory = match self.payload_memory() {
            Ok(memory) => memory,
            Err(error) => return ProcRead::Complete(Err(error)),
        };
        let Some(memory) = memory.filter(|m| m.alive()) else {
            return ProcRead::Complete(Ok(Vec::new()));
        };
        let mut readers = self.readers.lock().unwrap();
        if readers
            .memory
            .as_ref()
            .is_none_or(|old| !old.same_resource(&memory))
        {
            readers.pages.clear();
            readers.memory = Some(memory.clone());
        }
        if self.is_memory() {
            // Keep outstanding leases across a retry, without pinning every page ever visited.
            readers.pages.retain(|base, _| {
                *base >= offset & !(trames_memory::PAGE_SIZE - 1)
                    && *base < offset.saturating_add(count.min(64 * 1024) as u64)
            });
        }
        let mut missing = Vec::new();
        let bytes = self.image_read(&memory, offset, count, |address, out| {
            let base = address & !(trames_memory::PAGE_SIZE - 1);
            let page = match readers.pages.entry(base) {
                alloc::collections::btree_map::Entry::Occupied(page) => page.into_mut(),
                alloc::collections::btree_map::Entry::Vacant(page) => {
                    page.insert(memory.prepare_read_page(base)?)
                }
            };
            match page.try_read_chunk(address, out) {
                Some(Ok(n)) => Some(n),
                Some(Err(_)) => Some(0),
                None => {
                    // Discover the rest of this read's pages in the same pass.
                    // These placeholder bytes are preparation advice only: the
                    // entire owned result is discarded before any output/f_pos.
                    missing.push(page.clone());
                    out.fill(0);
                    Some(out.len())
                }
            }
        });
        if !missing.is_empty() {
            memory.request_reads(&missing);
            return ProcRead::Waiting(missing.into_iter().map(ProcWait::Page).collect());
        }
        ProcRead::Complete(self.read_result(bytes.unwrap_or_default(), count))
    }
    pub fn read(&self, offset: u64, count: usize, caller: &Vfs) -> Result<Vec<u8>> {
        if count == 0 {
            return Ok(Vec::new());
        }
        if self.live_payload() {
            return match self.read_payload(offset, count) {
                ProcRead::Complete(result) => result,
                ProcRead::Waiting(_) => Err(Errno(11)),
            };
        }
        // maps is a byte stream. Re-rendering at each byte offset can splice
        // different layouts in the middle of a line when another thread maps
        // or unmaps memory. Keep one image until the reader starts at zero.
        if self.path.ends_with(b"/maps") {
            let mut stream = self.mapping_stream.lock().unwrap();
            if offset == 0 || stream.bytes.is_none() {
                stream.bytes = Some(self.text(caller)?.into());
            }
            let text = stream.bytes.as_ref().unwrap();
            let start = offset.min(text.len() as u64) as usize;
            return Ok(text[start..text.len().min(start.saturating_add(count))].to_vec());
        }
        let text = self.text(caller)?;
        let start = offset.min(text.len() as u64) as usize;
        Ok(text[start..text.len().min(start.saturating_add(count))].to_vec())
    }
    fn text(&self, caller: &Vfs) -> Result<Vec<u8>> {
        if let Some(saved) = &self.saved {
            return Ok(saved.clone());
        }
        if self.memory.as_ref().is_some_and(|memory| !memory.alive()) {
            if self.target.as_ref().is_some_and(|task| !task.present()) {
                return Err(Errno(3));
            }
            return Ok(Vec::new());
        }
        let renderer = &self.renderer;
        let path = ResolvedPath {
            directory_inode: None,
            fuse_entry: None,
            indexed_position: None,
            #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
            host_position: None,
            retained_directory: None,
            proc_binding: None,
            key: self.path.clone(),
            mount: self
                .mount
                .as_ref()
                .map(|m| Mount::query_projection(m.clone(), &mut BTreeMap::new())),
        };
        if path.ends_with(b"/children") {
            use core::fmt::Write;
            let tids = self
                .target
                .as_ref()
                .and_then(|task| task.children(&renderer.namespace))
                .ok_or(Errno(3))?;
            let mut text = String::new();
            for tid in tids {
                write!(text, "{tid} ").unwrap();
            }
            return Ok(text.into_bytes());
        }
        let mut query = ProcQuery::new(
            &self.path,
            ProcRefresh::for_path(&self.path),
            &renderer.namespace,
            if self.target.is_some() && self.path.ends_with(b"/stat") {
                caller.pid
            } else {
                renderer.pid
            },
        );
        query.retained = self.target.as_ref();
        let mut runtime = self.source.observe(query);
        if self.target.as_ref().is_some_and(|target| {
            !runtime
                .processes
                .iter()
                .any(|task| task.identity == target.identity())
        }) {
            return Err(Errno(3));
        }
        if let Some(memory) = &self.memory {
            for task in &mut runtime.processes {
                if self
                    .target
                    .as_ref()
                    .is_some_and(|target| target.identity() == task.identity)
                {
                    task.maps = memory.maps_at_root(self.map_root.as_ref()).to_vec();
                }
            }
        }
        match caller.pseudo_content_for_reader(&path, Some((renderer, &runtime)))? {
            Some((Content::File(data), _)) => data.read_at(0, data.len() as usize),
            _ => Err(Errno(3)),
        }
    }
}
impl Vfs {
    pub(super) fn published_global(
        &self,
        path: &[u8],
    ) -> Option<Arc<MetadataCell<pseudo::PseudoFs>>> {
        if path != b"/sys" && !path.starts_with(b"/sys/") {
            let tail = path.strip_prefix(b"/proc")?;
            if !tail.is_empty() && !tail.starts_with(b"/") {
                return None;
            }
            let first = tail
                .strip_prefix(b"/")
                .unwrap_or(tail)
                .split(|&b| b == b'/')
                .next()
                .unwrap_or_default();
            if matches!(first, b"self" | b"thread-self")
                || first.first().is_some_and(u8::is_ascii_digit)
            {
                return None;
            }
        }
        self.pseudo.borrow().publication.clone()
    }
    pub(super) fn proc_runtime_file(&self, path: &ResolvedPath) -> Option<Arc<ProcFile>> {
        if matches!(
            path.key.as_slice(),
            b"/proc/pressure/memory" | b"/proc/zoneinfo" | b"/proc/vmstat"
        ) && self.memory_pressure().is_some()
        {
            return None;
        }
        if !self.uses_pseudo(path) || !self.pseudo_readonly(path) {
            return None;
        }
        let source = self.pseudo.borrow().source.clone();
        let demand = ProcRefresh::for_path(path);
        // Live guest bytes still require an actual read capability. Loaded
        // argv/environment metadata must never silently become their authority.
        if source.as_ref().is_some_and(|s| !s.available(demand)) {
            return None;
        }
        let parts: Vec<_> = path
            .strip_prefix(b"/proc/")
            .unwrap_or_default()
            .split(|b| *b == b'/')
            .collect();
        let local_pid = if parts.get(1) == Some(&b"task".as_slice()) {
            parts.get(2)
        } else {
            parts.first()
        }
        .and_then(|part| core::str::from_utf8(part).ok())
        .and_then(|part| part.parse::<u32>().ok());
        let target = match local_pid {
            Some(pid) => {
                let pid = self.proc_namespace(path).global(pid)?;
                Some(
                    path.proc_binding
                        .as_ref()
                        .and_then(|p| p.at(path, self.proc_namespace(path).id()))
                        .map(|p| p.target.clone())
                        .or_else(|| source.as_ref()?.task(pid))?,
                )
            }
            None => None,
        };
        // Published global proc/sys metadata already has an original shared
        // authority. It does not grant a guest-mm capability for numeric PID
        // files, cmdline, environment, maps or saved auxv.
        if source.is_none()
            && (local_pid.is_some()
                || demand.arguments()
                || demand.environment()
                || demand.mappings()
                || demand.auxiliary())
        {
            return None;
        }
        let payload = if memory_path(path) {
            Some(Payload::Memory)
        } else if demand.arguments() {
            Some(Payload::CommandLine)
        } else if demand.environment() {
            Some(Payload::Environment)
        } else {
            None
        };
        let smaps = path.ends_with(b"/smaps") || path.ends_with(b"/smaps_rollup");
        let memory = if smaps || demand.mappings() || payload.is_some() {
            let memory = target.as_ref()?.memory_report();
            if payload.is_some()
                && memory.as_ref().is_some_and(|m| {
                    (!matches!(payload, Some(Payload::Memory)) && m.image_ranges().is_none())
                        || !m.supports_reads()
                })
            {
                return None; // legacy synthetic fixtures without an actual image
            }
            if smaps && !memory.as_ref().is_some_and(|m| m.supports_reads()) {
                return None;
            }
            if smaps || demand.mappings() {
                Some(memory?)
            } else {
                memory
            }
        } else {
            None
        };
        let saved = if demand.auxiliary() {
            let mut query = ProcQuery::new(path, demand, self.proc_namespace(path), self.pid);
            query.retained = target.as_ref();
            Some(
                source
                    .as_ref()?
                    .observe(query)
                    .processes
                    .into_iter()
                    .find(|info| {
                        target
                            .as_ref()
                            .is_some_and(|task| task.identity() == info.identity)
                    })?
                    .auxiliary,
            )
        } else {
            None
        };
        let renderer = {
            let pseudo = self.pseudo.borrow();
            Renderer {
                pid: self.pid,
                namespace: self.proc_namespace(path).clone(),
                credentials: self.credentials.clone(),
                uts: self.uts.clone(),
                network: self.network.clone(),
                cgroups: self.cgroups.clone(),
                cgroup_namespace: self.cgroup_namespace.clone(),
                fs: self.fs.clone(),
                boot_id: pseudo.boot_id.clone(),
                video_device: pseudo.video_device.clone(),
                memory_pressure: pseudo.memory_pressure.clone(),
                live: source.is_some(),
            }
        };
        Some(Arc::new(ProcFile {
            path: path.key.clone(),
            mount: path.mount.as_ref().map(|m| m.shared.clone()),
            source: source.unwrap_or_else(|| {
                Arc::new(PublishedGlobal(
                    self.pseudo
                        .borrow()
                        .publication
                        .clone()
                        .unwrap_or_else(|| self.pseudo.clone()),
                ))
            }),
            target,
            // The proc directory can predate chroot. Capture the filesystem
            // view when opening the maps file through that directory.
            map_root: if (smaps || demand.mappings())
                && self.context.paths.borrow().root_node.is_some()
            {
                self.root_location().ok().and_then(|root| {
                    let original = root.mount?;
                    let (mount, path) = mounts::mapping_path(&original.shared, &root.key)
                        .unwrap_or((original.id, root.key));
                    (path != b"/").then(|| trames_memory::MappingRoot {
                        mount,
                        path: path.into(),
                    })
                })
            } else {
                None
            },
            memory,
            memory_target: Default::default(),
            saved,
            payload,
            mapping_stream: Default::default(),
            readers: Default::default(),
            renderer,
        }))
    }
}

#[cfg(test)]
mod published_tests {
    use super::*;
    use core::time::Duration;
    fn bytes(outcome: FileOutcome) -> Vec<u8> {
        let FileOutcome::Complete(reply) = outcome else {
            panic!("global metadata needs no owner/layout/byte wait")
        };
        reply.result.unwrap().into_bytes().expect("metadata bytes")
    }
    fn read(owner: &Vfs, file: FileTarget) -> Vec<u8> {
        bytes(
            FileWork::from_vfs(
                owner,
                file,
                FileCommand::Read {
                    count: 16384,
                    offset: Some(0),
                },
            )
            .run(),
        )
    }
    #[test]
    fn maps_chunks_keep_one_layout_and_rewind_observes_mapping_changes() {
        struct Task(trames_memory::MemoryReport);
        impl ProcTask for Task {
            fn identity(&self) -> u64 {
                1
            }
            fn pid(&self) -> u32 {
                1
            }
            fn observe(&self, _: ProcRefresh, _: Option<usize>) -> Option<ProcessInfo> {
                Some(ProcessInfo {
                    identity: 1,
                    pid: 1,
                    tgid: 1,
                    ..Default::default()
                })
            }
            fn memory_report(&self) -> Option<trames_memory::MemoryReport> {
                Some(self.0.clone())
            }
        }
        struct Source(Arc<Task>);
        impl ProcSource for Source {
            fn observe(&self, query: ProcQuery<'_>) -> RuntimeInfo {
                RuntimeInfo {
                    processes: self.0.observe(query.demand, None).into_iter().collect(),
                    ..Default::default()
                }
            }
            fn task(&self, pid: u32) -> Option<Arc<dyn ProcTask>> {
                (pid == 1).then(|| self.0.clone() as Arc<dyn ProcTask>)
            }
        }
        let mut memory = trames_memory::Memory::default();
        memory
            .map(0x20000, 4096, trames_memory::Permissions::RW)
            .unwrap();
        let mut owner = Vfs::default();
        owner.set_proc_source(Arc::new(Source(Arc::new(Task(memory.memory_report())))));
        let fd = owner.open_at(AT_FDCWD, b"/proc/1/maps", 0, 0).unwrap();
        let original = owner.pread(fd, 16384, 0).unwrap();
        assert!(!original.is_empty());
        let mut chunks = owner.pread(fd, 13, 0).unwrap();
        memory
            .map(0x10000, 4096, trames_memory::Permissions::R)
            .unwrap();
        memory.memory_report();
        chunks.extend(owner.pread(fd, 16384, 13).unwrap());
        assert_eq!(
            chunks, original,
            "mapping changes cannot splice a byte stream"
        );
        let refreshed = owner.pread(fd, 16384, 0).unwrap();
        assert_ne!(
            refreshed, original,
            "rewinding must observe the current layout"
        );
        assert!(String::from_utf8(refreshed)
            .unwrap()
            .contains("00010000-00011000"));
    }
    #[test]
    fn global_proc_text_keeps_read_access_and_rejects_writes_after_open() {
        let mut v = Vfs::default();
        v.set_runtime_info(
            1,
            RuntimeInfo {
                cpu_count: 2,
                cpu_counter_hz: 24_000_000,
                ..Default::default()
            },
        );
        for path in [
            b"/proc/cpuinfo".as_slice(),
            b"/proc/cmdline",
            b"/proc/filesystems",
        ] {
            let fd = v.open_at(AT_FDCWD, path, 2 | O_TRUNC, 0).unwrap();
            let bytes = v.pread(fd, 2048, 0).unwrap();
            assert!(!bytes.is_empty());
            if path == b"/proc/cpuinfo" {
                let bogomips = if cfg!(feature = "guest-amd64") {
                    "bogomips\t: 48.00"
                } else {
                    "BogoMIPS\t: 48.00"
                };
                assert_eq!(
                    core::str::from_utf8(&bytes)
                        .unwrap()
                        .matches(bogomips)
                        .count(),
                    2
                );
            }
            assert_eq!(v.pwrite(fd, b"x", 0), Err(Errno(5)));
            assert_eq!(v.pread(fd, 2048, 0).unwrap(), bytes);
            v.close(fd).unwrap();
        }
        assert_eq!(
            ProcRefresh::for_path(b"/proc/cmdline"),
            ProcRefresh::Independent
        );
        assert_eq!(
            ProcRefresh::for_path(b"/proc/1/cmdline"),
            ProcRefresh::Arguments
        );
    }
    #[test]
    fn all_published_global_metadata_uses_the_original_resource_on_source() {
        let mut owner = Vfs::default();
        owner.set_runtime_info(
            1,
            RuntimeInfo {
                cpu_count: 4,
                uptime: Duration::from_secs(123),
                memory_limit: 128 << 20,
                ..Default::default()
            },
        );
        let paths = owner.path_queries();
        for path in [
            b"/proc/version".as_slice(),
            b"/proc/cpuinfo",
            b"/proc/meminfo",
            b"/proc/uptime",
            b"/proc/stat",
            b"/sys/devices/system/cpu/online",
        ] {
            let solo = owner.open_at(AT_FDCWD, path, 0, 0).unwrap();
            let fd = paths
                .open_at_resolve(AT_FDCWD, path, 0, 0, 0, &DirectFiles::default())
                .expect("published global provider is retained")
                .unwrap();
            let target = owner
                .shared_files()
                .lookup(fd)
                .unwrap()
                .unwrap()
                .file_target()
                .expect("original metadata FileTarget");
            assert_eq!(
                read(&owner, target),
                owner.pread(solo, 16384, 0).unwrap(),
                "{}",
                String::from_utf8_lossy(path)
            );
            owner.close(fd).unwrap();
            owner.close(solo).unwrap();
        }
    }
    #[test]
    fn retained_global_file_observes_publication_and_live_provider_without_files_cycle() {
        struct Live(alloc::sync::Weak<MetadataCell<pseudo::PseudoFs>>);
        impl ProcSource for Live {
            fn observe(&self, _: ProcQuery<'_>) -> RuntimeInfo {
                // Provider callbacks can reenter the original publication.
                let _root = self.0.upgrade().unwrap().borrow().enabled;
                RuntimeInfo {
                    cpu_count: 9,
                    ..Default::default()
                }
            }
        }
        let mut owner = Vfs::default();
        owner.set_runtime_info(
            1,
            RuntimeInfo {
                cpu_count: 2,
                ..Default::default()
            },
        );
        let original = Arc::downgrade(&owner.pseudo);
        let paths = owner.path_queries();
        let fd = paths
            .open_at_resolve(
                AT_FDCWD,
                b"/sys/devices/system/cpu/online",
                0,
                0,
                0,
                &DirectFiles::default(),
            )
            .unwrap()
            .unwrap();
        let target = owner
            .shared_files()
            .lookup(fd)
            .unwrap()
            .unwrap()
            .file_target()
            .unwrap();
        assert_eq!(read(&owner, target.clone()), b"0-1\n");
        owner.set_runtime_info(
            1,
            RuntimeInfo {
                cpu_count: 6,
                ..Default::default()
            },
        );
        assert_eq!(read(&owner, target.clone()), b"0-5\n");
        owner.set_proc_source(Arc::new(Live(original.clone())));
        assert_eq!(read(&owner, target.clone()), b"0-8\n");
        let work = FileWork::from_vfs(
            &owner,
            target.clone(),
            FileCommand::Read {
                count: 64,
                offset: Some(0),
            },
        );
        owner.close(fd).unwrap();
        drop(paths);
        drop(owner);
        assert!(original.upgrade().is_some());
        assert_eq!(bytes(work.run()), b"0-8\n");
        drop(target);
        assert!(
            original.upgrade().is_none(),
            "last close must release the original publication"
        );
    }
    #[test]
    fn published_metadata_does_not_invent_live_pid_memory_or_override_explicit_exclusion() {
        struct Excluded;
        impl ProcSource for Excluded {
            fn available(&self, _: ProcRefresh) -> bool {
                false
            }
            fn observe(&self, _: ProcQuery<'_>) -> RuntimeInfo {
                panic!("unavailable original provider")
            }
        }
        let mut owner = Vfs::default();
        owner.set_runtime_info(
            1,
            RuntimeInfo {
                processes: vec![ProcessInfo {
                    pid: 1,
                    tgid: 1,
                    arguments: vec![b"metadata-only".to_vec()],
                    ..Default::default()
                }],
                ..Default::default()
            },
        );
        let paths = owner.path_queries();
        for path in [
            b"/proc/1/cmdline".as_slice(),
            b"/proc/1/environ",
            b"/proc/1/maps",
            b"/proc/1/auxv",
        ] {
            assert!(
                paths
                    .open_at_resolve(AT_FDCWD, path, 0, 0, 0, &DirectFiles::default())
                    .is_none(),
                "numeric PID metadata is not a live mm capability"
            );
        }
        owner.set_proc_source(Arc::new(Excluded));
        assert!(owner
            .path_queries()
            .open_at_resolve(AT_FDCWD, b"/proc/version", 0, 0, 0, &DirectFiles::default())
            .is_none());
        let fd = owner.open_at(AT_FDCWD, b"/proc/version", 0, 0).unwrap();
        assert!(owner.pread(fd, 8, 0).unwrap().starts_with(b"Linux"));
    }
}
