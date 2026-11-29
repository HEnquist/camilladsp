// CamillaDSP - A flexible tool for processing audio
// Copyright (C) 2026 Henrik Enquist
//
// This file is part of CamillaDSP.
//
// CamillaDSP is free software; you can redistribute it and/or modify it
// under the terms of either:
//
// a) the GNU General Public License version 3,
//    or
// b) the Mozilla Public License Version 2.0.
//
// You should have received copies of the GNU General Public License and the
// Mozilla Public License along with this program. If not, see
// <https://www.gnu.org/licenses/> and <https://www.mozilla.org/MPL/2.0/>.

// Registry of loaded ASIO drivers, keyed by device name.
//
// The Steinberg SDK keeps a process-wide singleton (an `AsioDrivers` instance plus the
// global `theAsioDriver` pointer) and exposes every driver call as a free function, which
// is why only one driver could be open at a time. The azo crate instead hands out an owned
// handle per instance, so this module keeps one entry per device name and capture
// and playback can use different devices.
//
// A registry is still needed rather than passing handles around: ASIO callbacks are bare
// function pointers with no user-data argument, and in full-duplex mode the capture and
// playback threads share a single instance.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};

use azo::driver::{Driver, Metadata, UnsafeHandle};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};

use crate::config::ConfigError;

/// A driver instance that can be moved between threads.
///
/// azo leaves its handles `!Send`, since a COM object normally belongs to the apartment that
/// created it. That does not apply to ASIO, see [`com_init_this_thread`], so the handle is
/// wrapped here to let the capture and playback threads share it.
struct AsioInstance(UnsafeHandle);

// SAFETY: ASIO interfaces cannot be marshalled, every call is a direct vtable call on the
// calling thread, and COM is initialised on every thread that uses an instance and stays
// initialised for the life of the process. Calls into one instance are serialised by the
// mutex in `DriverHandle`.
unsafe impl Send for AsioInstance {}

/// One loaded driver. The inner mutex serialises calls into a single instance, which
/// matters when capture and playback share one device in full-duplex mode.
type DriverHandle = Arc<Mutex<AsioInstance>>;

static DRIVERS: LazyLock<Mutex<HashMap<String, DriverHandle>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Initialise COM on the calling thread as a Single-Threaded Apartment.
///
/// ASIO drivers are COM objects that expect an STA. Instances are created with
/// [`UnsafeHandle::new`], so this module owns the COM lifecycle instead of azo. Every
/// thread that calls into a driver calls this first, and nothing here ever calls
/// `CoUninitialize`, so COM stays initialised for as long as the process runs. That is what
/// `UnsafeHandle::new` requires, and it means an instance can be created on one thread and
/// used or dropped on another, which is what full-duplex mode does.
///
/// Sharing an instance between threads is fine for ASIO specifically: the interfaces cannot
/// be marshalled at all (no method returns an `HRESULT`), so every call is a direct vtable
/// call on the calling thread, and hosts are expected to drive them from their own threads.
///
/// Safe to call more than once per thread; COM keeps a per-thread reference count.
///
/// Fails with `RPC_E_CHANGED_MODE` if the thread is already in a multi-threaded apartment.
/// That should not happen, every thread that gets here either starts out with no apartment
/// or has been through this function, but if it does then the assumption the rest of this
/// module rests on no longer holds, so the caller is told rather than left guessing.
pub(crate) fn com_init_this_thread() -> Result<(), ConfigError> {
    let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    trace!("CoInitializeEx returned 0x{:08x}", hr.0);
    if hr.is_err() {
        return Err(ConfigError::new(&format!(
            "Failed to initialise COM as a single-threaded apartment, \
             CoInitializeEx returned 0x{:08x}",
            hr.0
        )));
    }
    Ok(())
}

/// Drivers that ignore `setSampleRate` unless the instance is recreated.
///
/// The Steinberg built-in (generic) driver returns success and then reports the new rate
/// from `getSampleRate`, while the hardware keeps clocking at the old one. Recreating the
/// instance is the only thing that makes it switch, see the workaround in
/// `open_asio_device`.
///
/// This is deliberately an allow list rather than something applied to every driver. The
/// quirk appears to be rare: PortAudio's ASIO backend has no handling for it at all, and it
/// has been exercised against far more drivers than we have. Recreating an instance is also
/// not free of risk, ASIO4ALL deadlocks when asked to do it, so the reload is only done for
/// drivers known to need it.
const NEEDS_RATE_RELOAD: &[&str] = &["steinberg built-in"];

/// Drivers that are refused outright.
///
/// ASIO4ALL tolerates only one instance per process. It keeps the audio device open until
/// `ASIOStop` is called or its DLL is unloaded, which its author has confirmed on the
/// ASIO4ALL forum, so releasing an instance that was initialised but never started leaves
/// the device held, and creating the next one either deadlocks in `ASIOInit` or takes the
/// process down. A failed configuration followed by a corrected one reproduces that
/// crash every time, and `ASIOStop` before the release does not reliably help, it worked
/// once in three attempts.
///
/// Keeping the instance around to reuse it does not work either: it belongs to the COM
/// apartment of the device thread that created it, and that thread exits at the end of
/// every session. Making this driver safe would mean owning every ASIO instance on a
/// dedicated thread that lives as long as the process.
///
/// That is a lot of machinery for a driver that gives CamillaDSP nothing. All ASIO4ALL does
/// is make an ordinary WDM device reachable from applications that only speak ASIO, and
/// CamillaDSP already speaks Wasapi, where exclusive mode is just as bit-perfect with one
/// emulation layer less. Anyone pointing this backend at ASIO4ALL is better served by the
/// Wasapi backend, so the driver is refused with a message that says so.
const UNSUPPORTED_DRIVERS: &[&str] = &["asio4all"];

/// Case-insensitive substring match of a device name against a list of driver names.
///
/// Substring rather than equality because the same driver is named inconsistently: ASIO4ALL
/// appears as `ASIO4ALL v2` in the registry key and from `getDriverName`, but as
/// `Asio4all v2` in the description that device names are taken from.
fn matches_driver(devname: &str, names: &[&str]) -> bool {
    let lowercase = devname.to_lowercase();
    names.iter().any(|name| lowercase.contains(name))
}

/// Whether this driver needs to be recreated for a sample rate change to take effect.
pub(crate) fn needs_rate_reload(devname: &str) -> bool {
    matches_driver(devname, NEEDS_RATE_RELOAD)
}

/// Whether this driver is refused, see [`UNSUPPORTED_DRIVERS`].
pub(crate) fn is_unsupported_driver(devname: &str) -> bool {
    matches_driver(devname, UNSUPPORTED_DRIVERS)
}

/// Look up a loaded driver by device name.
fn lookup(devname: &str) -> Option<DriverHandle> {
    DRIVERS.lock().unwrap().get(devname).cloned()
}

/// Run `f` with the driver loaded for `devname`.
///
/// The registry lock is released before `f` runs, so calls to different devices do not
/// block each other. The per-driver lock is held for the duration of the call, so `f` must
/// not call back into this module for the same device.
pub(crate) fn with_driver<T>(
    devname: &str,
    f: impl FnOnce(&UnsafeHandle) -> Result<T, ConfigError>,
) -> Result<T, ConfigError> {
    let Some(handle) = lookup(devname) else {
        return Err(ConfigError::new(&format!(
            "No ASIO driver is loaded for device '{devname}'"
        )));
    };
    let guard = handle.lock().unwrap();
    f(&guard.0)
}

/// Whether a driver is currently loaded for `devname`.
pub(crate) fn driver_is_loaded(devname: &str) -> bool {
    lookup(devname).is_some()
}

/// List the names of all registered ASIO drivers.
///
/// The names are the `description` values under `HKLM\SOFTWARE\ASIO`, which is the same
/// string the SDK's driver list reports, so device names in existing configs stay valid.
pub fn list_device_names() -> Vec<String> {
    match Metadata::enumerate() {
        Ok(drivers) => drivers
            .iter()
            .map(|driver| driver.description.to_string_lossy())
            .collect(),
        Err(err) => {
            debug!("Failed to enumerate ASIO drivers: {err}");
            Vec::new()
        }
    }
}

/// Load an ASIO driver by name and initialise it.
///
/// Any instance previously loaded for the same name is released first. Drivers loaded for
/// other device names are left alone.
pub fn load_driver_by_name(name: &str) -> Result<(), ConfigError> {
    trace!("load_driver_by_name: loading '{name}'");
    if is_unsupported_driver(name) {
        return Err(ConfigError::new(&format!(
            "The ASIO driver '{name}' is not supported, use the Wasapi backend for this \
             device instead"
        )));
    }
    teardown_asio_driver(name);
    com_init_this_thread()?;

    let drivers = Metadata::enumerate()
        .map_err(|err| ConfigError::new(&format!("Failed to enumerate ASIO drivers: {err}")))?;
    let metadata = drivers
        .into_iter()
        .find(|driver| driver.description == name)
        .ok_or_else(|| ConfigError::new(&format!("No ASIO driver named '{name}' is registered")))?;

    // SAFETY: `com_init_this_thread` above initialised COM on this thread, and nothing in
    // this process ever calls `CoUninitialize`, so COM stays initialised for as long as the
    // instance lives. `SafeHandle` is not used because the COM guard it holds is `!Send`,
    // which would tie the instance to this thread.
    let driver = unsafe { UnsafeHandle::new(&metadata.clsid) }.map_err(|err| {
        ConfigError::new(&format!(
            "Failed to create an instance of ASIO driver '{name}': {err}"
        ))
    })?;

    if !driver.init(None) {
        let detail = driver.last_error();
        return Err(ConfigError::new(&format!(
            "Failed to initialise ASIO driver '{name}': {}",
            detail.to_string_lossy()
        )));
    }

    debug!(
        "Loaded ASIO driver '{}', version {}.",
        driver.name().to_string_lossy(),
        driver.version()
    );
    DRIVERS
        .lock()
        .unwrap()
        .insert(name.to_string(), Arc::new(Mutex::new(AsioInstance(driver))));
    trace!("load_driver_by_name: '{name}' loaded and initialised");
    Ok(())
}

/// Release the driver loaded for `devname`, if any.
///
/// Dropping the handle releases the COM object. Safe to call when nothing is loaded.
pub(crate) fn teardown_asio_driver(devname: &str) {
    // Take the handle out under the registry lock, then let it drop after the guard is
    // released, so the COM release does not run while the registry is locked.
    let previous = DRIVERS.lock().unwrap().remove(devname);
    if previous.is_some() {
        trace!("teardown_asio_driver: releasing the instance for '{devname}'");
    } else {
        trace!("teardown_asio_driver: no driver loaded for '{devname}', nothing to do");
    }
}
