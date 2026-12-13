// SPDX-License-Identifier: GPL-3.0-or-later
//! Unregister clears the original task only after all TLS stores succeed.
use super::*;

pub struct Call {
    stage: Stage,
    ids: Ids,
}
enum Stage {
    Start([u64; 4]),
    Reset(u64),
    Done,
}
impl Call {
    pub fn new([address, length, flags, signature, _, _]: [u64; 6]) -> Self {
        Self {
            stage: Stage::Start([address, length, flags, signature]),
            ids: Ids::default(),
        }
    }

    /// Resume on the same original task. Dropping a partial reset leaves
    /// the registration in force and does not undo completed user stores.
    pub fn advance<M: UserMemory>(
        &mut self,
        task: &RseqFor<impl ShortLocks>,
        memory: &mut M,
    ) -> Result<(), Failure<M::Fault>> {
        if let Stage::Start(args) = self.stage {
            self.stage = match task.prepare_call(args).map_err(Failure::Error)? {
                Some(old) => Stage::Reset(old.address),
                None => Stage::Done,
            };
        }
        if let Stage::Reset(address) = self.stage {
            self.ids.publish(memory, address, None)?;
            task.clear();
            self.stage = Stage::Done;
        }
        Ok(())
    }
}
