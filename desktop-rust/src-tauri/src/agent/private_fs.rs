//! Small platform filesystem boundary. Never repairs permissions on existing paths.
use std::{
    fs, io,
    path::{Component, Path},
};

fn unsafe_path() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "Unsafe backup path or permissions",
    )
}

#[cfg(all(test, windows))]
#[test]
fn canonical_drive_path_checks_the_root_and_children() {
    let tmp = tempfile::tempdir().unwrap();
    let nested = tmp.path().join("nested");
    fs::create_dir(&nested).unwrap();
    no_links(&nested).expect("existing Windows directory");
    let canonical = nested.canonicalize().unwrap();
    let Some(Component::Prefix(prefix)) = canonical.components().next() else {
        panic!("expected a Windows drive prefix");
    };
    assert!(matches!(prefix.kind(), std::path::Prefix::VerbatimDisk(_)));
    let root = canonical.ancestors().last().unwrap();
    no_links(root).expect("valid canonical drive root");
    no_links(&canonical).expect("existing canonical directory");
    assert_eq!(
        no_links(&canonical.join("missing")).unwrap_err().kind(),
        io::ErrorKind::NotFound
    );
    for invalid in [Path::new("C:relative"), Path::new(prefix.as_os_str())] {
        assert_eq!(
            no_links(invalid).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
    }
}

pub fn no_links(path: &Path) -> io::Result<()> {
    if !path.is_absolute()
        || path
            .components()
            .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
    {
        return Err(unsafe_path());
    }
    let mut current = std::path::PathBuf::new();
    let mut parts = path.components();
    while let Some(part) = parts.next() {
        current.push(part);
        // A drive prefix is not a directory. Inspect the complete root as
        // one path, then inspect each descendant exactly as before.
        #[cfg(windows)]
        if matches!(part, Component::Prefix(p) if matches!(
            p.kind(), std::path::Prefix::Disk(_) | std::path::Prefix::VerbatimDisk(_)
        )) {
            match parts.next() {
                Some(root @ Component::RootDir) => current.push(root),
                _ => return Err(unsafe_path()),
            }
        }
        let meta = fs::symlink_metadata(&current)?;
        if meta.file_type().is_symlink() {
            return Err(unsafe_path());
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            if meta.file_attributes() & 0x400 != 0 {
                return Err(unsafe_path());
            }
        }
    }
    Ok(())
}

// The management lock uses its own non-delete sharing mode. Backup reads and
// removals on Windows use the independently checked backup handles below.
pub fn regular_file(path: &Path) -> io::Result<fs::Metadata> {
    no_links(path)?;
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_file() {
        return Err(unsafe_path());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.nlink() != 1 || meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o077 != 0
        {
            return Err(unsafe_path());
        }
    }
    Ok(meta)
}

pub fn private_directory(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        open_private_directory(path).map(|_| ())
    }
    #[cfg(windows)]
    {
        prepare_directory(path, windows::create_management_directory)?;
        windows::verify_management_directory(path)
    }
}

#[cfg(unix)]
type PrivateDirectory = ();
#[cfg(windows)]
type PrivateDirectory = fs::File;

pub fn open_private_directory(path: &Path) -> io::Result<PrivateDirectory> {
    let meta = prepare_directory(path, create_private_directory)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o777 != 0o700 {
            return Err(unsafe_path());
        }
        Ok(())
    }
    #[cfg(windows)]
    {
        let _ = meta;
        windows::directory_handle(path)
    }
}

fn prepare_directory(
    path: &Path,
    create_directory: impl FnOnce(&Path) -> io::Result<()>,
) -> io::Result<fs::Metadata> {
    let parent = path.parent().ok_or_else(unsafe_path)?;
    no_links(parent)?;
    match fs::symlink_metadata(path) {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => create_directory(path)?,
        Err(e) => return Err(e),
    }
    no_links(path)?;
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_dir() {
        return Err(unsafe_path());
    }
    Ok(meta)
}

#[cfg(unix)]
fn create_private_directory(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new().mode(0o700).create(path)
}

#[cfg(windows)]
fn create_private_directory(path: &Path) -> io::Result<()> {
    windows::create(path)
}

// Unlike open_private_directory, the QA boundary must not accept an existing
// directory, even if its owner/permissions already look right.
#[cfg(all(feature = "portable-qa", any(windows, all(unix, test))))]
pub(super) fn create_qa_directory(path: &Path) -> io::Result<fs::File> {
    create_private_directory(path)?;
    #[cfg(windows)]
    return windows::directory_handle(path);
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let directory = open_qa_unix_directory(path)?;
        let meta = directory.metadata()?;
        if meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o777 != 0o700 {
            return Err(unsafe_path());
        }
        Ok(directory)
    }
}

#[cfg(all(feature = "portable-qa", any(windows, all(unix, test))))]
pub(super) fn pin_qa_parent(path: &Path) -> io::Result<(std::path::PathBuf, Vec<fs::File>)> {
    #[cfg(windows)]
    return windows::pin_qa_parent(path);
    #[cfg(unix)]
    {
        no_links(path)?;
        // Unix only runs fixtures. The authoritative Windows parent guards
        // deny deletion/rename; these test handles do not need to emulate it.
        let directory = open_qa_unix_directory(path)?;
        Ok((path.canonicalize()?, vec![directory]))
    }
}

#[cfg(all(feature = "portable-qa", unix, test))]
fn open_qa_unix_directory(path: &Path) -> io::Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
}

#[cfg(all(feature = "portable-qa", any(windows, all(unix, test))))]
pub(super) fn reserve_qa_database(path: &Path) -> io::Result<fs::File> {
    #[cfg(windows)]
    return create_backup_file(path);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)
    }
}

#[cfg(all(feature = "portable-qa", any(windows, all(unix, test))))]
pub(super) fn qa_database_identity(path: &Path) -> io::Result<same_file::Handle> {
    #[cfg(windows)]
    return open_backup_file(path, 1);
    #[cfg(unix)]
    {
        regular_file(path)?;
        same_file::Handle::from_path(path)
    }
}

#[cfg(windows)]
pub(super) use windows::{
    backup_file_identity, create_backup_file, delete_backup_file, open_backup_file,
    pin_retained_backup,
};

#[cfg(windows)]
mod windows {
    use super::*;
    use std::{
        ffi::{c_void, OsStr},
        mem::{offset_of, size_of, MaybeUninit},
        os::windows::{
            ffi::OsStrExt,
            fs::OpenOptionsExt,
            io::{AsRawHandle, FromRawHandle, OwnedHandle},
        },
        ptr, slice,
    };
    use windows_sys::Win32::{
        Foundation::{LocalFree, GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE},
        Security::{
            Authorization::{
                ConvertSecurityDescriptorToStringSecurityDescriptorW,
                ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
                GetSecurityInfo, SE_FILE_OBJECT,
            },
            EqualSid, GetAce, GetSecurityDescriptorControl, GetTokenInformation, IsValidAcl,
            IsValidSid, IsWellKnownSid, TokenUser, WinCreatorOwnerRightsSid, WinLocalSystemSid,
            ACCESS_ALLOWED_ACE, ACE_HEADER, CONTAINER_INHERIT_ACE, DACL_SECURITY_INFORMATION,
            INHERIT_ONLY_ACE, OBJECT_INHERIT_ACE, OWNER_SECURITY_INFORMATION, PSID,
            SECURITY_ATTRIBUTES, SECURITY_MAX_SID_SIZE, SE_DACL_PROTECTED, TOKEN_QUERY, TOKEN_USER,
        },
        Storage::FileSystem::{
            CreateDirectoryW, CreateFileW, FileDispositionInfoEx, GetFileInformationByHandle,
            GetFileType, SetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, CREATE_NEW, DELETE,
            FILE_ALL_ACCESS, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
            FILE_DISPOSITION_FLAG_DELETE, FILE_DISPOSITION_FLAG_POSIX_SEMANTICS,
            FILE_DISPOSITION_INFO_EX, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
            FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
            FILE_SHARE_WRITE, FILE_TYPE_DISK, READ_CONTROL,
        },
        System::Threading::{GetCurrentProcess, OpenProcessToken},
    };
    const DIRECTORY_ACL: &str = "D:P(A;OICI;FA;;;OW)(A;OICI;FA;;;SY)";
    const FILE_ACL: &str = "D:P(A;;FA;;;OW)(A;;FA;;;SY)";
    const PIN_SHARE: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE;
    const BACKUP_SHARE: u32 = PIN_SHARE | FILE_SHARE_DELETE;
    const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;

    fn wide(value: &OsStr) -> Vec<u16> {
        value.encode_wide().chain(Some(0)).collect()
    }

    struct LocalAllocation(*mut c_void);
    impl Drop for LocalAllocation {
        fn drop(&mut self) {
            unsafe { LocalFree(self.0) };
        }
    }

    fn with_user_sid<T>(f: impl FnOnce(PSID) -> io::Result<T>) -> io::Result<T> {
        #[repr(C)]
        struct TokenUserBuffer {
            user: TOKEN_USER,
            sid: [u8; SECURITY_MAX_SID_SIZE as usize],
        }
        unsafe {
            let mut token = ptr::null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
                return Err(io::Error::last_os_error());
            }
            let token = OwnedHandle::from_raw_handle(token.cast());
            let mut buffer = MaybeUninit::<TokenUserBuffer>::uninit();
            let mut length = 0;
            if GetTokenInformation(
                token.as_raw_handle().cast(),
                TokenUser,
                buffer.as_mut_ptr().cast(),
                size_of::<TokenUserBuffer>() as u32,
                &mut length,
            ) == 0 {
                return Err(io::Error::last_os_error());
            }
            // TOKEN_USER points into the live, aligned output buffer.
            let sid = (*buffer.as_ptr().cast::<TOKEN_USER>()).User.Sid;
            if sid.is_null() || IsValidSid(sid) == 0 {
                return Err(unsafe_path());
            }
            f(sid)
        }
    }

    fn with_new_security<T>(
        acl: &str,
        f: impl FnOnce(&SECURITY_ATTRIBUTES) -> io::Result<T>,
    ) -> io::Result<T> {
        with_user_sid(|sid| unsafe {
            // Explicit TokenUser owner, not the token's default owner (which
            // can be Administrators on an elevated profile).
            let mut sid_text = ptr::null_mut();
            if ConvertSidToStringSidW(sid, &mut sid_text) == 0 {
                return Err(io::Error::last_os_error());
            }
            let _sid_allocation = LocalAllocation(sid_text.cast());
            let owner = wide_from_win32(sid_text);
            with_security_descriptor(&format!("O:{owner}{acl}"), f)
        })
    }

    // Both Win32 conversion APIs below return a NUL-terminated allocation.
    unsafe fn wide_from_win32(text: *const u16) -> String {
        let mut len = 0;
        while unsafe { *text.add(len) } != 0 {
            len += 1;
        }
        String::from_utf16_lossy(unsafe { slice::from_raw_parts(text, len) })
    }

    fn with_security_descriptor<T>(
        descriptor: &str,
        f: impl FnOnce(&SECURITY_ATTRIBUTES) -> io::Result<T>,
    ) -> io::Result<T> {
        unsafe {
            let sddl: Vec<u16> = descriptor
                .encode_utf16()
                .chain(Some(0))
                .collect();
            let mut sd = LocalAllocation(ptr::null_mut());
            if ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                1,
                &mut sd.0,
                ptr::null_mut(),
            ) == 0 {
                return Err(io::Error::last_os_error());
            }
            f(&SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: sd.0,
                bInheritHandle: 0,
            })
        }
    }

    pub fn create(path: &Path) -> io::Result<()> {
        with_new_security(DIRECTORY_ACL, |attrs| create_directory(path, attrs))
    }

    pub fn create_management_directory(path: &Path) -> io::Result<()> {
        with_security_descriptor(DIRECTORY_ACL, |attrs| create_directory(path, attrs))
    }

    fn create_directory(path: &Path, attrs: &SECURITY_ATTRIBUTES) -> io::Result<()> {
        if unsafe { CreateDirectoryW(wide(path.as_os_str()).as_ptr(), attrs) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub fn verify_management_directory(path: &Path) -> io::Result<()> {
        let file = fs::OpenOptions::new()
            .access_mode(READ_CONTROL | FILE_READ_ATTRIBUTES)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .share_mode(BACKUP_SHARE)
            .open(path)?;
        verify_type(&file, true, 0)?;
        // Preserve the management lease's original protected owner/SYSTEM
        // DACL contract without requiring that the owner be TokenUser.
        unsafe {
            let mut sd = LocalAllocation(ptr::null_mut());
            let status = GetSecurityInfo(
                file.as_raw_handle().cast(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                &mut sd.0,
            );
            if status != 0 {
                return Err(io::Error::from_raw_os_error(status as i32));
            }
            let mut text = ptr::null_mut();
            if ConvertSecurityDescriptorToStringSecurityDescriptorW(
                sd.0,
                1,
                DACL_SECURITY_INFORMATION,
                &mut text,
                ptr::null_mut(),
            ) == 0 {
                return Err(io::Error::last_os_error());
            }
            let _text_allocation = LocalAllocation(text.cast());
            if wide_from_win32(text) != DIRECTORY_ACL {
                return Err(unsafe_path());
            }
        }
        Ok(())
    }

    pub fn create_backup_file(path: &Path) -> io::Result<fs::File> {
        create_backup_with_dacl(path, FILE_ACL)
    }

    fn create_backup_with_dacl(path: &Path, acl: &str) -> io::Result<fs::File> {
        with_new_security(acl, |attrs| {
            let handle = unsafe {
                CreateFileW(
                    wide(path.as_os_str()).as_ptr(),
                    GENERIC_READ | GENERIC_WRITE,
                    PIN_SHARE,
                    attrs,
                    CREATE_NEW,
                    FILE_FLAG_OPEN_REPARSE_POINT,
                    ptr::null_mut(),
                )
            };
            if handle == INVALID_HANDLE_VALUE {
                return Err(io::Error::last_os_error());
            }
            Ok(unsafe { fs::File::from_raw_handle(handle.cast()) })
        })
    }

    pub fn directory_handle(path: &Path) -> io::Result<fs::File> {
        let file = open_directory_handle(path)?;
        verify_object(&file, true, 0)?;
        Ok(file)
    }

    fn open_directory_handle(path: &Path) -> io::Result<fs::File> {
        // Metadata-only access does not establish a share reservation.
        // FILE_LIST_DIRECTORY is data access and pins the directory's name.
        fs::OpenOptions::new()
            .access_mode(READ_CONTROL | FILE_READ_ATTRIBUTES | FILE_LIST_DIRECTORY)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .share_mode(PIN_SHARE)
            .open(path)
    }

    #[cfg(feature = "portable-qa")]
    pub fn pin_qa_parent(path: &Path) -> io::Result<(std::path::PathBuf, Vec<fs::File>)> {
        use std::path::Prefix;
        use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;

        fn drive_path(path: &Path) -> io::Result<&str> {
            if !path.is_absolute()
                || path.components().any(|c| matches!(c, Component::ParentDir | Component::CurDir))
                || !matches!(path.components().next(),
                Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
            {
                return Err(unsafe_path());
            }
            let text = path.to_str().ok_or_else(unsafe_path)?;
            Ok(text.strip_prefix(r"\\?\").unwrap_or(text))
        }

        let requested = drive_path(path)?;
        let root = path.ancestors().last().ok_or_else(unsafe_path)?;
        let drive = wide(OsStr::new(drive_path(root)?));
        // SAFETY: drive is the NUL-terminated root of a fully qualified drive path.
        if unsafe { GetDriveTypeW(drive.as_ptr()) } != 3 /* DRIVE_FIXED */ {
            return Err(unsafe_path());
        }
        let ancestors: Vec<_> = path.ancestors().collect();
        let mut guards = Vec::with_capacity(ancestors.len());
        // No delete-sharing and no following reparse points. Open in order
        // so an already verified parent stays pinned while its child opens.
        for directory in ancestors.into_iter().rev() {
            let file = open_directory_handle(directory)?;
            verify_type(&file, true, 0)?;
            guards.push(file);
        }
        let canonical = path.canonicalize()?;
        if !drive_path(&canonical)?.eq_ignore_ascii_case(requested) {
            return Err(unsafe_path());
        }
        Ok((canonical, guards))
    }

    pub fn open_backup_file(path: &Path, links: u32) -> io::Result<same_file::Handle> {
        same_file::Handle::from_file(open_backup(path, links, GENERIC_READ, BACKUP_SHARE)?)
    }

    pub fn pin_retained_backup(path: &Path) -> io::Result<same_file::Handle> {
        // Keeps this validated name and its bytes stable through expiration
        // of a different file. Ordinary backup reuse does not take this guard.
        same_file::Handle::from_file(open_backup(path, 1, GENERIC_READ, FILE_SHARE_READ)?)
    }

    fn open_backup(path: &Path, links: u32, access: u32, share: u32) -> io::Result<fs::File> {
        no_links(path)?;
        let file = fs::OpenOptions::new()
            .access_mode(access | READ_CONTROL | FILE_READ_ATTRIBUTES)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .share_mode(share)
            .open(path)?;
        verify_object(&file, false, links)?;
        Ok(file)
    }

    pub fn delete_backup_file(
        path: &Path,
        expected: &same_file::Handle,
        links: u32,
    ) -> io::Result<()> {
        let file = same_file::Handle::from_file(open_backup(path, links, DELETE, BACKUP_SHARE)?)?;
        if &file != expected {
            return Err(unsafe_path());
        }
        // Remove the checked NTFS name via its handle, never by reopening an
        // unverified path. POSIX disposition detaches just this link when
        // this handle closes, even while the other link stays open.
        let disposition = FILE_DISPOSITION_INFO_EX {
            Flags: FILE_DISPOSITION_FLAG_DELETE | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS,
        };
        if unsafe {
            SetFileInformationByHandle(
                file.as_file().as_raw_handle().cast(),
                FileDispositionInfoEx,
                (&disposition as *const FILE_DISPOSITION_INFO_EX).cast(),
                size_of::<FILE_DISPOSITION_INFO_EX>() as u32,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub fn backup_file_identity(file: &fs::File) -> io::Result<[u32; 3]> {
        let info = file_information(file)?;
        Ok([
            info.dwVolumeSerialNumber,
            info.nFileIndexHigh,
            info.nFileIndexLow,
        ])
    }

    fn file_information(file: &fs::File) -> io::Result<BY_HANDLE_FILE_INFORMATION> {
        let mut info = MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
        if unsafe { GetFileInformationByHandle(file.as_raw_handle().cast(), info.as_mut_ptr()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(unsafe { info.assume_init() })
    }

    fn verify_type(file: &fs::File, directory: bool, links: u32) -> io::Result<()> {
        let info = file_information(file)?;
        if unsafe { GetFileType(file.as_raw_handle().cast()) } != FILE_TYPE_DISK
            || info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
            || (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0) != directory
            || (!directory && info.nNumberOfLinks != links)
        {
            return Err(unsafe_path());
        }
        Ok(())
    }

    fn verify_object(file: &fs::File, directory: bool, links: u32) -> io::Result<()> {
        verify_type(file, directory, links)?;
        with_user_sid(|sid| verify_security(file, sid, directory))
    }

    fn verify_security(file: &fs::File, user_sid: PSID, directory: bool) -> io::Result<()> {
        unsafe {
            let mut sd = LocalAllocation(ptr::null_mut());
            let mut owner = ptr::null_mut();
            let mut dacl = ptr::null_mut();
            let status = GetSecurityInfo(
                file.as_raw_handle().cast(),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                &mut owner,
                ptr::null_mut(),
                &mut dacl,
                ptr::null_mut(),
                &mut sd.0,
            );
            if status != 0 {
                return Err(io::Error::from_raw_os_error(status as i32));
            }
            if sd.0.is_null()
                || owner.is_null()
                || IsValidSid(owner) == 0
                || EqualSid(owner, user_sid) == 0
                || dacl.is_null()
                || IsValidAcl(dacl) == 0
            {
                return Err(unsafe_path());
            }
            if directory {
                let mut control = 0;
                let mut revision = 0;
                if GetSecurityDescriptorControl(sd.0, &mut control, &mut revision) == 0
                    || control & SE_DACL_PROTECTED == 0
                {
                    return Err(unsafe_path());
                }
            }
            let (mut owner_access, mut system_access) = (false, false);
            for index in 0..u32::from((*dacl).AceCount) {
                let mut ace = ptr::null_mut();
                if GetAce(dacl, index, &mut ace) == 0 || ace.is_null() {
                    return Err(unsafe_path());
                }
                let header = &*ace.cast::<ACE_HEADER>();
                let sid_offset = offset_of!(ACCESS_ALLOWED_ACE, SidStart);
                let ace_size = usize::from(header.AceSize);
                // Validate the bounded SID header and subauthorities before
                // passing the pointer into the Win32 SID APIs.
                if header.AceType != ACCESS_ALLOWED_ACE_TYPE || ace_size < sid_offset + 8 {
                    return Err(unsafe_path());
                }
                let sid = ace.cast::<u8>().add(sid_offset);
                let sub_authorities = usize::from(*sid.add(1));
                if ace_size < sid_offset + 8 + sub_authorities * size_of::<u32>()
                    || IsValidSid(sid.cast()) == 0
                {
                    return Err(unsafe_path());
                }

                let flags = u32::from(header.AceFlags);
                let inherit = OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE;
                let usable = (*ace.cast::<ACCESS_ALLOWED_ACE>()).Mask == FILE_ALL_ACCESS
                    && flags & INHERIT_ONLY_ACE == 0
                    && (!directory || flags & inherit == inherit);
                let is_owner = EqualSid(sid.cast(), owner) != 0
                    || IsWellKnownSid(sid.cast(), WinCreatorOwnerRightsSid) != 0;
                let is_system = IsWellKnownSid(sid.cast(), WinLocalSystemSid) != 0;
                if !is_owner && !is_system {
                    // Fail closed on all other trustees/ACE types. Inherited
                    // owner/SYSTEM allows are intentionally accepted on files.
                    return Err(unsafe_path());
                }
                owner_access |= usable && is_owner;
                system_access |= usable && is_system;
            }
            if !owner_access || !system_access {
                return Err(unsafe_path());
            }
        }
        Ok(())
    }

    #[cfg(test)]
    #[test]
    fn windows_backup_directory_guard_denies_rename_until_dropped() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("backups");
        let renamed = root.path().join("renamed");
        let guard = open_private_directory(&dir).unwrap();
        assert!(fs::rename(&dir, &renamed).is_err());
        assert!(dir.is_dir() && !renamed.exists());
        drop(guard);
        fs::rename(&dir, &renamed).unwrap();
    }

    #[cfg(test)]
    #[test]
    fn windows_backup_stage_guard_denies_rename_until_dropped() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("backups");
        let _dir = open_private_directory(&dir).unwrap();
        let path = dir.join("staging.tmp");
        let renamed = dir.join("renamed");
        let guard = create_backup_file(&path).unwrap();
        // SQLite-style read/write access must still work while the name is pinned.
        fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .open(&path)
            .unwrap();
        assert!(fs::rename(&path, &renamed).is_err());
        assert!(path.is_file() && !renamed.exists());
        drop(guard);
        fs::rename(&path, &renamed).unwrap();
    }

    #[cfg(test)]
    #[test]
    fn windows_management_directory_uses_legacy_dacl_not_backup_owner_policy() {
        use windows_sys::Win32::Security::WinWorldSid;
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("legacy-management");
        create_management_directory(&dir).unwrap();
        // This is the runtime's real entry point, including verification of
        // the descriptor produced under the account's default owner.
        private_directory(&dir).unwrap();
        let handle = open_directory_handle(&dir).unwrap();
        let mut group = [0u32; SECURITY_MAX_SID_SIZE as usize / size_of::<u32>()];
        let group = test_sid(&mut group, WinWorldSid);
        assert!(verify_security(&handle, group, true).is_err());
        verify_management_directory(&dir).unwrap();
    }

    #[cfg(test)]
    #[test]
    fn windows_backup_accepts_inherited_owner_system_aces() {
        use windows_sys::Win32::Security::INHERITED_ACE;

        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("backups");
        let _dir = open_private_directory(&dir).unwrap();
        let path = dir.join("inherited.sqlite3");
        // Specify the owner without a DACL, allowing the parent to supply it.
        let file = create_backup_with_dacl(&path, "").unwrap();
        unsafe {
            let mut sd = LocalAllocation(ptr::null_mut());
            let mut dacl = ptr::null_mut();
            let status = GetSecurityInfo(
                file.as_raw_handle().cast(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                ptr::null_mut(),
                ptr::null_mut(),
                &mut dacl,
                ptr::null_mut(),
                &mut sd.0,
            );
            assert_eq!(status, 0, "GetSecurityInfo failed: {status}");
            assert!(!sd.0.is_null());
            assert!(!dacl.is_null() && IsValidAcl(dacl) != 0);
            assert!((*dacl).AceCount > 0, "expected inherited ACEs");
            for index in 0..u32::from((*dacl).AceCount) {
                let mut ace = ptr::null_mut();
                assert_ne!(GetAce(dacl, index, &mut ace), 0);
                assert!(!ace.is_null());
                assert_ne!(u32::from((*ace.cast::<ACE_HEADER>()).AceFlags) & INHERITED_ACE, 0);
            }
        }
        drop(file);
        open_backup_file(&path, 1).expect("inherited owner and SYSTEM ACEs are private");
    }

    #[cfg(test)]
    #[test]
    fn windows_directory_and_file_reject_mismatched_owner_sid() {
        use windows_sys::Win32::Security::WinBuiltinAdministratorsSid;
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("backups");
        let directory = open_private_directory(&dir).unwrap();
        let path = dir.join("file.sqlite3");
        let file = create_backup_file(&path).unwrap();

        // Verify both real NTFS descriptors against a group SID without
        // forcing ownership changes or relying on SeRestorePrivilege.
        let mut group = [0u32; SECURITY_MAX_SID_SIZE as usize / size_of::<u32>()];
        let group = test_sid(&mut group, WinBuiltinAdministratorsSid);
        for (handle, is_directory) in [(&directory, true), (&file, false)] {
            assert_eq!(
                verify_security(handle, group, is_directory)
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::PermissionDenied
            );
        }
    }

    #[cfg(test)]
    fn test_sid(buffer: &mut [u32], kind: windows_sys::Win32::Security::WELL_KNOWN_SID_TYPE) -> PSID {
        use windows_sys::Win32::Security::CreateWellKnownSid;
        let mut group_len = SECURITY_MAX_SID_SIZE;
        assert!(std::mem::size_of_val(buffer) >= group_len as usize);
        let group = buffer.as_mut_ptr().cast();
        assert_ne!(
            unsafe {
                CreateWellKnownSid(
                    kind,
                    ptr::null_mut(),
                    group,
                    &mut group_len,
                )
            },
            0
        );
        group
    }
}
