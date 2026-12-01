//! Determine which sidebar mounts the user can eject or unmount on macOS.

use super::{
    DriveRemoval, MountedDrive,
    network_mounts::{macos_mount_path, macos_mounts},
};
use anyhow::{Result, bail};
use objc2::rc::autoreleasepool;
use objc2_app_kit::NSWorkspace;
use objc2_foundation::{
    NSArray, NSNumber, NSURL, NSURLVolumeIsEjectableKey, NSURLVolumeIsInternalKey,
    NSURLVolumeIsRemovableKey,
};
use std::{
    collections::HashMap,
    ffi::{CStr, CString},
    os::unix::ffi::OsStrExt,
    path::PathBuf,
    ptr::NonNull,
};

fn volume_url(path: &CStr) -> objc2::rc::Retained<NSURL> {
    let path = NonNull::new(path.as_ptr().cast_mut()).unwrap();
    // SAFETY: path is a NUL-terminated native filesystem path, valid for the call.
    unsafe {
        NSURL::fileURLWithFileSystemRepresentation_isDirectory_relativeToURL(path, true, None)
    }
}

fn removal_option(path: &CStr, mount: &libc::statfs) -> Option<DriveRemoval> {
    if mount.f_flags & (libc::MNT_DONTBROWSE | libc::MNT_ROOTFS | libc::MNT_AUTOMOUNTED) as u32 != 0
    {
        return None;
    }
    let eject = mount.f_flags & libc::MNT_LOCAL as u32 != 0;
    if eject {
        // SAFETY: these immutable Foundation keys are available on all supported macOS versions.
        let [ejectable, removable, internal] = unsafe {
            [
                NSURLVolumeIsEjectableKey,
                NSURLVolumeIsRemovableKey,
                NSURLVolumeIsInternalKey,
            ]
        };
        let keys = NSArray::from_slice(&[ejectable, removable, internal]);
        let values = volume_url(path).resourceValuesForKeys_error(&keys).ok()?;
        let flag = |key| {
            values
                .objectForKey(key)?
                .downcast::<NSNumber>()
                .ok()
                .map(|value| value.boolValue())
        };
        if flag(ejectable) != Some(true)
            && flag(removable) != Some(true)
            && flag(internal) != Some(false)
        {
            return None;
        }
    }
    let source = mount
        .f_mntfromname
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| c as u8)
        .collect();
    Some(DriveRemoval { eject, source })
}

pub(super) fn removal_options() -> HashMap<PathBuf, DriveRemoval> {
    autoreleasepool(|_| {
        macos_mounts()
            .into_iter()
            .filter_map(|mount| {
                let path = macos_mount_path(&mount);
                if !path.is_absolute() || path.parent().is_none() {
                    return None;
                }
                let action =
                    removal_option(&CString::new(path.as_os_str().as_bytes()).ok()?, &mount)?;
                Some((path, action))
            })
            .collect()
    })
}

pub(super) fn remove(drive: &MountedDrive) -> Result<()> {
    autoreleasepool(|_| {
        let path = CString::new(drive.path.as_os_str().as_bytes())?;
        // Verify the exact mount and its source again before touching the filesystem.
        let Some(mount) = macos_mounts()
            .into_iter()
            .find(|m| macos_mount_path(m) == drive.path)
        else {
            bail!("The volume is no longer mounted");
        };
        let Some(action) =
            removal_option(&path, &mount).filter(|action| Some(action) == drive.removal.as_ref())
        else {
            bail!("The mounted volume changed or is no longer ejectable");
        };
        if action.eject {
            NSWorkspace::sharedWorkspace()
                .unmountAndEjectDeviceAtURL_error(&volume_url(&path))
                .map_err(|error| anyhow::anyhow!("{}", error.localizedDescription()))?;
        // SAFETY: path is a NUL-terminated mount point. Zero flags request a normal unmount.
        } else if unsafe { libc::unmount(path.as_ptr(), 0) } != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(())
    })
}
