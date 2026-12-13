// SPDX-License-Identifier: GPL-3.0-or-later
//! Hosted bindings for the common child wait transaction.
use super::*;
use crate::lifecycle::wait::call::Call;
use trames_memory::PageFault;

type Binding = (Arc<Children>, PidNamespace, u32);

pub struct WaitCall {
    call: Call<Binding>,
    fault: Option<PageFault>,
}
impl WaitCall {
    pub fn prepare(
        caller: u32,
        number: u32,
        args: [u64; 6],
        files: &trames_vfs::FdFlags,
        namespace: &PidNamespace,
    ) -> Self {
        let call = match Wait::prepare_with_files(caller, number, args, files, namespace) {
            Ok(request) => Call::accepted(request),
            Err(error) => Call::rejected(number, args, error.0),
        };
        Self { call, fault: None }
    }
    pub fn accepted(request: Wait) -> Self {
        Self {
            call: Call::accepted(request),
            fault: None,
        }
    }
    pub fn arguments(&self) -> [u64; 6] {
        self.call.arguments()
    }
    pub fn interruptible(&self) -> bool {
        self.call.interruptible()
    }
    pub fn fault(&self) -> Option<PageFault> {
        self.fault.clone()
    }
    pub fn family(&self) -> Option<Arc<Children>> {
        let (_, binding) = self.call.waiting()?;
        Some(binding?.0.clone())
    }
    pub fn readiness(
        &self,
        family: &Arc<Children>,
        namespace: &PidNamespace,
        group: u32,
    ) -> impl FnOnce() -> bool + use<> {
        let fault = self.fault();
        let waiting = self.call.waiting().map(|(request, binding)| {
            (
                *request,
                binding
                    .cloned()
                    .unwrap_or_else(|| (family.clone(), namespace.clone(), group)),
            )
        });
        move || match fault {
            Some(fault) => fault.wait.ready(),
            None => waiting.is_none_or(|(request, (family, namespace, group))| {
                family.ready(request, &namespace, group)
            }),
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
        self.fault = None;
        let result = self.call.check(
            || (family.clone(), namespace.clone(), group),
            |(family, namespace, group), request| family.select_output(request, namespace, *group),
            &mut View(memory),
        )?;
        self.finish(result)
    }
    pub fn interrupt(&mut self, memory: &mut impl CpuMemory) -> Option<Result<u64, Errno>> {
        self.fault = None;
        let result = self.call.interrupt(&mut View(memory));
        self.finish(result)
    }
    fn finish(&mut self, result: Result<u64, Failure<PageFault>>) -> Option<Result<u64, Errno>> {
        Some(match result {
            Ok(value) => Ok(value),
            Err(Failure::Page(fault)) => {
                self.fault = Some(fault);
                return None;
            }
            Err(Failure::Error(errno)) => Err(Errno(errno)),
        })
    }
}
