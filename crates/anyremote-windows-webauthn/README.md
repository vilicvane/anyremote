# anyremote-windows-webauthn

Typed, owned Windows WebAuthn creation/assertion calls with cancellation and native provider selection. MIT licensed. Private credential keys stay in the authenticator.

```rust,no_run
# #[cfg(windows)] {
use anyremote_windows_webauthn::{CreateRequest, CreationOptions, RelyingParty, User};
let operation = CreateRequest {
    rp: RelyingParty { id: "example.com".into(), name: "Example".into() },
    user: User { id: vec![1], name: "demo".into(), display_name: "Demo".into() },
    client_data_json: br#"{"type":"webauthn.create","challenge":"ZGVtby1vbmx5","origin":"https://example.com","crossOrigin":false}"#.to_vec(),
    algorithms: vec![-7, -257],
    options: CreationOptions::default(),
}.prepare()?;
let cancel = operation.cancellation();
// On a worker: operation.execute(owner_hwnd). Windows displays authentication UI.
// The sample challenge is not suitable for production; use a fresh RP challenge.
cancel.cancel()?;
# }
# Ok::<(), Box<dyn std::error::Error>>(())
```

`prepare` validates sizes, operation type, domain association, exact origin form, credential lists and timeout without opening UI. It preserves the exact `clientDataJSON` bytes. Native calls use typed fields and owned buffers, with no JSON/base64 conversion of credential output. The caller receives raw attestation/assertion bytes and must perform RP-side verification.

## Trust and supported scope

This is a **trusted native application API**, not a browser security boundary. The caller authenticates the peer, authorizes RP/origin, validates public suffixes, related-origin rules and iframe policy, and supplies trustworthy client data. The suffix check in this crate cannot replace those policies. Cross-origin client data requires `topOrigin`; authorization of it remains the caller's responsibility.

Requires Windows WebAuthn API version 3 or newer. Creation preserves required/preferred/discouraged resident key semantics and supports Any/Platform/CrossPlatform attachment. Get supports explicit IDs or discoverable selection. COSE algorithms remain in caller order. Unsupported extensions, hybrid/transport hints, enterprise attestation and conditional mediation are not exposed by this initial API; a relay must reject unsupported requirements rather than drop them.

The Windows chooser may include Hello, installed password managers, phones and security keys. Actual provider visibility depends on settings, provider registration and caller signing trust. This crate does not install certificates, repair provider registration or start helpers. MS-RDPEWA parsing and remote session routing remain separate work.

## Lifecycle

An `Operation` executes at most once, synchronously, using a live owner HWND. Run it on a worker, keeping the UI thread responsive and the owner alive. Obtain a cancellation handle before dispatch. Pre-start cancellation is guaranteed; native in-progress cancellation is best effort. Windows may not yet have registered a just-starting operation, or completion may win; cancellation errors remain visible. Cancellation does not promise the dialog is closed. A successful create may already have persisted a credential when shutdown races with completion.

Ordinary tests only validate/prepare/cancel requests and never open a chooser. `cargo run -p anyremote-windows-webauthn --example prepare` demonstrates this safe preparation path. Fresh create/get/signature verification after extraction still needs an explicit interactive application and real authenticator acceptance.

Version 0.1 is an initial API. No crates.io publication has been performed.
