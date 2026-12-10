//! WebSocket connections for pages' scripts: one tokio task per socket, talking to the page
//! through events (what arrives) and a channel of commands (what to send).

use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio_tungstenite::tungstenite::{
    self, Message,
    client::IntoClientRequest,
    http::HeaderValue,
    protocol::{CloseFrame, frame::coding::CloseCode},
};
use url::Url;

/// What a socket tells its page.
#[derive(Debug, Clone, PartialEq)]
pub enum SocketEvent {
    /// Connected; the subprotocol the server picked ("" if none).
    Open(String),
    Text(String),
    Binary(Vec<u8>),
    /// The connection could not be made, or broke. A `Closed` follows.
    Error(String),
    Closed {
        code: u16,
        reason: String,
        clean: bool,
    },
}

/// What the page asks of a socket.
pub enum SocketCommand {
    Text(String),
    Binary(Vec<u8>),
    Close(u16, String),
}

/// The address with `ws`/`wss` in place of `http`/`https`, which is what cookies, the filter and
/// TLS go by.
pub fn http_equivalent(url: &Url) -> Url {
    let mut http = url.clone();
    let _ = http.set_scheme(if url.scheme() == "wss" { "https" } else { "http" });
    http
}

/// Who connects: the page's address (for `Origin`), its cookies, and the user agent.
pub struct Connect {
    pub url: Url,
    pub page: Url,
    pub protocols: Vec<String>,
    pub cookies: Option<HeaderValue>,
}

trait Stream: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send {}
impl<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send> Stream for T {}

fn tls_config() -> Result<Arc<rustls::ClientConfig>, String> {
    use rustls_platform_verifier::ConfigVerifierExt;
    let _ = rustls::crypto::ring::default_provider().install_default();
    let mut config = rustls::ClientConfig::with_platform_verifier().map_err(|e| e.to_string())?;
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Arc::new(config))
}

async fn open(connect: &Connect) -> Result<(tokio_tungstenite::WebSocketStream<Box<dyn Stream>>, String), String> {
    let host = connect.url.host_str().ok_or("the address has no host")?.to_owned();
    let port = connect.url.port_or_known_default().ok_or("the address has no port")?;
    // Read-only: frames must be readable to be checked (see `connecting_only`), so a gateway
    // is asked not to compress them (the page, finding its compressed stream unreadable, falls
    // back to plain frames itself).
    let mut url = connect.url.clone();
    if crate::read_only() && url.query_pairs().any(|(k, _)| k == "compress") {
        let pairs: Vec<(String, String)> = url
            .query_pairs()
            .map(|(k, v)| (k.to_string(), if k == "compress" { "none".to_owned() } else { v.to_string() }))
            .collect();
        url.query_pairs_mut().clear().extend_pairs(pairs);
    }
    let mut request = url.as_str().into_client_request().map_err(|e| e.to_string())?;
    let headers = request.headers_mut();
    let origin = connect.page.origin().ascii_serialization();
    if let Ok(origin) = HeaderValue::from_str(&origin) {
        headers.insert("origin", origin);
    }
    headers.insert("user-agent", HeaderValue::from_static(crate::net::USER_AGENT));
    if let Some(cookies) = &connect.cookies {
        headers.insert("cookie", cookies.clone());
    }
    if !connect.protocols.is_empty()
        && let Ok(list) = HeaderValue::from_str(&connect.protocols.join(", "))
    {
        headers.insert("sec-websocket-protocol", list);
    }
    let tcp = tokio::time::timeout(Duration::from_secs(15), tokio::net::TcpStream::connect((host.as_str(), port)))
        .await
        .map_err(|_| "the server took too long to answer".to_string())?
        .map_err(|e| e.to_string())?;
    let _ = tcp.set_nodelay(true);
    let stream: Box<dyn Stream> = if connect.url.scheme() == "wss" {
        let name = rustls::pki_types::ServerName::try_from(host.clone()).map_err(|e| e.to_string())?;
        let tls =
            tokio_rustls::TlsConnector::from(tls_config()?).connect(name, tcp).await.map_err(|e| e.to_string())?;
        Box::new(tls)
    } else {
        Box::new(tcp)
    };
    let handshake = tokio_tungstenite::client_async(request, stream);
    let (socket, response) = tokio::time::timeout(Duration::from_secs(20), handshake)
        .await
        .map_err(|_| "the server took too long to answer".to_string())?
        .map_err(|e| match e {
            tungstenite::Error::Http(response) => format!("the server answered {}", response.status()),
            e => e.to_string(),
        })?;
    let protocol =
        response.headers().get("sec-websocket-protocol").and_then(|v| v.to_str().ok()).unwrap_or("").to_owned();
    Ok((socket, protocol))
}

/// In read-only mode, what may still be sent: a gateway's identify (`op` 2), resume (6) and
/// heartbeat (1), which change nothing.
fn connecting_only(text: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(text)
        .ok()
        .and_then(|v| v.get("op").and_then(serde_json::Value::as_u64))
        .is_some_and(|op| matches!(op, 1 | 2 | 6))
}

/// Connects and then relays: what arrives goes to `tell`, what the page sends comes through
/// `commands`. Ends when the connection does, or when the page lets go of `commands`.
pub async fn run(connect: Connect, mut commands: UnboundedReceiver<SocketCommand>, tell: impl Fn(SocketEvent)) {
    let (mut socket, protocol) = match open(&connect).await {
        Ok(opened) => opened,
        Err(why) => {
            tell(SocketEvent::Error(why));
            tell(SocketEvent::Closed { code: 1006, reason: String::new(), clean: false });
            return;
        }
    };
    tell(SocketEvent::Open(protocol));
    let mut closing = false;
    loop {
        tokio::select! {
            incoming = socket.next() => match incoming {
                Some(Ok(Message::Text(text))) => tell(SocketEvent::Text(text.as_str().to_owned())),
                Some(Ok(Message::Binary(bytes))) => tell(SocketEvent::Binary(bytes.to_vec())),
                Some(Ok(Message::Close(frame))) => {
                    let (code, reason) = frame.map(|f| (u16::from(f.code), f.reason.as_str().to_owned())).unwrap_or((1005, String::new()));
                    // Answer the server's close (tungstenite queues the reply; flushing sends it).
                    let _ = socket.flush().await;
                    tell(SocketEvent::Closed { code, reason, clean: true });
                    return;
                }
                Some(Ok(_)) => {} // ping, pong, raw frames: tungstenite deals with them
                Some(Err(e)) => {
                    tell(SocketEvent::Error(e.to_string()));
                    tell(SocketEvent::Closed { code: 1006, reason: String::new(), clean: false });
                    return;
                }
                None => {
                    tell(SocketEvent::Closed { code: if closing { 1000 } else { 1006 }, reason: String::new(), clean: closing });
                    return;
                }
            },
            command = commands.recv(), if !closing => {
                let sent = match command {
                    Some(SocketCommand::Text(text)) if crate::read_only() && !connecting_only(&text) => Ok(()),
                    Some(SocketCommand::Binary(_)) if crate::read_only() => Ok(()),
                    Some(SocketCommand::Text(text)) => socket.send(Message::text(text)).await,
                    Some(SocketCommand::Binary(bytes)) => socket.send(Message::binary(bytes)).await,
                    Some(SocketCommand::Close(code, reason)) => {
                        closing = true;
                        let frame = CloseFrame { code: CloseCode::from(code), reason: reason.into() };
                        socket.close(Some(frame)).await
                    }
                    // The page is gone: nobody is left to tell.
                    None => {
                        let _ = socket.close(None).await;
                        return;
                    }
                };
                if let Err(e) = sent && !closing {
                    tell(SocketEvent::Error(e.to_string()));
                    tell(SocketEvent::Closed { code: 1006, reason: String::new(), clean: false });
                    return;
                }
            }
        }
    }
}
