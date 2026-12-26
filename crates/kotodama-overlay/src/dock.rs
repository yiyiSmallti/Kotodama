//! The island slides horizontally along the top. A drag consumes the click
//! even if it returns to the starting point or ends on an approval button.

use crate::scene::{Rect, Reply};

pub(crate) const INSET: f32 = 12.0;
const SLOP: f32 = 5.0;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Dock {
    Left,
    #[default]
    Center,
    Right,
}

impl Dock {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Center => "center",
            Self::Right => "right",
        }
    }

    /// Keep the outer edge anchored as captions and questions expand.
    pub(crate) fn left(self, screen: f32, width: f32, drag: Option<&Gesture>) -> f32 {
        let mid = ((screen - width) / 2.0).max(0.0);
        let margin = INSET.min(mid);
        let right = 2.0 * mid - margin;
        if let Some(left) = drag.and_then(|g| g.left(width)) {
            return left.clamp(margin, right);
        }
        match self {
            Self::Left => margin,
            Self::Center => mid,
            Self::Right => right,
        }
    }
}

pub(crate) struct Gesture {
    down: [f32; 2],
    grip: f32,
    x: Option<f32>,
    pub target: Option<Reply>,
}

impl Gesture {
    pub fn new(at: [f32; 2], isle: Rect, target: Option<Reply>) -> Self {
        Self {
            down: at,
            grip: ((at[0] - isle.x) / isle.w.max(1.0)).clamp(0.0, 1.0),
            x: None,
            target,
        }
    }

    pub fn update(&mut self, [x, y]: [f32; 2]) {
        if self.x.is_some() || (x - self.down[0]).hypot(y - self.down[1]) >= SLOP {
            self.x = Some(x);
        }
    }

    fn left(&self, width: f32) -> Option<f32> {
        Some(self.x? - self.grip * width)
    }

    pub fn drop_at(&self, screen: f32, width: f32) -> Option<Dock> {
        let left = self.left(width)?;
        let travel = screen - width - 2.0 * INSET;
        let fraction = if travel > SLOP {
            (left - INSET) / travel
        } else {
            self.x? / screen.max(1.0)
        };
        Some(if fraction < 0.25 {
            Dock::Left
        } else if fraction > 0.75 {
            Dock::Right
        } else {
            Dock::Center
        })
    }
}
