use std::{error::Error, io::Write, net::SocketAddr, str::FromStr, time::Duration};

use iroh::{Endpoint, RelayMode, endpoint::presets};
use iroh_base::RelayUrl;
use iroh_relay::server::{RelayConfig, RelayUrls, Server, ServerConfig};
use miopunch_native_probe::native_network::{prefer_product_cipher, tls256_provider};

const ALPN: &[u8] = b"miopunch/browser-probe/1";
const CONNECTION_TIMEOUT: Duration = Duration::from_secs(30);

fn validate_request(request: &[u8]) -> Result<(), &'static str> {
    if request == b"PING" {
        Ok(())
    } else {
        Err("unexpected request")
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<String> = std::env::args().collect();
    match args.as_slice() {
        [_, action, certificate_path] if action == "relay-tls" => {
            let certificate = rcgen::generate_simple_self_signed(vec!["localhost".into()])?;
            std::fs::write(certificate_path, certificate.cert.der())?;
            let key = rustls::pki_types::PrivatePkcs8KeyDer::from(
                certificate.signing_key.serialize_der(),
            );
            serve_tls(certificate.cert.der().clone(), key.into(), ([127,0,0,1],0).into(), "localhost").await?;
        }
        [_, action, certificate_path, key_path] if action == "relay-tls-files" => {
            let certificate = rustls::pki_types::CertificateDer::from(std::fs::read(certificate_path)?);
            let key = rustls::pki_types::PrivatePkcs8KeyDer::from(std::fs::read(key_path)?);
            serve_tls(certificate, key.into(), ([127,0,0,1],0).into(), "localhost").await?;
        }
        [_, action, certificate_path, key_path, bind, host] if action == "relay-tls-files" => {
            let certificate = rustls::pki_types::CertificateDer::from(std::fs::read(certificate_path)?);
            let key = rustls::pki_types::PrivatePkcs8KeyDer::from(std::fs::read(key_path)?);
            let address: SocketAddr = bind.parse()?;
            let _: RelayUrl = format!("https://{host}:{}/", address.port()).parse()?;
            serve_tls(certificate, key.into(), address, host).await?;
        }
        [_, action, port] if action == "relay" => {
            let addr = SocketAddr::from_str(&format!("127.0.0.1:{port}"))?;
            let listener = std::net::TcpListener::bind(addr)?;
            let url = format!("http://{}/", listener.local_addr()?).parse()?;
            let mut relay = RelayConfig::from_http_listener(listener)?;
            relay.relay_urls = Some(RelayUrls::new([url])?);
            let mut config = ServerConfig::default();
            config.relay = Some(relay);
            let server = Server::spawn(config).await?;
            println!("RELAY {}", server.http_addr().ok_or("no relay address")?);
            tokio::signal::ctrl_c().await?;
            server.shutdown().await?;
        }
        [_, action, relay_url] if action == "serve" => {
            let relay_url: RelayUrl = relay_url.parse()?;
            let endpoint = prefer_product_cipher(Endpoint::builder(presets::Minimal))
                .portmapper_config(iroh::endpoint::PortmapperConfig::Disabled)
                .relay_mode(RelayMode::custom([relay_url]))
                .clear_ip_transports()
                .alpns(vec![ALPN.to_vec()])
                .bind()
                .await?;
            endpoint.online().await;
            println!("READY {}", endpoint.id());
            loop {
                let incoming = tokio::select! {
                    incoming = endpoint.accept() => incoming.ok_or("endpoint closed")?,
                    _ = tokio::signal::ctrl_c() => break,
                };
                let result = tokio::select! {
                    result = tokio::time::timeout(CONNECTION_TIMEOUT, async {
                        let connection = incoming.await?;
                        let result: Result<(), Box<dyn Error>> = async {
                            let (mut send, mut recv) = connection.accept_bi().await?;
                            let request = recv.read_to_end(64).await?;
                            validate_request(&request)?;
                            send.write_all(b"PONG").await?;
                            send.finish()?;
                            connection.closed().await;
                            Ok(())
                        }.await;
                        if result.is_err() {
                            connection.close(0u32.into(), b"probe ended");
                        }
                        result
                    }) => result,
                    result = tokio::signal::ctrl_c() => {
                        result?;
                        break;
                    }
                };
                match result {
                    Ok(Ok(())) => println!("PONG"),
                    Ok(Err(error)) => { let _ = writeln!(std::io::stderr(), "probe connection: {error}"); }
                    Err(_) => { let _ = writeln!(std::io::stderr(), "probe connection timed out"); }
                }
            }
            endpoint.close().await;
        }
        _ => return Err("usage: browser-probe-native relay <port> | relay-tls <certificate-output> | relay-tls-files <certificate-der> <key-pkcs8-der> | serve <relay-url>".into()),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_accepts_only_ping() {
        assert!(validate_request(b"PING").is_ok());
        assert!(validate_request(b"PONG").is_err());
        assert!(validate_request(b"").is_err());
    }
}

// Test fixtures keep the trust root and signing keys in their owned temp directory.
async fn serve_tls(
    certificate: rustls::pki_types::CertificateDer<'static>,
    key: rustls::pki_types::PrivateKeyDer<'static>,
    addr: SocketAddr,
    host: &str,
) -> Result<(), Box<dyn Error>> {
    let tls = rustls::ServerConfig::builder_with_provider(tls256_provider())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_no_client_auth()
        .with_single_cert(vec![certificate], key)?;
    let listener = std::net::TcpListener::bind(addr)?;
    let url = format!("https://{host}:{}/", listener.local_addr()?.port()).parse()?;
    let mut relay = RelayConfig::new(SocketAddr::new(addr.ip(), 0));
    relay.relay_urls = Some(RelayUrls::new([url])?);
    relay.tls = Some(iroh_relay::server::TlsConfig::from_https_listener(
        listener,
        iroh_relay::server::CertConfig::Manual { server_config: tls },
    )?);
    let mut config = ServerConfig::default();
    config.relay = Some(relay);
    let server = Server::spawn(config).await?;
    println!(
        "RELAY https://{host}:{}/",
        server.https_addr().ok_or("no HTTPS relay address")?.port()
    );
    use tokio::io::AsyncBufReadExt;
    let mut input = tokio::io::BufReader::new(tokio::io::stdin());
    let mut command = String::new();
    tokio::select! {
        result = tokio::signal::ctrl_c() => result?,
        result = input.read_line(&mut command) => { result?; }
    }
    server.shutdown().await?;
    Ok(())
}
