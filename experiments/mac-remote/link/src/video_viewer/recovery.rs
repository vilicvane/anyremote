use anyhow::{Result, ensure};
use std::time::{Duration, Instant};

const RECOVERY_LIMIT: Duration = Duration::from_secs(8);
const RETRY_SPACING: Duration = Duration::from_secs(1);
const MAX_ATTEMPTS: u8 = 4;

/// These deadlines exist only while awaiting the first frame or recovering a
/// known loss. A request receipt is not an IDR/decode acknowledgement.
pub(super) struct Recovery {
    active: Option<Active>,
}
struct Active {
    deadline: Instant,
    next_attempt: Instant,
    attempts: u8,
}
impl Recovery {
    pub fn awaiting_first_frame(now: Instant) -> Self {
        Self {
            active: Some(Active {
                deadline: now + RECOVERY_LIMIT,
                next_attempt: now + Duration::from_secs(2),
                attempts: 0,
            }),
        }
    }
    pub fn lost(&mut self, now: Instant) {
        // Further loss or request ACKs never extend the overall recovery budget.
        let active = self.active.get_or_insert(Active {
            deadline: now + RECOVERY_LIMIT,
            next_attempt: now,
            attempts: 0,
        });
        // A known broken chain no longer needs the silent first-frame grace.
        // After the first request, repeated loss must preserve retry spacing.
        if active.attempts == 0 {
            active.next_attempt = active.next_attempt.min(now);
        }
    }
    pub fn decoded_idr(&mut self) {
        self.active = None;
    }
    pub fn request_due(&mut self, now: Instant, request_pending: bool) -> Result<bool> {
        let Some(active) = &mut self.active else {
            return Ok(false);
        };
        ensure!(
            now < active.deadline,
            "IDR recovery expired without a decoded IDR"
        );
        if request_pending || now < active.next_attempt || active.attempts >= MAX_ATTEMPTS {
            return Ok(false);
        }
        active.attempts += 1;
        active.next_attempt = now + RETRY_SPACING;
        Ok(true)
    }
    pub fn next_deadline(&self, request_pending: bool) -> Option<Instant> {
        self.active.as_ref().map(|active| {
            if request_pending || active.attempts >= MAX_ATTEMPTS {
                active.deadline
            } else {
                active.next_attempt.min(active.deadline)
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn known_loss_interrupts_silent_first_frame_grace() {
        let start = Instant::now();
        let loss = start + Duration::from_millis(500);
        let mut recovery = Recovery::awaiting_first_frame(start);
        assert_eq!(
            recovery.next_deadline(false),
            Some(start + Duration::from_secs(2))
        );
        assert!(!recovery.request_due(loss, false).unwrap());

        recovery.lost(loss);
        assert_eq!(recovery.next_deadline(false), Some(loss));
        assert!(recovery.request_due(loss, false).unwrap());
        assert!(!recovery.request_due(loss, false).unwrap());
    }

    #[test]
    fn repeated_loss_preserves_retry_spacing_and_original_deadline() {
        let start = Instant::now();
        let first_request = start + Duration::from_millis(500);
        let mut recovery = Recovery::awaiting_first_frame(start);
        recovery.lost(first_request);
        assert!(recovery.request_due(first_request, false).unwrap());

        for second in 1..4 {
            let request = first_request + Duration::from_secs(second);
            let repeated_loss = request - Duration::from_millis(100);
            recovery.lost(repeated_loss);
            assert_eq!(recovery.next_deadline(false), Some(request));
            assert!(!recovery.request_due(repeated_loss, false).unwrap());
            assert!(recovery.request_due(request, false).unwrap());
        }

        let repeated_loss = start + Duration::from_secs(7);
        recovery.lost(repeated_loss);
        assert!(!recovery.request_due(repeated_loss, false).unwrap());
        assert_eq!(recovery.next_deadline(false), Some(start + RECOVERY_LIMIT));
        assert!(recovery.request_due(start + RECOVERY_LIMIT, false).is_err());
    }

    #[test]
    fn pending_receipt_does_not_consume_or_finish_recovery() {
        let start = Instant::now();
        let mut recovery = Recovery { active: None };
        recovery.lost(start);
        assert!(!recovery.request_due(start, true).unwrap());
        assert!(recovery.request_due(start, false).unwrap());
        assert!(
            !recovery
                .request_due(start + Duration::from_secs(2), true)
                .unwrap()
        );
        // The ACK only removes request_pending. The IDR may still be lost.
        assert!(
            recovery
                .request_due(start + Duration::from_secs(2), false)
                .unwrap()
        );
        recovery.decoded_idr();
        assert_eq!(recovery.next_deadline(false), None);
    }
    #[test]
    fn silent_first_frame_and_repeated_loss_have_a_fixed_bound() {
        let start = Instant::now();
        let mut recovery = Recovery::awaiting_first_frame(start);
        assert!(!recovery.request_due(start, false).unwrap());
        for second in 2..6 {
            assert!(
                recovery
                    .request_due(start + Duration::from_secs(second), false)
                    .unwrap()
            );
        }
        recovery.lost(start + Duration::from_secs(6));
        assert!(
            !recovery
                .request_due(start + Duration::from_secs(6), false)
                .unwrap()
        );
        assert!(recovery.request_due(start + RECOVERY_LIMIT, false).is_err());
    }
}
