//! Connects one account through an HTTP or SOCKS5 proxy.

use crate::error::{ApiError, Result};
use std::time::Duration;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    time::timeout,
};
use url::Url;
use whatsapp_rust::transport::{BoxedStream, StreamDialer, TokioTransportError};

pub struct ProxyDialer(pub Url);

const TIMEOUT: Duration = Duration::from_secs(20);

fn percent_decoded(raw: &str) -> String {
    // A form pair decodes percent escapes; '+' must stay a plus, so it is escaped first.
    url::form_urlencoded::parse(raw.replace('+', "%2B").as_bytes()).next().map(|(k, _)| k.into_owned()).unwrap_or_default()
}

pub async fn dial(proxy: &Url, host: &str, port: u16) -> std::io::Result<TcpStream> {
    let bad = |m: &str| std::io::Error::other(m.to_owned());
    let proxy_host = proxy.host_str().ok_or_else(|| bad("proxy has no host"))?;
    let user = percent_decoded(proxy.username());
    let pass = percent_decoded(proxy.password().unwrap_or(""));
    if proxy.scheme() == "socks5" {
        let at = (proxy_host, proxy.port().unwrap_or(1080));
        let stream = if user.is_empty() {
            tokio_socks::tcp::Socks5Stream::connect(at, (host, port)).await
        } else {
            tokio_socks::tcp::Socks5Stream::connect_with_password(at, (host, port), &user, &pass).await
        };
        return Ok(stream.map_err(std::io::Error::other)?.into_inner());
    }
    let mut stream = TcpStream::connect((proxy_host, proxy.port_or_known_default().unwrap_or(80))).await?;
    let mut request = format!("CONNECT {host}:{port} HTTP/1.1\r\nHost: {host}:{port}\r\n");
    if !user.is_empty() {
        use base64::Engine;
        let token = base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pass}"));
        request += &format!("Proxy-Authorization: Basic {token}\r\n");
    }
    stream.write_all(format!("{request}\r\n").as_bytes()).await?;
    // Read byte by byte: anything after the header already belongs to the tunnel.
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() > 8192 {
            return Err(bad("proxy answered with an oversized header"));
        }
        head.push(stream.read_u8().await?);
    }
    let status = String::from_utf8_lossy(&head);
    let line = status.lines().next().unwrap_or_default();
    if line.split(' ').nth(1) != Some("200") {
        return Err(bad(&format!("proxy refused the connection: {line}")));
    }
    Ok(stream)
}

#[whatsapp_rust::async_trait]
impl StreamDialer for ProxyDialer {
    async fn dial(&self, host: &str, port: u16) -> std::result::Result<BoxedStream, TokioTransportError> {
        let stream = timeout(TIMEOUT, dial(&self.0, host, port))
            .await
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "proxy did not answer in time"))??;
        Ok(Box::new(stream))
    }
}

/// Media goes through the same proxy as the connection.
pub fn media_agent(proxy: &str) -> Result<ureq::Agent> {
    let proxy = ureq::Proxy::new(proxy).map_err(|e| ApiError::invalid(format!("proxy_url: {e}")))?;
    Ok(ureq::Agent::config_builder().proxy(Some(proxy)).build().new_agent())
}

/// Checks that WhatsApp is reachable, returning the time it took in milliseconds.
pub async fn check(proxy: &str) -> std::result::Result<u128, String> {
    let started = std::time::Instant::now();
    let target = ("web.whatsapp.com", 443);
    let result = match Url::parse(proxy) {
        Ok(url) => timeout(TIMEOUT, dial(&url, target.0, target.1)).await,
        Err(_) => timeout(TIMEOUT, TcpStream::connect(target)).await,
    };
    match result {
        Ok(Ok(_)) => Ok(started.elapsed().as_millis()),
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err("timed out".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn http_proxy_tunnel_sends_credentials_and_keeps_following_bytes() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut buf = vec![0; 1024];
            let n = s.read(&mut buf).await.unwrap();
            s.write_all(b"HTTP/1.1 200 OK\r\n\r\nhello").await.unwrap();
            String::from_utf8_lossy(&buf[..n]).into_owned()
        });
        let url = Url::parse(&format!("http://me:p%40ss@127.0.0.1:{port}")).unwrap();
        let mut stream = dial(&url, "example.test", 443).await.unwrap();
        let mut rest = [0; 5];
        stream.read_exact(&mut rest).await.unwrap();
        assert_eq!(&rest, b"hello");
        let request = server.await.unwrap();
        assert!(request.starts_with("CONNECT example.test:443 HTTP/1.1") && request.contains("Basic bWU6cEBzcw=="), "{request}");
    }
}
