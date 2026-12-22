// SPDX-License-Identifier: GPL-3.0-or-later
//! The original inode and its allocation revision survive an asynchronous
//! stat. A concurrent mutation invalidates the cache, not the caller's reply.
use super::*;

pub(crate) enum Blocks {
    Ready(u64),
    #[cfg(any(target_os = "none", test))]
    Pending {
        source: Arc<DiskBacking>,
        revision: u64,
        issued: Option<Arc<provider::device::Submission>>,
    },
}
impl DiskBacking {
    pub(super) fn publish_blocks(&self, revision: u64, blocks: u64) {
        self.files.with(|files| {
            if files.allocation_revision == revision {
                files.blocks = Some(blocks);
            }
        });
    }
    pub(crate) fn allocation(self: &Arc<Self>) -> Result<Blocks> {
        #[cfg(any(target_os = "none", test))]
        if self
            ._store
            .as_ref()
            .is_some_and(|s| s.io.object_channel().is_some())
        {
            let (known, revision) = self
                .files
                .with(|files| (files.blocks, files.allocation_revision));
            return Ok(match known {
                Some(n) => Blocks::Ready(n),
                None => Blocks::Pending {
                    source: self.clone(),
                    revision,
                    issued: None,
                },
            });
        }
        self.blocks().map(Blocks::Ready)
    }
}
#[cfg(any(target_os = "none", test))]
impl Blocks {
    pub(crate) fn resolve(self) -> Result<u64> {
        match self {
            Self::Ready(n) => Ok(n),
            Self::Pending {
                source,
                issued: None,
                ..
            } => source.blocks(),
            Self::Pending {
                issued: Some(_), ..
            } => unreachable!("submitted stat belongs to its work"),
        }
    }
    pub(crate) fn progress(&mut self) -> Result<u64> {
        let Self::Pending {
            source,
            revision,
            issued,
        } = self
        else {
            unreachable!("only cold queries need a continuation")
        };
        if issued.is_none() {
            let Some(channel) = source.store()?.object_channel() else {
                return source.blocks();
            };
            *issued = Some(provider::device::Submission::blocks(source, channel)?);
        }
        issued.as_ref().unwrap().wait_ready()?;
        let blocks = issued.take().unwrap().reply()?[0];
        source.publish_blocks(*revision, blocks);
        Ok(blocks)
    }
}
