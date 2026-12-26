// SPDX-License-Identifier: GPL-3.0-or-later
//! The device has a single sequential manifest cursor. The same reply
//! parser serves boot, resumable publication and final mount teardown.
use super::*;

pub struct Upload {
    cursor: Lease,
    sent: usize,
    objects: bool,
    #[cfg(any(target_os = "none", test))]
    issued: Option<Arc<Submission>>,
}
impl Upload {
    pub(super) fn new(channel: Arc<dyn Channel>, objects: bool) -> Self {
        Self {
            cursor: Lease {
                channel,
                id: 0,
                kind: LeaseKind::Direct,
            },
            sent: 0,
            objects,
            #[cfg(any(target_os = "none", test))]
            issued: None,
        }
    }

    pub(crate) fn progress(&mut self, bytes: &[u8], _queued: bool) -> Result<Publication> {
        use Publication::*;
        if bytes.is_empty() {
            return Ok(NotStarted(Errno(22)));
        }
        loop {
            let request = Request {
                handle: self.cursor.id,
                args: [bytes.len() as u64, self.sent as u64, self.objects as u64],
                ..Request::new(REPLACE_MANIFEST)
            };
            let channel = self.cursor.channel.as_ref();
            let limit = channel.max_payload();
            #[cfg(any(target_os = "none", test))]
            let queued = self.issued.is_some()
                || (_queued && channel.async_writes() && crate::resource_io::can_suspend());
            #[cfg(any(target_os = "none", test))]
            let limit = self.issued.as_ref().map_or_else(
                || if queued { limit.min(PAYLOAD) } else { limit },
                |request| request.length(),
            );
            let chunk = &bytes[self.sent..(self.sent.saturating_add(limit)).min(bytes.len())];
            let direct = || channel.exchange(request, Payload::Write(chunk));
            #[cfg(any(target_os = "none", test))]
            let reply = if queued {
                // Once submitted, ownership of the physical reply survives a
                // change of executor or the end of the caller's syscall.
                if self.issued.is_none() {
                    self.issued = Some(match Submission::metadata(channel, request, chunk) {
                        Ok(request) => request,
                        Err(error) if crate::resource_io::waiting() => return Err(error),
                        Err(error) if self.sent == 0 => return Ok(NotStarted(error)),
                        Err(error) => return Ok(Rejected(self.sent, error)),
                    });
                }
                self.issued.as_ref().unwrap().wait_ready()?;
                self.issued.take().unwrap().reply()
            } else {
                direct()
            };
            #[cfg(not(any(target_os = "none", test)))]
            let reply = direct();
            // A completed exchange consumes the physical cursor unless it
            // returns MORE. Ambiguous outcomes must never be retried.
            let [tag, count, value] = match reply {
                Ok(reply) => reply,
                Err(e) => return Ok(Unknown(self.sent, e)),
            };
            let end = self.sent + chunk.len();
            let full = count == end as u64;
            let last = end == bytes.len();
            let errno = || Errno(value as u32);
            return Ok(match (tag, value) {
                (MORE, 1..)
                    if full && !last && (self.cursor.id == 0 || self.cursor.id == value) =>
                {
                    self.cursor.id = value;
                    self.sent = end;
                    continue;
                }
                (NOT_STARTED, 1..=0xffff_ffff) if self.sent == 0 && count == 0 => {
                    NotStarted(errno())
                }
                (REJECTED, 1..=0xffff_ffff) if (self.sent as u64..=end as u64).contains(&count) => {
                    self.cursor.id = 0;
                    Rejected(count as usize, errno())
                }
                (RENAMED, 1..=0xffff_ffff) if full && last => {
                    self.cursor.id = 0;
                    Unsynced(errno())
                }
                (DURABLE, 0) if full && last => {
                    self.cursor.id = 0;
                    Durable
                }
                _ => Unknown(self.sent, Errno(5)),
            });
        }
    }
}

#[cfg(any(target_os = "none", test))]
impl Drop for Upload {
    fn drop(&mut self) {
        let Some(request) = self.issued.take() else {
            return;
        };
        // A first-window reply may *create* a cursor after cancellation.
        // Close only the original ID or the one first assigned by the device.
        let mut cursor = Lease {
            id: core::mem::take(&mut self.cursor.id),
            channel: self.cursor.channel.clone(),
            kind: LeaseKind::Direct,
        };
        let end = self.sent + request.length();
        request.abandon(Box::new(move |_, reply| {
            match reply {
                Ok([MORE, n, id]) if n == end as u64 && cursor.id == 0 => cursor.id = id,
                Ok([DURABLE | RENAMED | REJECTED, _, _]) => cursor.id = 0,
                _ => {}
            }
            drop(cursor);
        }));
    }
}

fn open_request(clear: bool) -> Request {
    let mut request = Request::key(RECORD, Key::Journal);
    request.args = [JOURNAL_IO, clear as u64, 0];
    request
}
fn opened(
    channel: Arc<dyn Channel>,
    clear: bool,
    [id, tag, n]: [u64; 3],
) -> Result<(Box<dyn RecordIo>, Position)> {
    if id == 0 {
        return Err(Errno(5));
    }
    let lease = Lease {
        channel,
        id,
        kind: LeaseKind::Journal,
    };
    Ok((Box::new(lease), position(tag, n, clear.then_some(0), clear)))
}
impl Remote {
    pub(super) fn record_journal(&self, clear: bool) -> Result<(Box<dyn RecordIo>, Position)> {
        opened(self.channel.clone(), clear, self.call(open_request(clear))?)
    }
}

#[cfg(any(target_os = "none", test))]
pub struct Opening {
    channel: Arc<dyn Channel>,
    pub(crate) clear: bool,
    request: Option<Arc<Submission>>,
}
#[cfg(any(target_os = "none", test))]
impl Opening {
    pub(super) fn begin(channel: Arc<dyn Channel>, clear: bool) -> Result<Self> {
        let request = Submission::metadata(channel.as_ref(), open_request(clear), &[])?;
        Ok(Self {
            channel,
            clear,
            request: Some(request),
        })
    }
    pub(crate) fn wait(&self) -> Result<()> {
        self.request.as_ref().unwrap().wait_ready()
    }
    pub(crate) fn take(mut self) -> Result<(Box<dyn RecordIo>, Position)> {
        opened(
            self.channel.clone(),
            self.clear,
            self.request.take().unwrap().reply()?,
        )
    }
}
#[cfg(any(target_os = "none", test))]
impl Drop for Opening {
    fn drop(&mut self) {
        let Some(request) = self.request.take() else {
            return;
        };
        let channel = self.channel.clone();
        let clear = self.clear;
        request.abandon(Box::new(move |_, reply| {
            if let Ok(reply) = reply {
                drop(opened(channel, clear, reply));
            }
        }));
    }
}
