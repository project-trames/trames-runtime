// SPDX-License-Identifier: GPL-3.0-or-later
//! Native private management directories, not emulated Unix mode bits.
use std::{
    ffi::c_void,
    fs::{File, OpenOptions},
    io,
    os::windows::{
        ffi::OsStrExt,
        fs::OpenOptionsExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::Path,
};
use windows_sys::Win32::{
    Foundation::*,
    Security::{Authorization::*, *},
    Storage::FileSystem::*,
    System::Threading::*,
};
struct Local(*mut c_void);
impl Drop for Local {
    fn drop(&mut self) {
        unsafe {
            LocalFree(self.0);
        }
    }
}
fn token() -> io::Result<OwnedHandle> {
    let mut handle = std::ptr::null_mut();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut handle) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}
fn token_user(token: &OwnedHandle) -> io::Result<Vec<u64>> {
    let mut size = 0;
    unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            std::ptr::null_mut(),
            0,
            &mut size,
        );
    }
    if size == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut data = vec![0u64; (size as usize).div_ceil(8)];
    if unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            data.as_mut_ptr().cast(),
            size,
            &mut size,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(data)
}
fn private_descriptor() -> io::Result<Local> {
    let token = token()?;
    let user = token_user(&token)?;
    let sid = unsafe { (*user.as_ptr().cast::<TOKEN_USER>()).User.Sid };
    let mut text = std::ptr::null_mut();
    if unsafe { ConvertSidToStringSidW(sid, &mut text) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let text_owner = Local(text.cast());
    let mut length = 0;
    while unsafe { *text.add(length) } != 0 {
        length += 1;
    }
    let sid_string = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(text, length) });
    let sddl: Vec<u16> =
        format!("O:{sid_string}D:P(A;OICI;FA;;;{sid_string})(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)")
            .encode_utf16()
            .chain([0])
            .collect();
    drop(text_owner);
    let mut descriptor = std::ptr::null_mut();
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor,
            std::ptr::null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(Local(descriptor))
}
/// Create an exclusive native temporary file with a private DACL from its first
/// observable instant. Its exact original handle owns delete-on-close cleanup.
pub fn private_temporary_file(path: &Path) -> io::Result<File> {
    let descriptor = private_descriptor()?;
    let wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    if wide.contains(&0) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let wide: Vec<u16> = wide.into_iter().chain([0]).collect();
    let attributes = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: 0,
    };
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            GENERIC_READ | GENERIC_WRITE | DELETE,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            &attributes,
            CREATE_NEW,
            FILE_ATTRIBUTE_TEMPORARY | FILE_FLAG_DELETE_ON_CLOSE,
            std::ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_handle(handle) })
}
/// Retains the verified original directory handle. New directories are private
/// from creation; existing current-user/admin-owned directories get the same
/// protected, inheritable current-user/SYSTEM/Administrators DACL.
pub fn private_directory(path: &Path) -> io::Result<File> {
    let descriptor_owner = private_descriptor()?;
    let descriptor = descriptor_owner.0;
    let mut sid = std::ptr::null_mut();
    let mut owner_defaulted = 0;
    if unsafe { GetSecurityDescriptorOwner(descriptor, &mut sid, &mut owner_defaulted) } == 0
        || sid.is_null()
    {
        return Err(io::Error::last_os_error());
    }
    let wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    if wide.contains(&0) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let wide: Vec<u16> = wide.into_iter().chain([0]).collect();
    let attributes = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor,
        bInheritHandle: 0,
    };
    if let Some(parent) = path.parent() {
        match std::fs::symlink_metadata(parent) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                private_directory(parent)?;
            }
            Err(e) => return Err(e),
            Ok(_) => {}
        }
    }
    if unsafe { CreateDirectoryW(wide.as_ptr(), &attributes) } == 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(ERROR_ALREADY_EXISTS as i32) {
            return Err(error);
        }
    }
    let file = OpenOptions::new()
        .access_mode(READ_CONTROL | WRITE_DAC | FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    let mut tag = FILE_ATTRIBUTE_TAG_INFO::default();
    if unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileAttributeTagInfo,
            (&raw mut tag).cast(),
            std::mem::size_of_val(&tag) as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    if tag.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || tag.FileAttributes & FILE_ATTRIBUTE_DIRECTORY == 0
    {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut owner = std::ptr::null_mut();
    let mut original_acl: *mut ACL = std::ptr::null_mut();
    let mut original = std::ptr::null_mut();
    let status = unsafe {
        GetSecurityInfo(
            file.as_raw_handle(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            std::ptr::null_mut(),
            &mut original_acl,
            std::ptr::null_mut(),
            &mut original,
        )
    };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    let _original = Local(original);
    if owner.is_null()
        || (unsafe { EqualSid(owner, sid) } == 0
            && unsafe { IsWellKnownSid(owner, WinBuiltinAdministratorsSid) } == 0)
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let mut present = 0;
    let mut defaulted = 0;
    let mut acl = std::ptr::null_mut();
    if unsafe { GetSecurityDescriptorDacl(descriptor, &mut present, &mut acl, &mut defaulted) } == 0
    {
        return Err(io::Error::last_os_error());
    }
    if present == 0 || acl.is_null() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut control = 0;
    let mut revision = 0;
    if unsafe { GetSecurityDescriptorControl(original, &mut control, &mut revision) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // Reapplying an inheritable DACL walks existing descendants. Cold registry
    // opens must not recursively rewrite an already-private guest store.
    if control & SE_DACL_PROTECTED != 0 && !original_acl.is_null() {
        // Both ACLs are validated, independently owned native descriptor copies.
        let desired =
            unsafe { std::slice::from_raw_parts(acl.cast::<u8>(), (*acl).AclSize as usize) };
        let current = unsafe {
            std::slice::from_raw_parts(original_acl.cast::<u8>(), (*original_acl).AclSize as usize)
        };
        if desired == current {
            return Ok(file);
        }
    }
    let status = unsafe {
        SetSecurityInfo(
            file.as_raw_handle(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            acl,
            std::ptr::null_mut(),
        )
    };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn acl(file: &File) -> (u16, u16) {
        let mut descriptor = std::ptr::null_mut();
        let mut acl = std::ptr::null_mut();
        assert_eq!(
            unsafe {
                GetSecurityInfo(
                    file.as_raw_handle(),
                    SE_FILE_OBJECT,
                    DACL_SECURITY_INFORMATION,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    &mut acl,
                    std::ptr::null_mut(),
                    &mut descriptor,
                )
            },
            0
        );
        let _descriptor = Local(descriptor);
        let mut control = 0;
        let mut revision = 0;
        assert_ne!(
            unsafe { GetSecurityDescriptorControl(descriptor, &mut control, &mut revision) },
            0
        );
        assert!(!acl.is_null());
        (control, unsafe { (*acl).AceCount })
    }
    #[test]
    fn private_temporary_file_is_protected_exclusive_and_deleted_by_its_last_handle() {
        use std::io::{Read, Seek, SeekFrom, Write};
        let root = std::env::temp_dir().join(format!(
            "tn temp {} {}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let directory = private_directory(&root).unwrap();
        let path = root.join("snapshot");
        let mut file = private_temporary_file(&path).unwrap();
        assert_ne!(acl(&file).0 & SE_DACL_PROTECTED, 0);
        assert_eq!(acl(&file).1, 3);
        file.write_all(b"owned snapshot").unwrap();
        file.sync_all().unwrap();
        assert!(private_temporary_file(&path).is_err());
        let mut alias = file.try_clone().unwrap();
        drop(file);
        alias.seek(SeekFrom::Start(0)).unwrap();
        let mut data = Vec::new();
        alias.read_to_end(&mut data).unwrap();
        assert_eq!(data, b"owned snapshot");
        drop(alias);
        assert!(!path.exists());
        drop(directory);
        std::fs::remove_dir(root).unwrap();
    }
    #[test]
    fn private_management_directory_uses_real_protected_inheritable_native_acl() {
        let root = std::env::temp_dir().join(format!(
            "tn private {} {}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let file = private_directory(&root).unwrap();
        let (control, entries) = acl(&file);
        assert_ne!(control & SE_DACL_PROTECTED, 0);
        assert_eq!(entries, 3);
        let data = root.join("metadata");
        std::fs::write(&data, b"original").unwrap();
        assert_eq!(
            acl(&File::open(&data).unwrap()).1,
            3,
            "children inherit the original private DACL"
        );
        assert!(private_directory(&data).is_err());
        assert_eq!(std::fs::read(&data).unwrap(), b"original");
        drop(private_directory(&root).unwrap());
        drop(file);
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn private_management_directory_rejects_a_native_junction_before_changing_target_acl() {
        let root = std::env::temp_dir().join(format!(
            "tn junction {} {}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let owner = private_directory(&root).unwrap();
        let target = root.join("target");
        std::fs::create_dir(&target).unwrap();
        let target_file = OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(&target)
            .unwrap();
        let before = acl(&target_file);
        let link = root.join("link");
        let result = std::process::Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-Command", "$ErrorActionPreference='Stop'; $null=New-Item -ItemType Junction -Path $env:TRAMES_TEST_JUNCTION -Target $env:TRAMES_TEST_TARGET"])
            .env("TRAMES_TEST_JUNCTION", &link).env("TRAMES_TEST_TARGET", &target)
            .output().unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert!(private_directory(&link).is_err());
        assert_eq!(acl(&target_file), before);
        drop(target_file);
        std::fs::remove_dir(link).unwrap();
        drop(owner);
        std::fs::remove_dir_all(root).unwrap();
    }
}
