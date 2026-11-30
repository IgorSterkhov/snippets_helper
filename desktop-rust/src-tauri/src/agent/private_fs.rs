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
    let parent = path.parent().ok_or_else(unsafe_path)?;
    no_links(parent)?;
    match fs::symlink_metadata(path) {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => create_private_directory(path)?,
        Err(e) => return Err(e),
    }
    no_links(path)?;
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_dir() {
        return Err(unsafe_path());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o777 != 0o700 {
            return Err(unsafe_path());
        }
    }
    #[cfg(windows)]
    windows::verify_directory_acl(path)?;
    Ok(())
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

#[cfg(windows)]
mod windows {
    use super::*;
    use std::{os::windows::ffi::OsStrExt, ptr};
    use windows_sys::Win32::{
        Foundation::LocalFree,
        Security::{
            Authorization::{
                ConvertSecurityDescriptorToStringSecurityDescriptorW,
                ConvertStringSecurityDescriptorToSecurityDescriptorW, GetNamedSecurityInfoW,
                SE_FILE_OBJECT,
            },
            DACL_SECURITY_INFORMATION, SECURITY_ATTRIBUTES,
        },
        Storage::FileSystem::CreateDirectoryW,
    };
    // OW means this object's owner; inheritance keeps every backup owner-private.
    const ACL: &str = "D:P(A;OICI;FA;;;OW)(A;OICI;FA;;;SY)";
    fn wide(value: &std::ffi::OsStr) -> Vec<u16> {
        value.encode_wide().chain(Some(0)).collect()
    }
    pub fn create(path: &Path) -> io::Result<()> {
        unsafe {
            let mut sd = ptr::null_mut();
            if ConvertStringSecurityDescriptorToSecurityDescriptorW(
                wide(std::ffi::OsStr::new(ACL)).as_ptr(),
                1,
                &mut sd,
                ptr::null_mut(),
            ) == 0
            {
                return Err(io::Error::last_os_error());
            }
            let attrs = SECURITY_ATTRIBUTES {
                nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: sd,
                bInheritHandle: 0,
            };
            let ok = CreateDirectoryW(wide(path.as_os_str()).as_ptr(), &attrs);
            let error = io::Error::last_os_error();
            LocalFree(sd);
            if ok == 0 {
                return Err(error);
            }
        }
        Ok(())
    }
    pub fn verify_directory_acl(path: &Path) -> io::Result<()> {
        unsafe {
            let mut sd = ptr::null_mut();
            let status = GetNamedSecurityInfoW(
                wide(path.as_os_str()).as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                &mut sd,
            );
            if status != 0 {
                return Err(io::Error::from_raw_os_error(status as i32));
            }
            let mut text = ptr::null_mut();
            let ok = ConvertSecurityDescriptorToStringSecurityDescriptorW(
                sd,
                1,
                DACL_SECURITY_INFORMATION,
                &mut text,
                ptr::null_mut(),
            );
            let error = io::Error::last_os_error();
            LocalFree(sd);
            if ok == 0 {
                return Err(error);
            }
            let mut len = 0;
            while *text.add(len) != 0 {
                len += 1;
            }
            let value = String::from_utf16_lossy(std::slice::from_raw_parts(text, len));
            LocalFree(text as _);
            if value != ACL {
                return Err(unsafe_path());
            }
        }
        Ok(())
    }
}
