//! The model and the user at one desktop, at the same time, each with a program of their own.
//!
//! This is the real thing: windows, a cursor, a keyboard. The test needs them for itself, so it
//! only runs if it is told to, on a computer that nobody uses:
//!
//! ```sh
//! KOTODAMA_DESKTOP=1 cargo test -p kotodama-client --features native,overlay --test desktop
//! ```
//!
//! It starts itself again for each of the two programs, and for the user's hands. With the feature
//! `overlay` everything is done a second time, with the overlay on the screen, and with `ROUNDS=3`
//! three more times. `ONLY=menu` picks those that have this in their names.

#[cfg(any(target_os = "macos", windows))]
mod desk;
#[cfg(all(feature = "overlay", any(target_os = "macos", windows)))]
mod shown;
#[cfg_attr(target_os = "macos", path = "macos.rs")]
#[cfg_attr(windows, path = "windows.rs")]
#[cfg(any(target_os = "macos", windows))]
mod system;

fn main() {
    // An X server knows the user by the devices, and a test has none to offer.
    #[cfg(any(target_os = "macos", windows))]
    desk::main();
}
