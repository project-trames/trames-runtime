// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux fcntl ownership and status ioctl transfers. An accepted provider
//! retains the original open description, not a numeric descriptor lookup.
use crate::Errno;

pub enum Change {
    Owner(u32, u32),
    Signal(u32),
    Nonblocking(bool),
    Async(bool),
    Cloexec(bool),
}
pub trait Resource {
    fn change(&self, change: Change) -> Result<(), Errno>;
    fn owner(&self) -> Result<(u32, u32), Errno>;
    fn signal(&self) -> u32;
}
pub enum Transfer<'a> {
    Input(&'a mut [u8]),
    Output(&'a [u8]),
    /// One put_user store, even when the address straddles a page.
    Scalar([u8; 4]),
}

#[derive(Clone, Copy)]
enum Command {
    SetOwner,
    GetOwner,
    SetSignal,
    GetSignal,
    SetExtended,
    GetExtended,
    Nonblocking,
    Async,
    Cloexec(bool),
    SetSocketOwner,
    GetSocketOwner,
}
pub struct Control {
    command: Command,
    argument: u64,
    bytes: [u8; 8],
    captured: bool,
    result: Option<Result<u64, Errno>>,
}
pub fn status_ioctl(request: u32) -> bool {
    matches!(request,0x5421 | 0x5450..=0x5452 | 0x8901..=0x8904)
}
pub fn owner_command(request: u32) -> bool {
    matches!(request, 8..=11 | 15 | 16)
}
fn owner(pid: i32) -> Result<Change, Errno> {
    if pid == i32::MIN {
        return Err(Errno(22));
    }
    Ok(Change::Owner(
        if pid < 0 { 2 } else { 1 },
        pid.unsigned_abs(),
    ))
}
impl Control {
    fn new(command: Command, argument: u64) -> Self {
        Self {
            command,
            argument,
            bytes: [0; 8],
            captured: false,
            result: None,
        }
    }
    pub fn fcntl(command: u32, argument: u64, path_only: bool) -> Result<Self, Errno> {
        if path_only {
            return Err(Errno(9));
        }
        let command = match command {
            8 => Command::SetOwner,
            9 => Command::GetOwner,
            10 => Command::SetSignal,
            11 => Command::GetSignal,
            15 => Command::SetExtended,
            16 => Command::GetExtended,
            _ => return Err(Errno(22)),
        };
        Ok(Self::new(command, argument))
    }
    /// The provider has already accepted the file and checked ioctl access.
    pub fn ioctl(request: u32, argument: u64, socket: bool) -> Result<Self, Errno> {
        let command = match request {
            0x5450 | 0x5451 => Command::Cloexec(request == 0x5451),
            0x5421 => Command::Nonblocking,
            0x5452 => Command::Async,
            0x8901 | 0x8902 if socket => Command::SetSocketOwner,
            0x8903 | 0x8904 if socket => Command::GetSocketOwner,
            _ => return Err(Errno(25)),
        };
        Ok(Self::new(command, argument))
    }
    /// Retry only a suspended transfer. Keep its byte cursor in the caller.
    /// The original read must finish before any owner/flag mutation. Getters
    /// snapshot before the first store and never resolve the owner again.
    pub fn progress<E>(
        &mut self,
        resource: &impl Resource,
        transfer: impl FnOnce(u64, Transfer<'_>) -> Result<(), E>,
    ) -> Result<Result<u64, Errno>, E> {
        if let Some(result) = self.result {
            return Ok(result);
        }
        let result = self.step(resource, transfer)?;
        self.result = Some(result);
        Ok(result)
    }
    fn step<E>(
        &mut self,
        resource: &impl Resource,
        transfer: impl FnOnce(u64, Transfer<'_>) -> Result<(), E>,
    ) -> Result<Result<u64, Errno>, E> {
        use Command::*;
        let arg = self.argument;
        let change = match self.command {
            SetOwner => owner(arg as i32),
            SetSignal if arg as u32 > 64 => Err(Errno(22)),
            SetSignal => Ok(Change::Signal(arg as u32)),
            GetSignal => return Ok(Ok(u64::from(resource.signal()))),
            Cloexec(on) => Ok(Change::Cloexec(on)),
            SetExtended => {
                transfer(arg, Transfer::Input(&mut self.bytes))?;
                let kind = u32::from_le_bytes(self.bytes[..4].try_into().unwrap());
                let pid = i32::from_le_bytes(self.bytes[4..].try_into().unwrap());
                if kind > 2 {
                    Err(Errno(22))
                } else if pid < 0 {
                    Err(Errno(3))
                } else {
                    Ok(Change::Owner(kind, pid as u32))
                }
            }
            Nonblocking | Async | SetSocketOwner => {
                transfer(arg, Transfer::Input(&mut self.bytes[..4]))?;
                let value = i32::from_le_bytes(self.bytes[..4].try_into().unwrap());
                match self.command {
                    Nonblocking => Ok(Change::Nonblocking(value != 0)),
                    Async => Ok(Change::Async(value != 0)),
                    _ => owner(value),
                }
            }
            GetOwner | GetExtended | GetSocketOwner => {
                if !self.captured {
                    let (kind, pid) = match resource.owner() {
                        Ok(value) => value,
                        Err(e) => return Ok(Err(e)),
                    };
                    if matches!(self.command, GetExtended) {
                        self.bytes[..4].copy_from_slice(&kind.to_le_bytes());
                        self.bytes[4..].copy_from_slice(&pid.to_le_bytes());
                    } else {
                        let value = if kind == 2 {
                            (-i64::from(pid)) as u64
                        } else {
                            u64::from(pid)
                        };
                        if matches!(self.command, GetOwner) {
                            return Ok(Ok(value));
                        }
                        self.bytes[..4].copy_from_slice(&(value as u32).to_le_bytes());
                    }
                    self.captured = true;
                }
                let output = if matches!(self.command, GetExtended) {
                    Transfer::Output(&self.bytes)
                } else {
                    Transfer::Scalar(self.bytes[..4].try_into().unwrap())
                };
                transfer(arg, output)?;
                return Ok(Ok(0));
            }
        };
        Ok(change
            .and_then(|change| resource.change(change))
            .map(|()| 0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::cell::Cell;

    #[derive(Default)]
    struct Target {
        owner: Cell<(u32, u32)>,
        updates: Cell<usize>,
    }
    impl Resource for Target {
        fn change(&self, change: Change) -> Result<(), Errno> {
            let Change::Owner(kind, pid) = change else {
                panic!()
            };
            self.owner.set((kind, pid));
            self.updates.set(self.updates.get() + 1);
            Ok(())
        }
        fn owner(&self) -> Result<(u32, u32), Errno> {
            Ok(self.owner.get())
        }
        fn signal(&self) -> u32 {
            0
        }
    }
    #[test]
    fn socket_owner_retries_one_signed_scalar_from_the_original_snapshot() {
        let target = Target::default();
        target.owner.set((2, 7));
        let mut request = Control::ioctl(0x8903, 0x1ffe, true).unwrap();
        for pending in [true, false] {
            let result = request.progress(&target, |address, transfer| {
                assert_eq!(address, 0x1ffe);
                let Transfer::Scalar(word) = transfer else {
                    panic!()
                };
                assert_eq!(i32::from_le_bytes(word), -7);
                if pending {
                    Err(())
                } else {
                    Ok(())
                }
            });
            assert_eq!(result, if pending { Err(()) } else { Ok(Ok(0)) });
            target.owner.set((1, 8));
        }
    }
    #[test]
    fn incomplete_owner_change_has_no_effect_and_success_is_not_replayed() {
        let target = Target::default();
        let mut request = Control::fcntl(15, 0x1ffc, false).unwrap();
        assert_eq!(
            request.progress(&target, |_, transfer| {
                let Transfer::Input(bytes) = transfer else {
                    panic!()
                };
                bytes[..4].copy_from_slice(&2u32.to_le_bytes());
                Err(())
            }),
            Err(())
        );
        assert_eq!(target.updates.get(), 0);
        assert_eq!(
            request.progress(&target, |_, transfer| {
                let Transfer::Input(bytes) = transfer else {
                    panic!()
                };
                bytes[4..].copy_from_slice(&17u32.to_le_bytes());
                Ok::<_, ()>(())
            }),
            Ok(Ok(0))
        );
        assert_eq!(request.progress::<()>(&target, |_, _| panic!()), Ok(Ok(0)));
        assert_eq!(target.owner.get(), (2, 17));
        assert_eq!(target.updates.get(), 1);
    }
    #[test]
    fn reject_invalid_owners_before_mutation() {
        assert_eq!(Control::fcntl(15, 0, true).err(), Some(Errno(9)));
        assert_eq!(Control::ioctl(0x8902, 0, false).err(), Some(Errno(25)));
        let target = Target::default();
        for (kind, pid, errno) in [(3u32, -1i32, 22), (2, -1, 3)] {
            let result =
                Control::fcntl(15, 1, false)
                    .unwrap()
                    .progress::<()>(&target, |_, transfer| {
                        let Transfer::Input(bytes) = transfer else {
                            panic!()
                        };
                        bytes[..4].copy_from_slice(&kind.to_le_bytes());
                        bytes[4..].copy_from_slice(&pid.to_le_bytes());
                        Ok(())
                    });
            assert_eq!(result, Ok(Err(Errno(errno))));
        }
        assert_eq!(target.updates.get(), 0);
    }
}
