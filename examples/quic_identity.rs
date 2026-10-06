fn main() -> anyhow::Result<()> {
    let directory = std::env::args_os()
        .nth(1)
        .ok_or_else(|| anyhow::anyhow!("usage: quic_identity <new-private-directory>"))?;
    anyremote_probe::quic_transport::create_identity(std::path::Path::new(&directory))?;
    println!("Created certificate.der and private-key.der; copy only the certificate to clients.");
    Ok(())
}
