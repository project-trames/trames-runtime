// SPDX-License-Identifier: GPL-3.0-or-later
//! Hosted resource bindings and task-owned signal state.
use super::*;
pub type Pending = PendingQueue<trames_vfs::PidReference>;
pub type RetainedInfo = Delivery<trames_vfs::PidReference>;
impl Pending {
    pub fn enqueue(&mut self, sig: u32, info: Info) -> Result<(), Errno> {
        self.push(sig, info).map(|_| ()).map_err(Errno)
    }
}

#[derive(Default)]
pub struct Signals {
    pub presence: alloc::sync::Arc<crate::task::Presence>,
    pub reader: trames_shared::Published<alloc::sync::Arc<TaskReader>>,
    pub io: alloc::sync::Arc<IoTask>,
    pub io_directory: alloc::sync::Arc<IoDirectory>,
    pub actions: Actions,
    pub mask: u64,
    pub wait_mask: Option<u64>,
    pub frames: u32,
    pub alt_stack: AltStack,
}
impl Signals {
    /// Only Linux threads with an execution context need a kernel stack.
    /// Admit it before publishing the thread, even if its first turn is cold.
    pub fn prepare_task(self) -> Result<Self, Errno> {
        self.io.kernel_stack.prepare().ok_or(Errno(12))?;
        Ok(self)
    }

    /// A fork starts with empty queues. CLONE_SIGHAND shares dispositions;
    /// CLONE_THREAD additionally adopts the existing process pending queue.
    pub fn fork(&self, shared_actions: bool) -> Self {
        let child = Self {
            presence: Default::default(),
            reader: Default::default(),
            io: Default::default(),
            io_directory: self.io_directory.clone(),
            actions: if shared_actions {
                self.actions.shared()
            } else {
                self.actions.clone()
            },
            mask: self.mask,
            wait_mask: None,
            frames: self.frames,
            alt_stack: self.alt_stack,
        };
        child.io.publish_mask(child.mask);
        child.io.scheduling.inherit(&self.io.scheduling);
        child
    }
    pub fn exec(&mut self) {
        self.io.discard_frame();
        self.io.rseq.clear();
        self.io.proc_view.exec_perf();
        // Preserve the current mask, but no abandoned pselect/suspend restore
        // may later overwrite it in the new image.
        self.wait_mask = None;
        self.actions = self.actions.exec();
        self.frames = 0;
        self.alt_stack = AltStack::default();
    }
    pub fn pending_bits(&self) -> u64 {
        self.io.inbox.bits() | self.io.process().bits()
    }
    pub fn next_signal(&self, mask: u64) -> Option<(u32, bool)> {
        self.io.next(mask)
    }
    pub fn take_signal(&self, sig: u32, shared: bool) -> RetainedInfo {
        self.io.take(sig, shared).expect("selected pending signal")
    }
    pub fn discard(&self, sig: u32) {
        self.io.inbox.discard(sig);
        self.io.process().discard(sig);
    }
    pub fn clear_opposing(&mut self, sig: u32) {
        selection::discard_opposing(sig, |other| self.discard(other));
    }
    pub fn should_queue(&self, sig: u32) -> bool {
        (1..=64).contains(&sig)
            && (matches!(sig, 9 | 19)
                || self.actions.get(sig as usize).admits(
                    self.mask & (1 << (sig - 1)) != 0,
                    false,
                    false,
                ))
    }
    /// rt_sigaction mutation and task/process queue effects share sighand.
    pub fn action_call(
        &mut self,
        a: [u64; 6],
        memory: &mut impl CpuMemory,
    ) -> Result<Option<Action>, Errno> {
        self.actions.call_with(a, memory, |action| {
            if ignored(a[0] as u32, action)
                && !self
                    .io_directory
                    .discard_process(self.io.tgid(), a[0] as u32)
            {
                self.discard(a[0] as u32);
            }
        })
    }
    pub fn set_mask(&mut self, mask: u64) {
        self.mask = mask;
        self.io.publish_mask(mask);
    }
    pub fn mask_call(&mut self, a: [u64; 6], memory: &mut impl CpuMemory) -> Result<u64, Errno> {
        let old = self.mask;
        let input = MaskInput::import(a, memory)?;
        if let Some(mask) = input.apply(self.mask) {
            self.set_mask(mask);
        }
        control::export_mask(old, a[2], memory)?;
        // Context custody is transferred only at begin_io/finish_io. An owner
        // query needs neither a context mutex nor a redundant mask publication.
        Ok(0)
    }
}
