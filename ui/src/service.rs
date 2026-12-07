//! The firewall service (`sandcastle firewall-service`, see
//! `sandcastle::firewall`), registered with macOS through SMAppService. The
//! plist is in the bundle at `Contents/Library/LaunchDaemons`; macOS runs the
//! bundle's CLI as root once the owner allows it in System Settings. After
//! that, unlocking needs no admin prompt.

use std::path::PathBuf;

use serde::Serialize;

const PLIST: &str = "io.github.cburkhal.sandcastle.firewall.plist";

/// The service's plist in this bundle: `Contents/Library/LaunchDaemons`,
/// next to `Contents/MacOS` where the app runs from.
fn bundled_plist() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let contents = exe.parent()?.parent()?;
    Some(contents.join("Library/LaunchDaemons").join(PLIST)).filter(|plist| plist.is_file())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub enum State {
    /// Not turned on.
    Off,
    /// Registered; the owner still has to allow it in System Settings.
    NeedsApproval,
    On,
    /// This build has no service (a development build, or not macOS).
    Unavailable,
}

#[cfg(target_os = "macos")]
mod imp {
    use objc2::rc::Retained;
    use objc2::runtime::AnyObject;
    use objc2::{class, msg_send};
    use objc2_foundation::{NSError, NSString};

    use super::State;

    #[link(name = "ServiceManagement", kind = "framework")]
    extern "C" {}

    use super::PLIST;

    fn service() -> Retained<AnyObject> {
        let name = NSString::from_str(PLIST);
        // SAFETY: a documented class method taking an NSString and returning an SMAppService.
        unsafe { msg_send![class!(SMAppService), daemonServiceWithPlistName: &*name] }
    }

    pub fn state() -> State {
        // SAFETY: `status` is a documented property of type SMAppServiceStatus (NSInteger).
        let status: isize = unsafe { msg_send![&*service(), status] };
        // 0 not registered, 1 enabled, 2 requires approval, 3 not found.
        // macOS answers "not found" for a daemon that was never registered,
        // not only for a missing plist, so 3 is off here; whether the plist
        // is in the bundle is checked separately (`super::state`).
        match status {
            1 => State::On,
            2 => State::NeedsApproval,
            _ => State::Off,
        }
    }

    fn describe(error: Retained<NSError>) -> String {
        error.localizedDescription().to_string()
    }

    pub fn register() -> Result<(), String> {
        // SAFETY: documented method with an NSError out parameter.
        let result: Result<(), Retained<NSError>> = unsafe { msg_send![&*service(), registerAndReturnError: _] };
        result.map_err(describe)
    }

    pub fn unregister() -> Result<(), String> {
        // SAFETY: documented method with an NSError out parameter.
        let result: Result<(), Retained<NSError>> = unsafe { msg_send![&*service(), unregisterAndReturnError: _] };
        result.map_err(describe)
    }

    pub fn open_settings() {
        // SAFETY: documented class method without arguments.
        unsafe {
            let _: () = msg_send![class!(SMAppService), openSystemSettingsLoginItems];
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod imp {
    use super::State;

    pub fn state() -> State {
        State::Unavailable
    }
    pub fn register() -> Result<(), String> {
        Err("the firewall service needs macOS".into())
    }
    pub fn unregister() -> Result<(), String> {
        Ok(())
    }
    pub fn open_settings() {}
}

/// The service's state. A build without the CLI or the plist in its bundle
/// (a development build) has none.
pub fn state() -> State {
    if crate::bundled_cli().is_none() || bundled_plist().is_none() {
        return State::Unavailable;
    }
    imp::state()
}

/// Turn the service on: register it, then show System Settings where the
/// owner allows it. macOS reports a registration that waits for approval as
/// an error; the state tells.
pub fn turn_on() -> Result<State, String> {
    if state() == State::Unavailable {
        return Err("this copy of the app has no firewall service (a development build?)".into());
    }
    let result = imp::register();
    let now = imp::state();
    match now {
        State::On => Ok(now),
        State::NeedsApproval => {
            imp::open_settings();
            Ok(now)
        }
        _ => Err(result.err().unwrap_or_else(|| "macOS did not register the firewall service".into())),
    }
}

pub fn turn_off() -> Result<(), String> {
    imp::unregister()
}

pub fn open_settings() {
    imp::open_settings()
}
