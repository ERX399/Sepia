use super::{File, Path, denied, io};
use std::{
    ffi::c_void,
    fs::OpenOptions,
    mem::{size_of, zeroed},
    os::windows::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt},
        io::{AsRawHandle, FromRawHandle},
    },
    ptr::{addr_of, null_mut},
};
use windows_sys::Win32::{
    Foundation::{GetHandleInformation, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, LocalFree},
    Security::{
        ACCESS_ALLOWED_ACE, ACL,
        Authorization::{
            ConvertStringSecurityDescriptorToSecurityDescriptorW, ConvertStringSidToSidW,
            GetSecurityInfo, SE_FILE_OBJECT,
        },
        DACL_SECURITY_INFORMATION, EqualSid, GetAce, GetSecurityDescriptorControl,
        OWNER_SECURITY_INFORMATION, SE_DACL_PROTECTED, SECURITY_ATTRIBUTES,
    },
    Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, CREATE_NEW, CreateDirectoryW, CreateFileW, DELETE,
        FILE_ALL_ACCESS, FILE_APPEND_DATA, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_REPARSE_POINT,
        FILE_DELETE_CHILD, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_READ_ATTRIBUTES, FILE_WRITE_ATTRIBUTES, FILE_WRITE_DATA, FILE_WRITE_EA,
        GetFileInformationByHandle, READ_CONTROL, WRITE_DAC, WRITE_OWNER,
    },
    System::SystemServices::ACCESS_ALLOWED_ACE_TYPE,
};

/// Rights that let an account create, replace or remove entries, the Windows
/// counterpart of the group/other write bits a mode 0700 directory clears.
const WRITE_ACCESS: u32 = FILE_WRITE_DATA
    | FILE_APPEND_DATA
    | FILE_DELETE_CHILD
    | FILE_WRITE_EA
    | FILE_WRITE_ATTRIBUTES
    | DELETE
    | WRITE_DAC
    | WRITE_OWNER;

struct Local(*mut c_void);

impl Drop for Local {
    fn drop(&mut self) {
        // SAFETY: these allocations come from the Win32 security APIs below.
        unsafe { LocalFree(self.0) };
    }
}

fn sid() -> io::Result<String> {
    crate::db_settings::current_windows_sid().map_err(io::Error::other)
}

fn wide(value: &std::ffi::OsStr) -> io::Result<Vec<u16>> {
    let mut units: Vec<_> = value.encode_wide().collect();
    if units.contains(&0) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "embedded NUL"));
    }
    units.push(0);
    Ok(units)
}

fn create<T>(
    path: &Path,
    inheritance: &str,
    operation: impl FnOnce(*const u16, &SECURITY_ATTRIBUTES) -> io::Result<T>,
) -> io::Result<T> {
    let user = sid()?;
    let sddl = format!("O:{user}D:P(A;{inheritance};FA;;;{user})");
    let text = wide(sddl.as_ref())?;
    let name = wide(path.as_os_str())?;
    let mut descriptor = null_mut();
    // SAFETY: both strings and the returned descriptor live throughout creation.
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            text.as_ptr(),
            1,
            &mut descriptor,
            null_mut(),
        )
    } == 0
    {
        return Err(denied("could not construct private ACL"));
    }
    let descriptor = Local(descriptor);
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: 0,
    };
    // Capture the creation error (including AlreadyExists) before LocalFree.
    operation(name.as_ptr(), &attributes)
}

pub(super) fn try_create_private_file(path: &Path) -> io::Result<File> {
    create(path, "", |name, attributes| {
        // SAFETY: create supplies a terminated path and a live security descriptor.
        let handle = unsafe {
            CreateFileW(
                name,
                0x4000_0000 | READ_CONTROL | FILE_READ_ATTRIBUTES,
                0,
                attributes,
                CREATE_NEW,
                FILE_ATTRIBUTE_NORMAL,
                null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the successful CREATE_NEW transferred this handle to us.
        Ok(unsafe { File::from_raw_handle(handle) })
    })
}

pub(super) fn create_directory(path: &Path) -> io::Result<()> {
    create(path, "OICI", |name, attributes| {
        // SAFETY: same lifetime as for CreateFileW above.
        if unsafe { CreateDirectoryW(name, attributes) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    })
}

pub(super) type Identity = (u32, u32, u32);

pub(super) fn identity(file: &File) -> io::Result<Identity> {
    // SAFETY: this POD is initialized by the API on success.
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { zeroed() };
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((
        info.dwVolumeSerialNumber,
        info.nFileIndexHigh,
        info.nFileIndexLow,
    ))
}

pub(super) fn entry_identity(path: &Path) -> io::Result<Identity> {
    let file = OpenOptions::new()
        .access_mode(0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    identity(&file)
}

pub(super) fn open(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

pub(super) fn check_directory(path: &Path) -> io::Result<()> {
    let directory = OpenOptions::new()
        .access_mode(READ_CONTROL | FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    check_acl(&directory, true)
}

pub(super) fn check_new(file: &File) -> io::Result<()> {
    let mut flags = 0;
    // SAFETY: file owns the handle and flags is writable.
    if unsafe { GetHandleInformation(file.as_raw_handle(), &mut flags) } == 0
        || flags & HANDLE_FLAG_INHERIT != 0
    {
        return Err(denied("private handle must not be inheritable"));
    }
    check_private(file)
}

pub(super) fn check_private(file: &File) -> io::Result<()> {
    check_acl(file, false)
}

fn check_acl(file: &File, directory: bool) -> io::Result<()> {
    let metadata = file.metadata()?;
    if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || (directory && !metadata.is_dir())
        || (!directory && !metadata.is_file())
    {
        return Err(denied("unexpected private file type"));
    }
    let current = wide(sid()?.as_ref())?;
    let mut user = null_mut();
    // SAFETY: current is terminated. Local owns the converted SID.
    if unsafe { ConvertStringSidToSidW(current.as_ptr(), &mut user) } == 0 {
        return Err(denied("could not resolve the service account"));
    }
    let user = Local(user);
    let mut owner = null_mut();
    let mut acl: *mut ACL = null_mut();
    let mut descriptor = null_mut();
    // SAFETY: owner and acl borrow the descriptor until its LocalFree.
    let error = unsafe {
        GetSecurityInfo(
            file.as_raw_handle(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            null_mut(),
            &mut acl,
            null_mut(),
            &mut descriptor,
        )
    };
    if error != 0 {
        return Err(denied("could not inspect private ACL"));
    }
    let descriptor = Local(descriptor);
    let (mut control, mut revision) = (0, 0);
    // SAFETY: all inspected pointers are from GetSecurityInfo on a live handle.
    unsafe {
        if owner.is_null()
            || acl.is_null()
            || GetSecurityDescriptorControl(descriptor.0, &mut control, &mut revision) == 0
            || (!directory && (control & SE_DACL_PROTECTED == 0 || (*acl).AceCount != 1))
            || (EqualSid(user.0, owner) == 0 && !(directory && is_privileged(owner)))
        {
            return Err(denied("private file owner or DACL is invalid"));
        }
        for index in 0..(*acl).AceCount {
            let mut entry = null_mut();
            if GetAce(acl, u32::from(index), &mut entry) == 0 {
                return Err(denied("could not inspect private ACL entry"));
            }
            let ace = entry.cast::<ACCESS_ALLOWED_ACE>();
            if (*ace).Header.AceType != ACCESS_ALLOWED_ACE_TYPE as u8 {
                return Err(denied("unsupported private ACL entry"));
            }
            let principal = addr_of!((*ace).SidStart).cast_mut().cast();
            if EqualSid(user.0, principal) == 0 {
                // An existing service directory, like a mode 0755 parent on Unix, may
                // let other accounts list and read it, and may grant SYSTEM and
                // Administrators access; none of them may be able to write to it.
                if !directory || ((*ace).Mask & WRITE_ACCESS != 0 && !is_privileged(principal)) {
                    return Err(denied("another account has access to the private file"));
                }
            } else if !directory && ((*ace).Mask != FILE_ALL_ACCESS || (*ace).Header.AceFlags != 0)
            {
                return Err(denied(
                    "expected a single full-access service account grant",
                ));
            }
        }
    }
    Ok(())
}

// SYSTEM and Administrators are the accounts Windows itself makes the owner of
// everything an elevated service creates.
// SAFETY: caller passes a valid SID from the live ACL or the owner.
unsafe fn is_privileged(principal: *mut c_void) -> bool {
    use windows_sys::Win32::Security::{
        IsWellKnownSid, WinBuiltinAdministratorsSid, WinLocalSystemSid,
    };
    unsafe {
        IsWellKnownSid(principal, WinLocalSystemSid) != 0
            || IsWellKnownSid(principal, WinBuiltinAdministratorsSid) != 0
    }
}
