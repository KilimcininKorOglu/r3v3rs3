use crate::certs::acme::AcmeTarget;
use std::{
    collections::{HashMap, HashSet},
    time::{Duration, Instant, SystemTime},
};

/// Time to wait before a target whose order failed is ordered again.
pub const RETRY_AFTER_FAILURE: Duration = Duration::from_secs(60 * 60);

/// Decides when an ACME target gets a new order, so each target has at most one order at a time.
#[derive(Debug, Default)]
pub struct AcmeSchedule {
    in_progress: HashSet<AcmeTarget>,
    retry_after: HashMap<AcmeTarget, Instant>,
}

impl AcmeSchedule {
    pub fn is_due(
        &self,
        target: &AcmeTarget,
        next_renewal: Option<SystemTime>,
        now: Instant,
    ) -> bool {
        if self.in_progress.contains(target) {
            return false;
        }
        if self.retry_after.get(target).is_some_and(|at| now < *at) {
            return false;
        }
        next_renewal.is_none_or(|next| next.elapsed().is_ok())
    }

    pub fn start(&mut self, target: AcmeTarget) {
        self.in_progress.insert(target);
    }

    pub fn finish(&mut self, target: &AcmeTarget, succeeded: bool, now: Instant) {
        self.in_progress.remove(target);
        if succeeded {
            self.retry_after.remove(target);
        } else {
            self.retry_after
                .insert(target.clone(), now + RETRY_AFTER_FAILURE);
        }
    }

    /// Starts the order of an explicit request, whatever the renewal time and the wait after a
    /// failure say. Returns false, and starts nothing, when the target has a running order:
    /// that order answers the request.
    pub fn start_now(&mut self, target: &AcmeTarget) -> bool {
        if self.in_progress.contains(target) {
            return false;
        }
        self.retry_after.remove(target);
        self.in_progress.insert(target.clone());
        true
    }

    pub fn is_idle(&self) -> bool {
        self.in_progress.is_empty()
    }
}

#[cfg(test)]
mod test {
    use super::*;

    fn target() -> AcmeTarget {
        AcmeTarget::new("abc".parse().unwrap(), ["example.com"])
    }

    #[test]
    fn a_target_with_a_running_order_is_not_due() {
        let mut schedule = AcmeSchedule::default();
        let now = Instant::now();
        assert!(schedule.is_due(&target(), None, now));

        schedule.start(target());
        assert!(!schedule.is_due(&target(), None, now));
        assert!(!schedule.is_idle());

        // Another target of the same entry has its own order.
        let other = AcmeTarget::new("abc".parse().unwrap(), ["app.example.com"]);
        assert!(schedule.is_due(&other, None, now));

        schedule.finish(&target(), true, now);
        assert!(schedule.is_due(&target(), None, now));
        assert!(schedule.is_idle());
    }

    #[test]
    fn a_failed_order_waits_before_the_next_order() {
        let mut schedule = AcmeSchedule::default();
        let now = Instant::now();
        schedule.start(target());
        schedule.finish(&target(), false, now);

        assert!(!schedule.is_due(&target(), None, now));
        assert!(schedule.is_due(&target(), None, now + RETRY_AFTER_FAILURE));
    }

    /// An explicit request does not wait for the retry time of a failed order.
    #[test]
    fn an_explicit_request_orders_a_failed_target_at_once() {
        let mut schedule = a_failed_schedule(Instant::now());
        assert!(!schedule.is_due(&target(), None, Instant::now()));

        assert!(schedule.start_now(&target()));
        assert!(!schedule.is_idle());
    }

    /// Two orders of one target at the same time answer the same challenges and store two
    /// certificates, and a certificate authority counts both against its rate limit. So an
    /// explicit request for a target with a running order starts no second one, and the
    /// running order still ends the target once.
    #[test]
    fn an_explicit_request_starts_no_second_order_of_a_target() {
        let mut schedule = AcmeSchedule::default();
        let now = Instant::now();
        schedule.start(target());

        assert!(!schedule.start_now(&target()));
        assert!(!schedule.is_due(&target(), None, now));

        schedule.finish(&target(), true, now);
        assert!(schedule.is_idle());
        assert!(schedule.start_now(&target()));
    }

    /// A schedule with one target that just failed its order.
    fn a_failed_schedule(now: Instant) -> AcmeSchedule {
        let mut schedule = AcmeSchedule::default();
        schedule.start(target());
        schedule.finish(&target(), false, now);
        schedule
    }

    #[test]
    fn a_target_is_due_only_after_its_renewal_time() {
        let schedule = AcmeSchedule::default();
        let now = Instant::now();
        let hour = Duration::from_secs(3600);
        assert!(!schedule.is_due(&target(), Some(SystemTime::now() + hour), now));
        assert!(schedule.is_due(&target(), Some(SystemTime::now() - hour), now));
    }
}
