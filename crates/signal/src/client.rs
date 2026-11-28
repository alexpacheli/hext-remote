//! The app's side of signaling.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use hext_crypto::{DeviceKey, PublicKey};
use tokio::net::TcpStream;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{Connector, MaybeTlsStream, WebSocketStream};

use crate::{
    AccountCall, AccountReply, ClientMsg, DeviceId, PROTOCOL, Rejection, SIGNAL_PATH, ServerMsg,
    auth_message,
};

/// How long logging in may take.
const LOGIN_TIMEOUT: Duration = Duration::from_secs(15);
/// The server pings every 20 s: this long without hearing anything from it,
/// the connection is gone even if the network never said so (a router that
/// reconnected, a new IP, a computer that slept, a NAT that forgot it). A
/// host waiting on such a connection would never log in again, and look
/// offline until its service restarted.
const SILENCE_LIMIT: Duration = Duration::from_secs(75);

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("servidor de sinalização: {0}")]
    WebSocket(#[from] tokio_tungstenite::tungstenite::Error),
    #[error("mensagem inválida do servidor: {0}")]
    Json(#[from] serde_json::Error),
    #[error("o servidor respondeu fora do protocolo: {0}")]
    Protocol(String),
    #[error("o servidor recusou: {0}")]
    Server(String),
    #[error(
        "versão do protocolo de sinalização incompatível: a nossa é {local}, a do servidor é {remote}"
    )]
    Version { local: u16, remote: u16 },
    #[error("o servidor de sinalização fechou a conexão")]
    Closed,
    #[error("o servidor de sinalização não respondeu a tempo")]
    Timeout,
    #[error("nenhum sinal do servidor: a conexão caiu sem aviso")]
    Silent,
}

type Result<T, E = ClientError> = std::result::Result<T, E>;

/// Longest wait for a host's answer (the server gives up sooner).
const ANSWER_TIMEOUT: Duration = Duration::from_secs(90);
/// Longest wait for the server to say who is online.
const PRESENCE_TIMEOUT: Duration = Duration::from_secs(15);
/// How long an account call may take (a password hash takes a moment).
const ACCOUNT_TIMEOUT: Duration = Duration::from_secs(30);

/// A logged-in connection to the server.
pub struct Client {
    ws: WebSocketStream<MaybeTlsStream<TcpStream>>,
    id: DeviceId,
    takes_attempts: bool,
    takes_presence: bool,
    /// The server answers [`ClientMsg::Account`].
    takes_accounts: bool,
    /// The relay the server says to use instead of the build's.
    relay: Option<crate::RelayHint>,
    next_request: u64,
    /// When anything (a message, a ping) last came from the server.
    heard: Instant,
    /// How long without hearing from it ends the connection.
    silence: Duration,
}

/// How a device logs in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// Takes requests for its ID (one host login per device).
    Host,
    /// Only makes requests; does not disturb a host on the same device.
    Viewer,
}

/// A host's yes: what to expect and how to get in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Access {
    /// The host's device key: pin it.
    pub host_key: PublicKey,
    /// Where it can be reached (`ip:port`).
    pub addrs: Vec<String>,
    /// Present it instead of an access code; good for one session.
    pub session_code: String,
}

impl Client {
    /// Connects to `server` (`wss://host` or, for tests, `ws://host:port`)
    /// and logs in with `key`.
    pub async fn connect(
        server: &str,
        key: &DeviceKey,
        device_name: &str,
        app_version: &str,
        role: Role,
    ) -> Result<Self> {
        let url = format!("{}{SIGNAL_PATH}", server.trim_end_matches('/'));
        let login = async {
            let (ws, _) = tokio_tungstenite::connect_async_tls_with_config(
                url,
                None,
                false,
                Some(Connector::Rustls(tls_config())),
            )
            .await?;
            let mut client = Self {
                ws,
                // Replaced once the server says.
                id: DeviceId::new(DeviceId::MIN).expect("a valid ID"),
                takes_attempts: false,
                takes_presence: false,
                takes_accounts: false,
                relay: None,
                next_request: 1,
                heard: Instant::now(),
                silence: SILENCE_LIMIT,
            };
            let nonce = match client.recv().await? {
                ServerMsg::Challenge { protocol, nonce } if protocol == PROTOCOL => nonce,
                ServerMsg::Challenge { protocol, .. } => {
                    return Err(ClientError::Version {
                        local: PROTOCOL,
                        remote: protocol,
                    });
                }
                other => return Err(unexpected(&other)),
            };
            client
                .send(&ClientMsg::Hello {
                    protocol: PROTOCOL,
                    public_key: key.public_key(),
                    signature: key.sign(&auth_message(&nonce)),
                    device_name: device_name.to_owned(),
                    app_version: app_version.to_owned(),
                    accepts_requests: role == Role::Host,
                    notices: true,
                })
                .await?;
            match client.recv().await? {
                ServerMsg::Welcome {
                    id,
                    takes_attempts,
                    takes_presence,
                    takes_accounts,
                    relay,
                } => {
                    client.id = id;
                    client.takes_attempts = takes_attempts;
                    client.takes_presence = takes_presence;
                    client.takes_accounts = takes_accounts;
                    client.relay = relay;
                }
                other => return Err(unexpected(&other)),
            }
            Ok(client)
        };
        tokio::time::timeout(LOGIN_TIMEOUT, login)
            .await
            .map_err(|_| ClientError::Timeout)?
    }

    /// This device's ID.
    pub fn id(&self) -> DeviceId {
        self.id
    }

    /// Asks device `to` for access and waits for the answer (from its user,
    /// or the server: offline, timeout…). `unattended`: with the password, so
    /// nobody is asked. `on_waiting` runs if the host says it is locked.
    pub async fn request_access(
        &mut self,
        to: DeviceId,
        (unattended, remember): (bool, bool),
        account: Option<crate::chain::BindAsk>,
        mut on_waiting: impl FnMut(),
    ) -> Result<Result<Access, Rejection>> {
        let request = self.next_request;
        self.next_request += 1;
        self.send(&ClientMsg::Connect {
            request,
            to,
            unattended,
            remember: remember && unattended,
            account: account.filter(|_| unattended),
        })
        .await?;
        let answer = async {
            loop {
                match self.recv().await? {
                    ServerMsg::Accepted {
                        request: r,
                        host_key,
                        addrs,
                        session_code,
                    } if r == request => {
                        return Ok(Ok(Access {
                            host_key,
                            addrs,
                            session_code,
                        }));
                    }
                    ServerMsg::Rejected { request: r, reason } if r == request => {
                        return Ok(Err(reason));
                    }
                    ServerMsg::Waiting { request: r } if r == request => on_waiting(),
                    _ => {} // about something else
                }
            }
        };
        tokio::time::timeout(ANSWER_TIMEOUT, answer)
            .await
            .map_err(|_| ClientError::Timeout)?
    }

    /// Whether the server takes [`ClientMsg::Attempt`].
    pub fn takes_attempts(&self) -> bool {
        self.takes_attempts
    }

    /// Whether the server answers [`ClientMsg::Presence`].
    pub fn takes_presence(&self) -> bool {
        self.takes_presence
    }

    /// Whether the server answers [`ClientMsg::Account`].
    pub fn takes_accounts(&self) -> bool {
        self.takes_accounts
    }

    /// The relay the server says this device should use (`None`: the
    /// build's).
    pub fn relay(&self) -> Option<&crate::RelayHint> {
        self.relay.as_ref()
    }

    /// Which of `ids` are online, of those the server tells this device
    /// about (see [`ServerMsg::Presence`]). Only on servers that take it.
    pub async fn presence(&mut self, ids: &[DeviceId]) -> Result<Vec<DeviceId>> {
        Ok(self.presence_named(ids).await?.0)
    }

    /// [`Self::presence`], and the names those computers go by now (none
    /// from older servers).
    pub async fn presence_named(
        &mut self,
        ids: &[DeviceId],
    ) -> Result<(Vec<DeviceId>, Vec<crate::HostName>)> {
        let ids = ids.iter().copied().take(crate::MAX_PRESENCE).collect();
        self.send(&ClientMsg::Presence { ids }).await?;
        let answer = async {
            loop {
                if let ServerMsg::Presence { online, names } = self.recv().await? {
                    return Ok((online, names));
                }
            }
        };
        tokio::time::timeout(PRESENCE_TIMEOUT, answer)
            .await
            .map_err(|_| ClientError::Timeout)?
    }

    /// Makes an account call and waits for its answer (other messages that
    /// come meanwhile are dropped). Only on servers that take it
    /// ([`Client::takes_accounts`]).
    pub async fn account(&mut self, call: AccountCall) -> Result<AccountReply> {
        let request = self.next_request;
        self.next_request += 1;
        self.send(&ClientMsg::Account { request, call }).await?;
        let answer = async {
            loop {
                if let ServerMsg::Account { request: r, reply } = self.recv().await?
                    && r == request
                {
                    return Ok(reply);
                }
            }
        };
        tokio::time::timeout(ACCOUNT_TIMEOUT, answer)
            .await
            .map_err(|_| ClientError::Timeout)?
    }

    pub async fn send(&mut self, msg: &ClientMsg) -> Result<()> {
        self.ws.send(Message::text(msg.to_json())).await?;
        Ok(())
    }

    /// The next message from the server. [`ServerMsg::Error`] ends the
    /// connection and comes back as [`ClientError::Server`]; so long without
    /// hearing from the server (not even its pings), as
    /// [`ClientError::Silent`]. Safe to cancel: the silence counts from the
    /// last thing heard, not from each call. A connection left unread for a
    /// while (between presence calls, say) is not taken for silent: the
    /// server's pings wait in it, and the read comes before the deadline.
    /// Sending does not count: a write to a dead connection still goes out.
    pub async fn recv(&mut self) -> Result<ServerMsg> {
        loop {
            let next = tokio::time::timeout_at(self.heard + self.silence, self.ws.next());
            let Ok(next) = next.await else {
                return Err(ClientError::Silent);
            };
            self.heard = Instant::now();
            match next {
                Some(Ok(Message::Text(text))) => {
                    return match serde_json::from_str(&text)? {
                        ServerMsg::Error { message } => Err(ClientError::Server(message)),
                        msg => Ok(msg),
                    };
                }
                Some(Ok(Message::Close(_))) | None => return Err(ClientError::Closed),
                // Pings are answered by the library.
                Some(Ok(_)) => {}
                Some(Err(e)) => return Err(e.into()),
            }
        }
    }

    /// Says goodbye and closes the connection.
    pub async fn close(mut self) -> Result<()> {
        self.ws.close(None).await?;
        Ok(())
    }
}

fn unexpected(msg: &ServerMsg) -> ClientError {
    match msg {
        ServerMsg::Error { message } => ClientError::Server(message.clone()),
        other => ClientError::Protocol(format!("{other:?}")),
    }
}

/// TLS with the usual public CAs, on the same crypto (ring) as the rest
/// (built once: the app reconnects often). Also for the app's downloads.
pub fn tls_config() -> Arc<rustls::ClientConfig> {
    static CONFIG: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
    CONFIG.get_or_init(build_tls_config).clone()
}

fn build_tls_config() -> Arc<rustls::ClientConfig> {
    let roots = rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("ring supports the default versions")
        .with_root_certificates(roots)
        .with_no_client_auth();
    Arc::new(config)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    /// A server that logs any device in and then pings every `ping` (never,
    /// if `None`), answering nothing else.
    async fn server(ping: Option<Duration>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            let challenge = ServerMsg::Challenge {
                protocol: PROTOCOL,
                nonce: [7; crate::NONCE_LEN],
            };
            ws.send(Message::text(challenge.to_json())).await.unwrap();
            let _hello = ws.next().await;
            let welcome = ServerMsg::Welcome {
                id: DeviceId::new(DeviceId::MIN).unwrap(),
                takes_attempts: true,
                takes_presence: true,
                takes_accounts: true,
                relay: None,
            };
            ws.send(Message::text(welcome.to_json())).await.unwrap();
            match ping {
                Some(every) => loop {
                    tokio::time::sleep(every).await;
                    if ws.send(Message::Ping(Default::default())).await.is_err() {
                        return;
                    }
                },
                // Holds the connection open and says nothing: like one the
                // network dropped without telling either side.
                None => std::future::pending().await,
            }
        });
        format!("ws://{addr}")
    }

    /// Far above the test server's 100 ms pings: a slow CI runner does not
    /// make a live connection look silent.
    const LIMIT: Duration = Duration::from_millis(1500);

    async fn login(server: &str) -> Client {
        let key = DeviceKey::generate().unwrap();
        let mut client = Client::connect(server, &key, "teste", "0", Role::Host)
            .await
            .unwrap();
        client.silence = LIMIT;
        client
    }

    #[tokio::test]
    async fn a_silent_server_ends_the_connection() {
        let mut client = login(&server(None).await).await;
        let ended = tokio::time::timeout(LIMIT * 5, client.recv()).await;
        assert!(matches!(ended, Ok(Err(ClientError::Silent))), "{ended:?}");
    }

    #[tokio::test]
    async fn pings_keep_it_alive_across_cancelled_waits() {
        let mut client = login(&server(Some(Duration::from_millis(100))).await).await;
        // Waits cut short (as a `select!` does) neither end it nor miss the
        // pings: well past the limit, it is still on.
        for _ in 0..25 {
            let wait = tokio::time::timeout(Duration::from_millis(100), client.recv()).await;
            assert!(wait.is_err(), "{wait:?}");
        }
    }

    #[tokio::test]
    async fn silence_adds_up_across_cancelled_waits() {
        let mut client = login(&server(None).await).await;
        // Each wait is shorter than the limit, but the silence adds up.
        let mut ended = None;
        for _ in 0..40 {
            if let Ok(result) =
                tokio::time::timeout(Duration::from_millis(100), client.recv()).await
            {
                ended = Some(result);
                break;
            }
        }
        assert!(matches!(ended, Some(Err(ClientError::Silent))), "{ended:?}");
    }

    #[tokio::test]
    async fn a_connection_left_unread_is_not_taken_for_silent() {
        let mut client = login(&server(Some(Duration::from_millis(100))).await).await;
        // Unread past the limit, as between presence calls: the pings that
        // came meanwhile are read before the deadline counts.
        tokio::time::sleep(LIMIT + Duration::from_millis(500)).await;
        let wait = tokio::time::timeout(Duration::from_millis(300), client.recv()).await;
        assert!(wait.is_err(), "{wait:?}");
    }
}
