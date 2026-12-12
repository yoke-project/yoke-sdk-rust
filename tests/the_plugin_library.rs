//! The cases of the-plugin-library.std.md, one test each, against a plugin channel that records what
//! arrives and says what it is told to.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::mpsc;
use tokio_stream::StreamExt;
use tokio_stream::wrappers::{ReceiverStream, UnixListenerStream};
use tonic::{Request, Response, Status, Streaming};

use pb::register_server::{Register, RegisterServer};
use pb::session_server::{Session, SessionServer};
use yoke_proto::plugin::v1 as pb;
use yoke_sdk::base::Error;
use yoke_sdk::plugin::{
    Capability, Declaration, Event, Object, Outcome, SDK_LINE, Severity, Stream, start_with,
};

/// What the channel saw, and what it will answer.
#[derive(Default)]
struct Seen {
    registrations: Vec<pb::RegisterRequest>,
    bound_when_registered: Vec<bool>,
    sessions: usize,
    received: Vec<(Instant, pb::Envelope)>,
    to_unit: Option<mpsc::Sender<Result<pb::Envelope, Status>>>,
}

#[derive(Clone)]
struct Channel {
    seen: Arc<Mutex<Seen>>,
    answer: Arc<pb::RegisterResponse>,
    bind: PathBuf,
    // Sends nothing on a Session, not even the start of its answer, until two heartbeats arrived.
    quiet: bool,
}

#[tonic::async_trait]
impl Register for Channel {
    async fn register(
        &self,
        request: Request<pb::RegisterRequest>,
    ) -> Result<Response<pb::RegisterResponse>, Status> {
        let mut seen = self.seen.lock().unwrap();
        seen.registrations.push(request.into_inner());
        seen.bound_when_registered.push(self.bind.exists());
        Ok(Response::new((*self.answer).clone()))
    }
}

#[tonic::async_trait]
impl Session for Channel {
    type OpenStream = ReceiverStream<Result<pb::Envelope, Status>>;

    async fn open(
        &self,
        request: Request<Streaming<pb::Envelope>>,
    ) -> Result<Response<Self::OpenStream>, Status> {
        let (tx, rx) = mpsc::channel(16);
        {
            let mut seen = self.seen.lock().unwrap();
            seen.sessions += 1;
            seen.to_unit = Some(tx);
        }
        let mut inbound = request.into_inner();
        let seen = self.seen.clone();
        let quiet = self.quiet;
        let reading = tokio::spawn(async move {
            while let Some(Ok(e)) = inbound.next().await {
                let closing = matches!(&e.payload, Some(pb::envelope::Payload::Session(s))
                    if matches!(s.kind, Some(pb::session_message::Kind::Close(_))));
                let mut seen = seen.lock().unwrap();
                seen.received.push((Instant::now(), e));
                if closing {
                    // The Core ends the stream on a CLOSE.
                    seen.to_unit = None;
                }
            }
        });
        if quiet {
            let deadline = Instant::now() + Duration::from_millis(1500);
            while self
                .seen
                .lock()
                .unwrap()
                .received
                .iter()
                .filter(|(_, e)| is_health(e))
                .count()
                < 2
                && Instant::now() < deadline
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
        let _ = reading;
        Ok(Response::new(ReceiverStream::new(rx)))
    }
}

/// A plugin channel on a socket of its own, and the environment a unit started against it reads.
struct Bench {
    channel: Channel,
    dir: PathBuf,
    env: HashMap<String, String>,
}

impl Drop for Bench {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn accepted() -> pb::RegisterResponse {
    pb::RegisterResponse {
        outcome: pb::register_response::Outcome::Accepted as i32,
        session_id: "sid-1".into(),
        granted: Some(pb::Surface::default()),
        heartbeat: Some(pb::HeartbeatTerms {
            interval: Some(prost_types::Duration {
                seconds: 0,
                nanos: 100_000_000,
            }),
            tolerance: 3,
        }),
        ..Default::default()
    }
}

async fn bench(answer: pb::RegisterResponse) -> Bench {
    bench_of(answer, false).await
}

async fn bench_of(answer: pb::RegisterResponse, quiet: bool) -> Bench {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "ykr-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
    ));
    std::fs::create_dir_all(dir.join("plugins")).unwrap();
    let socket = dir.join("plugin.sock");
    let bind = dir.join("plugins").join("acquire.sock");
    let channel = Channel {
        seen: Arc::default(),
        answer: Arc::new(answer),
        bind: bind.clone(),
        quiet,
    };
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let served = channel.clone();
    tokio::spawn(async move {
        tonic::transport::Server::builder()
            .add_service(RegisterServer::new(served.clone()))
            .add_service(SessionServer::new(served))
            .serve_with_incoming(UnixListenerStream::new(listener))
            .await
            .ok();
    });
    let env = HashMap::from([
        (
            "YOKE_PLUGIN".to_string(),
            "com.yoke.station.acquire".to_string(),
        ),
        ("YOKE_UNIT".to_string(), "acquire".to_string()),
        (
            "YOKE_SOCKET".to_string(),
            socket.to_string_lossy().into_owned(),
        ),
        ("YOKE_BIND".to_string(), bind.to_string_lossy().into_owned()),
        ("YOKE_TOKEN".to_string(), "t-1".to_string()),
    ]);
    Bench { channel, dir, env }
}

impl Bench {
    fn getenv(&self) -> impl Fn(&str) -> Option<String> + '_ {
        |k| self.env.get(k).cloned()
    }

    fn seen<T>(&self, read: impl FnOnce(&Seen) -> T) -> T {
        read(&self.channel.seen.lock().unwrap())
    }

    async fn send(&self, e: pb::Envelope) {
        let tx = self
            .seen(|s| s.to_unit.clone())
            .expect("no Session is open");
        tx.send(Ok(e)).await.unwrap();
    }

    /// Waits until the channel has received an envelope for which found holds, and returns it.
    async fn received(&self, found: impl Fn(&pb::Envelope) -> bool) -> pb::Envelope {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if let Some(e) = self.seen(|s| {
                s.received
                    .iter()
                    .map(|(_, e)| e)
                    .find(|e| found(e))
                    .cloned()
            }) {
                return e;
            }
            assert!(Instant::now() < deadline, "the channel never received it");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

fn station() -> Declaration {
    Declaration {
        id: "com.yoke.station.acquire".into(),
        needs: vec!["device:instrument".into()],
        streams: vec![
            Stream {
                id: "station.spectra".into(),
                tolerates_loss: false,
                tolerates_reorder: false,
                max_frame: 0,
                ..Default::default()
            },
            Stream {
                id: "station.diagnostics".into(),
                tolerates_loss: true,
                tolerates_reorder: true,
                max_frame: 0,
                ..Default::default()
            },
        ],
        commands: vec!["calibrate".into()],
        queries: vec!["head-status".into()],
        occurrences: vec!["calibration.drift".into()],
        capabilities: vec![
            Capability {
                name: "stream.spectra.publish".into(),
                governs: Object::Stream("station.spectra".into()),
            },
            Capability {
                name: "stream.diagnostics.publish".into(),
                governs: Object::Stream("station.diagnostics".into()),
            },
            Capability {
                name: "command.calibrate.accept".into(),
                governs: Object::Command("calibrate".into()),
            },
            Capability {
                name: "query.head-status.answer".into(),
                governs: Object::Query("head-status".into()),
            },
            Capability {
                name: "event.calibration-drift.report".into(),
                governs: Object::Occurrence("calibration.drift".into()),
            },
        ],
        ..Default::default()
    }
}

fn is_health(e: &pb::Envelope) -> bool {
    matches!(e.payload, Some(pb::envelope::Payload::Health(_)))
}

// std: yoke-sdk-rust:the-plugin-library.01
#[test]
fn a_declaration_generates_the_manifest() {
    let want = "\
manifest: 1
id: com.yoke.station.acquire
protocol: 1
needs:
  - device:instrument
streams:
  - id: station.spectra
  - id: station.diagnostics
    tolerates_loss: true
    tolerates_reorder: true
commands:
  - id: calibrate
queries:
  - id: head-status
occurrences:
  - id: calibration.drift
capabilities:
  - name: stream.spectra.publish
    governs:
      stream: station.spectra
  - name: stream.diagnostics.publish
    governs:
      stream: station.diagnostics
  - name: command.calibrate.accept
    governs:
      command: calibrate
  - name: query.head-status.answer
    governs:
      query: head-status
  - name: event.calibration-drift.report
    governs:
      occurrence: calibration.drift
";
    assert_eq!(station().manifest(), want);
}

// std: yoke-sdk-rust:the-plugin-library.02
#[test]
fn nothing_the_model_does_not_have_can_be_declared() {
    let source = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/plugin.rs"),
    )
    .unwrap();
    for name in ["Declaration", "Stream", "Capability", "Object"] {
        let start = source
            .find(&format!("pub struct {name} "))
            .or_else(|| source.find(&format!("pub enum {name} ")))
            .unwrap_or_else(|| panic!("no type {name}"));
        let body = &source[start..start + source[start..].find('}').unwrap()];
        for forbidden in ["endpoint", "autostart", "digest", "description"] {
            assert!(
                !body.to_lowercase().contains(forbidden),
                "{name} lets an author set {forbidden}"
            );
        }
    }
}

// std: yoke-sdk-rust:the-plugin-library.03
#[tokio::test]
async fn the_registration_claims_what_the_manifest_declares() {
    let b = bench(accepted()).await;
    let d = station();
    let _unit = start_with(&d, b.getenv()).await.unwrap();
    let request = b.seen(|s| s.registrations[0].clone());
    assert_eq!(
        (
            request.plugin.as_str(),
            request.unit.as_str(),
            request.token.as_str()
        ),
        ("com.yoke.station.acquire", "acquire", "t-1")
    );
    assert_eq!(request.protocol, 1);
    assert_eq!(request.language, "rust");
    assert_eq!(request.sdk_line, SDK_LINE);
    let declared = request.declared.unwrap();
    assert_eq!(
        declared.capabilities,
        d.capabilities
            .iter()
            .map(|c| c.name.clone())
            .collect::<Vec<_>>()
    );
    assert_eq!(
        declared.streams,
        vec!["station.spectra", "station.diagnostics"]
    );
    assert_eq!(declared.commands, d.commands);
    assert_eq!(declared.queries, d.queries);
    assert_eq!(declared.occurrences, d.occurrences);
}

// std: yoke-sdk-rust:the-plugin-library.04
#[tokio::test]
async fn the_units_socket_is_bound_before_it_registers() {
    let b = bench(accepted()).await;
    let _unit = start_with(&station(), b.getenv()).await.unwrap();
    assert_eq!(b.seen(|s| s.bound_when_registered.clone()), vec![true]);
}

// std: yoke-sdk-rust:the-plugin-library.05
#[tokio::test]
async fn a_refusal_is_surfaced_and_never_retried() {
    let b = bench(pb::RegisterResponse {
        outcome: pb::register_response::Outcome::Refused as i32,
        stage: pb::Stage::Authentication as i32,
        code: "admission.auth.consumed".into(),
        message: "the token was already spent".into(),
        ..Default::default()
    })
    .await;
    match start_with(&station(), b.getenv()).await {
        Err(Error::Refusal(r)) => {
            assert_eq!(r.code, "admission.auth.consumed");
            assert_eq!(r.stage.as_deref(), Some("authentication"));
        }
        Err(other) => panic!("starting failed with {other}"),
        Ok(_) => panic!("a refused unit started"),
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(b.seen(|s| (s.registrations.len(), s.sessions)), (1, 0));
}

// std: yoke-sdk-rust:the-plugin-library.06
#[tokio::test]
async fn an_acceptance_with_restrictions_names_what_was_withheld() {
    let mut answer = accepted();
    answer.outcome = pb::register_response::Outcome::AcceptedWithRestrictions as i32;
    answer.granted = Some(pb::Surface {
        streams: vec!["station.spectra".into()],
        capabilities: vec!["stream.spectra.publish".into()],
        ..Default::default()
    });
    answer.withheld = Some(pb::Surface {
        streams: vec!["station.diagnostics".into()],
        capabilities: vec!["stream.diagnostics.publish".into()],
        occurrences: vec!["calibration.drift".into()],
        ..Default::default()
    });
    let b = bench(answer).await;
    let unit = start_with(&station(), b.getenv()).await.unwrap();
    let admission = unit.admission();
    assert!(admission.restricted);
    assert_eq!(admission.granted.streams, vec!["station.spectra"]);
    assert_eq!(admission.withheld.streams, vec!["station.diagnostics"]);
    assert_eq!(
        admission.withheld.capabilities,
        vec!["stream.diagnostics.publish"]
    );
    assert_eq!(admission.withheld.occurrences, vec!["calibration.drift"]);
}

// std: yoke-sdk-rust:the-plugin-library.07
#[tokio::test]
async fn the_session_opens_and_beats_on_the_cores_terms() {
    let b = bench(accepted()).await;
    let unit = start_with(&station(), b.getenv()).await.unwrap();
    unit.health(10, "ready").await.unwrap();
    tokio::time::sleep(Duration::from_millis(450)).await;
    let received = b.seen(|s| s.received.clone());
    let first = &received[0].1;
    assert!(
        matches!(&first.payload, Some(pb::envelope::Payload::Session(s)) if matches!(s.kind, Some(pb::session_message::Kind::Open(_)))),
        "the first envelope is {first:?}"
    );
    assert_eq!(first.session_id, "sid-1");
    let beats: Vec<Instant> = received
        .iter()
        .filter(|(_, e)| is_health(e))
        .map(|(at, _)| *at)
        .collect();
    assert!(beats.len() >= 3, "{} heartbeats in 450 ms", beats.len());
    for pair in beats.windows(2) {
        assert!(
            pair[1] - pair[0] >= Duration::from_millis(50),
            "two heartbeats {:?} apart",
            pair[1] - pair[0]
        );
    }
}

// std: yoke-sdk-rust:the-plugin-library.08
#[tokio::test]
async fn the_end_of_a_session_is_surfaced_and_nothing_reconnects() {
    let b = bench(accepted()).await;
    let unit = start_with(&station(), b.getenv()).await.unwrap();
    b.received(|e| matches!(e.payload, Some(pb::envelope::Payload::Session(_))))
        .await;
    b.send(pb::Envelope {
        message_id: "c-1".into(),
        session_id: "sid-1".into(),
        payload: Some(pb::envelope::Payload::Session(pb::SessionMessage {
            kind: Some(pb::session_message::Kind::Revoked(
                pb::session_message::Revoked {
                    cause: pb::session_message::revoked::Cause::PluginDisabled as i32,
                    line: "an operator disabled it".into(),
                },
            )),
        })),
        ..Default::default()
    })
    .await;
    match tokio::time::timeout(Duration::from_secs(2), unit.next())
        .await
        .unwrap()
    {
        Some(Event::Ended(end)) => {
            assert!(!end.closed);
            assert_eq!(end.cause.as_deref(), Some("plugin disabled"));
            assert_eq!(end.line, "an operator disabled it");
        }
        other => panic!("the unit surfaced {other:?}"),
    }
    assert!(unit.next().await.is_none(), "something followed the end");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(b.seen(|s| (s.registrations.len(), s.sessions)), (1, 1));
}

// std: yoke-sdk-rust:the-plugin-library.09
#[tokio::test]
async fn an_orderly_close_is_the_units() {
    let b = bench(accepted()).await;
    let unit = start_with(&station(), b.getenv()).await.unwrap();
    unit.close().await.unwrap();
    b.received(|e| matches!(&e.payload, Some(pb::envelope::Payload::Session(s)) if matches!(s.kind, Some(pb::session_message::Kind::Close(_))))).await;
    match tokio::time::timeout(Duration::from_secs(3), unit.next())
        .await
        .unwrap()
    {
        Some(Event::Ended(end)) => assert!(end.closed, "the end is {end:?}"),
        other => panic!("the unit surfaced {other:?}"),
    }
}

// std: yoke-sdk-rust:the-plugin-library.10
#[tokio::test]
async fn what_the_core_sends_is_surfaced_and_answered_correlated() {
    let b = bench(accepted()).await;
    let unit = start_with(&station(), b.getenv()).await.unwrap();
    b.received(|e| matches!(e.payload, Some(pb::envelope::Payload::Session(_))))
        .await;
    b.send(pb::Envelope {
        message_id: "c-1".into(),
        session_id: "sid-1".into(),
        payload: Some(pb::envelope::Payload::Control(pb::Control {
            kind: Some(pb::control::Kind::Command(pb::control::Command {
                r#type: "calibrate".into(),
                payload: vec![],
            })),
        })),
        ..Default::default()
    })
    .await;
    b.send(pb::Envelope {
        message_id: "c-2".into(),
        session_id: "sid-1".into(),
        payload: Some(pb::envelope::Payload::Query(pb::Query {
            kind: Some(pb::query::Kind::Question(pb::query::Question {
                r#type: "head-status".into(),
                payload: vec![],
                ..Default::default()
            })),
        })),
        ..Default::default()
    })
    .await;
    let command = match tokio::time::timeout(Duration::from_secs(2), unit.next())
        .await
        .unwrap()
    {
        Some(Event::Command(c)) => c,
        other => panic!("first the unit surfaced {other:?}"),
    };
    assert_eq!(command.r#type, "calibrate");
    let question = match tokio::time::timeout(Duration::from_secs(2), unit.next())
        .await
        .unwrap()
    {
        Some(Event::Question(q)) => q,
        other => panic!("second the unit surfaced {other:?}"),
    };
    assert_eq!(question.r#type, "head-status");
    unit.ack(&command, Outcome::Done, "calibrated")
        .await
        .unwrap();
    unit.answer(&question, b"42".to_vec()).await.unwrap();
    let ack = b
        .received(|e| matches!(e.payload, Some(pb::envelope::Payload::Ack(_))))
        .await;
    assert_eq!(ack.correlation_id, "c-1");
    let answer = b
        .received(|e| matches!(e.payload, Some(pb::envelope::Payload::Query(_))))
        .await;
    assert_eq!(answer.correlation_id, "c-2");
}

// std: yoke-sdk-rust:the-plugin-library.11
#[tokio::test]
async fn an_occurrence_carries_the_authors_severity_or_is_refused() {
    let b = bench(accepted()).await;
    let unit = start_with(&station(), b.getenv()).await.unwrap();
    assert!(
        unit.report("calibration.drift", None, "drifting", vec![])
            .await
            .is_err()
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        b.seen(|s| !s
            .received
            .iter()
            .any(|(_, e)| matches!(e.payload, Some(pb::envelope::Payload::Event(_))))),
        "an occurrence with no severity was sent"
    );
    unit.report(
        "calibration.drift",
        Some(Severity::of(40)),
        "drifting",
        vec![],
    )
    .await
    .unwrap();
    let event = b
        .received(|e| matches!(e.payload, Some(pb::envelope::Payload::Event(_))))
        .await;
    match event.payload {
        Some(pb::envelope::Payload::Event(ev)) => assert_eq!(
            (ev.occurrence.as_str(), ev.severity),
            ("calibration.drift", 40)
        ),
        _ => unreachable!(),
    }
}

// std: yoke-sdk-rust:the-plugin-library.12
#[tokio::test]
async fn nothing_is_emitted_on_a_stream_not_activated() {
    let b = bench(accepted()).await;
    let unit = start_with(&station(), b.getenv()).await.unwrap();
    match unit.emit("station.spectra", b"x".to_vec()).await {
        Err(Error::Refusal(r)) => assert_eq!(r.code, "stream.inactive"),
        other => panic!("emitting answered {other:?}"),
    }
    let mut entries: Vec<String> = std::fs::read_dir(b.dir.join("plugins"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    entries.sort();
    assert_eq!(
        entries,
        vec!["acquire.sock"],
        "a socket was made for the stream"
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        b.seen(|s| !s
            .received
            .iter()
            .any(|(_, e)| matches!(e.payload, Some(pb::envelope::Payload::Data(_))))),
        "data reached the channel"
    );
}

// std: yoke-sdk-rust:the-plugin-library.13
#[tokio::test]
async fn the_units_reports_reach_the_core_whatever_it_has_sent() {
    let b = bench_of(accepted(), true).await;
    let unit = tokio::time::timeout(
        Duration::from_millis(500),
        start_with(&station(), b.getenv()),
    )
    .await
    .expect("starting waited for the Core to send something")
    .unwrap();
    unit.health(10, "ready").await.unwrap();
    b.received(is_health).await;
    let deadline = Instant::now() + Duration::from_secs(2);
    while health_of(&b).len() < 2 {
        assert!(
            Instant::now() < deadline,
            "the channel received {:?}",
            health_of(&b)
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Every health report the channel received, as its grade and its line.
fn health_of(b: &Bench) -> Vec<String> {
    b.seen(|s| {
        s.received
            .iter()
            .filter_map(|(_, e)| match &e.payload {
                Some(pb::envelope::Payload::Health(h)) => Some(format!("{} {}", h.grade, h.line)),
                _ => None,
            })
            .collect()
    })
}

// std: yoke-sdk-rust:the-plugin-library.14
#[tokio::test]
async fn a_beat_repeats_the_authors_last_report() {
    let b = bench(accepted()).await;
    let unit = start_with(&station(), b.getenv()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(350)).await;
    let before = health_of(&b);
    assert!(
        before.is_empty(),
        "before the author reported, the channel received {before:?}"
    );
    unit.health(40, "warming").await.unwrap();
    tokio::time::sleep(Duration::from_millis(350)).await;
    let first = health_of(&b);
    unit.health(10, "ready").await.unwrap();
    tokio::time::sleep(Duration::from_millis(350)).await;
    let all = health_of(&b);
    let second = &all[all.iter().position(|r| r == "10 ready").unwrap()..];
    assert!(
        first.len() >= 3 && first.iter().all(|r| r == "40 warming"),
        "after the first report the channel received {first:?}"
    );
    assert!(
        second.len() >= 3 && second.iter().all(|r| r == "10 ready"),
        "after the second report the channel received {second:?}"
    );
}

/// A packet socket and a datagram socket the test listens on, as the Core would for two activated
/// streams, and an address nothing listens on.
struct Transports {
    ordered: String,
    framed: String,
    nobody: String,
    packets: mpsc::UnboundedReceiver<Vec<u8>>,
    datagrams: std::os::unix::net::UnixDatagram,
}

fn listening(b: &Bench) -> Transports {
    use socket2::{Domain, SockAddr, Socket, Type};
    let ordered = b.dir.join("spectra.sock");
    let framed = b.dir.join("preview.sock");
    let listener = Socket::new(Domain::UNIX, Type::SEQPACKET, None).unwrap();
    listener.bind(&SockAddr::unix(&ordered).unwrap()).unwrap();
    listener.listen(1).unwrap();
    let (tx, packets) = mpsc::unbounded_channel();
    std::thread::spawn(move || {
        let Ok((conn, _)) = listener.accept() else {
            return;
        };
        let mut buf = vec![std::mem::MaybeUninit::<u8>::uninit(); 1 << 16];
        loop {
            match conn.recv(&mut buf) {
                Ok(0) | Err(_) => return,
                Ok(n) => {
                    let packet = buf[..n]
                        .iter()
                        .map(|b| unsafe { b.assume_init() })
                        .collect();
                    if tx.send(packet).is_err() {
                        return;
                    }
                }
            }
        }
    });
    let datagrams = std::os::unix::net::UnixDatagram::bind(&framed).unwrap();
    datagrams
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    Transports {
        ordered: ordered.to_string_lossy().into_owned(),
        framed: framed.to_string_lossy().into_owned(),
        nobody: b.dir.join("nobody.sock").to_string_lossy().into_owned(),
        packets,
        datagrams,
    }
}

fn control(id: &str, kind: pb::control::Kind) -> pb::Envelope {
    pb::Envelope {
        message_id: id.into(),
        session_id: "sid-1".into(),
        payload: Some(pb::envelope::Payload::Control(pb::Control {
            kind: Some(kind),
        })),
        ..Default::default()
    }
}

fn activate(
    id: &str,
    stream: &str,
    transport: pb::control::activate::Transport,
    address: &str,
) -> pb::Envelope {
    control(
        id,
        pb::control::Kind::Activate(pb::control::Activate {
            stream: stream.into(),
            transport: transport as i32,
            address: address.into(),
        }),
    )
}

/// The acknowledgement the channel received for the message identified.
async fn acked(b: &Bench, id: &str) -> pb::Ack {
    let e = b
        .received(|e| {
            e.correlation_id == id && matches!(e.payload, Some(pb::envelope::Payload::Ack(_)))
        })
        .await;
    match e.payload {
        Some(pb::envelope::Payload::Ack(a)) => a,
        _ => unreachable!(),
    }
}

/// The next event the author is handed that `pick` recognises, skipping others.
async fn handed<T>(unit: &yoke_sdk::plugin::Unit, pick: impl Fn(Event) -> Option<T>) -> T {
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Some(v) = unit.next().await.and_then(&pick) {
                return v;
            }
        }
    })
    .await
    .expect("the author was handed nothing of the kind")
}

// std: yoke-sdk-rust:the-plugin-library.15
#[tokio::test]
async fn an_activation_connects_the_library_and_is_acknowledged() {
    use pb::control::activate::Transport;
    let b = bench(accepted()).await;
    let tr = listening(&b);
    let unit = start_with(&station(), b.getenv()).await.unwrap();
    b.received(|e| matches!(e.payload, Some(pb::envelope::Payload::Session(_))))
        .await;
    b.send(activate(
        "c-1",
        "station.spectra",
        Transport::Ordered,
        &tr.ordered,
    ))
    .await;
    assert_eq!(
        acked(&b, "c-1").await.outcome,
        pb::ack::Outcome::Done as i32
    );
    let a = handed(&unit, |e| match e {
        Event::Activated(a) => Some(a),
        _ => None,
    })
    .await;
    assert_eq!(
        (a.stream.as_str(), a.transport.as_str()),
        ("station.spectra", "ordered")
    );
    b.send(activate(
        "c-2",
        "station.preview",
        Transport::Framed,
        &tr.framed,
    ))
    .await;
    assert_eq!(
        acked(&b, "c-2").await.outcome,
        pb::ack::Outcome::Done as i32
    );
    let a = handed(&unit, |e| match e {
        Event::Activated(a) => Some(a),
        _ => None,
    })
    .await;
    assert_eq!(
        (a.stream.as_str(), a.transport.as_str()),
        ("station.preview", "framed")
    );
    b.send(activate(
        "c-3",
        "station.diagnostics",
        Transport::Ordered,
        &tr.nobody,
    ))
    .await;
    let failed = acked(&b, "c-3").await;
    assert_eq!(failed.outcome, pb::ack::Outcome::Failed as i32);
    assert!(!failed.line.is_empty(), "the failure says nothing");
    match unit.emit("station.diagnostics", b"x".to_vec()).await {
        Err(Error::Refusal(r)) => assert_eq!(r.code, "stream.inactive"),
        other => panic!("emitting on the failed stream answered {other:?}"),
    }
}

// std: yoke-sdk-rust:the-plugin-library.16
#[tokio::test]
async fn emit_writes_one_envelope_per_packet_or_one_frame_per_datagram() {
    use pb::control::activate::Transport;
    use prost::Message;
    let b = bench(accepted()).await;
    let mut tr = listening(&b);
    let unit = start_with(&station(), b.getenv()).await.unwrap();
    b.received(|e| matches!(e.payload, Some(pb::envelope::Payload::Session(_))))
        .await;
    b.send(activate(
        "c-1",
        "station.spectra",
        Transport::Ordered,
        &tr.ordered,
    ))
    .await;
    acked(&b, "c-1").await;
    b.send(activate(
        "c-2",
        "station.preview",
        Transport::Framed,
        &tr.framed,
    ))
    .await;
    acked(&b, "c-2").await;
    for p in ["one", "two", "three"] {
        unit.emit("station.spectra", p.as_bytes().to_vec())
            .await
            .unwrap();
        unit.emit("station.preview", p.as_bytes().to_vec())
            .await
            .unwrap();
    }
    for (n, p) in ["one", "two", "three"].iter().enumerate() {
        let packet = tokio::time::timeout(Duration::from_secs(2), tr.packets.recv())
            .await
            .expect("no packet")
            .expect("the ordered socket closed");
        let e = pb::Envelope::decode(packet.as_slice()).expect("a packet that is not an envelope");
        assert!(
            !e.message_id.is_empty() && e.session_id == "sid-1" && e.sent_at_unix_nano > 0,
            "{e:?}"
        );
        match e.payload {
            Some(pb::envelope::Payload::Data(d)) => {
                assert_eq!(
                    (d.sequence, d.payload.as_slice()),
                    (n as u64 + 1, p.as_bytes())
                )
            }
            other => panic!("a packet carrying {other:?}"),
        }
        let mut buf = [0u8; 256];
        let len = tr.datagrams.recv(&mut buf).expect("no datagram");
        assert!(len >= 16, "a datagram shorter than a header");
        assert_eq!(
            u64::from_le_bytes(buf[0..8].try_into().unwrap()),
            n as u64 + 1
        );
        assert!(
            u64::from_le_bytes(buf[8..16].try_into().unwrap()) > 0,
            "no clock"
        );
        assert_eq!(&buf[16..len], p.as_bytes());
    }
    assert!(
        b.seen(|s| !s
            .received
            .iter()
            .any(|(_, e)| matches!(e.payload, Some(pb::envelope::Payload::Data(_))))),
        "data reached the Session"
    );
}

// std: yoke-sdk-rust:the-plugin-library.17
#[tokio::test]
async fn a_stop_closes_the_transport_and_emit_is_refused_after_it() {
    use pb::control::activate::Transport;
    let b = bench(accepted()).await;
    let mut tr = listening(&b);
    let unit = start_with(&station(), b.getenv()).await.unwrap();
    b.received(|e| matches!(e.payload, Some(pb::envelope::Payload::Session(_))))
        .await;
    b.send(activate(
        "c-1",
        "station.spectra",
        Transport::Ordered,
        &tr.ordered,
    ))
    .await;
    acked(&b, "c-1").await;
    b.send(control(
        "c-2",
        pb::control::Kind::Stop(pb::control::Stop {
            stream: "station.spectra".into(),
        }),
    ))
    .await;
    assert_eq!(
        acked(&b, "c-2").await.outcome,
        pb::ack::Outcome::Done as i32
    );
    let stopped = handed(&unit, |e| match e {
        Event::Stopped { stream } => Some(stream),
        _ => None,
    })
    .await;
    assert_eq!(stopped, "station.spectra");
    match unit.emit("station.spectra", b"after".to_vec()).await {
        Err(Error::Refusal(r)) => assert_eq!(r.code, "stream.inactive"),
        other => panic!("emitting after the stop answered {other:?}"),
    }
    let closed = tokio::time::timeout(Duration::from_secs(2), tr.packets.recv())
        .await
        .expect("the connection was not closed");
    assert!(
        closed.is_none(),
        "a packet reached the socket after the stop"
    );
}

/// A ring of layout 1 behind a packet socket, as the Core creates one: the first connection is handed the
/// descriptor that writes, on one byte.
struct CoreRing {
    path: String,
    mem: usize,
    slots: usize,
    capacity: usize,
}

fn core_ring(b: &Bench, slots: usize, capacity: usize) -> CoreRing {
    use rustix::fs::{MemfdFlags, ftruncate, memfd_create};
    use rustix::mm::{MapFlags, ProtFlags, mmap};
    use rustix::net::{RecvFlags, SendAncillaryBuffer, SendAncillaryMessage, SendFlags, sendmsg};
    use socket2::{Domain, SockAddr, Socket, Type};
    use std::os::fd::AsFd;

    let size = 64 + slots * (32 + capacity);
    let fd = memfd_create("yoke-test", MemfdFlags::CLOEXEC).unwrap();
    ftruncate(&fd, size as u64).unwrap();
    let mem = unsafe {
        mmap(
            std::ptr::null_mut(),
            size,
            ProtFlags::READ | ProtFlags::WRITE,
            MapFlags::SHARED,
            &fd,
            0,
        )
    }
    .unwrap() as *mut u8;
    unsafe {
        std::ptr::copy_nonoverlapping(b"YOKERING".as_ptr(), mem, 8);
        (mem.add(8) as *mut u32).write(1u32.to_le());
        (mem.add(12) as *mut u32).write((slots as u32).to_le());
        (mem.add(16) as *mut u32).write((capacity as u32).to_le());
    }
    let path = b.dir.join("ring.sock");
    let listener = Socket::new(Domain::UNIX, Type::SEQPACKET, None).unwrap();
    listener.bind(&SockAddr::unix(&path).unwrap()).unwrap();
    listener.listen(1).unwrap();
    std::thread::spawn(move || {
        let Ok((conn, _)) = listener.accept() else {
            return;
        };
        let fds = [fd.as_fd()];
        let mut space = [std::mem::MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
        let mut control = SendAncillaryBuffer::new(&mut space);
        control.push(SendAncillaryMessage::ScmRights(&fds));
        let _ = sendmsg(
            &conn,
            &[std::io::IoSlice::new(&[0])],
            &mut control,
            SendFlags::empty(),
        );
        // The Core keeps the socket open for the life of the stream.
        let mut hold = [std::mem::MaybeUninit::<u8>::uninit(); 1];
        let _ = conn.recv(&mut hold);
        let _ = RecvFlags::empty();
    });
    CoreRing {
        path: path.to_string_lossy().into_owned(),
        mem: mem as usize,
        slots,
        capacity,
    }
}

impl CoreRing {
    fn published(&self) -> u64 {
        u64::from_le(unsafe { std::ptr::read_volatile((self.mem + 24) as *const u64) })
    }

    /// Frame `n`'s sequence, clock and payload as its slot holds them.
    fn slot(&self, n: u64) -> (u64, u64, Vec<u8>) {
        let at = self.mem + 64 + ((n - 1) as usize % self.slots) * (32 + self.capacity);
        unsafe {
            let length = u32::from_le(std::ptr::read_volatile((at + 16) as *const u32)) as usize;
            (
                u64::from_le(std::ptr::read_volatile(at as *const u64)),
                u64::from_le(std::ptr::read_volatile((at + 8) as *const u64)),
                std::slice::from_raw_parts((at + 32) as *const u8, length).to_vec(),
            )
        }
    }
}

// std: yoke-sdk-rust:the-plugin-library.18
#[tokio::test]
async fn activated_on_the_ring_emit_publishes_into_it() {
    use pb::control::activate::Transport;
    let b = bench(accepted()).await;
    let unit = start_with(&station(), b.getenv()).await.unwrap();
    b.received(|e| matches!(e.payload, Some(pb::envelope::Payload::Session(_))))
        .await;
    assert!(
        b.seen(|s| s.registrations[0].transports.clone())
            .contains(&(Transport::SharedObject as i32)),
        "the registration does not offer the shared ring"
    );
    let ring = core_ring(&b, 4, 64);
    b.send(activate(
        "c-1",
        "station.preview",
        Transport::SharedObject,
        &ring.path,
    ))
    .await;
    assert_eq!(
        acked(&b, "c-1").await.outcome,
        pb::ack::Outcome::Done as i32,
        "the activation on the ring was not acknowledged done"
    );
    let a = handed(&unit, |e| match e {
        Event::Activated(a) => Some(a),
        _ => None,
    })
    .await;
    assert_eq!(
        (a.stream.as_str(), a.transport.as_str()),
        ("station.preview", "shared object")
    );
    for i in 1..=3u8 {
        unit.emit("station.preview", vec![i, 0xdd]).await.unwrap();
    }
    assert_eq!(ring.published(), 3);
    for n in 1..=3u64 {
        let (sequence, clock, payload) = ring.slot(n);
        assert_eq!(sequence, n, "frame {n}");
        assert_ne!(clock, 0, "frame {n} has no clock");
        assert_eq!(payload, vec![n as u8, 0xdd], "frame {n}");
    }
    match unit.emit("station.preview", vec![0; 65]).await {
        Err(Error::Refusal(r)) => {
            assert_eq!(r.code, "stream.inactive");
            assert!(
                r.message.contains("64"),
                "the refusal does not name the capacity: {}",
                r.message
            );
        }
        other => panic!("a payload larger than a slot answered {other:?}"),
    }
    assert_eq!(ring.published(), 3, "the refused frame was published");
}

// std: yoke-sdk-rust:the-plugin-library.19
#[tokio::test]
async fn every_family_a_unit_originates_has_an_act() {
    let b = bench(accepted()).await;
    let unit = start_with(&station(), b.getenv()).await.unwrap();
    b.received(|e| matches!(e.payload, Some(pb::envelope::Payload::Session(_))))
        .await;
    b.send(control(
        "c-1",
        pb::control::Kind::Command(pb::control::Command {
            r#type: "calibrate".into(),
            payload: vec![],
        }),
    ))
    .await;
    b.send(pb::Envelope {
        message_id: "c-2".into(),
        session_id: "sid-1".into(),
        payload: Some(pb::envelope::Payload::Query(pb::Query {
            kind: Some(pb::query::Kind::Question(pb::query::Question {
                r#type: "head-status".into(),
                payload: vec![],
                ..Default::default()
            })),
        })),
        ..Default::default()
    })
    .await;
    let command = handed(&unit, |e| match e {
        Event::Command(c) => Some(c),
        _ => None,
    })
    .await;
    let question = handed(&unit, |e| match e {
        Event::Question(q) => Some(q),
        _ => None,
    })
    .await;
    unit.ack(&command, Outcome::Accepted, "starting")
        .await
        .unwrap();
    unit.ack(&command, Outcome::Done, "").await.unwrap();
    unit.fail(&question.id, "head.unreachable", "the head does not answer")
        .await
        .unwrap();
    let error = b
        .received(|e| matches!(e.payload, Some(pb::envelope::Payload::Error(_))))
        .await;
    assert_eq!(error.correlation_id, "c-2");
    match error.payload {
        Some(pb::envelope::Payload::Error(err)) => {
            assert_eq!(err.code, "head.unreachable");
            assert_eq!(err.message, "the head does not answer");
        }
        other => panic!("not an error: {other:?}"),
    }
    let outcomes = b.seen(|s| {
        s.received
            .iter()
            .map(|(_, e)| e)
            .filter(|e| e.correlation_id == "c-1")
            .filter_map(|e| match &e.payload {
                Some(pb::envelope::Payload::Ack(a)) => Some(a.outcome),
                _ => None,
            })
            .collect::<Vec<_>>()
    });
    assert_eq!(
        outcomes,
        vec![
            pb::ack::Outcome::Accepted as i32,
            pb::ack::Outcome::Done as i32
        ]
    );
    let answered = b.seen(|s| {
        s.received
            .iter()
            .any(|(_, e)| matches!(e.payload, Some(pb::envelope::Payload::Query(_))))
    });
    assert!(!answered, "the question was answered as well as failed");
}

// std: yoke-sdk-rust:the-plugin-library.20
#[tokio::test]
async fn on_a_stream_socket_emit_writes_each_message_after_its_length() {
    use pb::control::activate::Transport;
    use std::io::Read as _;
    let d = Declaration {
        id: "com.yoke.station.acquire".into(),
        streams: vec![
            Stream {
                id: "station.raw".into(),
                tolerates_loss: true,
                max_frame: 4 << 20,
                ..Default::default()
            },
            Stream {
                id: "station.plain".into(),
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    let m = d.manifest();
    assert!(
        m.contains("max_frame: 4194304") && m.matches("max_frame").count() == 1,
        "{m}"
    );
    let b = bench(accepted()).await;
    let path = b.dir.join("framed.sock");
    let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
    let reader = std::thread::spawn(move || {
        let (mut conn, _) = listener.accept().unwrap();
        let mut length = [0u8; 4];
        conn.read_exact(&mut length).unwrap();
        let mut body = vec![0u8; u32::from_le_bytes(length) as usize];
        conn.read_exact(&mut body).unwrap();
        body
    });
    let unit = start_with(&station(), b.getenv()).await.unwrap();
    b.received(|e| matches!(e.payload, Some(pb::envelope::Payload::Session(_))))
        .await;
    let offered = b.seen(|s| s.registrations[0].transports.clone());
    for t in [
        Transport::SharedObject,
        Transport::OrderedStream,
        Transport::FramedStream,
    ] {
        assert!(offered.contains(&(t as i32)), "offered {offered:?}");
    }
    b.send(activate(
        "c-1",
        "station.preview",
        Transport::FramedStream,
        path.to_str().unwrap(),
    ))
    .await;
    acked(&b, "c-1").await;
    unit.emit("station.preview", vec![5u8; 600 << 10])
        .await
        .unwrap();
    let body = reader.join().unwrap();
    assert_eq!(body.len(), 16 + (600 << 10));
    assert_eq!(u64::from_le_bytes(body[0..8].try_into().unwrap()), 1);
}

// std: yoke-sdk-rust:the-plugin-library.21
#[test]
fn emit_on_a_stream_the_core_does_not_read_waits_without_holding_a_worker() {
    use pb::control::activate::Transport;
    use socket2::{Domain, SockAddr, Socket, Type};
    let (done, finished) = std::sync::mpsc::channel();
    // One thread for the whole runtime: an emit that held its worker would stop everything else on it.
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let b = bench(accepted()).await;
            let ordered = b.dir.join("stalled.sock");
            let listener = Socket::new(Domain::UNIX, Type::SEQPACKET, None).unwrap();
            listener.bind(&SockAddr::unix(&ordered).unwrap()).unwrap();
            listener.listen(1).unwrap();
            // The Core's side accepts and never reads.
            let held = std::thread::spawn(move || listener.accept().map(|(conn, _)| conn));
            let unit = start_with(&station(), b.getenv()).await.unwrap();
            b.received(|e| matches!(e.payload, Some(pb::envelope::Payload::Session(_))))
                .await;
            b.send(activate(
                "c-1",
                "station.spectra",
                Transport::Ordered,
                &ordered.to_string_lossy(),
            ))
            .await;
            acked(&b, "c-1").await;
            let _conn = held.join().unwrap().unwrap();
            let unit = Arc::new(unit);
            let emitted = Arc::new(std::sync::atomic::AtomicU64::new(0));
            let emitter = {
                let (unit, emitted) = (unit.clone(), emitted.clone());
                tokio::spawn(async move {
                    loop {
                        unit.emit("station.spectra", vec![7u8; 32 << 10])
                            .await
                            .unwrap();
                        emitted.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                })
            };
            // The buffer fills and the emitter waits; the runtime's one thread goes on.
            let mut last = u64::MAX;
            loop {
                tokio::time::sleep(Duration::from_millis(100)).await;
                let now = emitted.load(std::sync::atomic::Ordering::Relaxed);
                if now == last {
                    break;
                }
                last = now;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
            assert_eq!(
                emitted.load(std::sync::atomic::Ordering::Relaxed),
                last,
                "the emitter went on with nobody reading"
            );
            assert!(!emitter.is_finished(), "the emitter ended: {last} sent");
            emitter.abort();
        });
        let _ = done.send(());
    });
    finished
        .recv_timeout(Duration::from_secs(20))
        .expect("the runtime's one thread stopped: emit held it");
}

// std: yoke-sdk-rust:the-plugin-library.22
#[tokio::test]
async fn a_unit_is_named_after_its_executable() {
    // As the kernel names a unit the Core started through the descriptor.
    std::fs::write("/proc/self/comm", "3").unwrap();
    let b = bench(accepted()).await;
    let _unit = start_with(&station(), b.getenv()).await.unwrap();
    let first = std::env::args_os().next().unwrap();
    let name = std::path::Path::new(&first)
        .file_name()
        .unwrap()
        .as_encoded_bytes();
    let comm = std::fs::read("/proc/self/comm").unwrap();
    assert_eq!(
        String::from_utf8_lossy(comm.strip_suffix(b"\n").unwrap_or(&comm)),
        String::from_utf8_lossy(&name[..name.len().min(15)])
    );
}

// std: yoke-sdk-rust:the-plugin-library.23
#[test]
fn a_declaration_says_what_it_uses_and_what_it_rewrites() {
    let mut uses = std::collections::BTreeMap::new();
    uses.insert(
        "accounts".to_string(),
        yoke_sdk::plugin::Use {
            questions: vec!["oauth.token".into()],
            streams: vec!["oauth.status".into()],
        },
    );
    let d = Declaration {
        id: "com.yoke.calendar".into(),
        needs: vec!["unit:accounts".into(), "secret:refresh".into()],
        uses,
        rewrites: vec!["refresh".into()],
        capabilities: vec![
            Capability {
                name: "query.oauth.token.ask".into(),
                governs: Object::UseQuery("accounts".into(), "oauth.token".into()),
            },
            Capability {
                name: "stream.oauth.status.follow".into(),
                governs: Object::UseStream("accounts".into(), "oauth.status".into()),
            },
        ],
        ..Default::default()
    };
    let want = "\
manifest: 1
id: com.yoke.calendar
protocol: 1
needs:
  - unit:accounts
  - secret:refresh
uses:
  accounts:
    questions:
      - oauth.token
    streams:
      - oauth.status
rewrites:
  - refresh
capabilities:
  - name: query.oauth.token.ask
    governs:
      use:
        need: accounts
        query: oauth.token
  - name: stream.oauth.status.follow
    governs:
      use:
        need: accounts
        stream: oauth.status
";
    assert_eq!(d.manifest(), want);
    let plain = station().manifest();
    assert!(
        !plain.contains("uses:") && !plain.contains("rewrites:") && !plain.contains("use:"),
        "a declaration with no use generated\n{plain}"
    );
}

// std: yoke-sdk-rust:the-plugin-library.24
#[tokio::test]
async fn a_question_surfaces_who_asked_its_deadline_and_its_chain() {
    let b = bench(accepted()).await;
    let unit = start_with(&station(), b.getenv()).await.unwrap();
    b.received(|e| matches!(e.payload, Some(pb::envelope::Payload::Session(_))))
        .await;
    b.send(pb::Envelope {
        message_id: "q-1".into(),
        session_id: "sid-1".into(),
        payload: Some(pb::envelope::Payload::Query(pb::Query {
            kind: Some(pb::query::Kind::Question(pb::query::Question {
                r#type: "head-status".into(),
                asker: "unit:archive".into(),
                deadline: 1794760121000,
                chain: "0123456789abcdef0123456789abcdef".into(),
                ..Default::default()
            })),
        })),
        ..Default::default()
    })
    .await;
    let q = match tokio::time::timeout(Duration::from_secs(2), unit.next())
        .await
        .unwrap()
    {
        Some(Event::Question(q)) => q,
        other => panic!("the unit surfaced {other:?}"),
    };
    assert_eq!(q.id, "q-1");
    assert_eq!(q.asker, "unit:archive");
    assert_eq!(
        q.deadline,
        std::time::UNIX_EPOCH + Duration::from_millis(1794760121000)
    );
    assert_eq!(q.chain, "0123456789abcdef0123456789abcdef");
    unit.answer(&q, b"ok".to_vec()).await.unwrap();
    let answer = b
        .received(|e| matches!(e.payload, Some(pb::envelope::Payload::Query(_))))
        .await;
    assert_eq!(answer.correlation_id, "q-1");
}

// std: yoke-sdk-rust:the-plugin-library.25
#[test]
fn a_secret_the_unit_rewrites_is_replaced_in_place() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = std::env::temp_dir().join(format!("yk-rewrite-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let secret = dir.join("refresh");
    std::fs::create_dir_all(&secret).unwrap();
    std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o700)).unwrap();
    let path = secret.join("value");
    std::fs::write(&path, b"old").unwrap();
    yoke_sdk::plugin::rewrite(&path, b"new").unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"new");
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(std::fs::read_dir(&secret).unwrap().count(), 1);
    // A directory the unit may not write leaves the value whole.
    std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o500)).unwrap();
    // An account that writes anywhere, as root does, has nothing to show here.
    if std::fs::File::create(secret.join("probe")).is_err() {
        assert!(yoke_sdk::plugin::rewrite(&path, b"newer").is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"new");
    }
    std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o700)).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

/// A Plugin with a family of two members, labelled, that stops unwatched, and a family it is not granted.
fn cameras() -> Declaration {
    Declaration {
        id: "com.yoke.station.acquire".into(),
        streams: vec![
            Stream {
                id: "camera.video".into(),
                family: true,
                instances: 2,
                max_frame: 4 << 20,
                label: "image/jpeg".into(),
                stops_unwatched: true,
                ..Default::default()
            },
            Stream {
                id: "camera.audio".into(),
                family: true,
                ..Default::default()
            },
        ],
        capabilities: vec![
            Capability {
                name: "stream.video.publish".into(),
                governs: Object::Stream("camera.video".into()),
            },
            Capability {
                name: "stream.audio.publish".into(),
                governs: Object::Stream("camera.audio".into()),
            },
        ],
        ..Default::default()
    }
}

/// An acceptance granting `camera.video` alone.
fn cameras_granted() -> pb::RegisterResponse {
    pb::RegisterResponse {
        granted: Some(pb::Surface {
            capabilities: vec!["stream.video.publish".into()],
            streams: vec!["camera.video".into()],
            ..Default::default()
        }),
        ..accepted()
    }
}

fn code_of<T: std::fmt::Debug>(r: Result<T, Error>) -> String {
    match r {
        Err(Error::Refusal(r)) => r.code,
        other => format!("{other:?}"),
    }
}

// std: yoke-sdk-rust:the-plugin-library.26
#[tokio::test]
async fn a_family_is_declared_and_the_library_says_it_offers_families() {
    let manifest = cameras().manifest();
    assert!(
        manifest.contains("  - id: camera.video\n    max_frame: 4194304\n    family: true\n    instances: 2\n    label: image/jpeg\n    stops_unwatched: true\n"),
        "the Manifest is\n{manifest}"
    );
    assert!(
        manifest.contains("  - id: camera.audio\n    family: true\ncapabilities:"),
        "the Manifest is\n{manifest}"
    );
    let plain = station().manifest();
    for key in ["family", "instances", "label", "stops_unwatched"] {
        assert!(
            !plain.contains(key),
            "a stream that is no family says {key}"
        );
    }
    let b = bench(cameras_granted()).await;
    let _unit = start_with(&cameras(), b.getenv()).await.unwrap();
    assert!(
        b.seen(|s| s.registrations[0].families),
        "the registration does not say the library offers families"
    );
}

// std: yoke-sdk-rust:the-plugin-library.27
#[tokio::test]
async fn an_offer_is_checked_in_the_cores_order_and_sent() {
    use yoke_sdk::plugin::{Offer, Offered};
    let b = bench(cameras_granted()).await;
    let unit = start_with(&cameras(), b.getenv()).await.unwrap();
    b.received(|e| matches!(e.payload, Some(pb::envelope::Payload::Session(_))))
        .await;
    let first = unit
        .offer("camera.video", "usb-1-2", Offer::default())
        .await
        .unwrap();
    assert_eq!(
        first,
        Offered {
            stream: "camera.video.usb-1-2".into(),
            family: "camera.video".into(),
            key: "usb-1-2".into(),
            max_frame: 4 << 20,
            label: "image/jpeg".into(),
        }
    );
    let offer = |max_frame: u64, label: &str| Offer {
        max_frame,
        label: label.into(),
    };
    for (family, key, o, code) in [
        ("camera.still", "usb-1", offer(0, ""), "scope.undeclared"),
        ("camera.audio", "mic-1", offer(0, ""), "scope.withheld"),
        ("camera.video", "USB_1", offer(0, ""), "stream.member.key"),
        (
            "camera.video",
            "usb-1-2",
            offer(0, ""),
            "stream.member.offered",
        ),
        (
            "camera.video",
            "usb-2",
            offer((4 << 20) + 1, ""),
            "stream.member.max_frame",
        ),
        (
            "camera.video",
            "usb-2",
            offer(0, "image\tjpeg"),
            "stream.member.label",
        ),
    ] {
        assert_eq!(
            code_of(unit.offer(family, key, o).await),
            code,
            "offering {family}.{key}"
        );
    }
    let second = unit
        .offer("camera.video", "usb-2", offer(1 << 20, "video/h264"))
        .await
        .unwrap();
    assert_eq!(
        (second.max_frame, second.label.as_str()),
        (1 << 20, "video/h264")
    );
    assert_eq!(
        code_of(unit.offer("camera.video", "usb-3", Offer::default()).await),
        "stream.family.full"
    );
    let offers = |b: &Bench| {
        b.seen(|s| {
            s.received
                .iter()
                .filter_map(|(_, e)| match &e.payload {
                    Some(pb::envelope::Payload::Session(pb::SessionMessage {
                        kind: Some(pb::session_message::Kind::StreamOffer(o)),
                    })) => Some(o.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>()
        })
    };
    let deadline = Instant::now() + Duration::from_secs(2);
    while offers(&b).len() < 2 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let sent = offers(&b);
    assert_eq!(sent.len(), 2, "the Core was sent {sent:?}");
    assert_eq!(
        (
            sent[0].key.as_str(),
            sent[0].max_frame,
            sent[0].label.as_str()
        ),
        ("usb-1-2", 0, "")
    );
    assert_eq!(
        (
            sent[1].key.as_str(),
            sent[1].max_frame,
            sent[1].label.as_str()
        ),
        ("usb-2", 1 << 20, "video/h264")
    );
    let names: Vec<_> = unit.offers().into_iter().map(|o| o.stream).collect();
    assert_eq!(names, ["camera.video.usb-1-2", "camera.video.usb-2"]);
}

// std: yoke-sdk-rust:the-plugin-library.28
#[tokio::test]
async fn a_withdrawal_is_sent_and_ends_the_member() {
    use pb::control::activate::Transport;
    use yoke_sdk::plugin::Offer;
    let b = bench(cameras_granted()).await;
    let tr = listening(&b);
    let unit = start_with(&cameras(), b.getenv()).await.unwrap();
    b.received(|e| matches!(e.payload, Some(pb::envelope::Payload::Session(_))))
        .await;
    unit.offer("camera.video", "usb-1", Offer::default())
        .await
        .unwrap();
    b.send(activate(
        "c-1",
        "camera.video.usb-1",
        Transport::Ordered,
        &tr.ordered,
    ))
    .await;
    acked(&b, "c-1").await;
    unit.emit("camera.video.usb-1", b"frame".to_vec())
        .await
        .unwrap();
    unit.withdraw("camera.video", "usb-1").await.unwrap();
    b.received(|e| {
        matches!(&e.payload, Some(pb::envelope::Payload::Session(pb::SessionMessage {
            kind: Some(pb::session_message::Kind::StreamWithdraw(w)),
        })) if w.family == "camera.video" && w.key == "usb-1")
    })
    .await;
    assert_eq!(
        code_of(unit.emit("camera.video.usb-1", b"late".to_vec()).await),
        "stream.inactive"
    );
    assert_eq!(
        code_of(unit.withdraw("camera.video", "usb-1").await),
        "stream.member.unknown"
    );
    assert!(unit.offers().is_empty());
    unit.offer("camera.video", "usb-1", Offer::default())
        .await
        .unwrap();
}
