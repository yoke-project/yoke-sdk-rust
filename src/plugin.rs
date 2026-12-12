//! The library a Plugin unit is written with.
//!
//! One declaration is both the Manifest the library generates and the surface its registration claims,
//! so the two cannot be written apart. Starting a unit performs the first acts in their order: read the
//! environment, bind the unit's own socket, register, open the Session — and then beats on the terms the
//! Core assigned, repeating the author's last health report. Everything the Session brings is surfaced,
//! its end included: a Session that ends ends the incarnation, and the library never reconnects, never
//! retries an admission, never polls, never creates a stream's transport and never chooses a severity or
//! a grade.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::io::Interest;
use tokio::io::unix::AsyncFd;
use tokio::net::UnixListener;
use tokio::sync::mpsc;
use tokio_stream::wrappers::UnboundedReceiverStream;

use crate::base::{Envelopes, Error, PLUGIN_CONTRACT, Refusal, dial, environment, refusal_of};
use pb::envelope::Payload;
use yoke_proto::plugin::v1 as pb;

/// What this library says it is, at admission.
pub const SDK_LINE: &str = concat!("yoke-sdk-rust ", env!("CARGO_PKG_VERSION"));

/// What a Plugin says about itself: what is true of the binary wherever it runs.
#[derive(Debug, Clone, Default)]
pub struct Declaration {
    pub id: String,
    /// `<class>` or `<class>:<name>`.
    pub needs: Vec<String>,
    pub streams: Vec<Stream>,
    pub commands: Vec<String>,
    pub queries: Vec<String>,
    pub occurrences: Vec<String>,
    pub capabilities: Vec<Capability>,
    /// For each `unit` need, what the Plugin uses of the unit bound to it: questions it asks and streams it
    /// follows, in that unit's vocabulary. There are no commands: a unit never instructs another.
    pub uses: BTreeMap<String, Use>,
    /// The `secret` needs whose value the unit replaces itself, with [`rewrite`].
    pub rewrites: Vec<String>,
}

/// What a Plugin uses of one `unit` need.
#[derive(Debug, Clone, Default)]
pub struct Use {
    pub questions: Vec<String>,
    pub streams: Vec<String>,
}

/// A stream the Plugin may publish, and what its data tolerates.
#[derive(Debug, Clone, Default)]
pub struct Stream {
    pub id: String,
    pub tolerates_loss: bool,
    pub tolerates_reorder: bool,
    /// The largest payload the stream emits, in bytes; zero is the Core's default, 1 MiB.
    pub max_frame: u64,
    /// Makes the stream a kind rather than a stream: its members, `<id>.<key>`, are offered while the unit
    /// runs, with [`Unit::offer`], and each is started and emitted on as any stream.
    pub family: bool,
    /// How many members a family may have offered at once; zero is the Core's default, 8.
    pub instances: u32,
    /// What the data is, as a media type: printable ASCII, at most 64 bytes. The Core carries it to
    /// clients and never reads it.
    pub label: String,
    /// Has the Core stop the stream, or a family's member, when it flows with nobody receiving it.
    pub stops_unwatched: bool,
}

/// A member of a family the unit offered: `stream` is `<family>.<key>`, the name it is started and
/// emitted on by.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Offered {
    pub stream: String,
    pub family: String,
    pub key: String,
    pub max_frame: u64,
    pub label: String,
}

/// What an offer may narrow: a largest frame no larger than the family's, and a label of its own. Zero
/// values keep the family's.
#[derive(Debug, Clone, Default)]
pub struct Offer {
    pub max_frame: u64,
    pub label: String,
}

const KEY_WIDTH: usize = 16;
const LABEL_CEILING: usize = 64;

fn key_ok(key: &str) -> bool {
    (1..=KEY_WIDTH).contains(&key.len())
        && key
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
}

fn label_ok(label: &str) -> bool {
    label.len() <= LABEL_CEILING && label.bytes().all(|c| (0x20..=0x7e).contains(&c))
}

/// What an operator may grant, governing exactly one object.
#[derive(Debug, Clone)]
pub struct Capability {
    pub name: String,
    pub governs: Object,
}

/// The one thing a capability governs.
#[derive(Debug, Clone)]
pub enum Object {
    Stream(String),
    Command(String),
    Query(String),
    Occurrence(String),
    Surface(String),
    /// A question of a `unit` need, named in `uses`: the need, then the query type.
    UseQuery(String, String),
    /// A stream of a `unit` need, named in `uses`: the need, then the stream.
    UseStream(String, String),
}

impl Declaration {
    /// The document the declaration generates.
    pub fn manifest(&self) -> String {
        let mut m = String::new();
        let _ = writeln!(
            m,
            "manifest: 1\nid: {}\nprotocol: {}",
            scalar(&self.id),
            PLUGIN_CONTRACT
        );
        if !self.needs.is_empty() {
            m.push_str("needs:\n");
            for need in &self.needs {
                let _ = writeln!(m, "  - {}", scalar(need));
            }
        }
        if !self.streams.is_empty() {
            m.push_str("streams:\n");
            for s in &self.streams {
                let _ = writeln!(m, "  - id: {}", scalar(&s.id));
                if s.tolerates_loss {
                    m.push_str("    tolerates_loss: true\n");
                }
                if s.tolerates_reorder {
                    m.push_str("    tolerates_reorder: true\n");
                }
                if s.max_frame > 0 {
                    let _ = writeln!(m, "    max_frame: {}", s.max_frame);
                }
                if s.family {
                    m.push_str("    family: true\n");
                }
                if s.instances > 0 {
                    let _ = writeln!(m, "    instances: {}", s.instances);
                }
                if !s.label.is_empty() {
                    let _ = writeln!(m, "    label: {}", scalar(&s.label));
                }
                if s.stops_unwatched {
                    m.push_str("    stops_unwatched: true\n");
                }
            }
        }
        for (key, list) in [
            ("commands", &self.commands),
            ("queries", &self.queries),
            ("occurrences", &self.occurrences),
        ] {
            if !list.is_empty() {
                let _ = writeln!(m, "{key}:");
                for id in list {
                    let _ = writeln!(m, "  - id: {}", scalar(id));
                }
            }
        }
        if !self.uses.is_empty() {
            m.push_str("uses:\n");
            for (need, u) in &self.uses {
                let _ = writeln!(m, "  {}:", scalar(need));
                for (key, list) in [("questions", &u.questions), ("streams", &u.streams)] {
                    if !list.is_empty() {
                        let _ = writeln!(m, "    {key}:");
                        for id in list {
                            let _ = writeln!(m, "      - {}", scalar(id));
                        }
                    }
                }
            }
        }
        if !self.rewrites.is_empty() {
            m.push_str("rewrites:\n");
            for name in &self.rewrites {
                let _ = writeln!(m, "  - {}", scalar(name));
            }
        }
        if !self.capabilities.is_empty() {
            m.push_str("capabilities:\n");
            for c in &self.capabilities {
                let _ = writeln!(m, "  - name: {}\n    governs:", scalar(&c.name));
                let (kind, id) = match &c.governs {
                    Object::Stream(id) => ("stream", id),
                    Object::Command(id) => ("command", id),
                    Object::Query(id) => ("query", id),
                    Object::Occurrence(id) => ("occurrence", id),
                    Object::Surface(id) => ("surface", id),
                    Object::UseQuery(need, id) | Object::UseStream(need, id) => {
                        let kind = if matches!(c.governs, Object::UseQuery(..)) {
                            "query"
                        } else {
                            "stream"
                        };
                        let _ = writeln!(
                            m,
                            "      use:\n        need: {}\n        {kind}: {}",
                            scalar(need),
                            scalar(id)
                        );
                        continue;
                    }
                };
                let _ = writeln!(m, "      {kind}: {}", scalar(id));
            }
        }
        m
    }

    /// What the registration claims: the declaration again, from the same value.
    fn surface(&self) -> pb::Surface {
        pb::Surface {
            capabilities: self.capabilities.iter().map(|c| c.name.clone()).collect(),
            streams: self.streams.iter().map(|s| s.id.clone()).collect(),
            commands: self.commands.clone(),
            queries: self.queries.clone(),
            occurrences: self.occurrences.clone(),
        }
    }
}

/// A value as YAML writes it: plain where it is an identifier, quoted otherwise.
fn scalar(value: &str) -> String {
    let plain = !value.is_empty()
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._:/-".contains(c))
        && value
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric());
    if plain {
        value.to_string()
    } else {
        format!("{value:?}")
    }
}

/// Five lists: what was granted, or what was withheld.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Scope {
    pub capabilities: Vec<String>,
    pub streams: Vec<String>,
    pub commands: Vec<String>,
    pub queries: Vec<String>,
    pub occurrences: Vec<String>,
}

impl From<Option<pb::Surface>> for Scope {
    fn from(s: Option<pb::Surface>) -> Self {
        let s = s.unwrap_or_default();
        Scope {
            capabilities: s.capabilities,
            streams: s.streams,
            commands: s.commands,
            queries: s.queries,
            occurrences: s.occurrences,
        }
    }
}

/// What the Core answered.
#[derive(Debug, Clone, Default)]
pub struct Admission {
    pub restricted: bool,
    pub granted: Scope,
    /// Item by item.
    pub withheld: Scope,
}

/// An instruction the Core sent, to be acknowledged.
#[derive(Debug, Clone)]
pub struct Command {
    pub id: String,
    pub r#type: String,
    pub payload: Vec<u8>,
}

/// A question the Core asked, to be answered. The Core states who asked, the instant the asker stops
/// waiting and the chain the question belongs to; the unit states none of them. A unit asking on a need's
/// channel while it answers names `id` as the cause.
#[derive(Debug, Clone)]
pub struct Question {
    pub id: String,
    pub r#type: String,
    pub payload: Vec<u8>,
    /// `unit:<unit>`, `channel:<name>` or `operator:<person>`.
    pub asker: String,
    /// The instant the asker stops waiting.
    pub deadline: SystemTime,
    /// The chain's identity, 32 lower-case hex digits.
    pub chain: String,
}

/// A stream the unit may now emit on, and where.
#[derive(Debug, Clone)]
pub struct Activated {
    pub stream: String,
    pub transport: String,
    pub address: String,
}

/// The end of the Session: closed by this unit, or revoked by the Core. Nothing follows it.
#[derive(Debug, Clone)]
pub struct Ended {
    pub closed: bool,
    /// For a revocation: liveness lost, plugin disabled, scope exceeded, protocol failure.
    pub cause: Option<String>,
    pub line: String,
}

/// What the Session brings, in the order it arrived; the last is an `Ended`.
#[derive(Debug)]
pub enum Event {
    Command(Command),
    Question(Question),
    Activated(Activated),
    Stopped {
        stream: String,
    },
    /// An error the Core answered a message with.
    Refused {
        correlation: String,
        error: Error,
    },
    Ended(Ended),
}

/// What became of a command.
#[derive(Debug, Clone, Copy)]
pub enum Outcome {
    Accepted,
    Done,
    Failed,
}

/// How routine or alarming an occurrence is, from 0 to 99: the author's statement and nobody else's.
#[derive(Debug, Clone, Copy)]
pub struct Severity(u8);

impl Severity {
    /// A severity the author states.
    pub fn of(n: u8) -> Self {
        Severity(n)
    }
}

/// What the Session's two tasks and the author's calls share.
struct Shared {
    envelopes: Envelopes,
    state: Mutex<State>,
    // The author's last health report, which every beat repeats; none until one. Held while a report is
    // read and sent, so a beat never sends a report older than one the author has already sent.
    health: Mutex<Option<pb::Health>>,
}

struct State {
    out: Option<mpsc::UnboundedSender<pb::Envelope>>,
    events: Option<mpsc::UnboundedSender<Event>>,
    ended: bool,
    closing: bool,
    active: HashMap<String, Arc<tokio::sync::Mutex<Emitting>>>,
    /// The members offered and not withdrawn, by stream identifier.
    offered: BTreeMap<String, Offered>,
}

/// One activated stream: the library's connection to its transport, and the next sequence.
struct Emitting {
    conn: Transport,
    next: u64,
}

/// Every transport a write may wait on is non-blocking and awaited, so that a stream the Core reads slowly
/// holds back its own emitter and never a worker of the runtime.
enum Transport {
    /// One data envelope per packet.
    Ordered(AsyncFd<socket2::Socket>),
    /// One frame per datagram: a little-endian header of sequence and clock, then the payload.
    Framed(AsyncFd<std::os::unix::net::UnixDatagram>),
    /// The ring the Core created, written into; the connection is held for the stream's life, since the
    /// Core closing it ends the stream.
    Ring(#[allow(dead_code)] socket2::Socket, crate::ring::Writer),
    /// A stream socket: each message, an envelope or a frame, after its length as a u32 little-endian.
    Lengthed {
        socket: AsyncFd<std::os::unix::net::UnixStream>,
        framed: bool,
    },
}

/// Registers a connected socket with the runtime, non-blocking.
fn awaited<T: std::os::fd::AsRawFd>(
    socket: T,
    nonblocking: impl FnOnce(&T) -> std::io::Result<()>,
) -> std::io::Result<AsyncFd<T>> {
    nonblocking(&socket)?;
    AsyncFd::with_interest(socket, Interest::WRITABLE)
}

/// Writes one message whole, waiting while the transport takes nothing. `write` is one attempt and says how
/// much it took; on a transport that keeps message boundaries (`atomic`), one attempt takes all or fails.
async fn whole<T: std::os::fd::AsRawFd>(
    fd: &AsyncFd<T>,
    message: &[u8],
    atomic: bool,
    mut write: impl FnMut(&T, &[u8]) -> std::io::Result<usize>,
) -> std::io::Result<()> {
    let mut at = 0;
    while at < message.len() {
        let mut ready = fd.writable().await?;
        match ready.try_io(|inner| write(inner.get_ref(), &message[at..])) {
            Ok(Ok(0)) => return Err(std::io::ErrorKind::WriteZero.into()),
            Ok(Ok(n)) if atomic && n < message.len() => {
                return Err(std::io::Error::other(
                    "the transport took part of a message",
                ));
            }
            Ok(Ok(n)) => at += n,
            Ok(Err(e)) => return Err(e),
            Err(_would_block) => continue,
        }
    }
    Ok(())
}

/// Reaches the transport an activation names, as the Core created it.
fn connect(a: &pb::control::Activate) -> Result<Emitting, String> {
    let unreachable = |e: std::io::Error| {
        format!(
            "the transport of {} at {} cannot be reached: {e}",
            a.stream, a.address
        )
    };
    let conn = match pb::control::activate::Transport::try_from(a.transport) {
        Ok(pb::control::activate::Transport::Ordered) => {
            use socket2::{Domain, SockAddr, Socket, Type};
            let socket = Socket::new(Domain::UNIX, Type::SEQPACKET, None).map_err(unreachable)?;
            socket
                .connect(&SockAddr::unix(&a.address).map_err(unreachable)?)
                .map_err(unreachable)?;
            Transport::Ordered(awaited(socket, |s| s.set_nonblocking(true)).map_err(unreachable)?)
        }
        Ok(pb::control::activate::Transport::Framed) => {
            let socket = std::os::unix::net::UnixDatagram::unbound().map_err(unreachable)?;
            socket.connect(&a.address).map_err(unreachable)?;
            Transport::Framed(awaited(socket, |s| s.set_nonblocking(true)).map_err(unreachable)?)
        }
        Ok(pb::control::activate::Transport::SharedObject) => connect_ring(a)?,
        Ok(
            t @ (pb::control::activate::Transport::OrderedStream
            | pb::control::activate::Transport::FramedStream),
        ) => Transport::Lengthed {
            socket: awaited(
                std::os::unix::net::UnixStream::connect(&a.address).map_err(unreachable)?,
                |s| s.set_nonblocking(true),
            )
            .map_err(unreachable)?,
            framed: t == pb::control::activate::Transport::FramedStream,
        },
        _ => {
            return Err(format!(
                "the transport {} of {} is not one this library reaches",
                a.transport, a.stream
            ));
        }
    };
    Ok(Emitting { conn, next: 0 })
}

/// Reaches a stream's ring: connects to the socket the activation names and takes the descriptor the Core
/// hands the first connection, on one byte.
fn connect_ring(a: &pb::control::Activate) -> Result<Transport, String> {
    use rustix::net::{RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, recvmsg};
    use socket2::{Domain, SockAddr, Socket, Type};
    let ring = |why: String| format!("the ring of {}: {why}", a.stream);
    let socket =
        Socket::new(Domain::UNIX, Type::SEQPACKET, None).map_err(|e| ring(e.to_string()))?;
    socket
        .connect(&SockAddr::unix(&a.address).map_err(|e| ring(e.to_string()))?)
        .map_err(|e| {
            format!(
                "the ring of {} at {} cannot be reached: {e}",
                a.stream, a.address
            )
        })?;
    let mut byte = [0u8; 1];
    let mut space = [std::mem::MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut control = RecvAncillaryBuffer::new(&mut space);
    recvmsg(
        &socket,
        &mut [std::io::IoSliceMut::new(&mut byte)],
        &mut control,
        RecvFlags::empty(),
    )
    .map_err(|e| ring(format!("no descriptor was handed: {e}")))?;
    let mut handed = None;
    for message in control.drain() {
        if let RecvAncillaryMessage::ScmRights(fds) = message {
            handed = fds.into_iter().next();
        }
    }
    let fd = handed.ok_or_else(|| ring("no descriptor was handed".into()))?;
    let writer = crate::ring::Writer::open(&fd).map_err(ring)?;
    Ok(Transport::Ring(socket, writer))
}

fn acknowledgement(outcome: pb::ack::Outcome, line: String) -> Payload {
    Payload::Ack(pb::Ack {
        outcome: outcome as i32,
        line,
    })
}

impl Shared {
    fn send(&self, payload: Payload) -> Result<(), Error> {
        self.deliver(self.envelopes.seal(payload))
    }

    fn answer(&self, to: &str, payload: Payload) -> Result<(), Error> {
        self.deliver(self.envelopes.answer(to, payload))
    }

    fn deliver(&self, e: pb::Envelope) -> Result<(), Error> {
        let state = self.state.lock().unwrap();
        match (&state.out, state.ended) {
            (Some(out), false) => out
                .send(e)
                .map_err(|_| Error::refusal("session.revoked", "the Session has ended")),
            _ => Err(Error::refusal("session.revoked", "the Session has ended")),
        }
    }

    fn surface(&self, event: Event) {
        if let Some(events) = &self.state.lock().unwrap().events {
            let _ = events.send(event);
        }
    }

    /// Ends the Session once: the end is surfaced, nothing follows it, and nothing more is sent.
    fn finish(&self, end: Ended) {
        let mut state = self.state.lock().unwrap();
        if state.ended {
            return;
        }
        state.ended = true;
        state.out = None;
        state.active.clear();
        if let Some(events) = state.events.take() {
            let _ = events.send(Event::Ended(end));
        }
    }
}

/// A started unit and its Session.
pub struct Unit {
    admission: Admission,
    events: tokio::sync::Mutex<mpsc::UnboundedReceiver<Event>>,
    shared: Arc<Shared>,
    /// The declaration's families, by identifier: what an offer is checked against.
    families: HashMap<String, Stream>,
    _socket: UnixListener,
}

/// Starts a unit from its environment.
pub async fn start(d: &Declaration) -> Result<Unit, Error> {
    start_with(d, |k| std::env::var(k).ok()).await
}

/// Names the process after its executable. The Core starts a unit through the descriptor it took the
/// executable's digest through, and the kernel names a process after the path executed — `/proc/self/fd/3`,
/// so `3` in every list of processes and in the journal. The name is the executable's, from the first
/// argument the Core passes, cut to the kernel's 15 bytes; where it cannot be written, nothing is said.
fn name_the_process() {
    let Some(first) = std::env::args_os().next() else {
        return;
    };
    let Some(name) = std::path::Path::new(&first).file_name() else {
        return;
    };
    let name = name.as_encoded_bytes();
    let _ = std::fs::write("/proc/self/comm", &name[..name.len().min(15)]);
}

/// Starts a unit from the environment `getenv` reads: bind, register, open the Session. A refusal is
/// returned with its stage and code, and nothing is tried again.
pub async fn start_with(
    d: &Declaration,
    getenv: impl Fn(&str) -> Option<String>,
) -> Result<Unit, Error> {
    let env = environment(getenv)?;
    name_the_process();
    // Bind before registering: registered and unreachable is the one order that is wrong.
    let _ = std::fs::remove_file(&env.bind);
    let socket = UnixListener::bind(&env.bind).map_err(|e| {
        Error::Transport(format!(
            "the unit's socket {} cannot be bound: {e}",
            env.bind.display()
        ))
    })?;
    let channel = dial(&env.socket).await?;
    let response = pb::register_client::RegisterClient::new(channel.clone())
        .register(pb::RegisterRequest {
            plugin: env.plugin,
            unit: env.unit,
            token: env.token,
            protocol: PLUGIN_CONTRACT,
            language: "rust".into(),
            sdk_line: SDK_LINE.into(),
            declared: Some(d.surface()),
            // This library offers a family's members, so a Manifest may declare a family.
            families: true,
            // This library writes the shared ring, so a stream of it that tolerates loss may be carried there.
            transports: vec![
                pb::control::activate::Transport::SharedObject as i32,
                pb::control::activate::Transport::OrderedStream as i32,
                pb::control::activate::Transport::FramedStream as i32,
            ],
            ..Default::default()
        })
        .await?
        .into_inner();
    let outcome = pb::register_response::Outcome::try_from(response.outcome)
        .unwrap_or(pb::register_response::Outcome::Unspecified);
    if outcome == pb::register_response::Outcome::Refused {
        return Err(Error::Refusal(Refusal {
            code: response.code,
            message: response.message,
            stage: Some(stage_name(response.stage)),
            ..Default::default()
        }));
    }

    let (out, outbound) = mpsc::unbounded_channel();
    let (events_tx, events) = mpsc::unbounded_channel();
    let shared = Arc::new(Shared {
        envelopes: Envelopes::new(&response.session_id),
        state: Mutex::new(State {
            out: Some(out),
            events: Some(events_tx),
            ended: false,
            closing: false,
            active: HashMap::new(),
            offered: BTreeMap::new(),
        }),
        health: Mutex::new(None),
    });
    // The first envelope is the OPEN, carrying the identity admission issued.
    shared.send(Payload::Session(pb::SessionMessage {
        kind: Some(pb::session_message::Kind::Open(
            pb::session_message::Open {},
        )),
    }))?;
    // The stream is opened where nothing waits on it: a Core may send nothing, not even the start of its
    // answer, until it has something to say, and the heartbeat must not wait for that.
    tokio::spawn(receive(
        shared.clone(),
        pb::session_client::SessionClient::new(channel),
        outbound,
    ));
    let interval = response
        .heartbeat
        .and_then(|h| h.interval)
        .map(|d| Duration::new(d.seconds.max(0) as u64, d.nanos.max(0) as u32));
    if let Some(interval) = interval.filter(|d| !d.is_zero()) {
        tokio::spawn(beat(shared.clone(), interval));
    }
    Ok(Unit {
        admission: Admission {
            restricted: outcome == pb::register_response::Outcome::AcceptedWithRestrictions,
            granted: response.granted.into(),
            withheld: response.withheld.into(),
        },
        events: tokio::sync::Mutex::new(events),
        shared,
        families: d
            .streams
            .iter()
            .filter(|s| s.family)
            .map(|s| (s.id.clone(), s.clone()))
            .collect(),
        _socket: socket,
    })
}

fn stage_name(stage: i32) -> String {
    pb::Stage::try_from(stage)
        .map(|s| words(s.as_str_name(), "STAGE_"))
        .unwrap_or_default()
}

/// An enumerator's name as a person reads it: `CAUSE_PLUGIN_DISABLED` is `plugin disabled`.
fn words(name: &str, prefix: &str) -> String {
    name.trim_start_matches(prefix)
        .to_lowercase()
        .replace('_', " ")
}

/// Repeats the author's last health report at the interval the Core assigned, until the Session ends.
/// Before the author's first report it sends nothing: a grade is the author's statement, and a unit that
/// never reports loses its liveness as a unit that sends nothing does.
async fn beat(shared: Arc<Shared>, interval: Duration) {
    let mut ticker = tokio::time::interval_at(tokio::time::Instant::now() + interval, interval);
    loop {
        ticker.tick().await;
        let last = shared.health.lock().unwrap();
        let ended = match last.as_ref() {
            Some(h) => shared.send(Payload::Health(h.clone())).is_err(),
            None => shared.state.lock().unwrap().ended,
        };
        if ended {
            return;
        }
    }
}

/// Opens the Session's stream, and surfaces what it brings until it ends.
async fn receive(
    shared: Arc<Shared>,
    mut client: pb::session_client::SessionClient<tonic::transport::Channel>,
    outbound: mpsc::UnboundedReceiver<pb::Envelope>,
) {
    let mut inbound = match client.open(UnboundedReceiverStream::new(outbound)).await {
        Ok(response) => response.into_inner(),
        Err(status) => {
            shared.finish(Ended {
                closed: false,
                cause: Some("liveness lost".into()),
                line: format!("the Session's stream could not be opened: {status}"),
            });
            return;
        }
    };
    loop {
        let e = match inbound.message().await {
            Ok(Some(e)) => e,
            ended => {
                let closing = shared.state.lock().unwrap().closing;
                let end = if closing {
                    Ended {
                        closed: true,
                        cause: None,
                        line: String::new(),
                    }
                } else {
                    let why = match ended {
                        Err(status) => status.to_string(),
                        _ => "the stream ended".into(),
                    };
                    Ended {
                        closed: false,
                        cause: Some("liveness lost".into()),
                        line: format!("the Session's stream ended: {why}"),
                    }
                };
                shared.finish(end);
                return;
            }
        };
        match e.payload {
            Some(Payload::Session(pb::SessionMessage {
                kind: Some(pb::session_message::Kind::Revoked(r)),
            })) => {
                let cause = pb::session_message::revoked::Cause::try_from(r.cause)
                    .map(|c| words(c.as_str_name(), "CAUSE_"))
                    .unwrap_or_default();
                shared.finish(Ended {
                    closed: false,
                    cause: Some(cause),
                    line: r.line,
                });
                return;
            }
            Some(Payload::Control(pb::Control { kind: Some(kind) })) => {
                match kind {
                    pb::control::Kind::Command(c) => shared.surface(Event::Command(Command {
                        id: e.message_id,
                        r#type: c.r#type,
                        payload: c.payload,
                    })),
                    pb::control::Kind::Activate(a) => {
                        let transport = pb::control::activate::Transport::try_from(a.transport)
                            .map(|t| words(t.as_str_name(), "TRANSPORT_"))
                            .unwrap_or_default();
                        match connect(&a) {
                            Ok(flow) => {
                                shared.state.lock().unwrap().active.insert(
                                    a.stream.clone(),
                                    Arc::new(tokio::sync::Mutex::new(flow)),
                                );
                                let _ = shared.answer(
                                    &e.message_id,
                                    acknowledgement(pb::ack::Outcome::Done, String::new()),
                                );
                            }
                            Err(why) => {
                                let _ = shared.answer(
                                    &e.message_id,
                                    acknowledgement(pb::ack::Outcome::Failed, why),
                                );
                                continue;
                            }
                        }
                        shared.surface(Event::Activated(Activated {
                            stream: a.stream,
                            transport,
                            address: a.address,
                        }));
                    }
                    pb::control::Kind::Stop(s) => {
                        // Dropping the connection closes it.
                        shared.state.lock().unwrap().active.remove(&s.stream);
                        let _ = shared.answer(
                            &e.message_id,
                            acknowledgement(pb::ack::Outcome::Done, String::new()),
                        );
                        shared.surface(Event::Stopped { stream: s.stream });
                    }
                }
            }
            Some(Payload::Query(pb::Query {
                kind: Some(pb::query::Kind::Question(q)),
            })) => shared.surface(Event::Question(Question {
                id: e.message_id,
                r#type: q.r#type,
                payload: q.payload,
                asker: q.asker,
                deadline: UNIX_EPOCH + Duration::from_millis(q.deadline),
                chain: q.chain,
            })),
            Some(Payload::Error(err)) => shared.surface(Event::Refused {
                correlation: e.correlation_id,
                error: refusal_of(&err),
            }),
            _ => {}
        }
    }
}

impl Unit {
    /// What the Core answered the registration with.
    pub fn admission(&self) -> &Admission {
        &self.admission
    }

    /// The next thing the Session brings, in order; `None` once the end has been surfaced. The
    /// incarnation is then over, and the process should finish.
    pub async fn next(&self) -> Option<Event> {
        self.events.lock().await.recv().await
    }

    /// Ends the Session in order: a CLOSE, the unit's own departure.
    pub async fn close(&self) -> Result<(), Error> {
        {
            let mut state = self.shared.state.lock().unwrap();
            if state.ended {
                return Ok(());
            }
            state.closing = true;
        }
        let sent = self.shared.send(Payload::Session(pb::SessionMessage {
            kind: Some(pb::session_message::Kind::Close(
                pb::session_message::Close {},
            )),
        }));
        // Nothing more is sent: the Core ends the stream on a CLOSE.
        self.shared.state.lock().unwrap().out = None;
        let shared = self.shared.clone();
        tokio::spawn(async move {
            // If the Core does not end the stream, the departure still is one.
            tokio::time::sleep(Duration::from_secs(2)).await;
            shared.finish(Ended {
                closed: true,
                cause: None,
                line: String::new(),
            });
        });
        sent
    }

    /// Says what became of a command, correlated to it.
    pub async fn ack(&self, command: &Command, outcome: Outcome, line: &str) -> Result<(), Error> {
        let outcome = match outcome {
            Outcome::Accepted => pb::ack::Outcome::Accepted,
            Outcome::Done => pb::ack::Outcome::Done,
            Outcome::Failed => pb::ack::Outcome::Failed,
        };
        self.shared.answer(
            &command.id,
            Payload::Ack(pb::Ack {
                outcome: outcome as i32,
                line: line.into(),
            }),
        )
    }

    /// Answers a question, correlated to it.
    pub async fn answer(&self, question: &Question, payload: Vec<u8>) -> Result<(), Error> {
        self.shared.answer(
            &question.id,
            Payload::Query(pb::Query {
                kind: Some(pb::query::Kind::Answer(pb::query::Answer { payload })),
            }),
        )
    }

    /// Says what went wrong with a message the Core sent, correlated to it: a code in the unit's own
    /// terms and a message for a person. It is the unit's answer, so the exchange closes and whoever
    /// asked is refused with the code carried. A question failed is not also answered.
    pub async fn fail(&self, about: &str, code: &str, message: &str) -> Result<(), Error> {
        self.shared.answer(
            about,
            Payload::Error(pb::Error {
                code: code.into(),
                message: message.into(),
                detail: None,
            }),
        )
    }

    /// Reports an occurrence of a declared class, with the author's severity. With none it is refused:
    /// the library never states one on the author's behalf.
    pub async fn report(
        &self,
        occurrence: &str,
        severity: Option<Severity>,
        line: &str,
        detail: Vec<u8>,
    ) -> Result<(), Error> {
        let Some(Severity(severity)) = severity else {
            return Err(Error::Misuse(
                "an occurrence is reported with the author's severity, and none was stated".into(),
            ));
        };
        if severity > 99 {
            return Err(Error::Misuse(format!(
                "a severity runs from 0 to 99, and {severity} is not one"
            )));
        }
        self.shared.send(Payload::Event(pb::Event {
            occurrence: occurrence.into(),
            severity: severity.into(),
            line: line.into(),
            detail,
        }))
    }

    /// Reports how well the unit is: a grade from 0 to 99, and a line. The library repeats the last
    /// report at every beat, and sends no beat before the first: a unit keeps its liveness only once its
    /// author has reported, so the first report must come within the tolerance the Core assigned.
    pub async fn health(&self, grade: u8, line: &str) -> Result<(), Error> {
        if grade > 99 {
            return Err(Error::Misuse(format!(
                "a grade runs from 0 to 99, and {grade} is not one"
            )));
        }
        let report = pb::Health {
            grade: grade.into(),
            line: line.into(),
        };
        let mut last = self.shared.health.lock().unwrap();
        *last = Some(report.clone());
        self.shared.send(Payload::Health(report))
    }

    /// Makes a member of one of the unit's families: `<family>.<key>`, which a client may then start, and
    /// which is emitted on as any stream once the Core activates it. It is checked here as the Core checks
    /// it, in the same order, and refused with the Core's code; the Core checks it again.
    pub async fn offer(&self, family: &str, key: &str, o: Offer) -> Result<Offered, Error> {
        let refused = |code: &str, message: String| Err(Error::refusal(code, message));
        let member = format!("{family}.{key}");
        let Some(f) = self.families.get(family) else {
            return refused(
                "scope.undeclared",
                format!("the Plugin declares no family {family}"),
            );
        };
        if !self.admission.granted.streams.iter().any(|s| s == family) {
            return refused(
                "scope.withheld",
                format!("the family {family} is declared and not granted"),
            );
        }
        if !key_ok(key) {
            return refused(
                "stream.member.key",
                format!("the key {key:?} is not [a-z0-9-], 1 to {KEY_WIDTH} bytes"),
            );
        }
        let instances = if f.instances == 0 { 8 } else { f.instances } as usize;
        let max_frame = if f.max_frame == 0 {
            1 << 20
        } else {
            f.max_frame
        };
        let offered = Offered {
            stream: member.clone(),
            family: family.into(),
            key: key.into(),
            max_frame: if o.max_frame > 0 {
                o.max_frame
            } else {
                max_frame
            },
            label: if o.label.is_empty() {
                f.label.clone()
            } else {
                o.label.clone()
            },
        };
        {
            let mut state = self.shared.state.lock().unwrap();
            if state.offered.contains_key(&member) {
                return refused(
                    "stream.member.offered",
                    format!("the member {member} is already offered"),
                );
            }
            if state
                .offered
                .values()
                .filter(|m| m.family == family)
                .count()
                >= instances
            {
                return refused(
                    "stream.family.full",
                    format!("the family {family} already has its {instances} members"),
                );
            }
            if o.max_frame > max_frame {
                return refused(
                    "stream.member.max_frame",
                    format!(
                        "the member's largest frame, {} bytes, is above the family's {max_frame}",
                        o.max_frame
                    ),
                );
            }
            if !label_ok(&o.label) {
                return refused(
                    "stream.member.label",
                    format!(
                        "the label {:?} is not printable ASCII of at most {LABEL_CEILING} bytes",
                        o.label
                    ),
                );
            }
            state.offered.insert(member.clone(), offered.clone());
        }
        let sent = self.shared.send(Payload::Session(pb::SessionMessage {
            kind: Some(pb::session_message::Kind::StreamOffer(
                pb::session_message::StreamOffer {
                    family: family.into(),
                    key: key.into(),
                    max_frame: o.max_frame,
                    label: o.label,
                },
            )),
        }));
        if let Err(e) = sent {
            self.shared.state.lock().unwrap().offered.remove(&member);
            return Err(e);
        }
        Ok(offered)
    }

    /// Ends a member the unit offered: the name no longer exists, whatever flowed on it stops, and an
    /// emission on it is refused as on any stream not active.
    pub async fn withdraw(&self, family: &str, key: &str) -> Result<(), Error> {
        let member = format!("{family}.{key}");
        let offered = {
            let mut state = self.shared.state.lock().unwrap();
            // Dropping the connection closes it.
            state.active.remove(&member);
            state.offered.remove(&member).is_some()
        };
        if !offered {
            return Err(Error::refusal(
                "stream.member.unknown",
                format!("the member {member} is not offered"),
            ));
        }
        self.shared.send(Payload::Session(pb::SessionMessage {
            kind: Some(pb::session_message::Kind::StreamWithdraw(
                pb::session_message::StreamWithdraw {
                    family: family.into(),
                    key: key.into(),
                },
            )),
        }))
    }

    /// The members the unit has offered and not withdrawn, in the order of their names.
    pub fn offers(&self) -> Vec<Offered> {
        self.shared
            .state
            .lock()
            .unwrap()
            .offered
            .values()
            .cloned()
            .collect()
    }

    /// Sends data on a stream, on the transport its activation named: one data envelope per packet on
    /// the ordered transport, one frame per datagram on the framed one, numbered from 1 within the
    /// activation. Only the Core creates a stream's transport, so a stream it has not activated has
    /// nowhere to be written, and the library refuses rather than make one.
    pub async fn emit(&self, stream: &str, payload: Vec<u8>) -> Result<(), Error> {
        let Some(flow) = self
            .shared
            .state
            .lock()
            .unwrap()
            .active
            .get(stream)
            .cloned()
        else {
            return Err(Error::refusal(
                "stream.inactive",
                format!("the stream {stream} has not been activated"),
            ));
        };
        let mut flow = flow.lock().await;
        flow.next += 1;
        let sequence = flow.next;
        let written = match &mut flow.conn {
            Transport::Ordered(socket) => {
                let e = self
                    .shared
                    .envelopes
                    .seal(Payload::Data(pb::Data { sequence, payload }));
                let message = prost::Message::encode_to_vec(&e);
                whole(socket, &message, true, |s, m| s.send(m)).await
            }
            Transport::Framed(socket) => {
                let clock = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_nanos() as u64)
                    .unwrap_or(0);
                let mut frame = Vec::with_capacity(16 + payload.len());
                frame.extend_from_slice(&sequence.to_le_bytes());
                frame.extend_from_slice(&clock.to_le_bytes());
                frame.extend_from_slice(&payload);
                whole(socket, &frame, true, |s, m| s.send(m)).await
            }
            Transport::Ring(_, ring) => {
                let clock = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_nanos() as u64)
                    .unwrap_or(0);
                ring.publish(clock, &payload).map_err(std::io::Error::other)
            }
            Transport::Lengthed { socket, framed } => {
                use std::io::Write as _;
                let (socket, framed) = (&*socket, *framed);
                let message = if framed {
                    let clock = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map(|d| d.as_nanos() as u64)
                        .unwrap_or(0);
                    let mut frame = Vec::with_capacity(16 + payload.len());
                    frame.extend_from_slice(&sequence.to_le_bytes());
                    frame.extend_from_slice(&clock.to_le_bytes());
                    frame.extend_from_slice(&payload);
                    frame
                } else {
                    let e = self
                        .shared
                        .envelopes
                        .seal(Payload::Data(pb::Data { sequence, payload }));
                    prost::Message::encode_to_vec(&e)
                };
                // Written whole, after its length.
                let mut out = Vec::with_capacity(4 + message.len());
                out.extend_from_slice(&(message.len() as u32).to_le_bytes());
                out.extend_from_slice(&message);
                whole(socket, &out, false, |mut s, m| s.write(m)).await
            }
        };
        if written.is_err() {
            flow.next -= 1;
        }
        written.map(|_| ()).map_err(|err| {
            Error::refusal(
                "stream.inactive",
                format!("the transport of {stream} took nothing: {err}"),
            )
        })
    }
}

/// Replaces the value of a secret the Plugin declares in `rewrites`, at `path` — the value `${bind.<name>}`
/// resolved to — without a restart: the new value is written beside it as `value.new`, flushed, and renamed
/// over it, so a reader meets the old value or the new one and never a part of either. The Core never opens
/// it; the unit reads it again when it next needs it.
pub fn rewrite(path: impl AsRef<std::path::Path>, value: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    let path = path.as_ref();
    let dir = path.parent().unwrap_or_else(|| std::path::Path::new("."));
    let next = dir.join("value.new");
    let written = (|| {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&next)?;
        f.write_all(value)?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&next, path)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&next);
        return written;
    }
    if let Ok(d) = std::fs::File::open(dir) {
        let _ = d.sync_all();
    }
    Ok(())
}
