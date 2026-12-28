//! The client numbers xcap monitors. NSH's display order is not that order.
//! On Mac both APIs give us the same top-left desktop coordinates in points.
use nsh_core::desktop::{Display, DisplayId};
use nsh_core::element::desktop;
use nsh_core::prelude::{Bounds, Points};

use crate::session::Safety;

#[derive(Clone, Debug, PartialEq)]
pub struct Target {
    pub id: DisplayId,
    pub label: String,
    bounds: Bounds<Points>,
    scale: f32,
}

#[derive(Clone, PartialEq)]
pub struct Screens {
    displays: Vec<Display>,
    // An unmapped screen must keep its slot or subsequent client indices shift.
    order: Vec<Option<DisplayId>>,
}

impl Screens {
    pub fn current() -> Self {
        let displays = desktop::displays();
        #[cfg(all(target_os = "macos", not(test)))]
        let origins = crate::macos::capture_origins();
        // Tests use NSH's synthetic displays only. Other platforms do not
        // offer a picker until we can match their native capture backend.
        #[cfg(any(not(target_os = "macos"), test))]
        let origins = displays.iter().map(origin).collect::<Vec<_>>();
        Self::match_origins(displays, &origins)
    }

    fn match_origins(displays: Vec<Display>, origins: &[(i32, i32)]) -> Self {
        let order = origins
            .iter()
            .map(|&pos| {
                let mut matches = displays.iter().filter(|d| origin(d) == pos);
                let display = matches.next()?;
                (matches.next().is_none() && origins.iter().filter(|&&p| p == pos).count() == 1)
                    .then_some(display.id)
            })
            .collect();
        Self { displays, order }
    }

    fn by_id(&self, id: DisplayId) -> Option<&Display> {
        let mut matches = self.displays.iter().filter(|d| d.id == id);
        let screen = matches.next()?;
        matches.next().is_none().then_some(screen)
    }

    fn primary(&self) -> Option<&Display> {
        self.displays.iter().find(|d| d.primary)
    }

    pub fn options(&self) -> impl Iterator<Item = (usize, Target)> + '_ {
        (0..self.order.len()).filter_map(|i| Some((i, self.target(Some(i))?)))
    }

    pub fn target(&self, monitor: Option<usize>) -> Option<Target> {
        let screen = match monitor {
            Some(index) => self.by_id((*self.order.get(index)?)?)?,
            None => self.primary()?,
        };
        let number = match monitor {
            Some(index) => format!("显示器 {}", index + 1),
            None => "主屏幕".to_owned(),
        };
        let (x, y) = origin(screen);
        let location = if monitor.is_none() {
            ""
        } else if screen.primary {
            " · 主屏"
        } else if x < 0 {
            " · 左侧"
        } else if y < 0 {
            " · 上方"
        } else if x > 0 {
            " · 右侧"
        } else {
            " · 下方"
        };
        let name = screen.name.trim();
        let suffix = if name.is_empty() {
            String::new()
        } else {
            format!(" · {name}")
        };
        let size = screen.bounds.size;
        Some(Target {
            id: screen.id,
            label: format!(
                "{number}{suffix} · {} × {} 点{location}",
                size.width.0, size.height.0
            ),
            bounds: screen.bounds,
            scale: screen.scale_factor,
        })
    }

    // An open client captures its original display, but uses the origin
    // and scale from startup to map input. A new client resolves the index
    // again, so recheck that as well while connecting or reconnecting.
    pub fn session_matches(&self, safety: &Safety, connected: bool) -> bool {
        let Some(target) = &safety.target else {
            return true;
        };
        if !connected {
            return self.target(safety.monitor).as_ref() == Some(target);
        }
        self.by_id(target.id).is_some_and(|screen| {
            !safety.live || (screen.bounds == target.bounds && screen.scale_factor == target.scale)
        })
    }

    // Fallback is exclusively for presenting the popup, never for capture.
    // The running client owns the display it opened even after settings change.
    pub fn popup(&self, safety: &Safety) -> Option<Display> {
        if cfg!(target_os = "macos") && safety.screen {
            let id = match &safety.target {
                Some(target) => Some(target.id),
                None => safety
                    .monitor
                    .and_then(|i| self.order.get(i).copied().flatten()),
            };
            if let Some(screen) = id.and_then(|id| self.by_id(id)) {
                return Some(screen.clone());
            }
        }
        self.primary().or_else(|| self.displays.first()).cloned()
    }
}

fn origin(screen: &Display) -> (i32, i32) {
    let p = screen.bounds.origin;
    (p.x.0.round() as i32, p.y.0.round() as i32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nsh_core::prelude::*;

    fn screen(id: u64, x: f32, y: f32, w: f32, h: f32) -> Display {
        let area = bounds(point(px(x), px(y)), size(px(w), px(h)));
        let mut d = Display::new(DisplayId(id), area, area, id == 1);
        d.name = format!("屏幕 {id}");
        d
    }

    #[test]
    fn match_capture_order_without_compacting_ambiguous_or_absent_indices() {
        let main = screen(1, 0., 0., 1440., 900.);
        let left = screen(2, -800., 82., 800., 600.);
        let above = screen(3, 0., -480., 640., 480.);
        let screens = Screens::match_origins(
            vec![main.clone(), left.clone(), above.clone()],
            &[(0, 0), (0, -480), (999, 42), (-800, 82)],
        );
        assert_eq!(screens.target(None).unwrap().id, main.id);
        assert_eq!(screens.target(Some(1)).unwrap().id, above.id);
        assert!(screens.target(Some(2)).is_none());
        assert!(screens.target(Some(usize::MAX)).is_none());
        assert!(screens.target(Some(3)).unwrap().label.contains("左侧"));
        assert_eq!(
            screens.options().map(|(i, _)| i).collect::<Vec<_>>(),
            [0, 1, 3]
        );
        let mirrored = Screens::match_origins(
            vec![main.clone(), left.clone(), left],
            &[(0, 0), (-800, 82)],
        );
        assert!(mirrored.target(Some(1)).is_none());
        let duplicate = Screens::match_origins(vec![main], &[(0, 0), (0, 0)]);
        assert!(duplicate.target(Some(0)).is_none());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn popup_uses_the_session_display_even_if_indices_or_settings_change() {
        let main = screen(1, 0., 0., 1440., 900.);
        let left = screen(2, -320., 82., 320., 410.);
        let original =
            Screens::match_origins(vec![main.clone(), left.clone()], &[(0, 0), (-320, 82)]);
        let mut safety = Safety {
            screen: true,
            monitor: Some(1),
            ..Default::default()
        };
        assert_eq!(original.popup(&safety), Some(left.clone()));
        safety.target = original.target(safety.monitor);
        let reordered =
            Screens::match_origins(vec![main.clone(), left.clone()], &[(-320, 82), (0, 0)]);
        assert_ne!(reordered.target(safety.monitor), safety.target);
        assert_eq!(reordered.popup(&safety), Some(left.clone()));
        assert!(reordered.session_matches(&safety, true));
        assert!(!reordered.session_matches(&safety, false));
        let moved = Screens::match_origins(
            vec![main.clone(), screen(2, 1440., 0., 320., 410.)],
            &[(0, 0), (1440, 0)],
        );
        assert!(moved.session_matches(&safety, true));
        safety.live = true;
        assert!(!moved.session_matches(&safety, true));
        assert_eq!(crate::quick_width(&left), px(320.));
        let removed = Screens::match_origins(vec![main.clone()], &[(0, 0)]);
        assert_eq!(removed.popup(&safety), Some(main.clone()));
        assert!(removed.target(safety.monitor).is_none());
        assert!(!removed.session_matches(&safety, true));
        safety.screen = false;
        assert_eq!(original.popup(&safety), Some(main));
    }
}
