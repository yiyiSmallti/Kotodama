//! Connected seconds and provider-reported tokens are independent allowances.
//! A new allowance is only granted for a limit that was reached.
use kotodama_proto::GatewayMsg;
use tokio::time::{Duration, Instant};

/// Report each threshold at most once per resource in this session. A large
/// token report can cross several thresholds, so keep only the highest one.
#[derive(Default)]
struct Progress {
    seen: u8,
    notice: Option<u8>,
}

impl Progress {
    fn half(&self, used: u64, limit: u64) -> bool {
        self.seen < 5 && limit > 0 && used >= limit.div_ceil(2)
    }

    fn update(&mut self, used: u64, limit: u64) {
        if limit == 0 {
            return;
        }
        let tenth = (u128::from(used.min(limit)) * 10 / u128::from(limit)) as u8;
        if tenth > self.seen {
            self.seen = tenth;
            self.notice = (tenth != 5 && tenth != 10).then_some(10 * tenth);
        }
    }
}

pub(crate) struct Usage {
    start: Instant,
    increment: u64,
    limit: u64,
    tokens: u64,
    token_step: u64,
    token_limit: u64,
    pause: Option<Instant>,
    progress: Option<[Progress; 2]>,
    next_report: Instant,
    pub actions: u64,
    pub resume_work: bool,
}

impl Usage {
    pub fn new(seconds: u64, token_step: u64) -> Self {
        let start = Instant::now();
        Self {
            start,
            increment: seconds,
            limit: seconds,
            tokens: 0,
            token_step,
            token_limit: token_step,
            pause: None,
            progress: None,
            next_report: start,
            actions: 0,
            resume_work: false,
        }
    }

    pub fn checkpoints(mut self, enabled: bool) -> Self {
        self.progress = enabled.then(Default::default);
        self
    }

    pub fn notices(&mut self) -> impl Iterator<Item = GatewayMsg> + '_ {
        self.progress
            .iter_mut()
            .flatten()
            .enumerate()
            .filter_map(|(i, p)| {
                p.notice.take().map(|percent| GatewayMsg::BudgetNotice {
                    tokens: i == 1,
                    percent,
                })
            })
    }

    pub fn limited(&self) -> bool {
        self.limit > 0 || self.token_limit > 0
    }

    pub fn wake_at(&self) -> Instant {
        if self.limit > 0 {
            let mut seconds = self.limit;
            if let Some([time, _]) = &self.progress {
                if time.seen < 10 {
                    seconds = (u128::from(self.increment) * u128::from(time.seen + 1)).div_ceil(10)
                        as u64;
                }
            }
            if let Some(deadline) = self.start.checked_add(Duration::from_secs(seconds)) {
                return self.next_report.min(deadline);
            }
        }
        self.next_report
    }

    /// The writer can become ready before the session handles its timer.
    /// Reports and ordinary 10% notices are not dispatch deadlines.
    pub fn time_pause_at(&self) -> Option<Instant> {
        let seconds = if self
            .progress
            .as_ref()
            .is_some_and(|[time, _]| time.seen < 5)
        {
            self.increment.div_ceil(2)
        } else {
            self.limit
        };
        if seconds == 0 {
            return None;
        }
        self.start.checked_add(Duration::from_secs(seconds))
    }

    pub fn expired(&self, now: Instant) -> bool {
        self.token_pause_due() || self.time_pause_at().is_some_and(|until| now >= until)
    }

    pub fn token_pause_due(&self) -> bool {
        self.tokens_exhausted()
            || self
                .progress
                .as_ref()
                .is_some_and(|[_, tokens]| tokens.half(self.tokens, self.token_step))
    }

    pub fn record(&mut self, delta: u64) {
        self.tokens = self.tokens.saturating_add(delta);
        if self.progress.is_some() && self.token_step > 0 {
            self.next_report = self.start;
        }
    }

    pub fn token_message(&self) -> Option<GatewayMsg> {
        (self.tokens > 0 || self.token_limit > 0).then_some(GatewayMsg::TokenUsage {
            tokens: self.tokens,
            budget_tokens: self.token_limit,
        })
    }

    fn tokens_exhausted(&self) -> bool {
        self.token_limit > 0 && self.tokens >= self.token_limit
    }

    fn time_exhausted(&self, now: Instant) -> bool {
        self.limit > 0 && now.saturating_duration_since(self.start).as_secs() >= self.limit
    }

    pub fn paused(&self) -> bool {
        self.pause.is_some()
    }

    pub fn message(&self, now: Instant) -> GatewayMsg {
        GatewayMsg::Usage {
            elapsed_s: self
                .pause
                .unwrap_or(now)
                .saturating_duration_since(self.start)
                .as_secs(),
            budget_s: self.limit,
            actions: self.actions,
            paused: self.paused(),
        }
    }

    pub fn resume(&mut self, now: Instant) -> bool {
        let Some(since) = self.pause.take() else {
            return false;
        };
        if self.time_exhausted(since) {
            self.limit = since
                .saturating_duration_since(self.start)
                .as_secs()
                .saturating_add(self.increment);
        }
        if self.tokens_exhausted() {
            // A provider's last reply can cost more than the remaining allowance.
            self.token_limit = self.tokens.saturating_add(self.token_step);
        }
        self.start += now.saturating_duration_since(since);
        self.next_report = now + Duration::from_secs(5);
        true
    }

    /// Called before accepting any new work, also when a timer wakes an idle connection.
    pub fn tick(&mut self, now: Instant) -> Option<GatewayMsg> {
        if self.paused() {
            return None;
        }
        if self.expired(now) {
            self.pause = Some(now);
        } else if now < self.wake_at() {
            return None;
        }
        if let Some([time, tokens]) = &mut self.progress {
            time.update(
                now.saturating_duration_since(self.start).as_secs(),
                self.increment,
            );
            tokens.update(self.tokens, self.token_step);
            if self.pause.is_some() {
                // The full pause surface supersedes any outstanding notice.
                time.notice = None;
                tokens.notice = None;
            }
        }
        self.next_report = now + Duration::from_secs(5);
        Some(self.message(now))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn optional_notices_and_halfway_pause_are_independent_and_do_not_raise_limits() {
        let mut budget = Usage::new(60, 101).checkpoints(true);
        let start = budget.start;
        let at = |s| start + Duration::from_secs(s);
        let notice = |tokens, percent| GatewayMsg::BudgetNotice { tokens, percent };
        assert!(budget.tick(at(0)).is_some());
        assert_eq!(budget.wake_at(), at(5));
        budget.tick(at(5));
        assert_eq!(budget.wake_at(), at(6));
        assert!(budget.tick(at(6)).is_some());
        assert_eq!(budget.notices().collect::<Vec<_>>(), [notice(false, 10)]);
        assert!(budget.wake_at() > at(6));
        budget.record(50);
        budget.tick(at(7));
        assert_eq!(budget.notices().collect::<Vec<_>>(), [notice(true, 40)]);
        budget.record(1);
        assert!(budget.expired(at(8)));
        assert!(matches!(
            budget.tick(at(8)),
            Some(GatewayMsg::Usage { paused: true, .. })
        ));
        assert!(budget.notices().next().is_none());
        assert!(budget.resume(at(18)));
        assert_eq!((budget.token_limit, budget.limit), (101, 60));
        budget.record(16);
        budget.tick(at(19));
        assert_eq!(budget.notices().collect::<Vec<_>>(), [notice(true, 60)]);
        assert!(!budget.expired(at(39)));
        budget.tick(at(40));
        assert!(budget.paused());
        assert!(budget.resume(at(50)));
        assert_eq!((budget.token_limit, budget.limit), (101, 60));
        assert!(!budget.expired(at(50)));
        budget.record(39);
        budget.tick(at(51));
        assert!(budget.paused());
        assert!(budget.resume(at(51)));
        assert_eq!((budget.token_limit, budget.limit), (207, 60));
        assert!(!budget.expired(at(79)));
        budget.tick(at(80));
        assert!(budget.paused());
        assert!(budget.resume(at(81)));
        assert_eq!((budget.token_limit, budget.limit), (207, 120));
        assert!(!budget.expired(at(81)));
    }

    #[test]
    fn crossing_the_full_allowance_at_once_asks_only_once() {
        let mut budget = Usage::new(0, 4).checkpoints(true);
        budget.record(6);
        let now = budget.start;
        assert!(budget.tick(now).is_some());
        assert!(budget.paused());
        assert!(budget.notices().next().is_none());
        assert!(budget.resume(now));
        assert_eq!(budget.token_limit, 10);
        assert!(!budget.expired(now));
        assert!(budget.tick(now).is_none());
    }

    #[test]
    fn budget_only_extends_once_per_pause_and_does_not_count_waiting_time() {
        let mut budget = Usage::new(60, 0);
        let at = |s| Instant::now() + Duration::from_secs(s);
        assert!(!budget.resume(at(0)));
        assert!(budget.tick(at(59)).is_some());
        assert!(matches!(
            budget.tick(at(60)),
            Some(GatewayMsg::Usage {
                elapsed_s: 60,
                budget_s: 60,
                paused: true,
                ..
            })
        ));
        assert!(budget.tick(at(70)).is_none());
        let resume = at(120);
        assert!(budget.resume(resume));
        assert!(!budget.resume(resume));
        assert!(matches!(
            budget.message(resume),
            GatewayMsg::Usage {
                elapsed_s: 60,
                budget_s: 120,
                paused: false,
                ..
            }
        ));
        assert!(matches!(
            budget.tick(at(180)),
            Some(GatewayMsg::Usage { paused: true, .. })
        ));
    }

    #[test]
    fn resuming_a_token_pause_does_not_delay_a_nearby_time_limit_until_the_next_report() {
        let mut budget = Usage::new(60, 10);
        let at = |s| budget.start + Duration::from_secs(s);
        let (pause, resume, deadline) = (at(59), at(120), at(121));
        budget.record(10);
        assert!(budget.tick(pause).is_some());
        assert!(budget.paused());
        assert!(budget.resume(resume));
        assert_eq!(budget.wake_at(), deadline);
        assert!(!budget.expired(deadline - Duration::from_nanos(1)));
        assert!(budget.expired(deadline));
        assert!(matches!(
            budget.tick(deadline),
            Some(GatewayMsg::Usage {
                paused: true,
                elapsed_s: 60,
                ..
            })
        ));
    }

    #[test]
    fn one_limit_never_grants_more_of_the_other() {
        let mut budget = Usage::new(60, 100);
        let since = budget.start;
        let at = |s| since + Duration::from_secs(s);
        budget.record(79);
        assert!(budget.tick(at(1)).is_some());
        assert!(!budget.paused());
        budget.record(26);
        assert!(budget.tick(at(2)).is_some());
        assert!(budget.paused());
        budget.record(3);
        assert!(budget.resume(at(22)));
        assert_eq!(
            (budget.tokens, budget.token_limit, budget.limit),
            (108, 208, 60)
        );
        assert!(budget.tick(at(80)).is_some());
        assert!(budget.paused());
        assert!(budget.resume(at(120)));
        assert_eq!((budget.token_limit, budget.limit), (208, 120));
        budget.record(u64::MAX);
        assert_eq!(budget.tokens, u64::MAX);
        assert!(budget.tick(at(121)).is_some());
        assert!(budget.paused());
    }
}
