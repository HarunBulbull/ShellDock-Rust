use base64::{engine::general_purpose::STANDARD_NO_PAD, Engine};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use ssh2::{Channel as SshChannel, ErrorCode, Session};
use std::{
    collections::HashMap,
    fs,
    io::{ErrorKind, Read, Write},
    net::{TcpStream, ToSocketAddrs},
    path::{Path, PathBuf},
    sync::{mpsc, Arc, Mutex},
    thread,
    time::{Duration, Instant},
};
use tauri::{ipc::Channel, Manager, State};
use zeroize::Zeroizing;
mod drag_out;
mod files;
mod sftp;

type Result<T> = std::result::Result<T, String>;
pub(crate) fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

// libssh2 session error codes used for user-facing messages and retry decisions.
const LIBSSH2_ERROR_SOCKET_SEND: i32 = -7;
const LIBSSH2_ERROR_KEY_EXCHANGE_FAILURE: i32 = -8;
const LIBSSH2_ERROR_TIMEOUT: i32 = -9;
const LIBSSH2_ERROR_SOCKET_DISCONNECT: i32 = -13;
const LIBSSH2_ERROR_PASSWORD_EXPIRED: i32 = -15;
const LIBSSH2_ERROR_FILE: i32 = -16;
const LIBSSH2_ERROR_METHOD_NONE: i32 = -17;
const LIBSSH2_ERROR_AUTHENTICATION_FAILED: i32 = -18;
const LIBSSH2_ERROR_PUBLICKEY_UNVERIFIED: i32 = -19;
const LIBSSH2_ERROR_SOCKET_TIMEOUT: i32 = -30;
const LIBSSH2_ERROR_EAGAIN: i32 = -37;
const LIBSSH2_ERROR_AGENT_PROTOCOL: i32 = -42;
const LIBSSH2_ERROR_SOCKET_RECV: i32 = -43;
const LIBSSH2_ERROR_KEYFILE_AUTH_FAILED: i32 = -48;

/// Translates libssh2 errors into messages a user can act on. The raw libssh2
/// text is kept in parentheses for diagnostics.
pub(crate) fn ssh_error(e: &ssh2::Error) -> String {
    let friendly = match e.code() {
        ErrorCode::Session(LIBSSH2_ERROR_AUTHENTICATION_FAILED)
        | ErrorCode::Session(LIBSSH2_ERROR_PUBLICKEY_UNVERIFIED)
        | ErrorCode::Session(LIBSSH2_ERROR_METHOD_NONE) => {
            "Authentication failed: the server rejected the username or credential."
        }
        ErrorCode::Session(LIBSSH2_ERROR_FILE) | ErrorCode::Session(LIBSSH2_ERROR_KEYFILE_AUTH_FAILED) => {
            "Authentication failed: the private key could not be read. Check the key file and passphrase."
        }
        ErrorCode::Session(LIBSSH2_ERROR_PASSWORD_EXPIRED) => {
            "Authentication failed: the password has expired on the server."
        }
        ErrorCode::Session(LIBSSH2_ERROR_AGENT_PROTOCOL) => {
            "Authentication failed: the SSH agent is not running or has no usable key."
        }
        ErrorCode::Session(LIBSSH2_ERROR_KEY_EXCHANGE_FAILURE) => {
            "Key exchange failed: the server and ShellDock share no supported algorithm."
        }
        ErrorCode::Session(LIBSSH2_ERROR_TIMEOUT) | ErrorCode::Session(LIBSSH2_ERROR_SOCKET_TIMEOUT) => {
            "The server did not respond in time."
        }
        ErrorCode::Session(LIBSSH2_ERROR_SOCKET_DISCONNECT)
        | ErrorCode::Session(LIBSSH2_ERROR_SOCKET_RECV)
        | ErrorCode::Session(LIBSSH2_ERROR_SOCKET_SEND) => "The connection to the server was lost.",
        _ => return e.to_string(),
    };
    format!("{friendly} ({})", e.message())
}

/// SFTP status errors (missing file, permission denied, …) are answers from a
/// working connection. Everything else comes from the transport.
pub(crate) fn is_transport_error(e: &ssh2::Error) -> bool {
    match e.code() {
        // SSH_FX_NO_CONNECTION / SSH_FX_CONNECTION_LOST
        ErrorCode::SFTP(6 | 7) => true,
        ErrorCode::SFTP(_) => false,
        ErrorCode::Session(_) => true,
    }
}

#[derive(Clone, Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Connection {
    id: String,
    name: String,
    host: String,
    port: u16,
    username: String,
    auth: String,
    #[serde(default)]
    private_key: String,
    #[serde(default)]
    group: String,
    #[serde(default)]
    notes: String,
    #[serde(default)]
    favorite: bool,
    #[serde(default)]
    startup_directory: String,
}
impl Connection {
    fn validate(&self) -> Result<()> {
        if self.name.trim().is_empty()
            || self.host.trim().is_empty()
            || self.username.trim().is_empty()
            || self.port == 0
        {
            return Err("Name, host, username and a valid port are required.".into());
        }
        if !["password", "privateKey", "agent"].contains(&self.auth.as_str()) {
            return Err("Unsupported authentication method.".into());
        }
        if self.auth == "privateKey" && self.private_key.is_empty() {
            return Err("Select a private key.".into());
        }
        Ok(())
    }
    fn endpoint(&self) -> String {
        format!("[{}]:{}", self.host.trim(), self.port)
    }
}

/// Per-connection network tuning chosen in Settings.
#[derive(Clone, Copy, Deserialize, Debug)]
#[serde(rename_all = "camelCase", default)]
pub struct ConnectOptions {
    pub timeout_secs: u32,
    pub keepalive_secs: u32,
}
impl Default for ConnectOptions {
    fn default() -> Self {
        Self {
            timeout_secs: 10,
            keepalive_secs: 15,
        }
    }
}
impl ConnectOptions {
    fn connect_timeout(&self) -> Duration {
        Duration::from_secs(self.timeout_secs.clamp(3, 120) as u64)
    }
    /// libssh2 applies this to every blocking call, so it must exceed one
    /// network round trip by a wide margin even on slow links.
    fn session_timeout_ms(&self) -> u32 {
        (self.timeout_secs.clamp(3, 120) * 1000).max(30_000)
    }
    fn keepalive(&self) -> u32 {
        self.keepalive_secs.clamp(5, 300)
    }
}

#[derive(Default, Serialize, Deserialize)]
struct Store {
    #[serde(default)]
    connections: Vec<Connection>,
    #[serde(default)]
    hosts: HashMap<String, String>,
}
pub struct Context {
    connection: Connection,
    secret: Zeroizing<String>,
    fingerprint: String,
    options: ConnectOptions,
}
impl Context {
    #[cfg(test)]
    fn new(connection: Connection, secret: &str, fingerprint: String) -> Self {
        Self {
            connection,
            secret: Zeroizing::new(secret.to_string()),
            fingerprint,
            options: ConnectOptions::default(),
        }
    }
}
pub enum Input {
    Data(Vec<u8>),
    Resize(u32, u32),
    Close,
}
/// A workspace session. It outlives its interactive shell: when the shell
/// drops, the entry stays so SFTP browsing and transfers keep their identity
/// and an automatic reconnect can attach a new shell to the same id.
pub struct Live {
    input: Option<mpsc::Sender<Input>>,
    generation: u64,
    context: Arc<Context>,
    sftp: sftp::SftpSlot,
}
struct PendingHandshake {
    session: Session,
    fingerprint: String,
    created: Instant,
}
#[derive(Default)]
pub struct Backend {
    store: Mutex<Store>,
    sessions: Arc<Mutex<HashMap<String, Live>>>,
    path: Mutex<PathBuf>,
    transfers: Mutex<HashMap<String, Arc<std::sync::atomic::AtomicBool>>>,
    handshakes: Mutex<HashMap<String, PendingHandshake>>,
    external_edits: Arc<Mutex<HashMap<String, sftp::ExternalEditHandle>>>,
    startup_warning: Mutex<Option<String>>,
}
fn persist(state: &Backend, store: &Store) -> Result<()> {
    let path = state.path.lock().map_err(err)?;
    let temp = path.with_extension("tmp");
    fs::write(&temp, serde_json::to_vec_pretty(store).map_err(err)?).map_err(err)?;
    fs::rename(temp, &*path).map_err(err)
}

fn open_tcp(c: &Connection, options: &ConnectOptions) -> Result<TcpStream> {
    let host = c.host.trim();
    let addresses: Vec<_> = (host, c.port)
        .to_socket_addrs()
        .map_err(|e| format!("Could not resolve “{host}”: {e}"))?
        .collect();
    let timeout = options.connect_timeout();
    let mut last_error = None;
    for address in addresses {
        match TcpStream::connect_timeout(&address, timeout) {
            Ok(stream) => {
                // Nagle delays interactive keystrokes; TCP keepalive lets Windows
                // notice a silently dropped route even when SSH traffic is idle.
                let _ = stream.set_nodelay(true);
                let keepalive = socket2::TcpKeepalive::new()
                    .with_time(Duration::from_secs(20))
                    .with_interval(Duration::from_secs(5));
                let _ = socket2::SockRef::from(&stream).set_tcp_keepalive(&keepalive);
                return Ok(stream);
            }
            Err(e) => last_error = Some(e),
        }
    }
    Err(match last_error {
        Some(e) if e.kind() == ErrorKind::TimedOut => format!(
            "Connection to {host}:{} timed out after {} seconds.",
            c.port,
            timeout.as_secs()
        ),
        Some(e) if e.kind() == ErrorKind::ConnectionRefused => format!(
            "The server refused the connection on port {}. Check the host and port.",
            c.port
        ),
        Some(e) => format!("Unable to reach {host}:{}: {e}", c.port),
        None => format!("“{host}” did not resolve to any address."),
    })
}

fn handshake(c: &Connection, options: &ConnectOptions) -> Result<(Session, String)> {
    c.validate()?;
    let tcp = open_tcp(c, options)?;
    let mut session = Session::new().map_err(err)?;
    session.set_tcp_stream(tcp);
    session.set_timeout(options.session_timeout_ms());
    session.handshake().map_err(|e| ssh_error(&e))?;
    let (key, _) = session
        .host_key()
        .ok_or("Server did not provide a host key.")?;
    let fingerprint = format!("SHA256:{}", STANDARD_NO_PAD.encode(Sha256::digest(key)));
    Ok((session, fingerprint))
}
fn authenticate_session(session: Session, fingerprint: &str, context: &Context) -> Result<Session> {
    if fingerprint != context.fingerprint {
        return Err("Host key changed. Disconnect and review the server fingerprint.".into());
    }
    let c = &context.connection;
    let result = match c.auth.as_str() {
        "password" => session.userauth_password(&c.username, &context.secret),
        "privateKey" => session.userauth_pubkey_file(
            &c.username,
            None,
            Path::new(&c.private_key),
            if context.secret.is_empty() {
                None
            } else {
                Some(&context.secret)
            },
        ),
        "agent" => session.userauth_agent(&c.username),
        _ => return Err("Unsupported authentication.".into()),
    };
    result.map_err(|e| ssh_error(&e))?;
    if !session.authenticated() {
        return Err("Authentication failed: the server did not accept the credential.".into());
    }
    // Keepalives are sent explicitly by the shell worker and the SFTP pool
    // monitor. want_reply=false avoids unconsumed replies on idle sessions.
    session.set_keepalive(false, context.options.keepalive());
    Ok(session)
}
pub(crate) fn authenticate(context: &Context) -> Result<Session> {
    let (session, fingerprint) = handshake(&context.connection, &context.options)?;
    authenticate_session(session, &fingerprint, context)
}
pub(crate) async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tauri::async_runtime::spawn_blocking(f).await.map_err(err)?
}
pub(crate) fn context(state: &Backend, id: &str) -> Result<Arc<Context>> {
    state
        .sessions
        .lock()
        .map_err(err)?
        .get(id)
        .map(|s| s.context.clone())
        .ok_or("Session is closed. Reconnect the server tab.".into())
}
fn saved_secret(id: &str) -> Option<Zeroizing<String>> {
    keyring::Entry::new("ShellDock", id)
        .and_then(|e| e.get_password())
        .ok()
        .filter(|p| !p.is_empty())
        .map(Zeroizing::new)
}
#[tauri::command]
fn list_connections(state: State<Backend>) -> Result<Vec<Connection>> {
    Ok(state.store.lock().map_err(err)?.connections.clone())
}
#[tauri::command]
fn startup_warning(state: State<Backend>) -> Option<String> {
    state.startup_warning.lock().ok()?.take()
}
#[tauri::command]
fn save_connection(state: State<Backend>, connection: Connection) -> Result<()> {
    connection.validate()?;
    let mut store = state.store.lock().map_err(err)?;
    let previous = store.connections.clone();
    if let Some(slot) = store.connections.iter_mut().find(|c| c.id == connection.id) {
        *slot = connection;
    } else {
        store.connections.push(connection);
    }
    if let Err(e) = persist(&state, &store) {
        store.connections = previous;
        return Err(e);
    }
    Ok(())
}
#[tauri::command]
fn delete_connection(state: State<Backend>, id: String) -> Result<()> {
    let mut store = state.store.lock().map_err(err)?;
    let previous = store.connections.clone();
    store.connections.retain(|c| c.id != id);
    if let Err(e) = persist(&state, &store) {
        store.connections = previous;
        return Err(e);
    }
    if let Ok(entry) = keyring::Entry::new("ShellDock", &id) {
        let _ = entry.delete_credential();
    }
    Ok(())
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct HostProbe {
    fingerprint: String,
    previous: Option<String>,
}
fn handshake_key(c: &Connection) -> String {
    format!("{}|{}", c.id, c.endpoint())
}

fn take_pending_handshake(state: &Backend, c: &Connection) -> Option<(Session, String)> {
    let key = handshake_key(c);
    let mut map = state.handshakes.lock().ok()?;
    map.retain(|_, item| item.created.elapsed() < Duration::from_secs(60));
    map.remove(&key)
        .map(|item| (item.session, item.fingerprint))
}

#[tauri::command]
async fn probe_host(
    state: State<'_, Backend>,
    connection: Connection,
    options: Option<ConnectOptions>,
) -> Result<HostProbe> {
    let previous = state
        .store
        .lock()
        .map_err(err)?
        .hosts
        .get(&connection.endpoint())
        .cloned();
    let key = handshake_key(&connection);
    let conn = connection.clone();
    let options = options.unwrap_or_default();
    let (session, fingerprint) = blocking(move || handshake(&conn, &options)).await?;
    if let Ok(mut map) = state.handshakes.lock() {
        map.retain(|_, item| item.created.elapsed() < Duration::from_secs(60));
        map.insert(
            key,
            PendingHandshake {
                session,
                fingerprint: fingerprint.clone(),
                created: Instant::now(),
            },
        );
    }
    Ok(HostProbe {
        fingerprint,
        previous,
    })
}

#[tauri::command]
async fn list_saved_credentials(state: State<'_, Backend>) -> Result<Vec<String>> {
    let ids: Vec<String> = state
        .store
        .lock()
        .map_err(err)?
        .connections
        .iter()
        .map(|c| c.id.clone())
        .collect();
    blocking(move || {
        Ok(ids
            .into_iter()
            .filter(|id| saved_secret(id).is_some())
            .collect())
    })
    .await
}

#[tauri::command]
async fn save_credential(id: String, secret: String) -> Result<()> {
    blocking(move || {
        let entry = keyring::Entry::new("ShellDock", &id).map_err(err)?;
        if secret.is_empty() {
            let _ = entry.delete_credential();
        } else {
            entry.set_password(&secret).map_err(err)?;
        }
        Ok(())
    })
    .await
}

#[tauri::command]
async fn delete_credential(id: String) -> Result<()> {
    blocking(move || {
        if let Ok(entry) = keyring::Entry::new("ShellDock", &id) {
            let _ = entry.delete_credential();
        }
        Ok(())
    })
    .await
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TestConnectionResult {
    fingerprint: String,
    previous: Option<String>,
    trusted: bool,
    authenticated: bool,
    message: String,
}

#[tauri::command]
async fn test_connection(
    state: State<'_, Backend>,
    connection: Connection,
    secret: String,
    options: Option<ConnectOptions>,
) -> Result<TestConnectionResult> {
    connection.validate()?;
    let previous = state
        .store
        .lock()
        .map_err(err)?
        .hosts
        .get(&connection.endpoint())
        .cloned();
    let options = options.unwrap_or_default();
    blocking(move || {
        let (session, fingerprint) = handshake(&connection, &options)?;
        let trusted = previous.as_deref() == Some(fingerprint.as_str());
        if !trusted {
            return Ok(TestConnectionResult {
                fingerprint,
                previous: previous.clone(),
                trusted: false,
                authenticated: false,
                message: if previous.is_some() {
                    "Host key changed from stored fingerprint.".into()
                } else {
                    "Reachable. Host key is not trusted yet; it will prompt on connect.".into()
                },
            });
        }
        let mut effective_secret = Zeroizing::new(secret);
        if effective_secret.is_empty() {
            if let Some(saved) = saved_secret(&connection.id) {
                effective_secret = saved;
            }
        }
        let ctx = Context {
            connection,
            secret: effective_secret,
            fingerprint: fingerprint.clone(),
            options,
        };
        authenticate_session(session, &fingerprint, &ctx)?;
        Ok(TestConnectionResult {
            fingerprint,
            previous,
            trusted: true,
            authenticated: true,
            message: "Connected and authenticated successfully.".into(),
        })
    })
    .await
}
#[tauri::command]
fn trust_host(state: State<Backend>, connection: Connection, fingerprint: String) -> Result<()> {
    if !fingerprint.starts_with("SHA256:") {
        return Err("Invalid fingerprint.".into());
    }
    let mut store = state.store.lock().map_err(err)?;
    let endpoint = connection.endpoint();
    let previous = store.hosts.insert(endpoint.clone(), fingerprint);
    if let Err(e) = persist(&state, &store) {
        match previous {
            Some(value) => {
                store.hosts.insert(endpoint, value);
            }
            None => {
                store.hosts.remove(&endpoint);
            }
        }
        return Err(e);
    }
    Ok(())
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ShellClosed {
    /// `requested` (user/app closed it), `exit` (remote shell exited),
    /// `signal` (remote shell was killed, e.g. server reboot) or `lost`
    /// (transport failure). The UI reconnects automatically for the last two.
    reason: &'static str,
    exit_status: Option<i32>,
    signal: Option<String>,
}
#[derive(Clone, Serialize)]
#[serde(tag = "kind", content = "data", rename_all = "camelCase")]
enum TerminalEvent {
    Output(Vec<u8>),
    Closed(ShellClosed),
    Error(String),
}

enum ShellEnd {
    Requested,
    Exited(Option<i32>, Option<String>),
    Lost(String),
}

fn io_lost(e: std::io::Error) -> ShellEnd {
    ShellEnd::Lost(match e.kind() {
        ErrorKind::TimedOut => "The server stopped responding.".into(),
        _ => format!("The connection to the server was lost ({e})."),
    })
}

/// Interactive shell pump. The session is non-blocking; it sleeps only when
/// idle so bulk output (e.g. `cat` of a log) is not throttled.
fn run_shell(
    session: &Session,
    channel: &mut SshChannel,
    rx: &mpsc::Receiver<Input>,
    output: &Channel<TerminalEvent>,
    keepalive_every: Duration,
) -> ShellEnd {
    let mut pending: Vec<u8> = Vec::new();
    let mut offset = 0usize;
    let mut buffer = vec![0u8; 32 * 1024];
    let mut last_keepalive = Instant::now();
    loop {
        let mut active = false;
        loop {
            match rx.try_recv() {
                Ok(Input::Data(bytes)) => {
                    if offset >= pending.len() {
                        pending.clear();
                        offset = 0;
                    }
                    pending.extend(bytes);
                }
                Ok(Input::Resize(cols, rows)) => {
                    let _ = channel.request_pty_size(
                        cols.clamp(2, 500),
                        rows.clamp(2, 200),
                        None,
                        None,
                    );
                }
                Ok(Input::Close) | Err(mpsc::TryRecvError::Disconnected) => {
                    return ShellEnd::Requested
                }
                Err(mpsc::TryRecvError::Empty) => break,
            }
        }
        while offset < pending.len() {
            match channel.write(&pending[offset..]) {
                Ok(0) => break,
                Ok(n) => {
                    offset += n;
                    active = true;
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(e) => return io_lost(e),
            }
        }
        if offset >= pending.len() && !pending.is_empty() {
            pending.clear();
            offset = 0;
        }
        let mut read_this_round = 0usize;
        loop {
            match channel.read(&mut buffer) {
                Ok(0) => {
                    if channel.eof() {
                        let status = channel.exit_status().ok();
                        let signal = channel
                            .exit_signal()
                            .ok()
                            .and_then(|s| s.exit_signal)
                            .filter(|s| !s.is_empty());
                        return ShellEnd::Exited(status, signal);
                    }
                    break;
                }
                Ok(n) => {
                    if output
                        .send(TerminalEvent::Output(buffer[..n].to_vec()))
                        .is_err()
                    {
                        return ShellEnd::Requested;
                    }
                    active = true;
                    read_this_round += n;
                    if read_this_round >= 512 * 1024 {
                        break;
                    }
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(e) => return io_lost(e),
            }
        }
        // A keepalive sent in non-blocking mode can be left half-written; libssh2
        // then refuses every other packet with EAGAIN and the terminal freezes.
        // Send it in blocking mode, only when no channel write is in flight. A
        // stalled link makes this call time out, which surfaces the dead route.
        if pending.is_empty() && last_keepalive.elapsed() >= keepalive_every {
            session.set_blocking(true);
            let sent = session.keepalive_send();
            session.set_blocking(false);
            match sent {
                Ok(_) => {}
                Err(e) if e.code() == ErrorCode::Session(LIBSSH2_ERROR_EAGAIN) => {}
                Err(e) => return ShellEnd::Lost(ssh_error(&e)),
            }
            last_keepalive = Instant::now();
        }
        if !active {
            thread::sleep(Duration::from_millis(6));
        }
    }
}

#[allow(clippy::too_many_arguments)]
#[tauri::command]
async fn connect(
    state: State<'_, Backend>,
    connection: Connection,
    secret: String,
    remember: bool,
    output: Channel<TerminalEvent>,
    cols: u32,
    rows: u32,
    session_id: Option<String>,
    options: Option<ConnectOptions>,
) -> Result<String> {
    connection.validate()?;
    let fingerprint = state
        .store
        .lock()
        .map_err(err)?
        .hosts
        .get(&connection.endpoint())
        .cloned()
        .ok_or("Review and trust the host key first.")?;
    let pending = take_pending_handshake(&state, &connection);
    let sessions = state.sessions.clone();
    let options = options.unwrap_or_default();
    blocking(move || {
        let mut secret = Zeroizing::new(secret);
        if secret.is_empty() {
            if let Some(saved) = saved_secret(&connection.id) {
                secret = saved;
            }
        }
        let ctx = Arc::new(Context {
            connection,
            secret,
            fingerprint,
            options,
        });
        let session = match pending {
            Some((sess, fp)) => match authenticate_session(sess, &fp, &ctx) {
                Ok(session) => session,
                // The probed handshake may have gone stale while the user read
                // the fingerprint dialog. A fresh handshake is re-verified.
                Err(e) if !e.starts_with("Authentication failed") && !e.starts_with("Host key") => {
                    authenticate(&ctx)?
                }
                Err(e) => return Err(e),
            },
            None => authenticate(&ctx)?,
        };
        if remember && !ctx.secret.is_empty() {
            keyring::Entry::new("ShellDock", &ctx.connection.id)
                .map_err(err)?
                .set_password(&ctx.secret)
                .map_err(err)?;
        }
        let mut channel = session.channel_session().map_err(|e| ssh_error(&e))?;
        channel
            .request_pty(
                "xterm-256color",
                None,
                Some((cols.clamp(2, 500), rows.clamp(2, 200), 0, 0)),
            )
            .map_err(|e| ssh_error(&e))?;
        channel.shell().map_err(|e| ssh_error(&e))?;
        session.set_blocking(false);
        let (tx, rx) = mpsc::channel();
        let (id, generation) = {
            let mut map = sessions.lock().map_err(err)?;
            match session_id.filter(|id| map.contains_key(id)) {
                Some(id) => {
                    let live = map.get_mut(&id).ok_or("Session vanished.")?;
                    if let Some(previous) = live.input.replace(tx) {
                        let _ = previous.send(Input::Close);
                    }
                    live.generation += 1;
                    live.context = ctx.clone();
                    (id, live.generation)
                }
                None => {
                    let id = uuid::Uuid::new_v4().to_string();
                    map.insert(
                        id.clone(),
                        Live {
                            input: Some(tx),
                            generation: 1,
                            context: ctx.clone(),
                            sftp: Arc::new(Mutex::new(None)),
                        },
                    );
                    (id, 1)
                }
            }
        };
        let worker_id = id.clone();
        let keepalive_every = Duration::from_secs(ctx.options.keepalive() as u64);
        thread::spawn(move || {
            let end = run_shell(&session, &mut channel, &rx, &output, keepalive_every);
            if let Ok(mut map) = sessions.lock() {
                if let Some(live) = map.get_mut(&worker_id) {
                    if live.generation == generation {
                        live.input = None;
                    }
                }
            }
            let closed = match end {
                ShellEnd::Requested => ShellClosed {
                    reason: "requested",
                    exit_status: None,
                    signal: None,
                },
                ShellEnd::Exited(status, signal) => ShellClosed {
                    reason: if signal.is_some() { "signal" } else { "exit" },
                    exit_status: status,
                    signal,
                },
                ShellEnd::Lost(message) => {
                    let _ = output.send(TerminalEvent::Error(message));
                    ShellClosed {
                        reason: "lost",
                        exit_status: None,
                        signal: None,
                    }
                }
            };
            let _ = output.send(TerminalEvent::Closed(closed));
            let _ = channel.close();
        });
        Ok(id)
    })
    .await
}
fn shell_input(state: &Backend, id: &str, input: Input) -> Result<()> {
    state
        .sessions
        .lock()
        .map_err(err)?
        .get(id)
        .and_then(|live| live.input.as_ref())
        .ok_or("The shell is not connected.")?
        .send(input)
        .map_err(|_| "The shell is not connected.".to_string())
}
#[tauri::command]
fn terminal_write(state: State<Backend>, id: String, data: String) -> Result<()> {
    shell_input(&state, &id, Input::Data(data.into_bytes()))
}
#[tauri::command]
fn terminal_resize(state: State<Backend>, id: String, cols: u32, rows: u32) -> Result<()> {
    shell_input(&state, &id, Input::Resize(cols, rows))
}
fn cleanup_session_edits(
    edits: &Mutex<HashMap<String, sftp::ExternalEditHandle>>,
    session_id: &str,
) {
    if let Ok(mut map) = edits.lock() {
        let keys: Vec<String> = map
            .iter()
            .filter(|(_, h)| h.session_id == session_id)
            .map(|(k, _)| k.clone())
            .collect();
        for key in keys {
            if let Some(handle) = map.remove(&key) {
                handle
                    .stop
                    .store(true, std::sync::atomic::Ordering::Relaxed);
                let _ = fs::remove_dir_all(&handle.temp_dir);
            }
        }
    }
}

fn sweep_stale_temp_dirs() {
    let temp = std::env::temp_dir();
    let Ok(entries) = fs::read_dir(temp) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !(name.starts_with("shelldock-drag-") || name.starts_with("shelldock-edit-")) {
            continue;
        }
        if let Ok(meta) = entry.metadata() {
            if let Ok(modified) = meta.modified() {
                if modified.elapsed().unwrap_or_default() > Duration::from_secs(7200) {
                    let _ = fs::remove_dir_all(entry.path());
                }
            }
        }
    }
}

/// Ends the whole workspace session: shell, pooled SFTP and external edits.
#[tauri::command]
fn disconnect(state: State<Backend>, id: String) -> Result<()> {
    let removed = state.sessions.lock().map_err(err)?.remove(&id);
    if let Some(live) = removed {
        if let Some(input) = live.input {
            let _ = input.send(Input::Close);
        }
    }
    cleanup_session_edits(&state.external_edits, &id);
    Ok(())
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FileEntry {
    pub name: String,
    pub path: String,
    pub size: u64,
    pub directory: bool,
    pub symlink: bool,
    pub modified: u64,
    pub permissions: Option<u32>,
}

fn load_store(path: &Path) -> (Store, Option<String>) {
    if !path.exists() {
        return (Store::default(), None);
    }
    match fs::read(path)
        .map_err(err)
        .and_then(|bytes| serde_json::from_slice::<Store>(&bytes).map_err(err))
    {
        Ok(store) => (store, None),
        Err(reason) => {
            // Never silently discard saved servers: keep the unreadable file
            // next to the new one and tell the user where it is.
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let backup = path.with_extension(format!("corrupt-{stamp}.json"));
            let copied = fs::copy(path, &backup).is_ok();
            (
                Store::default(),
                Some(if copied {
                    format!(
                        "The saved workspace could not be read ({reason}). A copy was kept at {}.",
                        backup.display()
                    )
                } else {
                    format!("The saved workspace could not be read ({reason}).")
                }),
            )
        }
    }
}

pub fn run() {
    sweep_stale_temp_dirs();
    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            if let Some(window) = app.get_webview_window("main") {
                let _ = window.unminimize();
                let _ = window.show();
                let _ = window.set_focus();
            }
        }))
        .plugin(tauri_plugin_dialog::init())
        .manage(Backend::default())
        .setup(|app| {
            let folder = app.path().app_data_dir()?;
            fs::create_dir_all(&folder)?;
            let path = folder.join("workspace.json");
            let (store, warning) = load_store(&path);
            let state = app.state::<Backend>();
            *state.store.lock().unwrap() = store;
            *state.path.lock().unwrap() = path;
            *state.startup_warning.lock().unwrap() = warning;
            sftp::spawn_pool_keepalive(state.sessions.clone());
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            list_connections,
            startup_warning,
            save_connection,
            delete_connection,
            probe_host,
            trust_host,
            list_saved_credentials,
            save_credential,
            delete_credential,
            test_connection,
            connect,
            terminal_write,
            terminal_resize,
            disconnect,
            sftp::list_remote,
            sftp::remote_home,
            sftp::remote_action,
            sftp::remote_delete_batch,
            sftp::read_remote,
            sftp::write_remote,
            sftp::open_remote_external,
            sftp::stop_remote_external,
            sftp::remote_checksum,
            files::list_local,
            files::local_action,
            files::local_checksum,
            files::transfer_batch,
            files::cancel_transfer,
            drag_out::list_local_places,
            drag_out::open_local_default,
            drag_out::reveal_local,
            drag_out::start_external_drag
        ])
        .build(tauri::generate_context!())
        .expect("Unable to initialize ShellDock")
        .run(|app, event| {
            if matches!(event, tauri::RunEvent::Exit) {
                let state = app.state::<Backend>();
                if let Ok(mut sessions) = state.sessions.lock() {
                    for (_, live) in sessions.drain() {
                        if let Some(input) = live.input {
                            let _ = input.send(Input::Close);
                        }
                    }
                };
                if let Ok(jobs) = state.transfers.lock() {
                    for cancel in jobs.values() {
                        cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                }
                if let Ok(mut edits) = state.external_edits.lock() {
                    for (_, handle) in edits.drain() {
                        handle
                            .stop
                            .store(true, std::sync::atomic::Ordering::Relaxed);
                        let _ = fs::remove_dir_all(&handle.temp_dir);
                    }
                };
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufRead;
    struct Fixture(std::process::Child);
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    #[cfg(windows)]
    #[test]
    fn windows_credential_roundtrip_and_deletion() {
        // A unique fixture identity never reads or modifies the user's saved credentials.
        let id = uuid::Uuid::new_v4().to_string();
        let entry = keyring::Entry::new("ShellDock.Tests", &id).unwrap();
        struct Cleanup(keyring::Entry);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = self.0.delete_credential();
            }
        }
        let cleanup = Cleanup(entry);
        cleanup.0.set_password("temporary-test-credential").unwrap();
        assert_eq!(
            cleanup.0.get_password().unwrap(),
            "temporary-test-credential"
        );
        cleanup.0.delete_credential().unwrap();
        assert!(matches!(
            cleanup.0.get_password(),
            Err(keyring::Error::NoEntry)
        ));
    }
    #[test]
    fn live_ssh_and_sftp_roundtrip_rejects_changed_host_key() {
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../scripts/test-server.cjs");
        let keys = tempfile::tempdir().unwrap();
        let private_key = keys.path().join("fixture-key.pem");
        let ed25519_key = keys.path().join("fixture-ed25519");
        let mut child = std::process::Command::new("node")
            .arg(script)
            .arg(&private_key)
            .arg(&ed25519_key)
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("Node.js and npm ci are required for the fixture");
        let stdout = child.stdout.take().unwrap();
        let _fixture = Fixture(child);
        let mut port = String::new();
        std::io::BufReader::new(stdout)
            .read_line(&mut port)
            .unwrap();
        let mut c = connection();
        c.host = "127.0.0.1".into();
        c.port = port.trim().parse().unwrap();
        c.username = "tester".into();
        c.auth = "password".into();
        let (_, fingerprint) = handshake(&c, &ConnectOptions::default()).unwrap();
        let mut ctx = Context::new(c, "fixture-password", fingerprint);
        let session = authenticate(&ctx).unwrap();
        assert_eq!(
            session.methods(ssh2::MethodType::HostKey),
            Some("ssh-ed25519")
        );
        let mut shell = session.channel_session().unwrap();
        shell
            .request_pty("xterm-256color", None, Some((80, 24, 0, 0)))
            .unwrap();
        shell.shell().unwrap();
        shell.request_pty_size(100, 30, None, None).unwrap();
        let mut bytes = [0u8; 256];
        let n = shell.read(&mut bytes).unwrap();
        assert!(String::from_utf8_lossy(&bytes[..n]).contains("fixture ready"));
        shell.write_all(b"exit\r\n").unwrap();
        let mut output = String::new();
        shell.read_to_string(&mut output).unwrap();
        assert!(output.contains("exit"));
        let sftp = session.sftp().unwrap();
        assert!(sftp
            .readdir(Path::new("/"))
            .unwrap()
            .iter()
            .any(|(path, _)| path.ends_with("hello.txt")));
        let payload = "UTF-8: merhaba, dünya 🦀".as_bytes();
        {
            let mut file = sftp
                .open_mode(
                    Path::new("/roundtrip.txt"),
                    ssh2::OpenFlags::WRITE | ssh2::OpenFlags::CREATE | ssh2::OpenFlags::EXCLUSIVE,
                    0o644,
                    ssh2::OpenType::File,
                )
                .unwrap();
            file.write_all(payload).unwrap();
        }
        let mut downloaded = Vec::new();
        sftp.open(Path::new("/roundtrip.txt"))
            .unwrap()
            .read_to_end(&mut downloaded)
            .unwrap();
        assert_eq!(downloaded, payload);
        assert!(sftp
            .open_mode(
                Path::new("/roundtrip.txt"),
                ssh2::OpenFlags::WRITE | ssh2::OpenFlags::CREATE | ssh2::OpenFlags::EXCLUSIVE,
                0o644,
                ssh2::OpenType::File
            )
            .is_err());
        sftp.rename(
            Path::new("/roundtrip.txt"),
            Path::new("/renamed.txt"),
            Some(ssh2::RenameFlags::empty()),
        )
        .unwrap();
        sftp.unlink(Path::new("/renamed.txt")).unwrap();
        // Exercise the production batch engine with nested folders and multiple roots.
        let source_dir = tempfile::tempdir().unwrap();
        let folder = source_dir.path().join("project");
        fs::create_dir_all(folder.join("nested")).unwrap();
        fs::create_dir(folder.join("empty")).unwrap();
        fs::write(folder.join("nested/data.txt"), b"batch payload").unwrap();
        let loose = source_dir.path().join("loose.txt");
        fs::write(&loose, b"loose").unwrap();
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let request = files::BatchRequest {
            job_id: "test-batch".into(),
            sources: vec![
                folder.to_string_lossy().into(),
                loose.to_string_lossy().into(),
            ],
            destination: "/".into(),
            upload: true,
            policy: "skip".into(),
            verify: true,
            workers: None,
        };
        let uploaded = files::run_batch(&ctx, &request, &cancel, |_| {}).unwrap();
        assert_eq!(uploaded.completed_files, 2);
        assert_eq!(uploaded.completed_bytes, 18);
        assert!(sftp.stat(Path::new("/project/empty")).unwrap().is_dir());
        let skipped = files::run_batch(&ctx, &request, &cancel, |_| {}).unwrap();
        assert_eq!(skipped.skipped_files, 2);
        assert_eq!(skipped.completed_files, 0);
        let destination = tempfile::tempdir().unwrap();
        let download = files::BatchRequest {
            job_id: "download".into(),
            sources: vec!["/project".into(), "/loose.txt".into()],
            destination: destination.path().to_string_lossy().into(),
            upload: false,
            policy: "skip".into(),
            verify: true,
            workers: None,
        };
        let received = files::run_batch(&ctx, &download, &cancel, |_| {}).unwrap();
        assert_eq!(received.completed_files, 2);
        assert_eq!(
            fs::read(destination.path().join("project/nested/data.txt")).unwrap(),
            b"batch payload"
        );
        assert!(destination.path().join("project/empty").is_dir());
        fs::write(destination.path().join("loose.txt"), b"keep existing").unwrap();
        let again = files::run_batch(&ctx, &download, &cancel, |_| {}).unwrap();
        assert_eq!(again.skipped_files, 2);
        assert_eq!(
            fs::read(destination.path().join("loose.txt")).unwrap(),
            b"keep existing"
        );
        let mut replace_download = download.clone();
        replace_download.policy = "replace".into();
        assert_eq!(
            files::run_batch(&ctx, &replace_download, &cancel, |_| {})
                .unwrap()
                .completed_files,
            2
        );
        assert_eq!(
            fs::read(destination.path().join("loose.txt")).unwrap(),
            b"loose"
        );
        fs::write(&loose, b"replacement contents").unwrap();
        let mut replace_upload = request.clone();
        replace_upload.policy = "replace".into();
        assert_eq!(
            files::run_batch(&ctx, &replace_upload, &cancel, |_| {})
                .unwrap()
                .completed_files,
            2
        );
        let mut replaced = String::new();
        sftp.open(Path::new("/loose.txt"))
            .unwrap()
            .read_to_string(&mut replaced)
            .unwrap();
        assert_eq!(replaced, "replacement contents");
        let corrupt = source_dir.path().join("__corrupt_upload.txt");
        fs::write(&corrupt, b"expected bytes").unwrap();
        let corrupt_request = files::BatchRequest {
            job_id: "corrupt-server".into(),
            sources: vec![corrupt.to_string_lossy().into()],
            destination: "/".into(),
            upload: true,
            policy: "replace".into(),
            verify: true,
            workers: None,
        };
        assert!(files::run_batch(&ctx, &corrupt_request, &cancel, |_| {})
            .unwrap_err()
            .contains("verification failed"));
        {
            let mut original = sftp.create(Path::new("/__reject_commit.txt")).unwrap();
            original.write_all(b"original must survive").unwrap();
            original.close().unwrap();
        }
        let rejected_file = source_dir.path().join("__reject_commit.txt");
        fs::write(&rejected_file, b"new contents").unwrap();
        let rejected = files::BatchRequest {
            job_id: "rollback".into(),
            sources: vec![rejected_file.to_string_lossy().into()],
            destination: "/".into(),
            upload: true,
            policy: "replace".into(),
            verify: true,
            workers: None,
        };
        assert!(files::run_batch(&ctx, &rejected, &cancel, |_| {})
            .unwrap_err()
            .contains("original restored"));
        let mut original = String::new();
        sftp.open(Path::new("/__reject_commit.txt"))
            .unwrap()
            .read_to_string(&mut original)
            .unwrap();
        assert_eq!(original, "original must survive");
        assert!(!sftp
            .readdir(Path::new("/"))
            .unwrap()
            .iter()
            .any(|(p, _)| p.to_string_lossy().contains(".backup")
                || p.to_string_lossy().contains(".part")));
        let stop = std::sync::atomic::AtomicBool::new(false);
        assert!(files::run_batch(&ctx, &replace_upload, &stop, |p| {
            if p.current.ends_with("data.txt") {
                stop.store(true, std::sync::atomic::Ordering::Relaxed);
            }
        })
        .is_err());
        assert!(!sftp
            .readdir(Path::new("/project/nested"))
            .unwrap()
            .iter()
            .any(|(p, _)| p.to_string_lossy().contains(".part")));
        cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(files::run_batch(&ctx, &request, &cancel, |_| {})
            .unwrap_err()
            .contains("cancelled"));
        // Verify recursive deletion removes non-empty directories via SFTP RMDIR + UNLINK.
        assert!(sftp.rmdir(Path::new("/project")).is_err());
        sftp::delete_remote_entry(&sftp, "/project", 0).unwrap();
        assert!(sftp.stat(Path::new("/project")).is_err());
        assert!(sftp::delete_remote_entry(&sftp, "/", 0).is_err());
        // Verify remote YAML editor roundtrip, binary detection, and conflict protection.
        let yaml_res =
            sftp::write_remote_sftp(&sftp, "/app.yml", b"service:\n  port: 8080\n", None, false)
                .map_err(|e| e.to_string())
                .unwrap();
        let read_back = sftp::read_remote_sftp(&sftp, "/app.yml", None)
            .map_err(|e| e.to_string())
            .unwrap();
        assert_eq!(read_back.text, "service:\n  port: 8080\n");
        assert!(!read_back.binary);
        assert!(sftp::write_remote_sftp(
            &sftp,
            "/app.yml",
            b"updated",
            Some(yaml_res.mtime.unwrap_or(0) + 99),
            false,
        )
        .err()
        .unwrap()
        .to_string()
        .starts_with("CONFLICT:"));
        sftp::write_remote_sftp(&sftp, "/app.yml", b"service:\n  port: 9090\n", None, true)
            .map_err(|e| e.to_string())
            .unwrap();
        assert_eq!(
            sftp::read_remote_sftp(&sftp, "/app.yml", None)
                .map_err(|e| e.to_string())
                .unwrap()
                .text,
            "service:\n  port: 9090\n"
        );
        // Verify large trees (>2,000 items) and >2MB streamed files work in both
        // batch downloads and Windows external drag-and-drop.
        sftp.mkdir(Path::new("/minecraft"), 0o755).unwrap();
        sftp.mkdir(Path::new("/minecraft/plugins"), 0o755).unwrap();
        sftp.mkdir(Path::new("/minecraft/world"), 0o755).unwrap();
        sftp.mkdir(Path::new("/minecraft/world/empty"), 0o755)
            .unwrap();
        for dir_idx in 0..22 {
            let folder = format!("/minecraft/plugins/p{dir_idx}");
            sftp.mkdir(Path::new(&folder), 0o755).unwrap();
            for file_idx in 0..100 {
                let file_path = format!("{folder}/f{file_idx}.yml");
                let mut f = sftp
                    .open_mode(
                        Path::new(&file_path),
                        ssh2::OpenFlags::WRITE | ssh2::OpenFlags::CREATE,
                        0o644,
                        ssh2::OpenType::File,
                    )
                    .unwrap();
                f.write_all(b"ok").unwrap();
                f.close().unwrap();
            }
        }
        let big_payload = vec![0x5Au8; 2 * 1024 * 1024 + 131_072];
        {
            let mut f = sftp
                .open_mode(
                    Path::new("/minecraft/world/region.bin"),
                    ssh2::OpenFlags::WRITE | ssh2::OpenFlags::CREATE,
                    0o644,
                    ssh2::OpenType::File,
                )
                .unwrap();
            f.write_all(&big_payload).unwrap();
            f.close().unwrap();
        }
        let tree_entries = drag_out::collect_all_drag_entries(
            &sftp,
            &[drag_out::DragEntry {
                remote_path: "/minecraft".into(),
                relative_windows_path: "minecraft".into(),
                directory: true,
                size: 0,
            }],
            &std::sync::atomic::AtomicBool::new(false),
        )
        .unwrap();
        assert!(tree_entries.len() > 2_200);
        let large_batch_dest = tempfile::tempdir().unwrap();
        let large_download = files::BatchRequest {
            job_id: "large-tree".into(),
            sources: vec!["/minecraft".into()],
            destination: large_batch_dest.path().to_string_lossy().into(),
            upload: false,
            policy: "replace".into(),
            verify: false,
            workers: None,
        };
        let large_res = files::run_batch(
            &ctx,
            &large_download,
            &std::sync::atomic::AtomicBool::new(false),
            |_| {},
        )
        .unwrap();
        assert_eq!(large_res.completed_files, 2201);
        assert!(large_batch_dest
            .path()
            .join("minecraft/world/empty")
            .is_dir());
        assert_eq!(
            fs::read(large_batch_dest.path().join("minecraft/world/region.bin")).unwrap(),
            big_payload
        );
        #[cfg(windows)]
        {
            let drop_dest = tempfile::tempdir().unwrap();
            let drag_ctx = Arc::new(Context::new(
                ctx.connection.clone(),
                &ctx.secret,
                ctx.fingerprint.clone(),
            ));
            drag_out::test_mta_drop_to_dir(drag_ctx, "/minecraft", drop_dest.path()).unwrap();
            assert!(drop_dest.path().join("minecraft/world/empty").is_dir());
            assert_eq!(
                fs::read_to_string(drop_dest.path().join("minecraft/plugins/p21/f99.yml")).unwrap(),
                "ok"
            );
            assert_eq!(
                fs::read(drop_dest.path().join("minecraft/world/region.bin")).unwrap(),
                big_payload
            );
        }
        // A dropped connection mid-file must reconnect and resume from the
        // last acknowledged byte instead of failing or truncating the file.
        let flaky: Vec<u8> = (0..3 * 1024 * 1024 + 777)
            .map(|i| (i % 251) as u8)
            .collect();
        {
            let mut f = sftp
                .open_mode(
                    Path::new("/__drop_once.bin"),
                    ssh2::OpenFlags::WRITE | ssh2::OpenFlags::CREATE,
                    0o644,
                    ssh2::OpenType::File,
                )
                .unwrap();
            f.write_all(&flaky).unwrap();
            f.close().unwrap();
        }
        let resume_dest = tempfile::tempdir().unwrap();
        let reports = Mutex::new(Vec::<String>::new());
        let resumed = files::run_batch(
            &ctx,
            &files::BatchRequest {
                job_id: "resume-download".into(),
                sources: vec!["/__drop_once.bin".into()],
                destination: resume_dest.path().to_string_lossy().into(),
                upload: false,
                policy: "replace".into(),
                verify: false,
                workers: None,
            },
            &std::sync::atomic::AtomicBool::new(false),
            |p| reports.lock().unwrap().push(p.status.clone()),
        )
        .unwrap();
        assert_eq!(resumed.completed_files, 1);
        assert_eq!(resumed.completed_bytes, flaky.len() as u64);
        assert!(reports.lock().unwrap().iter().any(|s| s == "reconnecting"));
        assert_eq!(
            fs::read(resume_dest.path().join("__drop_once.bin")).unwrap(),
            flaky
        );
        // Same for uploads: the fixture drops the link once while /dropzone
        // receives data past 1 MiB.
        let session = authenticate(&ctx).unwrap();
        let sftp = session.sftp().unwrap();
        sftp.mkdir(Path::new("/dropzone"), 0o755).unwrap();
        let upload_source = source_dir.path().join("big-upload.bin");
        fs::write(&upload_source, &flaky).unwrap();
        let resumed_upload = files::run_batch(
            &ctx,
            &files::BatchRequest {
                job_id: "resume-upload".into(),
                sources: vec![upload_source.to_string_lossy().into()],
                destination: "/dropzone".into(),
                upload: true,
                policy: "replace".into(),
                verify: true,
                workers: None,
            },
            &std::sync::atomic::AtomicBool::new(false),
            |_| {},
        )
        .unwrap();
        assert_eq!(resumed_upload.completed_files, 1);
        let mut uploaded_back = Vec::new();
        sftp.open(Path::new("/dropzone/big-upload.bin"))
            .unwrap()
            .read_to_end(&mut uploaded_back)
            .unwrap();
        assert_eq!(uploaded_back, flaky);
        // "different" resumes a batch: files with matching sizes are skipped.
        let resume_again = files::run_batch(
            &ctx,
            &files::BatchRequest {
                job_id: "resume-different".into(),
                sources: vec!["/__drop_once.bin".into()],
                destination: resume_dest.path().to_string_lossy().into(),
                upload: false,
                policy: "different".into(),
                verify: false,
                workers: None,
            },
            &std::sync::atomic::AtomicBool::new(false),
            |_| {},
        )
        .unwrap();
        assert_eq!(resume_again.skipped_files, 1);
        // Invalid Windows names are reported per file instead of aborting.
        sftp.mkdir(Path::new("/mixed"), 0o755).unwrap();
        for name in ["/mixed/ok.txt", "/mixed/bad:name.txt"] {
            let mut f = sftp
                .open_mode(
                    Path::new(name),
                    ssh2::OpenFlags::WRITE | ssh2::OpenFlags::CREATE,
                    0o644,
                    ssh2::OpenType::File,
                )
                .unwrap();
            f.write_all(b"x").unwrap();
            f.close().unwrap();
        }
        let mixed_dest = tempfile::tempdir().unwrap();
        let mixed = files::run_batch(
            &ctx,
            &files::BatchRequest {
                job_id: "mixed".into(),
                sources: vec!["/mixed".into()],
                destination: mixed_dest.path().to_string_lossy().into(),
                upload: false,
                policy: "replace".into(),
                verify: false,
                workers: None,
            },
            &std::sync::atomic::AtomicBool::new(false),
            |_| {},
        );
        #[cfg(windows)]
        assert!(mixed.unwrap_err().contains("1 of 2 files failed"));
        #[cfg(not(windows))]
        assert!(mixed.is_ok());
        assert!(mixed_dest.path().join("mixed/ok.txt").is_file());
        ctx.fingerprint = "SHA256:wrong-host-key".into();
        assert!(authenticate(&ctx)
            .err()
            .unwrap()
            .contains("Host key changed"));
        ctx.fingerprint = handshake(&ctx.connection, &ConnectOptions::default())
            .unwrap()
            .1;
        ctx.secret = Zeroizing::new("incorrect-test-password".into());
        assert!(authenticate(&ctx).is_err());
        ctx.connection.auth = "privateKey".into();
        ctx.connection.private_key = private_key.to_string_lossy().into_owned();
        ctx.secret = Zeroizing::new("fixture-passphrase".into());
        assert!(authenticate(&ctx).unwrap().authenticated());
        ctx.secret = Zeroizing::new("incorrect-passphrase".into());
        assert!(authenticate(&ctx).is_err());
        ctx.connection.private_key = ed25519_key.to_string_lossy().into_owned();
        ctx.secret = Zeroizing::new(String::new());
        assert!(authenticate(&ctx).unwrap().authenticated());
    }
    fn connection() -> Connection {
        Connection {
            id: "test".into(),
            name: "Server".into(),
            host: "::1".into(),
            port: 22,
            username: "root".into(),
            auth: "agent".into(),
            private_key: String::new(),
            group: String::new(),
            notes: String::new(),
            favorite: false,
            startup_directory: String::new(),
        }
    }
    #[test]
    fn validates_connections() {
        let mut c = connection();
        assert!(c.validate().is_ok());
        c.port = 0;
        assert!(c.validate().is_err());
        c.port = 22;
        c.auth = "shell".into();
        assert!(c.validate().is_err());
    }
    #[test]
    fn endpoints_include_port_and_support_ipv6() {
        assert_eq!(connection().endpoint(), "[::1]:22");
    }
    #[test]
    fn metadata_contains_no_credentials() {
        let value = serde_json::to_string(&connection()).unwrap();
        assert!(!value.contains("password"));
        assert!(!value.contains("secret"));
    }
    #[test]
    fn persists_connection_and_host_trust() {
        let dir = tempfile::tempdir().unwrap();
        let state = Backend::default();
        *state.path.lock().unwrap() = dir.path().join("workspace.json");
        let mut store = Store::default();
        store.connections.push(connection());
        store
            .hosts
            .insert(connection().endpoint(), "SHA256:test".into());
        persist(&state, &store).unwrap();
        persist(&state, &store).unwrap();
        let loaded: Store =
            serde_json::from_slice(&fs::read(dir.path().join("workspace.json")).unwrap()).unwrap();
        assert_eq!(loaded.connections.len(), 1);
        assert_eq!(loaded.hosts["[::1]:22"], "SHA256:test");
    }
}
