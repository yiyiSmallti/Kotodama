//! Which program would get the next input? Only a known bare desktop has no owner.

use std::sync::Arc;

use anyhow::{ensure, Context, Result};

pub(crate) trait Windows: Send + Sync {
    /// Whoever may get a click there, none on the bare desktop. More than one if the system does not
    /// tell which of the windows let the mouse through.
    fn at(&self, at: (i32, i32)) -> Result<Vec<u32>>;
    /// A panel can have the keyboard without its application being in front.
    fn focused(&self) -> Result<Vec<u32>>;
}

#[derive(Clone, Default)]
pub struct KeepOff {
    pids: Arc<[u32]>,
    windows: Option<Arc<dyn Windows>>,
}

impl KeepOff {
    pub fn new(pids: Vec<u32>) -> Self {
        if pids.is_empty() {
            return Self::default();
        }
        Self {
            pids: pids.into(),
            #[cfg(feature = "native")]
            windows: Some(Arc::<crate::hand::System>::default()),
            #[cfg(not(feature = "native"))]
            windows: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn fake(pids: &[u32], windows: impl Windows + 'static) -> Self {
        Self {
            pids: pids.into(),
            windows: Some(Arc::new(windows)),
        }
    }

    pub(crate) fn enabled(&self) -> bool {
        !self.pids.is_empty()
    }

    fn windows(&self) -> Result<&dyn Windows> {
        self.windows.as_deref().context("no window API available")
    }

    pub(crate) fn owner(&self, pid: u32) -> Result<()> {
        if !self.enabled() {
            return Ok(());
        }
        ensure!(pid != 0, "unknown window owner");
        ensure!(
            !self.pids.contains(&pid),
            "refusing input to protected PID {pid}"
        );
        Ok(())
    }

    pub(crate) fn mouse(&self, at: (i32, i32)) -> Result<()> {
        if self.enabled() {
            let pids = self
                .windows()
                .and_then(|w| w.at(at))
                .with_context(|| format!("cannot determine mouse target at {at:?}"))?;
            for pid in pids {
                self.owner(pid)?;
            }
        }
        Ok(())
    }

    pub(crate) fn keyboard(&self) -> Result<()> {
        if self.enabled() {
            let pids = self
                .windows()
                .and_then(Windows::focused)
                .context("cannot determine keyboard focus")?;
            ensure!(!pids.is_empty(), "unknown keyboard focus");
            for pid in pids {
                self.owner(pid)?;
            }
        }
        Ok(())
    }
}
