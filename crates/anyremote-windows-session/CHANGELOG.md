# Changelog

## 0.1.0

- Strong serialized logon and process identities with checked reopening.
- Failed launch cleanup retains the exact unverified process lifetime for bounded wait/termination and protected PID-plus-creation-time recovery, without claiming session-token validation or changing Drop behavior.
- User-session enumeration excludes service session zero and explicit WTS listeners before querying logon facts; all user candidates retain exact ID validation and query failures.
- Event-driven, coalesced session observation with explicit unknown lock state and bounded shutdown wait.
- Explicit console connection, lock and disconnect requests with separate observation-based confirmation.
- Privileged target-user process creation without inherited broker identity, environment or handles.
- Explicit launch token policy defaults to rejecting elevation or above-medium integrity, checked before creation and before resuming the verified process; no automatic linked-token selection or de-elevation.
