//! Ignores a hotkey press right after another clip was accepted.

use std::time::{Duration, Instant};

#[derive(Debug, Default)]
pub struct SaveCooldown {
    last_successful_enqueue: Option<Instant>,
}

impl SaveCooldown {
    /// Returns the remaining cooldown at `now`, or `None` when a request may be
    /// accepted. This check is read-only; it never extends the cooldown.
    pub fn remaining_at(&self, now: Instant, cooldown: Duration) -> Option<Duration> {
        let last_accepted = self.last_successful_enqueue?;
        let elapsed = now.saturating_duration_since(last_accepted);
        (elapsed < cooldown).then(|| cooldown - elapsed)
    }

    /// Call only after a replay job has been successfully enqueued.
    pub fn record_successful_enqueue_at(&mut self, accepted_at: Instant) {
        self.last_successful_enqueue = Some(accepted_at);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ONE_SECOND: Duration = Duration::from_secs(1);

    #[test]
    fn first_request_is_not_in_cooldown() {
        let cooldown = SaveCooldown::default();
        assert_eq!(cooldown.remaining_at(Instant::now(), ONE_SECOND), None);
    }

    #[test]
    fn request_is_blocked_until_one_second_has_elapsed() {
        let start = Instant::now();
        let mut cooldown = SaveCooldown::default();
        cooldown.record_successful_enqueue_at(start);

        assert_eq!(
            cooldown.remaining_at(start + Duration::from_millis(999), ONE_SECOND),
            Some(Duration::from_millis(1))
        );
        assert_eq!(cooldown.remaining_at(start + ONE_SECOND, ONE_SECOND), None);
    }

    #[test]
    fn checking_cooldown_does_not_extend_it() {
        let start = Instant::now();
        let mut cooldown = SaveCooldown::default();
        cooldown.record_successful_enqueue_at(start);

        let check_time = start + Duration::from_millis(400);
        assert_eq!(
            cooldown.remaining_at(check_time, ONE_SECOND),
            Some(Duration::from_millis(600))
        );
        assert_eq!(cooldown.remaining_at(start + ONE_SECOND, ONE_SECOND), None);
    }

    #[test]
    fn a_hotkey_message_queued_before_acceptance_cannot_skip_cooldown() {
        let start = Instant::now();
        let mut cooldown = SaveCooldown::default();
        let accepted_at = start + Duration::from_millis(1_500);
        let queued_press_at = start + Duration::from_millis(1_200);
        cooldown.record_successful_enqueue_at(accepted_at);

        assert_eq!(
            cooldown.remaining_at(queued_press_at, ONE_SECOND),
            Some(ONE_SECOND)
        );
    }

    #[test]
    fn a_new_successful_enqueue_starts_a_new_cooldown_window() {
        let start = Instant::now();
        let mut cooldown = SaveCooldown::default();
        cooldown.record_successful_enqueue_at(start);

        let next_accepted = start + Duration::from_secs(2);
        cooldown.record_successful_enqueue_at(next_accepted);

        assert_eq!(
            cooldown.remaining_at(next_accepted + Duration::from_millis(250), ONE_SECOND),
            Some(Duration::from_millis(750))
        );
    }
}
