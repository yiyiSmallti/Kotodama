//! Check the app itself before launching either child. Only a button may ask.

#[cfg(any(target_os = "macos", test))]
use kotodama_app_core::Permission;
use kotodama_app_core::Permissions;

use crate::session::Safety;

pub const WAYLAND: &str = "Wayland 下窗口保护无法识别目标窗口，App 只能演练。";

pub fn wayland() -> bool {
    cfg!(target_os = "linux")
        && (std::env::var_os("WAYLAND_DISPLAY").is_some()
            || std::env::var_os("WAYLAND_SOCKET").is_some()
            || std::env::var("XDG_SESSION_TYPE").is_ok_and(|s| s.eq_ignore_ascii_case("wayland")))
}

pub fn missing(s: &Safety, granted: &Permissions) -> bool {
    s.screen && granted.screen == Some(false)
        || s.live && granted.accessibility == Some(false)
        || s.mic && granted.microphone == Some(false)
}

pub fn check(s: &Safety) -> Result<(), &'static str> {
    #[cfg(target_os = "macos")]
    let status = mac::status;
    #[cfg(not(target_os = "macos"))]
    let status = Permissions::default;
    preflight(s, wayland(), status)
}

fn preflight(
    s: &Safety,
    wayland: bool,
    status: impl FnOnce() -> Permissions,
) -> Result<(), &'static str> {
    if s.live && wayland {
        return Err(WAYLAND);
    }
    if (s.screen || s.live || s.mic) && missing(s, &status()) {
        return Err("请先在「权限」中允许本次会话需要的项目。");
    }
    Ok(())
}

#[cfg(target_os = "macos")]
pub mod mac {
    use block2::RcBlock;
    use nsh_platform_macos::objc2_foundation::{
        NSBundle, NSDictionary, NSNumber, NSString, ns_string,
    };
    use objc2::{class, msg_send, runtime::Bool};

    use super::{Permission, Permissions};

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGPreflightScreenCaptureAccess() -> bool;
        fn CGRequestScreenCaptureAccess() -> bool;
    }

    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        static kAXTrustedCheckOptionPrompt: &'static NSString;
        fn AXIsProcessTrustedWithOptions(options: Option<&NSDictionary<NSString, NSNumber>>) -> u8;
    }

    #[link(name = "AVFoundation", kind = "framework")]
    unsafe extern "C" {
        static AVMediaTypeAudio: &'static NSString;
    }

    pub fn status() -> Permissions {
        unsafe {
            let mic: isize = msg_send![class!(AVCaptureDevice), authorizationStatusForMediaType: AVMediaTypeAudio];
            Permissions {
                screen: Some(CGPreflightScreenCaptureAccess()),
                accessibility: Some(AXIsProcessTrustedWithOptions(None) != 0),
                microphone: Some(mic == 3), // AVAuthorizationStatusAuthorized
            }
        }
    }

    pub fn request(permission: Permission) -> Result<(), &'static str> {
        unsafe {
            match permission {
                Permission::Screen => {
                    CGRequestScreenCaptureAccess();
                }
                Permission::Accessibility => {
                    let options = NSDictionary::from_slices(
                        &[kAXTrustedCheckOptionPrompt],
                        &[&*NSNumber::new_bool(true)],
                    );
                    AXIsProcessTrustedWithOptions(Some(&options));
                }
                Permission::Microphone => {
                    // An unbundled development binary has no usage description.
                    if NSBundle::mainBundle()
                        .objectForInfoDictionaryKey(ns_string!("NSMicrophoneUsageDescription"))
                        .is_none()
                    {
                        return Err("此版本缺少麦克风用途说明，请使用安装包中的 App。");
                    }
                    // The page polls the status even after this call returns.
                    let done = RcBlock::new(|_: Bool| {});
                    let _: () = msg_send![class!(AVCaptureDevice),
                        requestAccessForMediaType: AVMediaTypeAudio, completionHandler: &*done];
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wayland_refuses_live_before_starting() {
        let live = Safety {
            live: true,
            ..Safety::default()
        };
        assert_eq!(preflight(&live, true, Permissions::default), Err(WAYLAND));
        assert!(preflight(&live, false, Permissions::default).is_ok());
    }

    #[test]
    fn synthetic_rehearsal_needs_nothing_and_each_device_is_independent() {
        let denied = Permissions {
            screen: Some(false),
            accessibility: Some(false),
            microphone: Some(false),
        };
        let mut s = Safety::default();
        assert!(!missing(&s, &denied));
        assert!(preflight(&s, true, || panic!("no permissions needed")).is_ok());
        for permission in [
            Permission::Screen,
            Permission::Accessibility,
            Permission::Microphone,
        ] {
            let mut granted = denied.clone();
            s = Safety::default();
            match permission {
                Permission::Screen => {
                    s.screen = true;
                    granted.screen = Some(true);
                }
                Permission::Accessibility => {
                    s.live = true;
                    granted.accessibility = Some(true);
                }
                Permission::Microphone => {
                    s.mic = true;
                    granted.microphone = Some(true);
                }
            }
            assert!(preflight(&s, false, || denied.clone()).is_err());
            assert!(preflight(&s, false, || granted).is_ok());
        }
    }
}
