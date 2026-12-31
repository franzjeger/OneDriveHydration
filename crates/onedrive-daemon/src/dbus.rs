//! The session-bus face of the daemon, so a tray never polls and never learns
//! what a unix socket is.
//!
//! The daemon's control socket stays the single authority: this surface holds
//! no state of its own beyond a cache of the last state line it saw, and every
//! eviction is one `evict` request over the same socket the CLI uses. The
//! service therefore adds no second owner of queue or placeholder truth — it
//! is a translator, and when it disagrees with the socket, the socket is
//! right.
//!
//! It lives on the *session* bus only. The daemon is a user process and its
//! socket is owner-only (`0o600`); the session bus enforces the same boundary
//! at AUTH time, because only the session owner can complete `EXTERNAL`
//! authentication against it. Eviction additionally re-checks the caller's
//! uid through the bus driver (see `ControlSurface::caller_permitted`) so
//! that running against a misconfigured or shared bus does not quietly widen
//! who may throw away local bytes.
//!
//! State flows one way. The service holds one long-lived `watch` connection
//! per daemon socket — the control socket for the counters, the auth-state
//! socket for the sign-in conclusion — each streaming one state line
//! immediately, another per change, no line when nothing changed, nothing
//! else ever. Every line is republished as D-Bus property values plus a
//! signal: `StateChanged` for the counters, `CredentialStateChanged` for the
//! sign-in, `DownloadChanged` for the in-flight download count. Separate
//! signals rather than one grown signal, because the tray deserializes
//! `StateChanged` with a fixed `(bool,u64,u64,u64)` signature and silently
//! drops anything shaped differently — the wire contract is additive only for
//! *new members* (a new property and its own signal), never for new arguments
//! on old ones.
//! However many trays and flyouts subscribe here, each daemon socket sees
//! exactly one watcher — this service — out of the small number it caps
//! watchers at; the connections are held even while nobody is subscribed,
//! because the properties have to answer a cold read correctly either way.
//!
//! When the daemon restarts, its socket is unlinked and rebound, so the held
//! connection dies; [`watch_daemon`] reconnects with exponential backoff
//! between [`RETRY_FLOOR`] and [`RETRY_CEILING`] rather than spinning, and
//! flips `DaemonRunning` to false in between so a tray shows "not running"
//! instead of stale numbers. A daemon at its watcher cap refuses by closing
//! the connection without a line — indistinguishable from a restart mid
//! connect, and handled the same way: the bounded retry, not an error.

use crate::auth_state::{self, CredentialState};
use crate::{auth_config, control_request, store_enrolled_credential};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use zbus::message::Header;
use zbus::names::BusName;
use zbus::object_server::SignalEmitter;

/// The well-known bus name the service owns, the object path it serves, and
/// the interface it exposes there. All three reuse the identifier the daemon
/// already registers with Secret Service, so the product presents one name
/// everywhere a user might look for it.
pub const BUS_NAME: &str = "io.github.franzjeger.OneDriveHydration";
/// See [`BUS_NAME`].
pub const OBJECT_PATH: &str = "/io/github/franzjeger/OneDriveHydration";
/// See [`BUS_NAME`].
pub const INTERFACE: &str = "io.github.franzjeger.OneDriveHydration";

/// Delay before the first reconnect attempt, and the value the delay resets
/// to after a connection that produced at least one state line.
pub const RETRY_FLOOR: Duration = Duration::from_secs(1);
/// The delay stops doubling here. A daemon that stays away costs one failed
/// `connect()` every thirty seconds, which is bounded and invisible; a tray
/// that waited minutes to notice a restarted daemon would not be.
pub const RETRY_CEILING: Duration = Duration::from_secs(30);

/// What the tray gets to know, exactly as the daemon last told us.
///
/// The counters keep their last-seen values while `daemon_running` is false.
/// That is deliberate: a tray decides "not running" from the flag alone, and
/// zeroing the counters would manufacture a state line the daemon never sent.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DaemonState {
    /// The control socket currently accepts and answers.
    pub daemon_running: bool,
    /// Local changes not yet uploaded, including uploads in flight.
    pub unsent: u64,
    /// Files excluded from backup because they are placeholders.
    pub excluded: u64,
    /// Other mounts that expose the sync root's files without hydration.
    pub exposures: u64,
    /// Fetches the client is serving right now — what a tray shows as
    /// "downloading N". Live, not walk-derived; 0 or 1 today, since the client
    /// serves one fetch at a time.
    pub downloading: u64,
    /// Whether the daemon is applying a cloud delta right now — the framework's
    /// watch-line `scanning` key (its `delta_busy` flag), surfaced here as the
    /// product's "Indexing…". A first sync or a large cloud change is when a user
    /// most wants a sign the daemon is working rather than stuck.
    pub indexing: bool,
    /// The relative paths of uploads in flight right now — the framework's
    /// watch-line `uploading` key, surfaced as the plasmoid's per-file
    /// "Uploading" list. Empty when nothing is being sent. Not `Copy` (a
    /// `Vec`), so `DaemonState` is cloned rather than copied at its move sites.
    pub uploading: Vec<String>,
}

/// Fold one `watch` state line into `state`. Returns whether the line carried
/// at least one key this build recognises.
///
/// A state line is space-separated `key=value`. Keys this build does not know
/// are skipped rather than refused — the daemon is allowed to grow new fields
/// before the tray learns to render them, and a surface that breaks on
/// upgrade is worse than one that shows a subset. A value that does not parse
/// as `u64` is skipped the same way, keeping the previous value, because a
/// half-applied line is still better than a dead watch connection.
pub fn apply_state_line(line: &str, state: &mut DaemonState) -> bool {
    let mut recognized = false;
    // `uploading` is a space-joined list of wire-encoded paths (which may
    // legitimately contain `=`, e.g. `b=c.txt`), so it is always the last key
    // on the wire line. Handle both `" uploading="` and a leading `"uploading="`.
    let (head, uploading) = if let Some(value) = line.strip_prefix("uploading=") {
        ("", Some(value))
    } else if let Some((head, value)) = line.rsplit_once(" uploading=") {
        (head, Some(value))
    } else {
        (line, None)
    };
    for token in head.split_whitespace() {
        let Some((key, value)) = token.split_once('=') else {
            continue;
        };
        let Ok(value) = value.parse::<u64>() else {
            continue;
        };
        match key {
            "unsent" => state.unsent = value,
            "excluded" => state.excluded = value,
            "exposures" => state.exposures = value,
            "downloading" => state.downloading = value,
            "scanning" => state.indexing = value != 0,
            _ => continue,
        }
        recognized = true;
    }
    if let Some(value) = uploading {
        state.uploading = if value.is_empty() {
            Vec::new()
        } else {
            value
                .split(' ')
                .map(hydration_client::wire::decode_path)
                .collect()
        };
        recognized = true;
    }
    recognized
}

/// One `watch` connection: publish every state line until the daemon hangs
/// up. Returns whether any state line arrived, which is what [`watch_daemon`]
/// uses to decide the connection was real enough to reset its backoff.
///
/// "Running" is decided by the first state line, not by the connect. The
/// daemon writes that line synchronously while adopting a watcher, so waiting
/// for it costs nothing — and the daemon refuses watchers over its cap by
/// closing the connection with a bare EOF and no line at all, which a
/// connect-time flag would misreport as one "running"/"stopped" flap per
/// retry, forever.
///
/// No read timeout is set. Silence is the healthy condition here — the daemon
/// promises a line only when something changed — so a timeout would turn a
/// quiet afternoon into a reconnect loop. Death of the daemon still surfaces
/// promptly as EOF because the socket closes with its process. The write half
/// stays open too, unlike `control_request`'s: after `watch` the daemon never
/// reads again, and the fully open socket is the whole subscription.
fn read_bounded_watch_line(
    reader: &mut BufReader<UnixStream>,
    max_bytes: usize,
) -> std::io::Result<Option<String>> {
    use std::io::Read;
    let mut buf = Vec::new();
    let n = reader
        .by_ref()
        .take((max_bytes + 1) as u64)
        .read_until(b'\n', &mut buf)?;
    if n == 0 {
        return Ok(None);
    }
    if buf.len() > max_bytes && !buf.ends_with(b"\n") {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "watch line exceeded safety cap",
        ));
    }
    String::from_utf8(buf)
        .map(Some)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

fn watch_once(
    socket: &Path,
    state: &mut DaemonState,
    on_state: &mut dyn FnMut(DaemonState),
) -> bool {
    let Ok(mut stream) = UnixStream::connect(socket) else {
        return false;
    };
    if !crate::stream_peer_same_uid(&stream) {
        return false;
    }
    if stream
        .set_write_timeout(Some(Duration::from_secs(10)))
        .is_err()
        || stream.write_all(b"watch\n").is_err()
    {
        return false;
    }
    let mut saw_state_line = false;
    let mut reader = BufReader::new(stream);
    while let Ok(Some(raw)) = read_bounded_watch_line(&mut reader, 1024 * 1024) {
        let line = raw.trim_end_matches(['\r', '\n']);
        if apply_state_line(line, state) {
            state.daemon_running = true;
            saw_state_line = true;
            on_state(state.clone());
        }
    }
    saw_state_line
}

/// Hold a `watch` connection to the daemon forever, reconnecting when it
/// drops, and hand every *distinct* state to `publish`.
///
/// Deduplication happens here even though the daemon already suppresses
/// identical consecutive lines, because a reconnect legitimately replays the
/// current state and the flag flips are ours, not the daemon's. `publish` is
/// assumed to start from [`DaemonState::default`] — the same state a freshly
/// served [`ControlSurface`] exposes — so a daemon that is simply absent
/// produces no publishes at all.
///
/// `sleep` and `keep_going` exist so tests can run the loop against a
/// scripted socket without real time passing; the binary passes
/// `thread::sleep` and `|| true`.
pub fn watch_daemon(
    socket: &Path,
    publish: &mut dyn FnMut(DaemonState),
    sleep: &mut dyn FnMut(Duration),
    keep_going: &mut dyn FnMut() -> bool,
) {
    let mut state = DaemonState::default();
    let mut last_published = DaemonState::default();
    let mut delay = RETRY_FLOOR;
    while keep_going() {
        let mut publish_distinct = |s: DaemonState| {
            if s != last_published {
                last_published = s.clone();
                publish(s);
            }
        };
        let saw_state_line = watch_once(socket, &mut state, &mut publish_distinct);
        state.daemon_running = false;
        // Clear in-flight activity when the daemon disappears so D-Bus properties
        // never advertise live transfers on a stopped daemon.
        state.downloading = 0;
        state.indexing = false;
        state.uploading.clear();
        publish_distinct(state.clone());
        // Reset only when the daemon actually spoke the protocol. A socket
        // that accepts but never sends a state line — a daemon at its
        // watcher cap refusing with a bare EOF, or one wedged at startup —
        // keeps the doubling, so retrying against a full daemon costs one
        // connect per ceiling interval, not a loop.
        if saw_state_line {
            delay = RETRY_FLOOR;
            sleep(delay);
        } else {
            sleep(delay);
            delay = RETRY_CEILING.min(delay * 2);
        }
    }
}

/// Extract the credential state from one auth-socket `watch` line, if the
/// line carries one. Unknown keys are skipped, per the wire contract; a
/// recognised key with an unrecognised value degrades to
/// [`CredentialState::Unknown`] inside `from_wire`, so a newer daemon's new
/// word reads as "cannot say" rather than as a dead connection.
pub fn apply_credential_line(line: &str) -> Option<CredentialState> {
    let mut found = None;
    for token in line.split_whitespace() {
        let Some((key, value)) = token.split_once('=') else {
            continue;
        };
        if key == auth_state::KEY {
            found = Some(CredentialState::from_wire(value));
        }
    }
    found
}

/// One `watch` connection to the auth-state socket; the shape of
/// [`watch_once`], for the same reasons line by line: running is decided by
/// the first state line, a bare-EOF refusal stays silent, and no read
/// timeout is set because silence is the healthy condition.
fn watch_credential_once(
    socket: &Path,
    state: &mut CredentialState,
    on_state: &mut dyn FnMut(CredentialState),
) -> bool {
    let Ok(mut stream) = UnixStream::connect(socket) else {
        return false;
    };
    if !crate::stream_peer_same_uid(&stream) {
        return false;
    }
    if stream
        .set_write_timeout(Some(Duration::from_secs(10)))
        .is_err()
        || stream.write_all(b"watch\n").is_err()
    {
        return false;
    }
    let mut saw_state_line = false;
    let mut reader = BufReader::new(stream);
    while let Ok(Some(raw)) = read_bounded_watch_line(&mut reader, 16 * 1024) {
        let line = raw.trim_end_matches(['\r', '\n']);
        if let Some(credential) = apply_credential_line(line) {
            *state = credential;
            saw_state_line = true;
            on_state(*state);
        }
    }
    saw_state_line
}

/// Hold a `watch` connection to the daemon's auth-state socket forever,
/// mirroring [`watch_daemon`]'s reconnect and dedup rules, with one
/// deliberate difference: on disconnect the published state becomes
/// [`CredentialState::Unknown`] instead of being held.
///
/// The counters can be held because a tray only ever *quotes* them while
/// the daemon is down. A credential assertion is different: it pairs with
/// an instruction — "sign in again" — and an instruction backed by a
/// process that no longer exists is exactly the wrong message this surface
/// exists to avoid. This loop also cannot mark its value as held: the
/// running/stopped flag lives on the control-socket loop, not here, so
/// "unknown" is the one honest word it has. An absent socket — a daemon
/// built before this surface, or none at all — therefore reads as a
/// permanent, quiet Unknown, which costs one bounded connect per backoff
/// ceiling, the same as [`watch_daemon`] against a stopped daemon.
pub fn watch_credential(
    socket: &Path,
    publish: &mut dyn FnMut(CredentialState),
    sleep: &mut dyn FnMut(Duration),
    keep_going: &mut dyn FnMut() -> bool,
) {
    let mut state = CredentialState::Unknown;
    let mut last_published = CredentialState::Unknown;
    let mut delay = RETRY_FLOOR;
    while keep_going() {
        let mut publish_distinct = |s: CredentialState| {
            if s != last_published {
                last_published = s;
                publish(s);
            }
        };
        let saw_state_line = watch_credential_once(socket, &mut state, &mut publish_distinct);
        state = CredentialState::Unknown;
        publish_distinct(state);
        if saw_state_line {
            delay = RETRY_FLOOR;
            sleep(delay);
        } else {
            sleep(delay);
            delay = RETRY_CEILING.min(delay * 2);
        }
    }
}

/// The daemon's one-line answer to `evict`, in a shape a caller can act on.
#[derive(Debug, PartialEq, Eq)]
pub enum EvictReply {
    /// `reclaimed <n> bytes` — the file is a placeholder again.
    Reclaimed(u64),
    /// `kept: <reason>` — the daemon refused, and the file is untouched.
    Kept(String),
    /// `error: <e>`, or a reply this build does not recognise, passed through
    /// verbatim so the user sees what the daemon actually said rather than a
    /// summary invented here.
    Failed(String),
}

/// Parse the control socket's reply to `evict`.
pub fn parse_evict_reply(reply: &str) -> EvictReply {
    if let Some(bytes) = reply
        .strip_prefix("reclaimed ")
        .and_then(|r| r.strip_suffix(" bytes"))
        .and_then(|n| n.parse().ok())
    {
        return EvictReply::Reclaimed(bytes);
    }
    if let Some(reason) = reply.strip_prefix("kept: ") {
        return EvictReply::Kept(reason.to_owned());
    }
    if let Some(error) = reply.strip_prefix("error: ") {
        return EvictReply::Failed(error.to_owned());
    }
    EvictReply::Failed(format!("unrecognized daemon reply: {reply}"))
}

/// Errors `Evict` can return, named so a tray can branch on them.
///
/// `Kept` is deliberately an error and not a zero-byte success: the user
/// asked for space back and did not get it, and the two callers written so
/// far both wanted to say why.
#[derive(Debug, zbus::DBusError)]
#[zbus(prefix = "io.github.franzjeger.OneDriveHydration.Error")]
pub enum Error {
    /// A transport-level zbus failure, kept for completeness.
    #[zbus(error)]
    ZBus(zbus::Error),
    /// The control socket is absent or refused the connection — the daemon
    /// is not running. A tray shows "not running", not a stack trace.
    DaemonUnavailable(String),
    /// The daemon refused the eviction and said why (open file, unsent
    /// content, not a hydrated placeholder, ...).
    Kept(String),
    /// The daemon answered `error:`, answered something unrecognisable, or
    /// the request could not be completed.
    Failed(String),
    /// The path was empty or contained bytes the line protocol cannot carry.
    InvalidPath(String),
    /// The caller's identity could not be established or is not the owner.
    Denied(String),
    /// The service lacks the public client configuration enrollment needs.
    EnrollmentUnavailable(String),
    /// A loopback listener is already waiting for this user's browser.
    EnrollmentBusy(String),
}

/// The object served at [`OBJECT_PATH`].
///
/// Reads are answered from the cached [`DaemonState`]; only `Evict` touches
/// the daemon, over a fresh short-lived control connection so a stuck
/// eviction can never wedge the state feed.
pub struct ControlSurface {
    socket: PathBuf,
    state: DaemonState,
    desktop_state: String,
    jobs: Arc<crate::jobs::Jobs>,
    last_job: String,
    /// The sign-in conclusion from the daemon's auth-state socket, or
    /// [`CredentialState::Unknown`] when no running daemon has asserted one.
    /// Unlike the counters it is never held across a daemon restart; see
    /// [`watch_credential`].
    credential: CredentialState,
    /// When `Some(uid)`, `Evict` refuses callers the bus cannot attribute to
    /// exactly that uid. The binary always sets this to its own euid,
    /// mirroring the socket's `0o600`. `None` exists for the peer-to-peer
    /// test harness only, where there is no bus driver to ask and the
    /// transport is a socketpair nothing else can reach.
    require_uid: Option<u32>,
    enrollment_client_id: Option<String>,
    enrollment_busy: Arc<AtomicBool>,
    enrollment_status: Arc<Mutex<String>>,
    wakeup: Arc<crate::jobs::Wakeup>,
}

impl ControlSurface {
    pub fn new(socket: PathBuf, require_uid: Option<u32>) -> Self {
        let wakeup = Arc::new(crate::jobs::Wakeup::default());
        Self {
            socket,
            state: DaemonState::default(),
            desktop_state: "{}".into(),
            jobs: Arc::new(crate::jobs::Jobs::with_wakeup(Arc::clone(&wakeup))),
            last_job: String::new(),
            credential: CredentialState::Unknown,
            require_uid,
            enrollment_client_id: None,
            enrollment_busy: Arc::new(AtomicBool::new(false)),
            enrollment_status: Arc::new(Mutex::new("idle".to_owned())),
            wakeup,
        }
    }

    pub fn wakeup(&self) -> Arc<crate::jobs::Wakeup> {
        Arc::clone(&self.wakeup)
    }

    /// Enable user-initiated browser enrollment. The caller, not this service,
    /// opens the returned URL in the desktop session.
    pub fn with_enrollment(mut self, client_id: String) -> Self {
        self.enrollment_client_id = Some(client_id);
        self
    }

    /// The eviction gate. The session bus already refuses other users at
    /// AUTH, so on a healthy system this is redundant — but "the bus is
    /// configured the way we assume" is exactly the kind of claim this
    /// project does not build destructive operations on. The check asks the
    /// bus driver who the caller is and fails closed: no sender, no answer,
    /// or no uid in the answer all deny.
    async fn caller_permitted(
        &self,
        header: &Header<'_>,
        connection: &zbus::Connection,
    ) -> Result<(), Error> {
        let Some(required) = self.require_uid else {
            return Ok(());
        };
        let Some(sender) = header.sender() else {
            return Err(Error::Denied(
                "the caller has no bus identity to check".to_owned(),
            ));
        };
        let credentials = zbus::fdo::DBusProxy::new(connection)
            .await
            .map_err(|e| Error::Denied(format!("could not reach the bus driver: {e}")))?
            .get_connection_credentials(BusName::Unique(sender.clone()))
            .await
            .map_err(|e| Error::Denied(format!("the bus could not identify the caller: {e}")))?;
        match credentials.unix_user_id() {
            Some(uid) if uid == required => Ok(()),
            Some(uid) => Err(Error::Denied(format!(
                "control actions are owner-only: caller has uid {uid}, the daemon owner is {required}"
            ))),
            None => Err(Error::Denied(
                "the bus did not report a uid for the caller".to_owned(),
            )),
        }
    }
}

#[zbus::interface(name = "io.github.franzjeger.OneDriveHydration")]
impl ControlSurface {
    #[zbus(property)]
    fn desktop_state(&self) -> &str {
        &self.desktop_state
    }

    #[zbus(property)]
    fn availability_job(&self) -> String {
        self.jobs.snapshot()
    }

    #[zbus(signal, name = "AvailabilityJobChanged")]
    pub async fn job_changed(emitter: &SignalEmitter<'_>, state: &str) -> zbus::Result<()>;

    async fn review_conflict(
        &self,
        path: String,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &zbus::Connection,
    ) -> Result<String, Error> {
        self.caller_permitted(&header, connection).await?;
        if path.is_empty() || path.contains(['\n', '\r', '\0']) {
            return Err(Error::InvalidPath(
                "conflict path cannot be empty or contain control characters".to_owned(),
            ));
        }
        let socket = self.socket.clone();
        let reply =
            blocking::unblock(move || crate::control_request(&socket, &format!("review {path}")))
                .await
                .map_err(|e| Error::Failed(e.to_string()))?;
        if reply.starts_with("error:") {
            Err(Error::Failed(reply))
        } else {
            Ok(reply)
        }
    }
    async fn resolve_conflict(
        &self,
        token: String,
        choice: String,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &zbus::Connection,
    ) -> Result<(), Error> {
        self.caller_permitted(&header, connection).await?;
        if self.jobs.is_running() {
            return Err(Error::Failed(
                "Finish or cancel the availability job first".into(),
            ));
        }
        if token.len() != 32
            || !token.bytes().all(|b| b.is_ascii_hexdigit())
            || !matches!(choice.as_str(), "local" | "cloud" | "both")
        {
            return Err(Error::Failed(
                "Review the versions before choosing one".into(),
            ));
        }
        let socket = self.socket.clone();
        let reply = blocking::unblock(move || {
            crate::control_request(&socket, &format!("resolve {token} {choice}"))
        })
        .await
        .map_err(|e| Error::Failed(e.to_string()))?;
        if reply.trim() == "resolution started" {
            self.wakeup.notify();
            Ok(())
        } else {
            Err(Error::Failed(reply))
        }
    }

    async fn set_folder_selection(
        &self,
        paths: Vec<String>,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &zbus::Connection,
    ) -> Result<(), Error> {
        self.caller_permitted(&header, connection).await?;
        if self.jobs.is_running() {
            return Err(Error::Failed(
                "Finish or cancel the current availability job first".into(),
            ));
        }
        let socket = self.socket.clone();
        let payload = serde_json::to_string(&paths).map_err(|e| Error::Failed(e.to_string()))?;
        let reply = blocking::unblock(move || {
            crate::control_request(&socket, &format!("selection {payload}"))
        })
        .await
        .map_err(|e| Error::Failed(e.to_string()))?;
        if reply.trim() == "selection saved" {
            self.wakeup.notify();
            Ok(())
        } else {
            Err(Error::Failed(reply))
        }
    }

    async fn list_cloud_folders(
        &self,
        path: String,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &zbus::Connection,
    ) -> Result<Vec<String>, Error> {
        self.caller_permitted(&header, connection).await?;
        if path.contains(['\n', '\r']) {
            return Err(Error::InvalidPath(
                "folder path cannot contain line breaks".to_owned(),
            ));
        }
        let socket = self.socket.clone();
        let reply = blocking::unblock(move || {
            let cmd = if path.is_empty() {
                "list_cloud".to_owned()
            } else {
                format!("list_cloud {path}")
            };
            crate::control_request(&socket, &cmd)
        })
        .await
        .map_err(|e| Error::Failed(e.to_string()))?;
        if reply.starts_with("error:") {
            Err(Error::Failed(reply))
        } else {
            serde_json::from_str(&reply).map_err(|e| Error::Failed(e.to_string()))
        }
    }

    #[zbus(name = "ListSharePointSites")]
    async fn list_share_point_sites(
        &self,
        query: String,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &zbus::Connection,
    ) -> Result<String, Error> {
        self.caller_permitted(&header, connection).await?;
        if query.contains(['\n', '\r', '\0']) {
            return Err(Error::InvalidPath(
                "SharePoint query cannot contain control characters".to_owned(),
            ));
        }
        let socket = self.socket.clone();
        let reply = blocking::unblock(move || {
            let trimmed = query.trim();
            let cmd = if trimmed.is_empty() {
                "sharepoint_sites".to_owned()
            } else {
                format!("sharepoint_sites {trimmed}")
            };
            crate::control_request_with_timeout(&socket, &cmd, Duration::from_secs(30))
        })
        .await
        .map_err(|e| Error::Failed(e.to_string()))?;
        if let Some(err) = reply.strip_prefix("error: ") {
            Err(Error::Failed(err.to_owned()))
        } else if reply.starts_with("error:") {
            Err(Error::Failed(reply))
        } else {
            Ok(reply)
        }
    }

    #[zbus(name = "ListSharePointDrives")]
    async fn list_share_point_drives(
        &self,
        site_id: String,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &zbus::Connection,
    ) -> Result<String, Error> {
        self.caller_permitted(&header, connection).await?;
        let trimmed = site_id.trim().to_owned();
        if trimmed.is_empty() || trimmed.contains(['\n', '\r', '\0']) {
            return Err(Error::InvalidPath(
                "SharePoint site id cannot be empty or contain control characters".to_owned(),
            ));
        }
        let socket = self.socket.clone();
        let reply = blocking::unblock(move || {
            crate::control_request_with_timeout(
                &socket,
                &format!("sharepoint_drives {trimmed}"),
                Duration::from_secs(30),
            )
        })
        .await
        .map_err(|e| Error::Failed(e.to_string()))?;
        if let Some(err) = reply.strip_prefix("error: ") {
            Err(Error::Failed(err.to_owned()))
        } else if reply.starts_with("error:") {
            Err(Error::Failed(reply))
        } else {
            Ok(reply)
        }
    }

    #[zbus(name = "AddSharePointLibrary")]
    #[allow(clippy::too_many_arguments)]
    async fn add_share_point_library(
        &self,
        site_id: String,
        site_name: String,
        drive_id: String,
        drive_name: String,
        folder_name: String,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &zbus::Connection,
    ) -> Result<String, Error> {
        self.caller_permitted(&header, connection).await?;
        if self.jobs.is_running() {
            return Err(Error::Failed(
                "Finish or cancel the current availability job first".into(),
            ));
        }
        let payload = serde_json::json!({
            "site_id": site_id.trim(),
            "site_name": site_name.trim(),
            "drive_id": drive_id.trim(),
            "drive_name": drive_name.trim(),
            "folder_name": (!folder_name.trim().is_empty()).then_some(folder_name.trim()),
        })
        .to_string();
        let socket = self.socket.clone();
        let reply = blocking::unblock(move || {
            crate::control_request_with_timeout(
                &socket,
                &format!("sharepoint_add {payload}"),
                Duration::from_secs(30),
            )
        })
        .await
        .map_err(|e| Error::Failed(e.to_string()))?;
        if let Some(err) = reply.strip_prefix("error: ") {
            Err(Error::Failed(err.to_owned()))
        } else if reply.starts_with("error:") {
            Err(Error::Failed(reply))
        } else {
            self.wakeup.notify();
            Ok(reply)
        }
    }

    #[zbus(name = "RemoveSharePointLibrary")]
    async fn remove_share_point_library(
        &self,
        drive_id: String,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &zbus::Connection,
    ) -> Result<String, Error> {
        self.caller_permitted(&header, connection).await?;
        if self.jobs.is_running() {
            return Err(Error::Failed(
                "Finish or cancel the current availability job first".into(),
            ));
        }
        let trimmed = drive_id.trim().to_owned();
        if trimmed.is_empty() || trimmed.contains(['\n', '\r', '\0']) {
            return Err(Error::InvalidPath(
                "SharePoint drive id cannot be empty or contain control characters".to_owned(),
            ));
        }
        let socket = self.socket.clone();
        let reply = blocking::unblock(move || {
            crate::control_request_with_timeout(
                &socket,
                &format!("sharepoint_remove {trimmed}"),
                Duration::from_secs(60),
            )
        })
        .await
        .map_err(|e| Error::Failed(e.to_string()))?;
        if let Some(err) = reply.strip_prefix("error: ") {
            Err(Error::Failed(err.to_owned()))
        } else if reply.starts_with("error:") {
            Err(Error::Failed(reply))
        } else {
            self.wakeup.notify();
            Ok(reply)
        }
    }

    async fn start_availability_job(
        &self,
        operation: String,
        paths: Vec<String>,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &zbus::Connection,
    ) -> Result<(), Error> {
        self.caller_permitted(&header, connection).await?;
        if !matches!(operation.as_str(), "keep" | "free") || paths.is_empty() || paths.len() > 1000
        {
            return Err(Error::Failed(
                "Choose files or folders and a valid availability action".into(),
            ));
        }
        let state: serde_json::Value =
            serde_json::from_str(&self.desktop_state).map_err(|e| Error::Failed(e.to_string()))?;
        if state
            .get("resolution")
            .and_then(|r| r.get("running"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            return Err(Error::Failed("Finish the conflict resolution first".into()));
        }
        let mount = state
            .get("mount")
            .and_then(|v| v.as_str())
            .filter(|_| self.state.daemon_running)
            .ok_or_else(|| Error::DaemonUnavailable("Wait for the sync service to connect".into()))?
            .to_owned();
        let socket = self.socket.clone();
        let jobs = Arc::clone(&self.jobs);
        blocking::unblock(move || {
            crate::jobs::check_issues(std::path::Path::new(&mount), &paths, &state)?;
            jobs.start(socket, mount.into(), paths, operation)
        })
        .await
        .map_err(|e| Error::Failed(e.to_string()))
    }

    async fn cancel_availability_job(
        &self,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &zbus::Connection,
    ) -> Result<(), Error> {
        self.caller_permitted(&header, connection).await?;
        self.jobs.cancel();
        Ok(())
    }

    async fn open_setup_wizard(
        &self,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &zbus::Connection,
    ) -> Result<(), Error> {
        self.caller_permitted(&header, connection).await?;
        let ctl_bin = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(|dir| dir.join("onedrive-hydrationctl")))
            .filter(|candidate| candidate.is_file())
            .unwrap_or_else(|| std::path::PathBuf::from("onedrive-hydrationctl"));
        std::thread::spawn(move || {
            // `.status()` waits and reaps the child when the wizard window closes
            // so repeated invocations never accumulate `<defunct>` zombies.
            let _ = std::process::Command::new(ctl_bin)
                .arg("setup")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
        });
        Ok(())
    }

    #[zbus(signal, name = "DesktopChanged")]
    pub async fn desktop_changed(emitter: &SignalEmitter<'_>, state: &str) -> zbus::Result<()>;

    async fn pause(
        &self,
        seconds: u64,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &zbus::Connection,
    ) -> Result<(), Error> {
        self.caller_permitted(&header, connection).await?;
        if seconds > 86400 {
            return Err(Error::Failed("Pause is limited to 24 hours".into()));
        }
        let socket = self.socket.clone();
        let reply =
            blocking::unblock(move || control_request(&socket, &format!("pause {seconds}")))
                .await
                .map_err(|e| Error::Failed(e.to_string()))?;
        if reply.trim() == "ok" {
            self.wakeup.notify();
            Ok(())
        } else {
            Err(Error::Failed(reply))
        }
    }

    async fn retry_pending(
        &self,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &zbus::Connection,
    ) -> Result<(), Error> {
        self.caller_permitted(&header, connection).await?;
        let socket = self.socket.clone();
        let reply = blocking::unblock(move || control_request(&socket, "retry"))
            .await
            .map_err(|e| Error::Failed(e.to_string()))?;
        if reply.trim() == "ok" {
            self.wakeup.notify();
            Ok(())
        } else {
            Err(Error::Failed(reply))
        }
    }
    /// Whether the daemon's control socket currently answers. When this is
    /// false the counter properties hold their last-seen values.
    #[zbus(property)]
    fn daemon_running(&self) -> bool {
        self.state.daemon_running
    }

    /// Local changes not yet uploaded, including uploads in flight.
    #[zbus(property)]
    fn unsent(&self) -> u64 {
        self.state.unsent
    }

    /// Files excluded from backup because they are placeholders.
    #[zbus(property)]
    fn excluded(&self) -> u64 {
        self.state.excluded
    }

    /// Other mounts that expose the sync root's files without hydration.
    /// Anything above zero is a warning state.
    #[zbus(property)]
    fn exposures(&self) -> u64 {
        self.state.exposures
    }

    /// Fetches the client is serving right now — a tray's "downloading N".
    /// 0 or 1 today, since the client serves one fetch at a time.
    #[zbus(property)]
    fn downloading(&self) -> u64 {
        self.state.downloading
    }

    /// Whether a cloud delta is applying right now — the tray's "Indexing…".
    /// A separate property (and its own PropertiesChanged) from `Downloading`,
    /// so a state that only starts a pass does not flap the download count.
    #[zbus(property)]
    fn indexing(&self) -> bool {
        self.state.indexing
    }

    /// The relative paths of uploads in flight right now — the plasmoid's
    /// per-file "Uploading" list. A `str[]`, empty when nothing is being sent.
    /// A separate property (and its own PropertiesChanged) from the `Unsent`
    /// count, so a state that only gains or loses a file in flight does not
    /// flap the counter.
    #[zbus(property)]
    fn uploading(&self) -> Vec<String> {
        self.state.uploading.clone()
    }

    /// The daemon's sign-in conclusion: `"healthy"`, `"unsaved"` (signed in
    /// and syncing, but the rotated credential cannot be written to Secret
    /// Service), `"rejected"` (the service has conclusively refused the
    /// stored credential; a new enrollment is the only cure), or
    /// `"unknown"` when no running daemon has asserted one — the daemon is
    /// stopped, or predates the auth-state socket. Readers must treat
    /// values they do not recognise as `"unknown"`: the vocabulary is
    /// allowed to grow. Never rely on this while `DaemonRunning` is false;
    /// it will read `"unknown"`, and that is the point — a stopped daemon
    /// cannot distinguish a missing credential from a locked keyring, and
    /// neither can this surface.
    #[zbus(property)]
    fn credential_state(&self) -> String {
        self.credential.as_wire().to_owned()
    }

    /// Return a hydrated file to a placeholder, freeing its local bytes.
    ///
    /// `path` is relative to the sync root and goes to the daemon unchanged —
    /// the daemon's reclaim path is the only place that decides what a path
    /// means, and it already refuses escapes. Returns the number of bytes
    /// reclaimed, or one of the named errors in [`Error`].
    async fn evict(
        &self,
        path: String,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &zbus::Connection,
    ) -> Result<u64, Error> {
        self.caller_permitted(&header, connection).await?;
        if path.is_empty() || path.chars().any(|c| matches!(c, '\n' | '\r' | '\0')) {
            return Err(Error::InvalidPath(
                "eviction needs a non-empty path without newline or NUL bytes".to_owned(),
            ));
        }
        let socket = self.socket.clone();
        let command = format!("evict {path}");
        // On a worker thread because `control_request` blocks for up to ten
        // seconds, and blocking here would stall every property read and
        // signal on this connection for the duration.
        match blocking::unblock(move || control_request(&socket, &command)).await {
            Ok(reply) => match parse_evict_reply(&reply) {
                EvictReply::Reclaimed(bytes) => Ok(bytes),
                EvictReply::Kept(reason) => Err(Error::Kept(reason)),
                EvictReply::Failed(detail) => Err(Error::Failed(detail)),
            },
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                ) =>
            {
                Err(Error::DaemonUnavailable(format!(
                    "the daemon control socket did not answer: {e}"
                )))
            }
            Err(e) => Err(Error::Failed(format!("control request failed: {e}"))),
        }
    }

    /// Prepare a browser/PKCE sign-in and return the URL the caller should open.
    /// The D-Bus service never launches the browser itself.
    async fn begin_enrollment(
        &self,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &zbus::Connection,
    ) -> Result<String, Error> {
        self.caller_permitted(&header, connection).await?;
        let client_id = self.enrollment_client_id.clone().ok_or_else(|| {
            Error::EnrollmentUnavailable(
                "the state service has no client id; reinstall the generated user units".to_owned(),
            )
        })?;
        if self
            .enrollment_busy
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Err(Error::EnrollmentBusy(
                "a browser sign-in is already waiting for its redirect".to_owned(),
            ));
        }
        let enrollment = match crate::pkce::BrowserEnrollment::begin(&client_id) {
            Ok(enrollment) => enrollment,
            Err(error) => {
                self.enrollment_busy.store(false, Ordering::SeqCst);
                return Err(Error::Failed(format!(
                    "browser enrollment could not start: {error}"
                )));
            }
        };
        if let Ok(mut status) = self.enrollment_status.lock() {
            *status = "waiting".to_owned();
        }
        let url = enrollment.authorize_url().to_owned();
        let busy = Arc::clone(&self.enrollment_busy);
        let status = Arc::clone(&self.enrollment_status);
        let socket = self.socket.clone();
        std::thread::spawn(move || {
            struct BusyGuard(Arc<AtomicBool>);
            impl Drop for BusyGuard {
                fn drop(&mut self) {
                    // Release pairs with Acquire CAS in `begin_enrollment`.
                    self.0.store(false, Ordering::Release);
                }
            }
            let _guard = BusyGuard(busy);
            let config = auth_config(client_id);
            let outcome = enrollment
                .complete(|refresh| store_enrolled_credential(&config, refresh))
                .map(|_| match auth_state::notify_enrollment(&socket) {
                    Ok(()) => {}
                    Err(error)
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                        ) => {}
                    Err(error) => eprintln!(
                        "onedrive-hydration-dbus: sign-in was stored but the daemon could not \
                         be notified: {error}"
                    ),
                });
            if let Err(error) = outcome {
                eprintln!("onedrive-hydration-dbus: browser enrollment failed: {error}");
                if let Ok(mut status) = status.lock() {
                    *status = format!("error:{error}");
                }
            } else if let Ok(mut status) = status.lock() {
                *status = "complete".to_owned();
            }
        });
        Ok(url)
    }

    /// Return progress for the user-initiated enrollment. The flyout polls
    /// this only while a browser flow is active; daemon state itself remains
    /// signal-driven. Values are `idle`, `waiting`, `complete`, or
    /// `error:<safe diagnostic>`.
    async fn enrollment_status(
        &self,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &zbus::Connection,
    ) -> Result<String, Error> {
        self.caller_permitted(&header, connection).await?;
        self.enrollment_status
            .lock()
            .map(|status| status.clone())
            .map_err(|_| Error::Failed("the enrollment status lock was poisoned".to_owned()))
    }

    /// Fired once per distinct state, carrying the same values as the
    /// properties so a subscriber never needs a follow-up read. Identical
    /// consecutive states are not signalled.
    #[zbus(signal)]
    pub async fn state_changed(
        emitter: &SignalEmitter<'_>,
        daemon_running: bool,
        unsent: u64,
        excluded: u64,
        exposures: u64,
    ) -> zbus::Result<()>;

    /// Fired once per distinct `CredentialState` value, carrying it, so a
    /// subscriber never needs a follow-up read. A new signal rather than a
    /// fifth argument on `StateChanged`: existing subscribers deserialize
    /// that signal by its exact signature and would silently drop a grown
    /// one. (The Rust name differs from the wire name only because the
    /// `credential_state` property already generates a
    /// `credential_state_changed` emitter for `PropertiesChanged`.)
    #[zbus(signal, name = "CredentialStateChanged")]
    pub async fn credential_changed(emitter: &SignalEmitter<'_>, state: &str) -> zbus::Result<()>;

    /// Fired when the number of in-flight downloads changes, carrying it, so a
    /// subscriber never needs a follow-up read. A new signal rather than a
    /// fifth argument on `StateChanged`, for the same reason
    /// `CredentialStateChanged` is separate: existing subscribers deserialize
    /// `StateChanged` by its exact `(bool,u64,u64,u64)` signature and would
    /// silently drop a grown one. (The Rust name differs from the wire name
    /// because the `downloading` property already generates a
    /// `downloading_changed` emitter for `PropertiesChanged`.)
    #[zbus(signal, name = "DownloadChanged")]
    pub async fn download_changed(
        emitter: &SignalEmitter<'_>,
        downloading: u64,
    ) -> zbus::Result<()>;

    /// Whether a cloud delta is applying, `IndexingChanged`. Its own signal, not
    /// a `StateChanged` argument, for the same reason `DownloadChanged` is:
    /// existing subscribers deserialize `StateChanged` by its exact
    /// `(bool,u64,u64,u64)` signature and would silently drop a grown one. (The
    /// Rust name differs from the wire name because the `indexing` property
    /// already generates an `indexing_changed` emitter for `PropertiesChanged`.)
    #[zbus(signal, name = "IndexingChanged")]
    pub async fn index_changed(emitter: &SignalEmitter<'_>, indexing: bool) -> zbus::Result<()>;

    /// Fired when the set of in-flight uploads changes, carrying it, so a
    /// subscriber never needs a follow-up read. A new signal rather than a
    /// `StateChanged` argument, for the same reason `DownloadChanged` is:
    /// existing subscribers deserialize `StateChanged` by its exact
    /// `(bool,u64,u64,u64)` signature and would silently drop a grown one. (The
    /// Rust name differs from the wire name because the `uploading` property
    /// already generates an `uploading_changed` emitter for
    /// `PropertiesChanged`.)
    #[zbus(signal, name = "ActiveUploadsChanged")]
    pub async fn active_uploads_changed(
        emitter: &SignalEmitter<'_>,
        uploading: Vec<String>,
    ) -> zbus::Result<()>;
}

/// Push a new state into a served [`ControlSurface`]: update the properties,
/// emit `PropertiesChanged` for each one that moved, then `StateChanged`.
///
/// Callable from a plain thread — this is the bridge [`watch_daemon`]'s
/// `publish` closure is expected to be built from. The caller is responsible
/// for only passing distinct states; this function emits unconditionally.
/// Push a new credential state into a served [`ControlSurface`]: update the
/// property, emit `PropertiesChanged` for it, then `CredentialStateChanged`.
/// The bridge [`watch_credential`]'s `publish` closure is built from, the
/// way [`publish_state`] serves [`watch_daemon`]; the caller passes distinct
/// states only, and this emits unconditionally.
pub fn publish_credential(
    iface: &zbus::blocking::object_server::InterfaceRef<ControlSurface>,
    credential: CredentialState,
) -> zbus::Result<()> {
    let mut surface = iface.get_mut();
    let previous = surface.credential;
    surface.credential = credential;
    let emitter = iface.signal_emitter();
    zbus::block_on(async {
        if previous != credential {
            surface.credential_state_changed(emitter).await?;
        }
        ControlSurface::credential_changed(emitter, credential.as_wire()).await
    })
}

pub fn publish_state(
    iface: &zbus::blocking::object_server::InterfaceRef<ControlSurface>,
    state: DaemonState,
) -> zbus::Result<()> {
    let mut surface = iface.get_mut();
    let previous = surface.state.clone();
    // `uploading` is a `Vec`, not `Copy`, so the move into `surface.state`
    // would take it with it; capture the fields the async block needs first.
    let uploading = state.uploading.clone();
    let (daemon_running, unsent, excluded, exposures, downloading, indexing) = (
        state.daemon_running,
        state.unsent,
        state.excluded,
        state.exposures,
        state.downloading,
        state.indexing,
    );
    surface.state = state;
    let emitter = iface.signal_emitter();
    zbus::block_on(async {
        if previous.daemon_running != daemon_running {
            surface.daemon_running_changed(emitter).await?;
        }
        if previous.unsent != unsent {
            surface.unsent_changed(emitter).await?;
        }
        if previous.excluded != excluded {
            surface.excluded_changed(emitter).await?;
        }
        if previous.exposures != exposures {
            surface.exposures_changed(emitter).await?;
        }
        if previous.downloading != downloading {
            surface.downloading_changed(emitter).await?;
        }
        if previous.indexing != indexing {
            surface.indexing_changed(emitter).await?;
        }
        if previous.uploading != uploading {
            surface.uploading_changed(emitter).await?;
        }
        // StateChanged keeps its pinned (bool,u64,u64,u64) shape and fires once
        // per distinct state, as before — downloading is deliberately not one of
        // its arguments. It rides its own DownloadChanged instead, emitted only
        // when it actually moved, so a state that differs only in an unsent count
        // does not also flap the download signal.
        ControlSurface::state_changed(emitter, daemon_running, unsent, excluded, exposures).await?;
        if previous.downloading != downloading {
            ControlSurface::download_changed(emitter, downloading).await?;
        }
        if previous.indexing != indexing {
            ControlSurface::index_changed(emitter, indexing).await?;
        }
        if previous.uploading != uploading {
            ControlSurface::active_uploads_changed(emitter, uploading).await?;
        }
        Ok(())
    })
}

/// Publish the framework's queue and confirmed outcomes without inferring them
/// from counter changes. The legacy watch contract remains unchanged.
pub fn publish_desktop(
    iface: &zbus::blocking::object_server::InterfaceRef<ControlSurface>,
    state: String,
) -> zbus::Result<()> {
    let mut surface = iface.get_mut();
    let job = surface.jobs.snapshot();
    if surface.last_job != job {
        surface.last_job = job.clone();
        zbus::block_on(async {
            surface
                .availability_job_changed(iface.signal_emitter())
                .await?;
            ControlSurface::job_changed(iface.signal_emitter(), &job).await
        })?;
    }
    if surface.desktop_state == state {
        return Ok(());
    }
    surface.desktop_state = state.clone();
    zbus::block_on(async {
        surface
            .desktop_state_changed(iface.signal_emitter())
            .await?;
        ControlSurface::desktop_changed(iface.signal_emitter(), &state).await
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;
    use std::thread;

    #[test]
    fn state_line_updates_only_the_keys_it_names() {
        let mut state = DaemonState::default();
        assert!(apply_state_line(
            "unsent=3 excluded=10 exposures=1 downloading=1",
            &mut state
        ));
        assert_eq!(
            state,
            DaemonState {
                daemon_running: false,
                unsent: 3,
                excluded: 10,
                exposures: 1,
                downloading: 1,
                indexing: false,
                uploading: Vec::new(),
            }
        );
        // A later line may carry fewer keys; the missing ones keep their
        // values rather than resetting.
        assert!(apply_state_line("unsent=2", &mut state));
        assert_eq!(state.unsent, 2);
        assert_eq!(state.excluded, 10);
    }

    #[test]
    fn the_uploading_key_carrys_a_list_of_paths() {
        let mut state = DaemonState::default();
        // Empty value: the key is present but nothing is being sent.
        assert!(apply_state_line(
            "unsent=1 excluded=0 exposures=0 downloading=0 scanning=0 uploading=",
            &mut state
        ));
        assert!(state.uploading.is_empty());
        // One path.
        assert!(apply_state_line(
            "unsent=1 excluded=0 exposures=0 downloading=0 scanning=0 uploading=Documents/report.docx",
            &mut state
        ));
        assert_eq!(state.uploading, vec!["Documents/report.docx".to_owned()]);
        // Several paths, and the escape scheme round-trips: a space in a path
        // is `\s`, so the token splits on real spaces only.
        assert!(apply_state_line(
            "unsent=2 excluded=0 exposures=0 downloading=0 scanning=0 uploading=a\\sfile.txt b=c.txt",
            &mut state
        ));
        assert_eq!(
            state.uploading,
            vec!["a file.txt".to_owned(), "b=c.txt".to_owned()]
        );
        // A line without the key at all leaves the list untouched.
        assert!(apply_state_line("unsent=9", &mut state));
        assert_eq!(
            state.uploading,
            vec!["a file.txt".to_owned(), "b=c.txt".to_owned()]
        );
    }

    #[test]
    fn unknown_keys_and_malformed_values_are_skipped_not_fatal() {
        let mut state = DaemonState::default();
        assert!(apply_state_line(
            "unsent=1 shiny_new_field=yes conflicts=4 excluded=2 exposures=0",
            &mut state
        ));
        assert_eq!((state.unsent, state.excluded, state.exposures), (1, 2, 0));
        // A known key with an unparseable value keeps the previous value.
        assert!(apply_state_line("unsent=lots excluded=3", &mut state));
        assert_eq!((state.unsent, state.excluded), (1, 3));
    }

    #[test]
    fn the_frameworks_scanning_key_maps_to_the_indexing_flag() {
        // The framework renders the delta pass as a `<u64>` (0/1); the product's
        // Indexing is that flag, true for any non-zero, false otherwise.
        let mut state = DaemonState::default();
        assert!(!state.indexing, "default is not indexing");
        assert!(apply_state_line("scanning=1", &mut state));
        assert!(state.indexing, "scanning=1 raises indexing");
        assert!(apply_state_line("scanning=0", &mut state));
        assert!(!state.indexing, "scanning=0 clears it");
        // Carried alongside the counters on a full line, and independent of them.
        assert!(apply_state_line(
            "unsent=0 downloading=1 scanning=1",
            &mut state
        ));
        assert!(state.indexing && state.downloading == 1);
    }

    #[test]
    fn a_line_with_no_recognized_keys_is_not_a_state_line() {
        let mut state = DaemonState::default();
        assert!(!apply_state_line("unknown command: watch", &mut state));
        assert!(!apply_state_line("", &mut state));
        assert_eq!(state, DaemonState::default());
    }

    #[test]
    fn evict_replies_parse_into_the_three_outcomes() {
        assert_eq!(
            parse_evict_reply("reclaimed 4096 bytes"),
            EvictReply::Reclaimed(4096)
        );
        assert_eq!(
            parse_evict_reply("kept: OpenByAnotherProcess"),
            EvictReply::Kept("OpenByAnotherProcess".to_owned())
        );
        assert_eq!(
            parse_evict_reply("error: no such placeholder"),
            EvictReply::Failed("no such placeholder".to_owned())
        );
        assert_eq!(
            parse_evict_reply("unknown command: evict x"),
            EvictReply::Failed("unrecognized daemon reply: unknown command: evict x".to_owned())
        );
    }

    /// The full life of a watch: connect, states, daemon restart, reconnect.
    #[test]
    fn watch_publishes_distinct_states_across_a_daemon_restart() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("daemon.ctl");
        let listener = UnixListener::bind(&socket).unwrap();
        let server = thread::spawn(move || {
            // First daemon lifetime.
            let (mut conn, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(conn.try_clone().unwrap())
                .read_line(&mut line)
                .unwrap();
            assert_eq!(line, "watch\n");
            conn.write_all(b"unsent=3 excluded=10 exposures=0\n")
                .unwrap();
            // The daemon promises not to repeat itself, but the client must
            // not depend on that promise.
            conn.write_all(b"unsent=3 excluded=10 exposures=0\n")
                .unwrap();
            conn.write_all(b"unsent=2 excluded=10 exposures=0 future=9\n")
                .unwrap();
            drop(conn);
            // The daemon restarted: a fresh connection replays current state.
            let (mut conn, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(conn.try_clone().unwrap())
                .read_line(&mut line)
                .unwrap();
            assert_eq!(line, "watch\n");
            conn.write_all(b"unsent=2 excluded=10 exposures=0\n")
                .unwrap();
            conn.write_all(b"unsent=0 excluded=12 exposures=1\n")
                .unwrap();
        });

        let mut published = Vec::new();
        let mut sleeps = Vec::new();
        let mut rounds = 0;
        watch_daemon(
            &socket,
            &mut |s| published.push(s),
            &mut |d| sleeps.push(d),
            &mut || {
                rounds += 1;
                rounds <= 2
            },
        );
        server.join().unwrap();

        let s = |daemon_running, unsent, excluded, exposures| DaemonState {
            daemon_running,
            unsent,
            excluded,
            exposures,
            // None of the daemon lines above carry `downloading`, so every
            // published state keeps the default zero.
            downloading: 0,
            indexing: false,
            uploading: Vec::new(),
        };
        assert_eq!(
            published,
            [
                s(true, 3, 10, 0),  // first state line carries "running" too
                s(true, 2, 10, 0),  // duplicate suppressed, unknown key ignored
                s(false, 2, 10, 0), // daemon went away; counters keep last values
                s(true, 2, 10, 0),  // reconnected; replayed state deduplicated
                s(true, 0, 12, 1),  // fresh state
                s(false, 0, 12, 1), // gone again
            ]
        );
        // Both connections carried state lines, so both reconnect delays sit
        // at the floor.
        assert_eq!(sleeps, [RETRY_FLOOR, RETRY_FLOOR]);
    }

    /// A daemon over its watcher cap refuses by closing the adopted
    /// connection with a bare EOF and no line — from this side, a connect
    /// that succeeds and a stream that ends immediately. That must not be
    /// reported as the daemon flapping, and must not retry hot.
    #[test]
    fn a_bare_eof_refusal_publishes_nothing_and_backs_off() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("full.ctl");
        let listener = UnixListener::bind(&socket).unwrap();
        let server = thread::spawn(move || {
            for _ in 0..3 {
                let (conn, _) = listener.accept().unwrap();
                let mut line = String::new();
                BufReader::new(&conn).read_line(&mut line).unwrap();
                assert_eq!(line, "watch\n");
                // Refused: dropped without a byte written.
            }
        });

        let mut sleeps = Vec::new();
        let mut rounds = 0;
        watch_daemon(
            &socket,
            &mut |s| panic!("published {s:?} on a refused watch"),
            &mut |d| sleeps.push(d),
            &mut || {
                rounds += 1;
                rounds <= 3
            },
        );
        server.join().unwrap();
        let secs: Vec<u64> = sleeps.iter().map(Duration::as_secs).collect();
        assert_eq!(secs, [1, 2, 4]);
    }

    #[test]
    fn credential_lines_parse_by_key_and_degrade_by_value() {
        assert_eq!(
            apply_credential_line("credential=healthy"),
            Some(CredentialState::Healthy)
        );
        assert_eq!(
            apply_credential_line("credential=rejected future_key=7"),
            Some(CredentialState::Rejected)
        );
        // A recognised key with a word this build does not know: the line
        // is a state line (the connection is healthy), the state is not
        // knowable. Unknown, not an error and not a dropped connection.
        assert_eq!(
            apply_credential_line("credential=quarantined"),
            Some(CredentialState::Unknown)
        );
        // No recognised key at all: not a state line.
        assert_eq!(apply_credential_line("unknown command: watch"), None);
        assert_eq!(apply_credential_line(""), None);
    }

    /// The full life of a credential watch: connect, states, daemon
    /// restart, reconnect — and the difference from the counter watch: a
    /// disconnect publishes Unknown instead of holding the last value.
    #[test]
    fn credential_watch_publishes_distinct_states_and_forgets_on_disconnect() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("daemon.auth");
        let listener = UnixListener::bind(&socket).unwrap();
        let server = thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(conn.try_clone().unwrap())
                .read_line(&mut line)
                .unwrap();
            assert_eq!(line, "watch\n");
            conn.write_all(b"credential=healthy\n").unwrap();
            conn.write_all(b"credential=healthy\n").unwrap(); // dedup fodder
            conn.write_all(b"credential=rejected\n").unwrap();
            drop(conn);
            // The daemon restarted healthy: a fresh connection replays the
            // current state.
            let (mut conn, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(conn.try_clone().unwrap())
                .read_line(&mut line)
                .unwrap();
            assert_eq!(line, "watch\n");
            conn.write_all(b"credential=healthy\n").unwrap();
        });

        let mut published = Vec::new();
        let mut rounds = 0;
        watch_credential(
            &socket,
            &mut |s| published.push(s),
            &mut |_| {},
            &mut || {
                rounds += 1;
                rounds <= 2
            },
        );
        server.join().unwrap();

        assert_eq!(
            published,
            [
                CredentialState::Healthy,
                CredentialState::Rejected,
                CredentialState::Unknown, // the asserting daemon went away
                CredentialState::Healthy, // reconnected
                CredentialState::Unknown, // gone again
            ]
        );
    }

    /// An absent auth socket — a daemon built before the surface existed,
    /// or no daemon at all — publishes nothing, forever, at a bounded cost.
    #[test]
    fn credential_watch_stays_quiet_and_backs_off_without_a_socket() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("never-bound.auth");
        let mut sleeps = Vec::new();
        let mut rounds = 0;
        watch_credential(
            &socket,
            &mut |s| panic!("published {s:?} without a daemon"),
            &mut |d| sleeps.push(d),
            &mut || {
                rounds += 1;
                rounds <= 6
            },
        );
        let secs: Vec<u64> = sleeps.iter().map(Duration::as_secs).collect();
        assert_eq!(secs, [1, 2, 4, 8, 16, 30]);
    }

    /// No daemon: no publishes (the surface already starts as "not
    /// running"), and the retry delay doubles to the ceiling instead of
    /// spinning.
    #[test]
    fn reconnect_backoff_doubles_to_the_ceiling_and_stays_there() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("never-bound.ctl");
        let mut sleeps = Vec::new();
        let mut rounds = 0;
        watch_daemon(
            &socket,
            &mut |s| panic!("published {s:?} without a daemon"),
            &mut |d| sleeps.push(d),
            &mut || {
                rounds += 1;
                rounds <= 8
            },
        );
        let secs: Vec<u64> = sleeps.iter().map(Duration::as_secs).collect();
        assert_eq!(secs, [1, 2, 4, 8, 16, 30, 30, 30]);
    }
}
