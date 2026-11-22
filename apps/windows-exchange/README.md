# Windows clipboard and file exchange

Enable explicit clipboard exchange on the Windows source with
`anyremote-windows-host --allow-clipboard-exchange`, or pass the same flag to
`anyremote-windows-session-host start` when the coordinator owns the session.
The source grants this capability per run. The desktop client exposes it only
for the selected, authorized attachment on the authenticated connection.
Opening the launcher can release keyboard focus and still leave the exchange
available.

**Push clipboard** reads local Unicode text or a Windows file drop once and
publishes it on the source. **Pull clipboard** does the reverse. **Send files**
uses files selected with the local file picker. To place received files in a
folder, use Paste in the recipient's file manager. A transfer never selects or
opens a destination on behalf of the user. The process keeps the last published
file batch available until another explicit publication or process exit.

A batch can contain up to 16 ordinary local files and 256 MiB in total.
The text limit is 1 MiB in UTF-8. Paths stay on their originating computer.
The recipient creates an exclusive staging directory and new files, checks
the declared lengths and per-file SHA-256 digests, and waits for a clean QUIC
stream finish before publishing the whole batch. Local and managed sources
check the live attachment again before commit. Returning the session to local
control, switching the selected mapping, disconnecting, or cancelling before
commit discards incomplete data. Cancellation after the sender has committed
waits for the recipient's acknowledgement. A disconnect at that boundary can
leave the final clipboard result unconfirmed.

The debug client accepts `push-clipboard`, `pull-clipboard` and
`cancel-exchange` on local JSONL. For example, `{"id":9,"cmd":"pull-clipboard"}`
completes with `exchange_done` or an error. To cancel that operation use
`{"id":10,"cmd":"cancel-exchange","operation":9}`. Wire and diagnostic messages
carry identities and status. Clipboard data and source paths do not enter
diagnostic output.

Run `cargo test -p anyremote-windows-exchange` for the ordinary checks.
On a dedicated Windows test machine with an administrator token, run
`cargo test -p anyremote-windows-exchange separate_window_stations -- --ignored --nocapture`
to exercise two private noninteractive window stations on one real mTLS QUIC
connection. The fixture checks Unicode text, native file drops, file contents,
a corrupt digest, cancellation, revocation before publication, and reuse of the
same connection. It creates a fresh throwaway identity pair. The fixture fails
if isolation cannot be established.
