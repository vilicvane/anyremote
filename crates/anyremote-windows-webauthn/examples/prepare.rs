//! Prepare a typed request, then cancel it. This example never opens a chooser.
#[cfg(windows)]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use anyremote_windows_webauthn::{CreateRequest, CreationOptions, RelyingParty, User};
    let operation=CreateRequest{
        rp:RelyingParty{id:"example.com".into(),name:"Example".into()},
        user:User{id:vec![1],name:"demo".into(),display_name:"Demo".into()},
        // Demonstration bytes only. A real RP generates and verifies a fresh challenge.
        client_data_json:br#"{"type":"webauthn.create","challenge":"ZGVtby1vbmx5","origin":"https://example.com","crossOrigin":false}"#.to_vec(),
        algorithms:vec![-7,-257],options:CreationOptions::default(),
    }.prepare()?;
    operation.cancellation().cancel()?;
    println!(
        "Request prepared and cancelled before UI. For real authentication, pass an application owner HWND to Operation::execute on a worker thread."
    );
    Ok(())
}
#[cfg(not(windows))]
fn main() {
    eprintln!("This example requires Windows.");
}
