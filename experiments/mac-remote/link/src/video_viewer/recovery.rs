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
        self.active.get_or_insert(Active {
            deadline: now + RECOVERY_LIMIT,
            next_attempt: now,
            attempts: 0,
        });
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
