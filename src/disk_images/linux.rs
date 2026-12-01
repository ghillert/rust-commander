use anyhow::{Context, Result};
use gtk4::{
    gio::{self, prelude::*},
    glib::{
        Variant,
        variant::{Handle, ObjectPath, ToVariant},
    },
};
use std::{
    collections::BTreeMap,
    ffi::OsStr,
    fs::File,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
};

const SERVICE: &str = "org.freedesktop.UDisks2";
const LOOP: &str = "org.freedesktop.UDisks2.Loop";
const FILESYSTEM: &str = "org.freedesktop.UDisks2.Filesystem";
// Some mounts involve an authorization prompt.
const TIMEOUT_MS: i32 = 120_000;
type Properties = BTreeMap<String, Variant>;
type Interfaces = BTreeMap<String, Properties>;

pub(super) fn mount(path: &Path) -> Result<Vec<PathBuf>> {
    let path = path.canonicalize()?;
    let bus = gio::bus_get_sync(gio::BusType::System, None::<&gio::Cancellable>)
        .context("The UDisks system service is required to mount disk images on Linux.")?;
    let objects = call(
        &bus,
        "/org/freedesktop/UDisks2",
        "org.freedesktop.DBus.ObjectManager",
        "GetManagedObjects",
        None,
    )
    .context("The UDisks system service is required to mount disk images on Linux.")?;
    let (objects,) = objects
        .get::<(BTreeMap<ObjectPath, Interfaces>,)>()
        .context("UDisks did not return its devices.")?;
    let mut existing = None;
    for (device, interfaces) in objects {
        let backing = interfaces
            .get(LOOP)
            .and_then(|properties| properties.get("BackingFile"))
            .and_then(Variant::get::<Vec<u8>>);
        if backing.as_deref().map(native_path) != Some(path.as_path()) {
            continue;
        }
        if let Some(points) = interfaces
            .get(FILESYSTEM)
            .and_then(|properties| properties.get("MountPoints"))
            .and_then(Variant::get::<Vec<Vec<u8>>>)
        {
            let paths: Vec<_> = points
                .iter()
                .map(|point| native_path(point))
                .filter(|path| path.is_absolute())
                .map(Path::to_owned)
                .collect();
            if !paths.is_empty() {
                return Ok(paths);
            }
        }
        existing = Some(device);
    }

    let created = existing.is_none();
    let device = match existing {
        Some(device) => device,
        None => setup_loop(&bus, &path)?,
    };
    let options = Properties::from([("options".into(), "ro".to_variant())]);
    let result = call(
        &bus,
        &device,
        FILESYSTEM,
        "Mount",
        Some(&(options,).to_variant()),
    )
    .and_then(|reply| {
        let (path,) = reply
            .get::<(String,)>()
            .context("UDisks did not return a mount path.")?;
        let path = PathBuf::from(path);
        anyhow::ensure!(path.is_absolute(), "UDisks returned an invalid mount path.");
        Ok(vec![path])
    });
    if created {
        let empty = Properties::new();
        // The kernel can release our loop once the user unmounts the filesystem.
        if result.is_ok() {
            let _ = call(
                &bus,
                &device,
                LOOP,
                "SetAutoclear",
                Some(&(true, empty).to_variant()),
            );
        } else {
            let _ = call(&bus, &device, LOOP, "Delete", Some(&(empty,).to_variant()));
        }
    }
    result
}

fn setup_loop(bus: &gio::DBusConnection, path: &Path) -> Result<ObjectPath> {
    let fds = gio::UnixFDList::new();
    let fd = fds.append(File::open(path)?)?;
    let options = Properties::from([("read-only".into(), true.to_variant())]);
    let (reply, _) = bus.call_with_unix_fd_list_sync(
        Some(SERVICE),
        "/org/freedesktop/UDisks2/Manager",
        "org.freedesktop.UDisks2.Manager",
        "LoopSetup",
        Some(&(Handle(fd), options).to_variant()),
        None,
        gio::DBusCallFlags::NONE,
        TIMEOUT_MS,
        Some(&fds),
        None::<&gio::Cancellable>,
    )?;
    let (device,) = reply
        .get::<(ObjectPath,)>()
        .context("UDisks did not return a loop device.")?;
    Ok(device)
}

fn call(
    bus: &gio::DBusConnection,
    device: &str,
    interface: &str,
    method: &str,
    args: Option<&Variant>,
) -> Result<Variant> {
    Ok(bus.call_sync(
        Some(SERVICE),
        device,
        interface,
        method,
        args,
        None,
        gio::DBusCallFlags::NONE,
        TIMEOUT_MS,
        None::<&gio::Cancellable>,
    )?)
}

fn native_path(bytes: &[u8]) -> &Path {
    Path::new(OsStr::from_bytes(bytes.strip_suffix(&[0]).unwrap_or(bytes)))
}
