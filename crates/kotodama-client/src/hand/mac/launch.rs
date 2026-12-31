//! Fixed bundles during partial speech. Confirmed names resolve locally.
//! Only a verified absolute application path can reach the system opener.
mod catalog;
use std::path::PathBuf;
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use anyhow::{ensure, Context, Result};
use kotodama_proto::MacApp;

use crate::executor::interrupted;
use crate::input::ActionTiming;

fn bundle(app: &MacApp) -> Result<PathBuf> {
    Ok(match app {
        MacApp::TextEdit => "/System/Applications/TextEdit.app",
        MacApp::Calculator => "/System/Applications/Calculator.app",
        MacApp::Freeform => "/System/Applications/Freeform.app",
        MacApp::Preview => "/System/Applications/Preview.app",
        MacApp::Notes => "/System/Applications/Notes.app",
        // Use the system bundle directly, never a replacement in /Applications.
        MacApp::Safari => "/System/Cryptexes/App/System/Applications/Safari.app",
        MacApp::Finder => "/System/Library/CoreServices/Finder.app",
        MacApp::Installed(name) => return catalog::lookup(name),
        MacApp::DefaultBrowser => return catalog::browser(),
    }
    .into())
}

fn request(timing: &ActionTiming, app: &MacApp) -> Result<(Command, PathBuf)> {
    // Invoke the system opener directly. No shell, PATH lookup, user
    // arguments, documents, URLs or inherited environment.
    timing.check_launch(app)?;
    let path = bundle(app)?;
    ensure!(path.is_absolute(), "application path must be absolute");
    let mut command = Command::new("/usr/bin/open");
    command
        .arg("-a")
        .arg(&path)
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    timing.check_launch(app)?;
    Ok((command, path))
}

pub(crate) fn launch_app(timing: &ActionTiming, app: MacApp) -> Result<()> {
    let (mut command, path) = request(timing, &app)?;
    let expected = path
        .canonicalize()
        .context("application unavailable on this Mac")?;
    timing.check_launch(&app)?;
    let switching = matches!(app, MacApp::Installed(_) | MacApp::DefaultBrowser)
        && catalog::frontmost().as_ref() != Some(&expected);
    let mut opener = command.spawn().context("starting the macOS app opener")?;
    let status = wait_for_opener(timing, Duration::from_secs(5), || opener.try_wait())
        .inspect_err(|_| {
            // Only reap our helper. Once macOS accepts a launch, closing
            // the user's application would risk discarding their work.
            let _ = opener.kill();
            let _ = opener.wait();
        })?;
    ensure!(status.success(), "could not open {} ({status})", app.name());
    if matches!(app, MacApp::Installed(_) | MacApp::DefaultBrowser) {
        // A successful opener can return while the previous app is still
        // visible. Only release the post-action frame floor after focus moves.
        timing.sent_input();
        wait_for_focus(timing, Duration::from_secs(3), || {
            catalog::frontmost().as_ref() == Some(&expected)
        })?;
        // Across Spaces, macOS can report the new foreground PID while
        // the previous desktop is still sliding across the captured frame.
        // Keep checking focus and the physical hand during the transition.
        if switching {
            let start = Instant::now();
            while start.elapsed() < Duration::from_millis(650) {
                timing.pause(Duration::from_millis(40));
                if timing.cancelled() {
                    return Err(interrupted("cancelled after app launch"));
                }
                timing.check_user()?;
                ensure!(
                    catalog::frontmost().as_ref() == Some(&expected),
                    "foreground changed after launch"
                );
            }
        }
    }
    Ok(())
}

fn wait_for_focus(
    timing: &ActionTiming,
    timeout: Duration,
    mut active: impl FnMut() -> bool,
) -> Result<()> {
    let start = Instant::now();
    let mut seen = false;
    loop {
        if timing.cancelled() {
            return Err(interrupted("cancelled after app launch"));
        }
        timing.check_user()?;
        let current = active();
        if current && seen {
            return Ok(());
        }
        seen = current;
        ensure!(
            start.elapsed() < timeout,
            "application did not come to the foreground"
        );
        timing.pause(Duration::from_millis(30));
    }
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
                authorized_app: Some(app.clone()),
                ..Default::default()
            };
            let (command, _) = request(&timing, &app).unwrap();
            assert_eq!(command.get_program(), "/usr/bin/open");
            assert_eq!(
                command.get_args().collect::<Vec<_>>(),
                ["-a", bundle(&app).unwrap().to_str().unwrap()]
            );
            let folder = match app {
                MacApp::Finder => "/System/Library/CoreServices",
                MacApp::Safari => "/System/Cryptexes/App/System/Applications",
                _ => "/System/Applications",
            };
            assert_eq!(
                bundle(&app).unwrap().to_str().unwrap(),
                format!("{folder}/{}.app", app.name())
            );
        }
    }

    #[test]
    fn wait_until_the_requested_app_has_stable_focus_or_stop() {
        let timing = ActionTiming::default();
        let mut observed = [false, true, false, true, true].into_iter();
        wait_for_focus(&timing, Duration::from_secs(2), || observed.next().unwrap()).unwrap();
        assert!(observed.next().is_none());
        assert!(wait_for_focus(&timing, Duration::ZERO, || false).is_err());
        let err = wait_for_focus(&timing, Duration::from_secs(2), || {
            timing.epoch.store(1, Ordering::SeqCst);
            true
        })
        .unwrap_err();
        assert!(err.is::<crate::executor::Refused>());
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
        assert!(request(&timing, &app).is_err());
        timing.authorized_app = Some(MacApp::Finder);
        assert!(request(&timing, &app).is_err());
        timing.authorized_app = Some(app.clone());
        timing.epoch.store(1, Ordering::SeqCst);
        assert!(request(&timing, &app)
            .unwrap_err()
            .is::<crate::executor::Refused>());
        timing.my_epoch = 1;
        let hint = Arc::new(FrameHint::default());
        hint.next_seq.store(9, Ordering::SeqCst);
        hint.mark_any_change();
        timing.strict_frame = Some((hint, 8));
        assert!(request(&timing, &app)
            .unwrap_err()
            .is::<crate::executor::Refused>());
    }
}
