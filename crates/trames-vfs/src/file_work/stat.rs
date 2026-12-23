// SPDX-License-Identifier: GPL-3.0-or-later
//! Stat waits retain scalar attributes and the original physical object.
//! Re-entry never resolves a pathname or looks up the descriptor number.
use super::*;
use stat_ops::Attributes;

impl FileWork {
    pub(crate) fn path_stat(resources: DataResources, stat: Attributes, mount: StatMount) -> Self {
        Self {
            continuation: Some(Box::new(Continuation::Stat(stat, Some(mount)))),
            ..Self::accepted(Context::Data(resources), None, FileCommand::Stat)
        }
    }
    pub(super) fn stat_description(mut self) -> FileOutcome {
        let Context::Data(resources) = &self.context else {
            unreachable!()
        };
        let scope = resource_io::Scope::enter();
        let result = resources.run(self.exclusive, |access| {
            let description = self.target.as_ref().unwrap().open_handle();
            let open = description.borrow();
            access
                .stat_file(&open)
                .map(|stat| stat.mapped(access.credentials))
        });
        if let Some(pending) = scope.finish() {
            self.resource_wait = Some(pending.wait);
            return FileOutcome::Waiting(self);
        }
        match result {
            Some((Ok(stat), _)) => self.run_stat(stat, None),
            Some((Err(error), _)) => Self::stat_reply(Err(error)),
            None => self.defer_operation(),
        }
    }
    pub(super) fn run_stat(
        mut self,
        mut stat: Attributes,
        mount: Option<StatMount>,
    ) -> FileOutcome {
        if let Some(blocks) = &mut stat.allocation {
            let scope = resource_io::Scope::enter();
            let result = blocks.progress();
            if let Some(pending) = scope.finish() {
                self.resource_wait = Some(pending.wait);
                self.continuation = Some(Box::new(Continuation::Stat(stat, mount)));
                return FileOutcome::Waiting(self);
            }
            match result {
                Ok(n) => stat.bytes[64..72].copy_from_slice(&n.to_le_bytes()),
                Err(error) => return Self::stat_reply(Err(error)),
            }
        }
        Self::stat_reply(Ok(match mount {
            Some(mount) => FileValue::FuseStat(stat.bytes, mount),
            None => FileValue::Stat(stat.bytes),
        }))
    }
    fn stat_reply(result: Result<FileValue>) -> FileOutcome {
        FileOutcome::Complete(FileReply {
            result,
            resources: Default::default(),
            file_size_signal: false,
            scratch: None,
        })
    }
}
