//! # Scripted server
//!
//! A scripted HTTP server answering the net module's requests: each
//! connection answers from its own script, in order, recording what was
//! written to it; once a script runs dry, the server's responder answers,
//! when one is set, else the stream ends as a server closing it.
//!
//! A read asking a zero timeout, which the HTTP layer sends to find whether
//! an idle connection is still open, sees only what the server did while
//! the connection idled: a close or a reset it scripted next, else nothing.

#![cfg_attr(
    not(all(
        feature = "msgraph",
        feature = "gmail",
        feature = "gcal",
        feature = "gpeople",
        feature = "carddav",
        feature = "caldav"
    )),
    allow(dead_code)
)]

use std::{
    collections::VecDeque,
    env,
    fs::OpenOptions,
    io::{self, ErrorKind, Write},
    path::Path,
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};

use io_free::{
    buffer::HostBuffers,
    net::{
        Handle, NetClose, NetError, NetIo, NetRead, NetReadParams, NetWrite, NetWriteParams,
        NetYield,
        connect::{NetConnect, NetEndpoint},
        tls::NetTlsUpgrade,
    },
    pump::Answer,
    vocab::Yields,
};

/// The directory each test's requests are written to when set, one file
/// per test, to compare two builds' requests.
const DUMP_VAR: &str = "NEVEREST_SCRIPT_DUMP";

/// What answers a request once its connection's script runs dry: its
/// request line in, the answer out.
type Responder = Box<dyn FnMut(&str) -> Vec<u8> + Send>;

/// What a connection does when a request asks for its answer.
#[derive(Clone, Debug)]
pub enum Step {
    /// Answers these octets.
    Reply(Vec<u8>),
    /// Ends the stream before any octet, as a connection the server
    /// closed while it idled.
    Close,
    /// Fails the read with a reset.
    Reset,
    /// Fails the read as one that waited too long.
    Timeout,
    /// Fails the write of the request with a broken pipe.
    Broken,
    /// Ends the stream at the read of the answer, the connection found
    /// open before the request.
    ///
    /// A server closing it between the layer's check and the request.
    EndUnseen,
    /// Fails the read of the answer with a reset, the connection found
    /// open before the request.
    ResetUnseen,
}

impl Step {
    /// A JSON answer of `status`.
    pub fn json(status: u16, body: &serde_json::Value) -> Self {
        let body = serde_json::to_vec(body).unwrap();
        let mut reply = format!(
            "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
            body.len()
        )
        .into_bytes();
        reply.extend_from_slice(&body);
        Self::Reply(reply)
    }

    /// A 200 answering `body` as JSON.
    pub fn ok(body: serde_json::Value) -> Self {
        Self::json(200, &body)
    }

    /// An error envelope of `status` and `code`, as Graph answers one.
    pub fn error(status: u16, code: &str) -> Self {
        Self::json(
            status,
            &serde_json::json!({ "error": { "code": code, "message": code } }),
        )
    }
}

/// An answer of `status`, carrying `headers` and no body.
pub fn reply(status: &str, headers: &[(&str, &str)]) -> String {
    answer(status, headers, "")
}

/// An answer of `status`, carrying `headers` and `body`.
pub fn answer(status: &str, headers: &[(&str, &str)], body: &str) -> String {
    let headers: String = headers
        .iter()
        .map(|(name, value)| format!("{name}: {value}\r\n"))
        .collect();
    format!(
        "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\n\r\n{body}",
        body.len()
    )
}

/// A JSON answer of `status` (its code and reason) carrying `body`.
pub fn json(status: &str, body: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

/// A 200 answering `body` as JSON.
pub fn ok(body: serde_json::Value) -> Vec<u8> {
    json("200 OK", &body.to_string())
}

struct Connection {
    index: usize,
    script: VecDeque<Step>,
    written: Vec<u8>,
    requests: Vec<Vec<u8>>,
    out: VecDeque<u8>,
}

/// The server: the scripts of the connections still to open, every
/// connection opened, and the responder.
///
/// A server made of routes ([`Server::routed`]) opens each connection on
/// the route of its host, sharing it, so each route sees its own.
#[derive(Clone, Default)]
pub struct Server {
    origins: Arc<Mutex<Vec<String>>>,
    pending: Arc<Mutex<VecDeque<Vec<Step>>>>,
    opened: Arc<Mutex<Vec<Arc<Mutex<Connection>>>>>,
    responder: Arc<Mutex<Option<Responder>>>,
    routes: Arc<Mutex<Vec<(String, Server)>>>,
    routed: Arc<Mutex<Vec<Server>>>,
}

impl Server {
    /// A server whose connections answer `scripts`, one each, in order.
    pub fn new(scripts: Vec<Vec<Step>>) -> Self {
        let server = Self::default();
        server.pending.lock().unwrap().extend(scripts);
        server
    }

    /// A server opening each connection on the server its host names in
    /// `routes`, refusing a host it does not name.
    pub fn routed<'a>(routes: impl IntoIterator<Item = (&'a str, Server)>) -> Self {
        let server = Self::default();
        let routes = routes
            .into_iter()
            .map(|(host, route)| (host.to_owned(), route));
        server.routes.lock().unwrap().extend(routes);
        server
    }

    /// A server of one connection answering `replies` in order.
    pub fn replying<R: Into<Vec<u8>>>(replies: impl IntoIterator<Item = R>) -> Self {
        let script = replies
            .into_iter()
            .map(|reply| Step::Reply(reply.into()))
            .collect();
        Self::new(vec![script])
    }

    /// Answers one network request, giving how many octets a read filled.
    ///
    /// A connection opens the next script, refused when none is left; a
    /// write is recorded; a read plays the connection's next step.
    pub fn serve<V: NetIo, B: HostBuffers>(
        &self,
        ask: NetYield,
        mut answer: Answer<'_, V, B>,
    ) -> Option<usize> {
        match ask {
            NetYield::Connect(to) => match self.open(to.endpoint) {
                Some(handle) => answer.reply(<V as Yields<NetConnect>>::reply(Ok(handle))),
                None => {
                    let refused =
                        io::Error::new(ErrorKind::ConnectionRefused, "no connection left");
                    answer.fail::<NetConnect>(NetError::failed(refused));
                }
            },
            NetYield::TlsUpgrade(_) => answer.reply(<V as Yields<NetTlsUpgrade>>::reply(Ok(()))),
            NetYield::Close(handle) => {
                answer.buffers().remove(handle);
                answer.reply(<V as Yields<NetClose>>::reply(Ok(())));
            }
            NetYield::Write(NetWriteParams { handle, bytes }) => {
                let connection = self.connection(handle);
                let mut connection = connection.lock().unwrap();

                if connection.out.is_empty()
                    && matches!(connection.script.front(), Some(Step::Broken))
                {
                    connection.script.pop_front();
                    let broken = io::Error::new(ErrorKind::BrokenPipe, "broken pipe");
                    answer.fail::<NetWrite>(NetError::failed(broken));
                    return None;
                }

                connection.written.extend_from_slice(&bytes);
                match connection.requests.last_mut() {
                    Some(request) if !begins_request(&bytes) => request.extend_from_slice(&bytes),
                    _ => connection.requests.push(bytes),
                }
                answer.reply(<V as Yields<NetWrite>>::reply(Ok(())));
            }
            NetYield::Read(NetReadParams { handle, timeout }) => {
                let probe = timeout == Some(Duration::ZERO);
                match self.read(handle, probe) {
                    Read::Bytes(bytes) => {
                        let spare = answer.spare(handle).expect("read buffer full");
                        let n = spare.len().min(bytes.len());
                        spare[..n].copy_from_slice(&bytes[..n]);
                        self.connection(handle)
                            .lock()
                            .unwrap()
                            .out
                            .extend(&bytes[n..]);
                        answer.filled(handle, n);
                        return Some(n);
                    }
                    Read::End => {
                        answer.filled(handle, 0);
                        return Some(0);
                    }
                    Read::Fail(err) => answer.fail::<NetRead>(err),
                }
            }
            _ => unimplemented!("a scripted server serves streams only"),
        }

        None
    }

    /// Reaches `endpoint` as a probe opening no script: refused when the
    /// server has routes and none names its host.
    pub fn reaches(&self, endpoint: &NetEndpoint) -> Result<(), NetError> {
        let host = match endpoint {
            NetEndpoint::Tcp { host, .. } | NetEndpoint::Tls { host, .. } => host,
            NetEndpoint::Unix(path) => path,
        };
        let routes = self.routes.lock().unwrap();
        if routes.is_empty() || routes.iter().any(|(name, _)| name == host) {
            return Ok(());
        }
        let refused = io::Error::new(ErrorKind::ConnectionRefused, format!("no route to {host}"));
        Err(NetError::failed(refused))
    }

    /// Opens the next scripted connection to `endpoint`, `None` when none
    /// is left, or on the route of its host when the server has routes.
    fn open(&self, endpoint: NetEndpoint) -> Option<Handle> {
        let host = match &endpoint {
            NetEndpoint::Tcp { host, .. } | NetEndpoint::Tls { host, .. } => host.clone(),
            NetEndpoint::Unix(path) => path.clone(),
        };
        let route = self
            .routes
            .lock()
            .unwrap()
            .iter()
            .find(|(name, _)| *name == host)
            .map(|(_, route)| route.clone());
        let origin = match endpoint {
            NetEndpoint::Tcp { host, port } | NetEndpoint::Tls { host, port, .. } => {
                format!("{host}:{port}")
            }
            NetEndpoint::Unix(path) => path,
        };
        self.origins.lock().unwrap().push(origin.clone());

        if !self.routes.lock().unwrap().is_empty() {
            let route = route?;
            route.origins.lock().unwrap().push(origin);
            let script = route.pending.lock().unwrap().pop_front()?;
            let connection = route.push(script);
            let mut opened = self.opened.lock().unwrap();
            opened.push(connection);
            self.routed.lock().unwrap().push(route);
            return Some(Handle((opened.len() - 1) as u32));
        }

        let script = self.pending.lock().unwrap().pop_front()?;
        self.push(script);
        Some(Handle((self.opened.lock().unwrap().len() - 1) as u32))
    }

    /// Opens a connection answering `script`.
    fn push(&self, script: Vec<Step>) -> Arc<Mutex<Connection>> {
        let mut opened = self.opened.lock().unwrap();
        let connection = Arc::new(Mutex::new(Connection {
            index: opened.len(),
            script: script.into(),
            written: Vec::new(),
            requests: Vec::new(),
            out: VecDeque::new(),
        }));
        opened.push(Arc::clone(&connection));
        connection
    }

    /// The connection `handle` names.
    fn connection(&self, handle: Handle) -> Arc<Mutex<Connection>> {
        Arc::clone(&self.opened.lock().unwrap()[handle.0 as usize])
    }

    /// Plays the next step of `handle`'s connection for a read, a `probe`
    /// seeing only a close or a reset scripted next.
    fn read(&self, handle: Handle, probe: bool) -> Read {
        let connection = self.connection(handle);
        let mut connection = connection.lock().unwrap();

        if !connection.out.is_empty() {
            return Read::Bytes(connection.out.drain(..).collect());
        }

        if probe {
            return match connection.script.front() {
                Some(Step::Close) => {
                    connection.script.pop_front();
                    Read::End
                }
                Some(Step::Reset) => {
                    connection.script.pop_front();
                    Read::Fail(reset())
                }
                _ => Read::Fail(NetError::TimedOut),
            };
        }

        match connection.script.pop_front() {
            Some(Step::Reply(reply)) => Read::Bytes(reply),
            Some(Step::Close | Step::Broken | Step::EndUnseen) => Read::End,
            Some(Step::Reset | Step::ResetUnseen) => Read::Fail(reset()),
            Some(Step::Timeout) => Read::Fail(NetError::TimedOut),
            None => {
                let route = self.routed.lock().unwrap().get(handle.0 as usize).cloned();
                let owner = route.as_ref().unwrap_or(self);
                let mut responder = owner.responder.lock().unwrap();
                let Some(responder) = responder.as_mut() else {
                    return Read::End;
                };
                let request = connection.requests.last().map(|r| line(r));
                Read::Bytes(responder(request.as_deref().unwrap_or_default()))
            }
        }
    }

    /// Adds `reply` to the script of the connection opened last, or of the
    /// next one when none is open yet.
    pub fn answer(&self, reply: impl Into<Vec<u8>>) {
        let step = Step::Reply(reply.into());
        if let Some(connection) = self.opened.lock().unwrap().last() {
            connection.lock().unwrap().script.push_back(step);
            return;
        }
        let mut pending = self.pending.lock().unwrap();
        match pending.front_mut() {
            Some(script) => script.push(step),
            None => pending.push_back(vec![step]),
        }
    }

    /// Answers every request past the scripts by `responder`, given the
    /// request's line.
    pub fn respond(&self, responder: impl FnMut(&str) -> Vec<u8> + Send + 'static) {
        *self.responder.lock().unwrap() = Some(Box::new(responder));
    }

    /// How many steps are left to play, on every connection.
    pub fn left(&self) -> usize {
        let opened: usize = self
            .opened
            .lock()
            .unwrap()
            .iter()
            .map(|connection| connection.lock().unwrap().script.len())
            .sum();
        let pending: usize = self.pending.lock().unwrap().iter().map(Vec::len).sum();
        opened + pending
    }

    /// The `host:port` each connection was opened to, in order.
    pub fn origins(&self) -> Vec<String> {
        self.origins.lock().unwrap().clone()
    }

    /// Everything written to the connection opened `index`th.
    pub fn written(&self, index: usize) -> String {
        let opened = self.opened.lock().unwrap();
        let written = opened[index].lock().unwrap().written.clone();
        String::from_utf8_lossy(&written).into_owned()
    }

    /// The request lines each opened connection was sent, in order, each
    /// its method and target.
    pub fn requests(&self) -> Vec<Vec<String>> {
        self.opened
            .lock()
            .unwrap()
            .iter()
            .map(|connection| {
                let connection = connection.lock().unwrap();
                connection.requests.iter().map(|r| line(r)).collect()
            })
            .collect()
    }

    /// The request lines of every connection, in order.
    pub fn lines(&self) -> Vec<String> {
        self.requests().into_iter().flatten().collect()
    }

    /// Every request of every connection, head and body, in order.
    pub fn sent(&self) -> Vec<String> {
        self.opened
            .lock()
            .unwrap()
            .iter()
            .flat_map(|connection| {
                let connection = connection.lock().unwrap();
                connection
                    .requests
                    .iter()
                    .map(|request| String::from_utf8_lossy(request).into_owned())
                    .collect::<Vec<_>>()
            })
            .collect()
    }
}

impl Drop for Connection {
    /// Writes the connection's requests to the test's file under
    /// [`DUMP_VAR`], when set.
    fn drop(&mut self) {
        let Some(dir) = env::var_os(DUMP_VAR) else {
            return;
        };

        let test = thread::current()
            .name()
            .unwrap_or("unnamed")
            .replace("::", ".");
        let path = Path::new(&dir).join(test);
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap();
        for request in &self.requests {
            let request = String::from_utf8_lossy(request);
            writeln!(file, "connection {}\n{request}\n", self.index).unwrap();
        }
    }
}

/// The method and target of `request`, from its request line.
fn line(request: &[u8]) -> String {
    let request = String::from_utf8_lossy(request);
    let line = request.split("\r\n").next().unwrap_or_default();
    line.trim_end_matches(" HTTP/1.1").to_owned()
}

/// Whether `chunk` begins a request: its first line is a request line.
fn begins_request(chunk: &[u8]) -> bool {
    let end = chunk
        .windows(2)
        .position(|pair| pair == b"\r\n")
        .unwrap_or(chunk.len());
    chunk[..end].ends_with(b" HTTP/1.1")
}

/// What a read of a scripted connection gives.
enum Read {
    Bytes(Vec<u8>),
    End,
    Fail(NetError),
}

/// A connection the server reset.
fn reset() -> NetError {
    NetError::failed(io::Error::new(ErrorKind::ConnectionReset, "reset"))
}
