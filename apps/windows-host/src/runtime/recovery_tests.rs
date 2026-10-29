use super::*;

#[test]
fn observation_retries_do_not_extend_the_original_recovery_budget() {
    let start = Instant::now();
    let mut recovery = ObservationRecovery::new(start);
    assert!(recovery.retry(start));
    assert_eq!(recovery.next, start + Duration::from_millis(10));

    assert!(recovery.retry(start + Duration::from_millis(995)));
    assert_eq!(recovery.next, start + Duration::from_secs(1));
    assert!(!recovery.retry(start + Duration::from_secs(1)));
    assert!(!recovery.retry(start + Duration::from_secs(2)));
}
