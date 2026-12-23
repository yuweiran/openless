use std::time::{Duration, Instant};

const QUIET_PERIOD: Duration = Duration::from_secs(2);
const COMPOSITION_PROBE_INTERVAL: Duration = Duration::from_millis(500);

pub(crate) struct EditSettle {
    changed_at: Option<Instant>,
    last_probe: Option<Instant>,
    composing: bool,
}

impl EditSettle {
    pub(crate) fn new(now: Instant) -> Self {
        Self {
            changed_at: Some(now),
            last_probe: None,
            composing: false,
        }
    }

    pub(crate) fn mark_changed(&mut self, now: Instant) {
        self.changed_at = Some(now);
    }

    pub(crate) fn ready(&self, now: Instant) -> bool {
        self.changed_at
            .is_some_and(|at| now.duration_since(at) >= QUIET_PERIOD)
    }

    pub(crate) fn probe_due(&mut self, changed: bool, now: Instant) -> bool {
        if changed {
            self.mark_changed(now);
            return true;
        }
        // Some IMEs end composition without sending another text change.
        // Only a pending edit needs periodic provider checks.
        self.changed_at.is_some()
            && (self.ready(now)
                || self
                    .last_probe
                    .is_none_or(|at| now.duration_since(at) >= COMPOSITION_PROBE_INTERVAL))
    }

    pub(crate) fn observe_composition(&mut self, active: bool, now: Instant) {
        self.last_probe = Some(now);
        if active || self.composing {
            self.mark_changed(now);
        }
        self.composing = active;
    }

    pub(crate) fn confirm_snapshot(&mut self, snapshot: &str, latest: &str, now: Instant) -> bool {
        if snapshot != latest {
            self.mark_changed(now);
            return false;
        }
        true
    }

    pub(crate) fn clear(&mut self) {
        self.changed_at = None;
    }
}

pub(crate) fn has_edit_events(text: bool, value: bool, composition_finalized: bool) -> bool {
    text || value || composition_finalized
}

pub(crate) fn can_publish(
    editor_is_current: impl FnOnce() -> bool,
    is_composing: impl FnOnce() -> bool,
    locally_eligible: impl FnOnce() -> bool,
) -> bool {
    editor_is_current() && !is_composing() && locally_eligible()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn composition_finalization_alone_keeps_the_watcher_armed() {
        assert!(has_edit_events(false, false, true));
        assert!(!has_edit_events(false, false, false));
    }

    #[test]
    fn settled_editor_stays_idle_until_an_event_rearms_checks() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut settle = EditSettle::new(start);
        assert!(settle.probe_due(false, start));
        settle.observe_composition(false, start);
        assert!(!settle.probe_due(false, at(250)));
        assert!(settle.probe_due(false, at(500)));
        settle.observe_composition(false, at(500));
        assert!(settle.probe_due(false, at(2000)));
        settle.clear();
        for tick in 9..200 {
            assert!(!settle.probe_due(false, at(tick * 250)));
        }
        assert!(settle.probe_due(true, at(50000)));
        assert!(!settle.ready(at(51999)));
        assert!(settle.ready(at(52000)));
    }

    #[test]
    fn events_and_quiet_deadline_bypass_composition_probe_throttle() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut settle = EditSettle::new(start);
        settle.observe_composition(false, start);
        assert!(settle.probe_due(true, at(250)));
        settle.observe_composition(false, at(2100));
        assert!(!settle.probe_due(false, at(2200)));
        assert!(settle.probe_due(false, at(2250)));
        assert!(settle.ready(at(2250)));
    }

    #[test]
    fn short_pause_and_new_edit_do_not_release_the_old_candidate() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut settle = EditSettle::new(start);
        assert!(settle.probe_due(false, start));
        assert!(!settle.ready(at(700)));
        settle.mark_changed(at(1400));
        assert!(!settle.ready(at(3399)));
        assert!(settle.ready(at(3400)));
        settle.observe_composition(false, at(3400));
        assert!(settle.ready(at(3400)));
        settle.clear();
        assert!(!settle.probe_due(false, at(3400)));
    }

    #[test]
    fn composition_holds_the_candidate_even_without_text_change_events() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut settle = EditSettle::new(start);
        assert!(settle.probe_due(false, start));
        settle.observe_composition(true, at(2000));
        assert!(!settle.ready(at(2000)));
        assert!(settle.probe_due(false, at(2500)));
        settle.observe_composition(true, at(8000));
        assert!(!settle.ready(at(8000)));
        settle.observe_composition(false, at(8100));
        assert!(!settle.ready(at(10099)));
        assert!(settle.ready(at(10100)));
    }

    #[test]
    fn finalization_event_restarts_quiet_period_even_after_cancellation() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut settle = EditSettle::new(start);
        settle.mark_changed(at(1999));
        settle.observe_composition(false, at(2000));
        assert!(!settle.ready(at(2000)));
        assert!(settle.ready(at(3999)));
    }

    #[test]
    fn ime_commit_between_text_and_composition_reads_restarts_quiet_period() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut settle = EditSettle::new(start);
        assert!(settle.ready(at(2000)));

        let snapshot = "我要bu'ji";
        settle.observe_composition(false, at(2001));
        assert!(settle.ready(at(2001)));
        assert!(!settle.confirm_snapshot(snapshot, "我要补给", at(2002)));

        assert!(!settle.ready(at(4001)));
        assert!(settle.ready(at(4002)));
        assert!(settle.confirm_snapshot("我要补给", "我要补给", at(4002)));
        assert!(settle.ready(at(4002)));
    }

    #[test]
    fn change_arriving_during_the_final_provider_check_vetoes_publish() {
        let dirty = std::cell::Cell::new(false);
        assert!(!can_publish(
            || {
                dirty.set(true);
                true
            },
            || false,
            || !dirty.get(),
        ));
        dirty.set(false);
        assert!(can_publish(|| true, || false, || !dirty.get()));
        assert!(!can_publish(|| false, || false, || !dirty.get()));
    }

    #[test]
    fn reconversion_starting_during_focus_check_vetoes_publish_without_a_text_change() {
        let composing = std::cell::Cell::new(false);
        assert!(!can_publish(
            || {
                composing.set(true);
                true
            },
            || composing.get(),
            || true,
        ));
    }
}
