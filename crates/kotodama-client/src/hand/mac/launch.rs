//! Only the live macOS hands reach this module. Never search Launch Services
//! by display name or bundle ID, or pass a document to the selected app.

use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use anyhow::{ensure, Context, Result};
use kotodama_proto::MacApp;

use crate::executor::interrupted;
use crate::input::ActionTiming;

fn bundle(app: MacApp) -> &'static str {
    match app {
        MacApp::TextEdit => "/System/Applications/TextEdit.app",
        MacApp::Calculator => "/System/Applications/Calculator.app",
        MacApp::Freeform => "/System/Applications/Freeform.app",
        MacApp::Preview => "/System/Applications/Preview.app",
        MacApp::Notes => "/System/Applications/Notes.app",
        // Use the system bundle directly, never a replacement in /Applications.
        MacApp::Safari => "/System/Cryptexes/App/System/Applications/Safari.app",
        MacApp::Finder => "/System/Library/CoreServices/Finder.app",
    }
}

fn request(timing: &ActionTiming, app: MacApp) -> Result<Command> {
    // Invoke the system opener directly. No shell, PATH lookup, user
    // arguments, documents, URLs or inherited environment.
    let mut command = Command::new("/usr/bin/open");
    command
        .arg("-a")
        .arg(bundle(app))
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    timing.check_launch(app)?;
    Ok(command)
}

pub(crate) fn launch_app(timing: &ActionTiming, app: MacApp) -> Result<()> {
    // A missing system bundle must never fall back to name-based lookup.
    ensure!(
        std::path::Path::new(bundle(app)).is_dir(),
        "{} is unavailable on this Mac",
        app.name()
    );
    let mut opener = request(timing, app)?
        .spawn()
        .context("starting the macOS app opener")?;
    let status = wait_for_opener(timing, Duration::from_secs(5), || opener.try_wait())
        .inspect_err(|_| {
            // Only reap our helper. Once macOS accepts a launch, closing
            // the user's application would risk discarding their work.
            let _ = opener.kill();
            let _ = opener.wait();
        })?;
    ensure!(status.success(), "could not open {} ({status})", app.name());
    Ok(())
}

fn wait_for_opener(
    timing: &ActionTiming,
    timeout: Duration,
    mut poll: impl FnMut() -> std::io::Result<Option<ExitStatus>>,
) -> Result<ExitStatus> {
    let started = Instant::now();
    loop {
        if timing.cancelled() {
            return Err(interrupted("cancelled during app launch"));
        }
        if let Some(status) = poll().context("waiting for the macOS app opener")? {
            return Ok(status);
        }
        ensure!(started.elapsed() < timeout, "macOS app opener timed out");
        timing.pause(Duration::from_millis(10));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::FrameHint;
    use std::sync::atomic::Ordering;
    use std::sync::Arc;

    #[test]
    fn launch_app_builds_only_fixed_system_requests_without_running_them() {
        for app in [
            MacApp::TextEdit,
            MacApp::Calculator,
            MacApp::Freeform,
            MacApp::Preview,
            MacApp::Notes,
            MacApp::Safari,
            MacApp::Finder,
        ] {
            let timing = ActionTiming {
                authorized_app: Some(app),
                ..Default::default()
            };
            let command = request(&timing, app).unwrap();
            assert_eq!(command.get_program(), "/usr/bin/open");
            assert_eq!(command.get_args().collect::<Vec<_>>(), ["-a", bundle(app)]);
            let folder = match app {
                MacApp::Finder => "/System/Library/CoreServices",
                MacApp::Safari => "/System/Cryptexes/App/System/Applications",
                _ => "/System/Applications",
            };
            assert_eq!(bundle(app), format!("{folder}/{}.app", app.name()));
        }
    }

    #[test]
    fn launch_app_stops_waiting_on_cancellation_timeout_or_opener_error() {
        let timing = ActionTiming::default();
        let mut calls = 0;
        let err = wait_for_opener(&timing, Duration::from_secs(5), || {
            calls += 1;
            timing.epoch.store(1, Ordering::SeqCst);
            Ok(None)
        })
        .unwrap_err();
        assert!(err.is::<crate::executor::Refused>());
        assert_eq!(calls, 1);

        let timing = ActionTiming::default();
        let err = wait_for_opener(&timing, Duration::ZERO, || Ok(None)).unwrap_err();
        assert!(err.to_string().contains("timed out"));
        let err = wait_for_opener(&timing, Duration::ZERO, || {
            Err(std::io::Error::other("fake"))
        })
        .unwrap_err();
        assert!(err.is::<std::io::Error>());
    }

    #[test]
    fn launch_app_rechecks_authorization_cancel_and_strict_frame_before_spawn() {
        let app = MacApp::TextEdit;
        let mut timing = ActionTiming::default();
        assert!(request(&timing, app).is_err());
        timing.authorized_app = Some(MacApp::Finder);
        assert!(request(&timing, app).is_err());
        timing.authorized_app = Some(app);
        timing.epoch.store(1, Ordering::SeqCst);
        assert!(request(&timing, app)
            .unwrap_err()
            .is::<crate::executor::Refused>());
        timing.my_epoch = 1;
        let hint = Arc::new(FrameHint::default());
        hint.next_seq.store(9, Ordering::SeqCst);
        hint.mark_any_change();
        timing.strict_frame = Some((hint, 8));
        assert!(request(&timing, app)
            .unwrap_err()
            .is::<crate::executor::Refused>());
    }
}
