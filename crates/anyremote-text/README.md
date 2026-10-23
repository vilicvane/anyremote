# anyremote-text

Portable text composition values and confirmed transaction ownership. This crate
contains no operating-system calls, transport, input injection or IME installer.

`Context::epoch` identifies a native editor context. It is independent of a
keyboard epoch; callers must also bind operations to a connection, authorized
target and fresh service generation. `Operation::Abort` is an owner-side cleanup
primitive and must not be exposed as an unscoped remote request.

All text offsets count UTF-16 code units. Text is limited to 4096 units per value;
surrogate pairs, display attributes, excerpt ranges and privacy flags are checked
explicitly. Deserialize does not validate: call each value's `validate` method
before applying it. Transport framing must bound serialized bytes before allocation.

`Transactions` records native success. Check a sequence before editing, record it
only after success, and retain ownership when an edit or cleanup fails. A timeout
with an unknown outcome is never permission to replay committed text. The native
adapter must fence deferred edit callbacks using its own lease and context identity.

Use `diagnostic()` projections for logs; the normal serialized values may contain
document text. Native error messages must also omit document contents.
