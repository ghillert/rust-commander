use anyhow::{Context, Result};
use objc2::rc::autoreleasepool;
use objc2_foundation::{
    NSArray, NSData, NSDictionary, NSPropertyListMutabilityOptions, NSPropertyListSerialization,
    NSString, ns_string,
};
use std::{
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

pub(super) fn mount(path: &Path) -> Result<Vec<PathBuf>> {
    let plist = super::output(
        Command::new("/usr/bin/hdiutil")
            .args([
                "attach",
                "-readonly",
                "-noautoopen",
                "-mount",
                "required",
                "-plist",
            ])
            .arg(path)
            .stdin(Stdio::null()),
    )?;
    volumes(&plist)
}

fn volumes(plist: &[u8]) -> Result<Vec<PathBuf>> {
    autoreleasepool(|_| {
        // SAFETY: We do not request the optional output format.
        let value = unsafe {
            NSPropertyListSerialization::propertyListWithData_options_format_error(
                &NSData::with_bytes(plist),
                NSPropertyListMutabilityOptions::Immutable,
                std::ptr::null_mut(),
            )
        }
        .map_err(|error| anyhow::anyhow!("{}", error.localizedDescription()))?;
        let volumes = value
            .downcast::<NSDictionary>()
            .ok()
            .and_then(|record| record.objectForKey(ns_string!("system-entities")))
            .and_then(|entities| entities.downcast::<NSArray>().ok())
            .context("macOS did not return disk image volumes.")?;
        Ok(volumes
            .iter()
            .filter_map(|entity| {
                let entity = entity.downcast::<NSDictionary>().ok()?;
                let path = entity
                    .objectForKey(ns_string!("mount-point"))?
                    .downcast::<NSString>()
                    .ok()?;
                let path = PathBuf::from(path.to_string());
                path.is_absolute().then_some(path)
            })
            .collect())
    })
}
