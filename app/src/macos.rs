use block2::RcBlock;
use objc2::runtime::{AnyObject, Bool};
use objc2::{class, msg_send};

// Same enumeration and capacity as xcap's macOS ImplMonitor::all. This
// queries geometry only, without taking a screenshot or requesting access.
#[cfg(not(test))]
pub fn capture_origins() -> Vec<(i32, i32)> {
    use nsh_platform_macos::objc2_foundation::NSRect;

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGGetActiveDisplayList(max: u32, ids: *mut u32, count: *mut u32) -> i32;
        fn CGDisplayBounds(display: u32) -> NSRect;
    }
    let mut ids = [0; 16];
    let mut count = 0;
    // SAFETY: both outputs are writable and max is the allocated capacity.
    if unsafe { CGGetActiveDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut count) } != 0 {
        return Vec::new();
    }
    ids.into_iter()
        .take(count as usize)
        .map(|id| {
            // SAFETY: CGDisplayBounds takes a display identifier by value.
            let p = unsafe { CGDisplayBounds(id) }.origin;
            (p.x.round() as i32, p.y.round() as i32)
        })
        .collect()
}

/// NSH keeps a window of its own for the main window, and shows it, blank, when the app is opened
/// again with none on the screen. Ours is always closed, so that one should never be seen, and it
/// must not stay either: the model may not click where the App has a window.
///
/// Call this while no other window is open.
pub fn hide_host() {
    each(|window| unsafe {
        // Neither the menu bar's item nor a popup can be the main window.
        let main: Bool = msg_send![window, canBecomeMainWindow];
        if main.as_bool() {
            let _: () = msg_send![window, setAlphaValue: 0.0f64];
            let _: () = msg_send![window, setIgnoresMouseEvents: Bool::YES];
        }
    });
}

/// Takes it off the screen again.
pub fn put_host_away() {
    each(|window| unsafe {
        let alpha: f64 = msg_send![window, alphaValue];
        let main: Bool = msg_send![window, canBecomeMainWindow];
        if main.as_bool() && alpha == 0.0 {
            let _: () = msg_send![window, orderOut: std::ptr::null::<AnyObject>()];
        }
    });
}

fn each(act: impl Fn(*mut AnyObject) + 'static) {
    let block = RcBlock::new(move || unsafe {
        let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
        let windows: *mut AnyObject = msg_send![app, windows];
        let count: usize = msg_send![windows, count];
        for i in 0..count {
            act(msg_send![windows, objectAtIndex: i]);
        }
    });
    unsafe {
        let queue: *mut AnyObject = msg_send![class!(NSOperationQueue), mainQueue];
        let _: () = msg_send![queue, addOperationWithBlock: &*block];
    }
}
