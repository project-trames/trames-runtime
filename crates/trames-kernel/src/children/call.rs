// SPDX-License-Identifier: GPL-3.0-or-later
//! The original selected/reaped child and captured ABI outputs are one wait.
use super::*;
use trames_memory::PageFault;

pub struct WaitCall {
    pub number: u32,
    pub args: [u64; 6],
    request: Result<Wait, Errno>,
    output: Option<Output>,
    fault: Option<PageFault>,
    binding: Option<(Arc<Children>, PidNamespace, u32)>,
}
impl WaitCall {
    pub fn prepare(
        caller: u32,
        number: u32,
        args: [u64; 6],
        files: &trames_vfs::FdFlags,
        namespace: &PidNamespace,
    ) -> Self {
        Self::new(
            number,
            args,
            Wait::prepare_with_files(caller, number, args, files, namespace),
        )
    }
    pub fn accepted(request: Wait) -> Self {
        Self::new(request.number, request.args, Ok(request))
    }
    fn new(number: u32, args: [u64; 6], request: Result<Wait, Errno>) -> Self {
        Self {
            number,
            args,
            request,
            output: None,
            fault: None,
            binding: None,
        }
    }
    pub fn interruptible(&self) -> bool {
        self.output.is_none()
    }
    pub fn fault(&self) -> Option<PageFault> {
        self.fault.clone()
    }
    pub fn family(&self) -> Option<Arc<Children>> {
        self.binding.as_ref().map(|(family, _, _)| family.clone())
    }
    pub fn readiness(
        &self,
        family: &Arc<Children>,
        namespace: &PidNamespace,
        group: u32,
    ) -> impl FnOnce() -> bool + use<> {
        let fault = self.fault();
        let request = self.request.ok().filter(|_| self.output.is_none());
        let (family, namespace, group) = self
            .binding
            .clone()
            .unwrap_or_else(|| (family.clone(), namespace.clone(), group));
        move || match fault {
            Some(fault) => fault.wait.ready(),
            None => request.is_none_or(|request| family.ready(request, &namespace, group)),
        }
    }
    pub fn ready(&self, family: &Arc<Children>, namespace: &PidNamespace, group: u32) -> bool {
        self.readiness(family, namespace, group)()
    }
    pub fn check(
        &mut self,
        family: &Arc<Children>,
        namespace: &PidNamespace,
        group: u32,
        memory: &mut impl CpuMemory,
    ) -> Option<Result<u64, Errno>> {
        if self.output.is_none() {
            let (family, namespace, group) = self
                .binding
                .get_or_insert_with(|| (family.clone(), namespace.clone(), group));
            self.output = Some(match self.request {
                Ok(request) => family.select_output(request, namespace, *group)?,
                Err(error) => Output::empty(self.number, self.args, Err(error.0)),
            });
        }
        self.copy(memory)
    }
    pub fn interrupt(&mut self, memory: &mut impl CpuMemory) -> Option<Result<u64, Errno>> {
        if self.output.is_none() {
            self.output = Some(Output::empty(self.number, self.args, Err(4)));
        }
        self.copy(memory)
    }
    fn copy(&mut self, memory: &mut impl CpuMemory) -> Option<Result<u64, Errno>> {
        self.fault = None;
        let output = self.output.as_mut().expect("selected wait outcome");
        Some(match output.progress(&mut View(memory)) {
            Ok(value) => Ok(value),
            Err(Failure::Page(fault)) => {
                self.fault = Some(fault);
                return None;
            }
            Err(Failure::Error(errno)) => Err(Errno(errno)),
        })
    }
}
