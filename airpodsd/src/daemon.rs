//! The long-running helper: keeps the AAP channel open, prints one JSON
//! state line per change (plus a heartbeat), and answers commands on a Unix
//! socket.

use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value, json};

use crate::audio;
use crate::ble;
use crate::bluez;
use crate::proto::{self, Device, Error, HDR, Session};
use crate::provider;
use crate::pw::Shared;
use crate::util::{self, log};

pub const HEARTBEAT: Duration = Duration::from_secs(10);
pub const DISCOVER: Duration = Duration::from_secs(4);
pub const AUDIO_POLL: Duration = Duration::from_secs(3);
/// How long to let a burst of PipeWire changes settle before re-reading.
const AUDIO_SETTLE: Duration = Duration::from_millis(50);
/// After this long without a packet, ask the AirPods for their state. A
/// channel that never answers is dead or silenced, and would otherwise keep
/// showing stale ear and battery state.
pub const PROBE_IDLE: Duration = Duration::from_secs(10);
/// How long to wait for an answer before trying harder.
pub const PROBE_WAIT: Duration = Duration::from_secs(3);
const SCHEMA: u32 = 1;
/// A case reading older than this is shown as the last known level.
pub const CASE_FRESH: Duration = Duration::from_secs(30);

pub type Finder = fn(Option<&str>) -> (Option<Device>, bool);

fn reply_error(msg: impl Into<String>) -> Value {
    json!({"ok": false, "error": msg.into()})
}

// ── Signals ───────────────────────────────────────────────────────────────────

static SIGNAL_PIPE: AtomicI32 = AtomicI32::new(-1);

extern "C" fn on_signal(_: libc::c_int) {
    let fd = SIGNAL_PIPE.load(Ordering::Relaxed);
    if fd >= 0 {
        unsafe { libc::write(fd, b"s".as_ptr() as *const libc::c_void, 1) };
    }
}

/// A non-blocking, close-on-exec pipe: (read end, write end).
pub fn pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0; 2];
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

/// Route SIGTERM/SIGINT into a pipe the loop polls, so the daemon removes its
/// socket on the way out. Returns the read end.
pub fn catch_signals() -> io::Result<OwnedFd> {
    let (rx, tx) = pipe()?;
    SIGNAL_PIPE.store(tx.as_raw_fd(), Ordering::Relaxed);
    std::mem::forget(tx); // lives as long as the process
    for sig in [libc::SIGTERM, libc::SIGINT] {
        unsafe { libc::signal(sig, on_signal as *const () as libc::sighandler_t) };
    }
    Ok(rx)
}

/// Get SIGTERM when the shell that started us dies.
pub fn die_with_parent() {
    unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) };
}

fn drain(fd: RawFd) {
    let mut buf = [0u8; 256];
    while unsafe { libc::read(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) } > 0 {}
}

// ── Daemon ────────────────────────────────────────────────────────────────────

pub struct Daemon {
    prefer: Option<String>,
    pub session: Option<Session>,
    pub status: String,
    pub error: String,
    pub bt_powered: bool,
    pub next_discover: Instant,
    backoff: Duration,
    last_emit: String,
    last_emit_at: Instant,
    pub running: bool,
    pub audio: Option<Value>,
    pub next_audio: Instant,
    /// When the last AAP packet arrived.
    last_rx: Instant,
    /// Unanswered probes since then: 1 = asked for state, 2 = repeated the
    /// handshake.
    probes: u8,
    probe_at: Instant,
    server: UnixListener,
    owner_token: String,
    graph: Shared,
    /// PipeWire thread -> loop: "the graph changed".
    wake: Option<OwnedFd>,
    signals: Option<OwnedFd>,
    pub wpctl: String,
    pub find: Finder,
    pub aliases: bluez::Aliases,
    pub out: Box<dyn Write + Send>,
    /// Shared with the broadcast scanner (ble.rs).
    pub scan: ble::Shared,
    /// Shared with the battery provider (provider.rs).
    pub battery: provider::Shared,
    /// The last case reading from the broadcasts, and which AirPods it's for.
    case_seen: Option<(ble::CaseReading, Instant)>,
    case_for: Option<String>,
}

impl Daemon {
    pub fn new(
        prefer: Option<String>,
        graph: Shared,
        wake: Option<OwnedFd>,
        signals: Option<OwnedFd>,
    ) -> io::Result<Daemon> {
        let (server, owner_token) = {
            let _lock = util::socket_lock()?;
            take_over(&util::socket_path())?
        };
        let now = Instant::now();
        Ok(Daemon {
            prefer,
            session: None,
            status: "starting".into(),
            error: String::new(),
            bt_powered: true,
            next_discover: now,
            backoff: DISCOVER,
            last_emit: String::new(),
            last_emit_at: now,
            running: true,
            audio: None,
            next_audio: now,
            last_rx: now,
            probes: 0,
            probe_at: now,
            server,
            owner_token,
            graph,
            wake,
            signals,
            wpctl: "wpctl".into(),
            find: bluez::find_airpods,
            aliases: bluez::Aliases::spawn(bluez::set_alias),
            out: Box::new(io::stdout()),
            scan: Default::default(),
            battery: Default::default(),
            case_seen: None,
            case_for: None,
        })
    }

    // Output --------------------------------------------------------------------

    pub fn state(&self) -> Value {
        let mut base = Map::new();
        base.insert("type".into(), "state".into());
        base.insert("schema".into(), SCHEMA.into());
        base.insert("status".into(), self.status.clone().into());
        base.insert("error".into(), self.error.clone().into());
        base.insert("bluetooth".into(), self.bt_powered.into());
        match &self.session {
            Some(s) => {
                base.extend(s.snapshot());
                self.merge_case(&mut base);
                base.insert("audio".into(), self.audio.clone().unwrap_or(Value::Null));
            }
            None => {
                base.insert("connected".into(), false.into());
            }
        }
        Value::Object(base)
    }

    pub fn emit(&mut self, force: bool) {
        let line = serde_json::to_string(&self.state()).expect("state is JSON");
        let now = Instant::now();
        if !force && line == self.last_emit && now - self.last_emit_at < HEARTBEAT {
            return;
        }
        self.last_emit = line;
        self.last_emit_at = now;
        let r = self
            .out
            .write_all(self.last_emit.as_bytes())
            .and_then(|_| self.out.write_all(b"\n"))
            .and_then(|_| self.out.flush());
        if r.is_err() {
            // Our reader (the shell) is gone.
            self.running = false;
        }
    }

    // Connection management -------------------------------------------------------

    pub fn drop_session(&mut self, reason: &str) {
        if let Some(s) = &mut self.session {
            s.close();
        }
        self.session = None;
        self.audio = None;
        if !reason.is_empty() {
            log!("disconnected: {reason}");
        }
        self.next_discover = Instant::now() + Duration::from_secs(1);
    }

    fn discover(&mut self) {
        let (dev, powered) = (self.find)(self.prefer.as_deref());
        self.bt_powered = powered;
        let Some(dev) = dev.filter(|_| powered) else {
            self.status = if powered { "no_device" } else { "bluetooth_off" }.into();
            self.error.clear();
            self.next_discover = Instant::now() + DISCOVER;
            return;
        };
        let mut session = Session::new(dev);
        self.status = "connecting".into();
        self.emit(false);
        if let Err(e) = session.open() {
            self.status = "error".into();
            self.error = format!("Could not open the AirPods control channel: {}", util::strerror(&e));
            log!("{}", self.error);
            self.next_discover = Instant::now() + self.backoff;
            self.backoff = (self.backoff * 2).min(Duration::from_secs(60));
            return;
        }
        log!("connected to {} {}", session.dev.name, session.dev.address);
        self.session = Some(session);
        self.status = "connected".into();
        self.error.clear();
        self.backoff = DISCOVER;
        self.next_audio = Instant::now();
        self.last_rx = Instant::now();
        self.probes = 0;
    }

    /// Tell the scanner what to look for, and pick up its latest case
    /// reading. Scan only while a bud is in the case: only then do the
    /// broadcasts carry the case battery, as on Apple's devices. Returns
    /// true when the reading changed.
    fn sync_scan(&mut self) -> bool {
        let session = self.session.as_ref().filter(|s| s.sock.is_some());
        let want = session.filter(|s| s.bud_in_case()).and_then(|s| Some((s.keys?, s.dev.address.clone())));
        let mut scan = ble::lock(&self.scan);
        if let Some(address) = session.map(|s| &s.dev.address) {
            if self.case_for.as_ref() != Some(address) {
                // Other AirPods: forget the last pair's case.
                self.case_for = Some(address.clone());
                scan.case = None;
            }
        }
        if scan.want != want {
            scan.want = want;
        }
        let changed = scan.case != self.case_seen;
        self.case_seen = scan.case;
        changed
    }

    /// Once we have given BlueZ an alias for these AirPods, keep it in step
    /// with their own name: a name given elsewhere (on an iPhone), or ours
    /// when BlueZ missed it (a failed write, or the helper quit first).
    /// Asked once per connection and name.
    fn sync_alias(&mut self) {
        let Some(s) = self.session.as_mut().filter(|s| s.sock.is_some()) else { return };
        let Some(name) = s.reported_name().map(str::to_string) else { return };
        if !s.alias_ours || s.shown_name == name || s.alias_asked.as_ref() == Some(&name) {
            return;
        }
        self.aliases.queue(&s.dev.address, &name);
        s.alias_asked = Some(name);
    }

    /// Show the connected AirPods' battery to the system.
    fn sync_battery(&self) {
        let want = self
            .session
            .as_ref()
            .filter(|s| s.sock.is_some())
            .and_then(|s| Some((s.dev.address.clone(), s.lowest_level()?)));
        provider::set(&self.battery, want);
    }

    /// Fill in the case battery from the broadcasts when the AAP report
    /// lacks it (it always does on some AirPods). A reading older than
    /// CASE_FRESH stays as the last known level.
    fn merge_case(&self, state: &mut Map<String, Value>) {
        let Some((case, at)) = self.case_seen else { return };
        // Until sync_scan has run for newly connected AirPods, the reading
        // is the last pair's.
        if self.session.as_ref().map(|s| &s.dev.address) != self.case_for.as_ref() {
            return;
        }
        let Some(Value::Object(battery)) = state.get_mut("battery") else { return };
        if battery.get("case").and_then(|c| c["available"].as_bool()) == Some(true) {
            return;
        }
        let fresh = at.elapsed() < CASE_FRESH;
        battery.insert(
            "case".into(),
            json!({"level": case.level, "charging": fresh && case.charging, "available": fresh, "last_known": !fresh}),
        );
    }

    /// When `check_alive` next has work to do.
    fn probe_due(&self) -> Instant {
        if self.probes == 0 { self.last_rx + PROBE_IDLE } else { self.probe_at + PROBE_WAIT }
    }

    /// Make sure the AirPods still answer: ask for their state after a quiet
    /// spell, repeat the handshake if they don't answer, and reconnect if
    /// that doesn't help either.
    fn check_alive(&mut self, now: Instant) {
        if self.session.is_none() || now < self.probe_due() {
            return;
        }
        // Read anything already waiting first: a slow client command can
        // hold the loop past the deadline while the answer sits unread.
        self.on_aap();
        if now < self.probe_due() {
            return;
        }
        let Some(s) = &self.session else { return };
        let sent = match self.probes {
            0 => s.ask_state(),
            1 => {
                log!("no answer from the AirPods; repeating the handshake");
                s.handshake_again()
            }
            _ => {
                self.drop_session("the AirPods stopped answering");
                self.emit(true);
                return;
            }
        };
        if let Err(e) = sent {
            self.drop_session(&util::os_error_text(&e));
            self.emit(true);
            return;
        }
        self.probes += 1;
        self.probe_at = now;
    }

    /// Re-read the audio link. Returns true when it changed.
    pub fn refresh_audio(&mut self) -> bool {
        self.next_audio = Instant::now() + AUDIO_POLL;
        let Some(s) = &self.session else { return false };
        let audio = crate::pw::lock(&self.graph).audio_link(&s.dev.address);
        let changed = audio != self.audio;
        self.audio = audio;
        changed
    }

    fn on_aap(&mut self) {
        let mut changed = false;
        let mut buf = [0u8; 4096];
        loop {
            let Some(sock) = self.session.as_ref().and_then(|s| s.sock.as_ref()) else { return };
            match sock.recv(&mut buf) {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    self.drop_session(&util::os_error_text(&e));
                    self.emit(true);
                    return;
                }
                Ok(0) => {
                    self.drop_session("channel closed");
                    self.emit(true);
                    return;
                }
                Ok(n) => {
                    // Only data packets show the channel works: a channel the
                    // AirPods have stopped serving still acks a handshake.
                    if buf[..n].starts_with(HDR) {
                        self.last_rx = Instant::now();
                        self.probes = 0;
                    }
                    changed |= self.session.as_mut().unwrap().handle(&buf[..n]);
                }
            }
        }
        if changed {
            self.emit(false);
        }
    }

    // Commands --------------------------------------------------------------------

    fn read_request(conn: &UnixStream) -> Result<(String, Vec<String>), String> {
        conn.set_read_timeout(Some(Duration::from_secs(2))).map_err(|e| util::os_error_text(&e))?;
        let mut buf = Vec::new();
        let mut reader = BufReader::new(conn).take(65536);
        reader.read_until(b'\n', &mut buf).map_err(|e| util::os_error_text(&e))?;
        let text = String::from_utf8(buf).map_err(|e| e.to_string())?;
        let text = if text.is_empty() { "{}" } else { &text };
        let req: Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
        let Some(req) = req.as_object() else { return Err("request must be a JSON object".into()) };
        let as_text = |v: &Value| match v {
            Value::String(s) => s.clone(),
            Value::Bool(true) => "True".into(),
            Value::Bool(false) => "False".into(),
            Value::Null => "None".into(),
            other => other.to_string(),
        };
        let cmd = req.get("cmd").map(as_text).unwrap_or_default();
        let args = match req.get("args") {
            None => Vec::new(),
            Some(Value::Array(a)) => a.iter().map(as_text).collect(),
            Some(_) => return Err("args must be a list".into()),
        };
        Ok((cmd, args))
    }

    fn on_client(&mut self, mut conn: UnixStream) {
        let reply = match Self::read_request(&conn) {
            Ok((cmd, args)) => self.command(&cmd, &args),
            Err(e) => reply_error(e),
        };
        let _ = conn.set_write_timeout(Some(Duration::from_secs(2)));
        let mut text = serde_json::to_string(&reply).expect("reply is JSON");
        text.push('\n');
        let _ = conn.write_all(text.as_bytes());
        drop(conn);
        if reply["ok"] == true && reply["changed"] == true {
            self.emit(false);
        }
    }

    pub fn command(&mut self, cmd: &str, args: &[String]) -> Value {
        match cmd {
            "quit" => {
                self.running = false;
                return json!({"ok": true});
            }
            "status" => return json!({"ok": true, "state": self.state()}),
            "reconnect" => {
                self.drop_session("reconnect requested");
                self.next_discover = Instant::now();
                return json!({"ok": true});
            }
            _ => {}
        }
        if self.session.is_none() {
            return reply_error("No AirPods connected");
        }
        let r = match cmd {
            "audio" => self.audio_command(args),
            "mode" => self.mode(args),
            "cycle" => self.session.as_mut().unwrap().cycle().map(|m| json!({"ok": true, "changed": true, "mode": m})),
            "set" => self.set(args),
            "rename" => self.rename(args),
            "settings" => Ok(json!({"ok": true, "settings": self.session.as_ref().unwrap().settings()})),
            _ => return reply_error(format!("unknown command '{cmd}'")),
        };
        match r {
            Ok(v) => v,
            Err(Error::Usage(msg)) => reply_error(msg),
            Err(Error::Io(e)) => {
                let text = util::os_error_text(&e);
                self.drop_session(&text);
                reply_error(format!("Lost the AirPods connection: {text}"))
            }
        }
    }

    fn mode(&mut self, args: &[String]) -> Result<Value, Error> {
        let Some(mode) = args.first() else {
            return Err(Error::Usage("usage: mode off|anc|transparency|adaptive".into()));
        };
        self.session.as_mut().unwrap().set("listening_mode", mode)?;
        Ok(json!({"ok": true, "changed": true, "mode": mode}))
    }

    fn set(&mut self, args: &[String]) -> Result<Value, Error> {
        if args.len() < 2 {
            return Err(Error::Usage("usage: set <setting> <value>".into()));
        }
        self.session.as_mut().unwrap().set(&args[0], &args[1..].join(" "))?;
        Ok(json!({"ok": true, "changed": true}))
    }

    fn rename(&mut self, args: &[String]) -> Result<Value, Error> {
        if args.is_empty() {
            return Err(Error::Usage("usage: rename <name>".into()));
        }
        let session = self.session.as_mut().unwrap();
        let name = session.rename(&args.join(" "))?;
        session.dev.name = name.clone();
        // BlueZ shows the new name too; Aliases asks it off the loop.
        proto::save_alias(&session.dev.address, &name);
        session.alias_ours = true;
        self.aliases.queue(&session.dev.address, &name);
        session.alias_asked = Some(name.clone());
        Ok(json!({"ok": true, "changed": true, "name": name}))
    }

    fn switch_profile(&self, kind: &str) -> Result<(), Error> {
        let address = &self.session.as_ref().unwrap().dev.address;
        let target = {
            let graph = crate::pw::lock(&self.graph);
            if !graph.connected {
                return Err(Error::Usage("Could not read PipeWire (is it running?)".into()));
            }
            graph.profile_target(address, kind)
        };
        let (device, index) = target.map_err(Error::Usage)?;
        audio::set_profile(&self.wpctl, device, index).map_err(Error::Usage)
    }

    fn audio_command(&mut self, args: &[String]) -> Result<Value, Error> {
        if args.is_empty() {
            let changed = self.refresh_audio();
            let Some(audio) = &self.audio else {
                return Err(Error::Usage("PipeWire has no audio device for the AirPods".into()));
            };
            return Ok(json!({"ok": true, "audio": audio, "changed": changed}));
        }
        match (args[0].as_str(), args.len()) {
            ("keep_quality", 2) => {
                let value = args[1].to_lowercase();
                if value != "on" && value != "off" {
                    return Err(Error::Usage("keep_quality takes on/off".into()));
                }
                audio::set_keep_quality(&self.wpctl, value == "on").map_err(Error::Usage)?;
                // With the switch off, WirePlumber no longer moves the AirPods
                // back from headset mode by itself, so do it now.
                if value == "on" {
                    self.refresh_audio();
                    if self.audio.as_ref().is_some_and(|a| a["profile"] == "headset") {
                        self.switch_profile("a2dp")?;
                    }
                }
            }
            ("profile", 2) => {
                if args[1] != "a2dp" && args[1] != "headset" {
                    return Err(Error::Usage("profile takes a2dp or headset".into()));
                }
                self.switch_profile(&args[1])?;
            }
            _ => return Err(Error::Usage("usage: audio [keep_quality on|off | profile a2dp|headset]".into())),
        }
        self.refresh_audio();
        Ok(json!({"ok": true, "changed": true}))
    }

    // Main loop -------------------------------------------------------------------

    /// One pass of the loop: due work, then wait up to the next deadline for
    /// a socket, the PipeWire thread or a signal.
    pub fn step(&mut self) {
        let now = Instant::now();
        if self.session.is_none() && now >= self.next_discover {
            self.discover();
            self.emit(false);
        }
        if self.session.is_some() && now >= self.next_audio && self.refresh_audio() {
            self.emit(false);
        }
        self.check_alive(now);
        if self.sync_scan() {
            self.emit(false);
        }
        self.sync_alias();
        self.sync_battery();
        if now.saturating_duration_since(self.last_emit_at) >= HEARTBEAT {
            self.emit(true); // heartbeat: lets the shell notice a dead helper
        }
        if unsafe { libc::getppid() } == 1 {
            self.running = false;
            return;
        }
        let deadline = if self.session.is_some() { self.next_audio.min(self.probe_due()) } else { self.next_discover };
        let timeout = deadline.saturating_duration_since(Instant::now()).clamp(Duration::from_millis(200), HEARTBEAT);

        let aap = self.session.as_ref().and_then(|s| s.sock.as_ref()).map(|s| s.as_raw_fd());
        let fds_in = [
            Some(self.server.as_raw_fd()),
            aap,
            self.wake.as_ref().map(|f| f.as_raw_fd()),
            self.signals.as_ref().map(|f| f.as_raw_fd()),
        ];
        let mut fds: Vec<libc::pollfd> =
            fds_in.iter().map(|fd| libc::pollfd { fd: fd.unwrap_or(-1), events: libc::POLLIN, revents: 0 }).collect();
        let n = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout.as_millis() as i32) };
        if n <= 0 {
            return;
        }
        let ready = |i: usize| fds[i].revents != 0;
        if ready(3) {
            drain(fds[3].fd);
            self.running = false;
            return;
        }
        if ready(2) {
            drain(fds[2].fd);
            let soon = Instant::now() + AUDIO_SETTLE;
            if soon < self.next_audio {
                self.next_audio = soon;
            }
        }
        if ready(0) {
            if let Ok((conn, _)) = self.server.accept() {
                let _ = conn.set_nonblocking(false);
                self.on_client(conn);
            }
        }
        if ready(1) {
            self.on_aap();
        }
    }

    pub fn run(&mut self) {
        let _ = self.server.set_nonblocking(true);
        self.emit(true);
        while self.running {
            self.step();
        }
        self.shutdown();
    }

    fn shutdown(&mut self) {
        self.drop_session("");
        // A newer daemon may have taken the path over; leave its socket alone.
        if let Ok(_lock) = util::socket_lock() {
            if fs::read_to_string(util::owner_path()).ok().as_deref() == Some(self.owner_token.as_str()) {
                let _ = fs::remove_file(util::socket_path());
                let _ = fs::remove_file(util::owner_path());
            }
        }
    }
}

/// Take over from an older daemon (e.g. one left behind by a shell reload),
/// then listen. Returns the listener and this daemon's ownership token.
fn take_over(path: &std::path::Path) -> io::Result<(UnixListener, String)> {
    if let Ok(mut c) = UnixStream::connect(path) {
        let _ = c.set_read_timeout(Some(Duration::from_secs(1)));
        let _ = c.set_write_timeout(Some(Duration::from_secs(1)));
        if c.write_all(b"{\"cmd\":\"quit\"}\n").is_ok() {
            let _ = c.read(&mut [0u8; 256]);
        }
        drop(c);
        std::thread::sleep(Duration::from_millis(500));
    }
    match fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let server = UnixListener::bind(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    // Ownership token: inode numbers can be reused after unlink, so the
    // socket is only ever removed by the daemon whose token is recorded.
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let token = format!("{}-{}", std::process::id(), nanos);
    fs::write(util::owner_path(), &token)?;
    server.set_nonblocking(true)?;
    Ok((server, token))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::tests::{ADDR, DEV_ID, add_recorder, fixture};
    use crate::l2cap::seqpacket_pair;
    use crate::proto;
    use crate::proto::tests::pods as pods_device;
    use crate::proto::tests::{pods, sent, with_state_dir};
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::sync::{Arc, Mutex};
    use std::thread;

    /// Shared buffer standing in for stdout.
    #[derive(Clone, Default)]
    struct Out(Arc<Mutex<Vec<u8>>>);
    impl Write for Out {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    impl Out {
        fn lines(&self) -> Vec<Value> {
            String::from_utf8(self.0.lock().unwrap().clone())
                .unwrap()
                .lines()
                .map(|l| serde_json::from_str(l).unwrap())
                .collect()
        }
    }

    fn no_device(_: Option<&str>) -> (Option<Device>, bool) {
        (None, true)
    }
    fn bt_off(_: Option<&str>) -> (Option<Device>, bool) {
        (None, false)
    }

    /// A fake wpctl that logs its argv and fails while `wpctl.fail` exists.
    fn fake_wpctl(dir: &Path) -> String {
        let path = dir.join("wpctl");
        let log = dir.join("wpctl.log");
        let fail = dir.join("wpctl.fail");
        fs::write(
            &path,
            format!(
                "#!/bin/sh\necho \"$*\" >> '{}'\n[ -e '{}' ] && {{ echo 'wpctl: boom' >&2; exit 1; }}\nexit 0\n",
                log.display(),
                fail.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        path.display().to_string()
    }

    fn calls(dir: &Path) -> Vec<String> {
        let log = dir.join("wpctl.log");
        let lines = fs::read_to_string(&log).unwrap_or_default().lines().map(str::to_string).collect();
        let _ = fs::remove_file(&log);
        lines
    }

    fn daemon(dir: &Path, graph: Shared) -> (Daemon, Out, OwnedFd) {
        let mut d = Daemon::new(None, graph, None, None).unwrap();
        let out = Out::default();
        d.out = Box::new(out.clone());
        d.wpctl = fake_wpctl(dir);
        d.find = no_device;
        d.aliases = bluez::Aliases::spawn(fake_alias);
        let mut s = Session::new(pods());
        let (a, b) = seqpacket_pair();
        s.sock = Some(a);
        d.session = Some(s);
        d.status = "connected".into();
        (d, out, b)
    }

    /// Names given to BlueZ by fake_alias, as (address, name).
    static ALIASES: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());

    /// Records the request; BlueZ "fails" names starting with "Fail".
    fn fake_alias(address: &str, name: &str) -> bool {
        ALIASES.lock().unwrap().push((address.into(), name.into()));
        !name.starts_with("Fail")
    }

    fn shared(g: crate::audio::Graph) -> Shared {
        Arc::new(Mutex::new(g))
    }

    fn set_graph(graph: &Shared, g: crate::audio::Graph) {
        *graph.lock().unwrap() = g;
    }

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn audio_prints_the_link_and_state_carries_it() {
        with_state_dir(|dir| {
            let graph = shared(fixture("a2dp", "aac", Some(true)));
            let (mut d, _out, _peer) = daemon(dir, graph.clone());
            let r = d.command("audio", &[]);
            assert_eq!(r["ok"], true);
            assert_eq!(r["audio"]["codec"], "aac");
            assert_eq!(r["changed"], true);
            assert_eq!(d.state()["audio"]["profile"], "a2dp");
            set_graph(&graph, fixture("headset", "msbc", Some(true)));
            assert_eq!(d.command("audio", &[])["changed"], true, "a change is reported so the daemon publishes it");
            assert_eq!(d.command("audio", &[])["changed"], false);
        });
    }

    #[test]
    fn keep_quality_commands() {
        with_state_dir(|dir| {
            let graph = shared(fixture("a2dp", "aac", Some(true)));
            let (mut d, _out, _peer) = daemon(dir, graph.clone());
            let key = audio::AUTOSWITCH_KEY;
            assert_eq!(d.command("audio", &args(&["keep_quality", "on"]))["ok"], true);
            assert_eq!(calls(dir), [format!("settings --save {key} false")], "A2DP: only saves the setting");

            set_graph(&graph, fixture("headset", "msbc", Some(true)));
            assert_eq!(d.command("audio", &args(&["keep_quality", "ON"]))["ok"], true);
            assert_eq!(calls(dir), [format!("settings --save {key} false"), format!("set-profile {DEV_ID} 1")]);

            assert_eq!(d.command("audio", &args(&["keep_quality", "off"])), json!({"ok": true, "changed": true}));
            assert_eq!(calls(dir), [format!("settings --save {key} true")], "off: no profile change");
        });
    }

    #[test]
    fn profile_commands() {
        with_state_dir(|dir| {
            let graph = shared(fixture("a2dp", "aac", Some(true)));
            let (mut d, _out, _peer) = daemon(dir, graph.clone());
            assert_eq!(d.command("audio", &args(&["profile", "headset"]))["ok"], true);
            assert_eq!(calls(dir), [format!("set-profile {DEV_ID} 4")]);
            for bad in [&["profile", "bogus"][..], &["keep_quality", "maybe"], &["volume"], &["profile"]] {
                assert_eq!(d.command("audio", &args(bad))["ok"], false, "{bad:?}");
            }
            assert!(calls(dir).is_empty());

            fs::write(dir.join("wpctl.fail"), "").unwrap();
            let r = d.command("audio", &args(&["keep_quality", "on"]));
            fs::remove_file(dir.join("wpctl.fail")).unwrap();
            assert_eq!(r, json!({"ok": false, "error": "wpctl: boom"}));
            calls(dir);

            let mut other = fixture("a2dp", "aac", Some(true));
            other
                .devices
                .get_mut(&DEV_ID)
                .unwrap()
                .props
                .insert("api.bluez5.address".into(), "AA:BB:CC:DD:EE:FF".into());
            set_graph(&graph, other);
            let r = d.command("audio", &args(&["profile", "headset"]));
            assert_eq!(r["error"], "The AirPods have no headset profile in PipeWire");
            assert_eq!(d.command("audio", &[])["error"], "PipeWire has no audio device for the AirPods");

            set_graph(&graph, crate::audio::Graph::default());
            assert_eq!(
                d.command("audio", &args(&["profile", "a2dp"]))["error"],
                "Could not read PipeWire (is it running?)"
            );
            assert!(calls(dir).is_empty());
        });
    }

    #[test]
    fn settings_commands() {
        with_state_dir(|dir| {
            let (mut d, _out, peer) = daemon(dir, shared(fixture("a2dp", "aac", Some(true))));
            assert_eq!(
                d.command("mode", &args(&["Transparency"])),
                json!({"ok": true, "changed": true, "mode": "Transparency"})
            );
            assert_eq!(
                d.command("set", &args(&["listening_cycle", "transparency", "anc"])),
                json!({"ok": true, "changed": true})
            );
            assert_eq!(d.command("cycle", &[])["mode"], "anc");
            assert_eq!(d.command("settings", &[])["settings"]["listening_mode"], "anc");
            assert_eq!(d.command("mode", &[])["error"], "usage: mode off|anc|transparency|adaptive");
            assert_eq!(d.command("set", &args(&["volume_swipe"]))["error"], "usage: set <setting> <value>");
            assert_eq!(d.command("frobnicate", &[])["error"], "unknown command 'frobnicate'");
            // The peer hangs up: the next send fails and the link is dropped.
            drop(peer);
            let r = d.command("set", &args(&["volume_swipe", "on"]));
            let err = r["error"].as_str().unwrap();
            assert!(err.starts_with("Lost the AirPods connection: [Errno "), "{err}");
            assert!(d.session.is_none() && d.audio.is_none());
            assert_eq!(d.command("mode", &args(&["anc"]))["error"], "No AirPods connected");
            assert_eq!(d.state()["connected"], false);
            assert!(d.state().get("audio").is_none());
        });
    }

    /// The names given to BlueZ once `n` have arrived (they come from a thread).
    fn aliases(n: usize) -> Vec<(String, String)> {
        let end = Instant::now() + Duration::from_secs(2);
        while ALIASES.lock().unwrap().len() < n && Instant::now() < end {
            thread::sleep(Duration::from_millis(10));
        }
        thread::sleep(Duration::from_millis(50)); // and no more
        ALIASES.lock().unwrap().clone()
    }

    #[test]
    fn rename_names_the_airpods_and_bluez() {
        with_state_dir(|dir| {
            let (mut d, _out, peer) = daemon(dir, shared(Default::default()));
            ALIASES.lock().unwrap().clear();
            let pods = |name: &str| ("74:77:86:2D:57:28".to_string(), name.to_string());
            // Never renamed here: BlueZ's name is left alone.
            d.step();
            assert!(aliases(0).is_empty());

            assert_eq!(
                d.command("rename", &args(&["Desk", "Pods"])),
                json!({"ok": true, "changed": true, "name": "Desk Pods"})
            );
            assert_eq!(sent(&peer), ["040004001a000109004465736b20506f6473"]);
            assert_eq!(proto::load_alias("74:77:86:2D:57:28").as_deref(), Some("Desk Pods"), "noted when asked");
            assert_eq!(aliases(1), [pods("Desk Pods")]);
            assert_eq!(d.state()["name"], "Desk Pods");
            assert_eq!(d.command("rename", &[])["error"], "usage: rename <name>");
            assert_eq!(d.command("rename", &args(&[&"x".repeat(33)]))["error"], "the name can be at most 32 bytes");
            d.step();
            assert_eq!(aliases(2).len(), 1, "no alias for a refused name, none twice");

            // Metadata sent before the rename doesn't bring the old name back.
            let meta = |peer: &OwnedFd, name: &str| {
                let mut p = b"\x04\x00\x04\x00\x1d\x00\x00\x00\x00\x00\x00\x00".to_vec();
                p.extend_from_slice(name.as_bytes());
                p.extend_from_slice(b"\0A3063\0");
                unsafe { libc::send(peer.as_raw_fd(), p.as_ptr() as *const libc::c_void, p.len(), 0) };
            };
            meta(&peer, "Old Pods");
            d.step();
            d.step();
            assert_eq!(d.state()["name"], "Desk Pods");
            assert_eq!(aliases(2).len(), 1);

            // Renamed on an iPhone: the next connection reports it, and BlueZ follows.
            // `shown`: the name BlueZ shows when the connection starts.
            let reconnect = |d: &mut Daemon, shown: &str| {
                let mut s = Session::new(Device { name: shown.into(), ..pods_device() });
                let (a, b) = seqpacket_pair();
                s.sock = Some(a);
                d.session = Some(s);
                b
            };
            let peer = reconnect(&mut d, "Desk Pods");
            meta(&peer, "Travel Pods");
            d.step();
            d.step();
            assert_eq!(aliases(2), [pods("Desk Pods"), pods("Travel Pods")]);
            d.step();
            assert_eq!(aliases(3).len(), 2, "once per name");

            // BlueZ already shows their name: nothing to do.
            ALIASES.lock().unwrap().clear();
            let peer = reconnect(&mut d, "Travel Pods");
            meta(&peer, "Travel Pods");
            d.step();
            d.step();
            assert!(aliases(0).is_empty());

            // BlueZ refuses: the next connection, still showing the old name, tries again.
            d.command("rename", &args(&["Fail Pods"]));
            assert_eq!(aliases(1), [pods("Fail Pods")]);
            let peer = reconnect(&mut d, "Travel Pods");
            meta(&peer, "Fail Pods");
            d.step();
            d.step();
            assert_eq!(aliases(2), [pods("Fail Pods"), pods("Fail Pods")]);
        });
    }

    #[test]
    fn a_first_rename_bluez_refused_is_repaired_on_reconnect() {
        with_state_dir(|dir| {
            let (mut d, _out, _peer) = daemon(dir, shared(Default::default()));
            ALIASES.lock().unwrap().clear();
            let pods = |name: &str| ("74:77:86:2D:57:28".to_string(), name.to_string());
            assert_eq!(proto::load_alias("74:77:86:2D:57:28"), None, "never renamed here");
            d.command("rename", &args(&["Fail Desk"]));
            assert_eq!(aliases(1), [pods("Fail Desk")]);
            // BlueZ still shows the old name when they reconnect.
            let mut s = Session::new(Device { name: "Pods".into(), ..pods_device() });
            let (a, peer) = seqpacket_pair();
            s.sock = Some(a);
            d.session = Some(s);
            let mut p = b"\x04\x00\x04\x00\x1d\x00\x00\x00\x00\x00\x00\x00".to_vec();
            p.extend_from_slice(b"Fail Desk\0A3063\0");
            unsafe { libc::send(peer.as_raw_fd(), p.as_ptr() as *const libc::c_void, p.len(), 0) };
            d.step();
            d.step();
            assert_eq!(aliases(2), [pods("Fail Desk"), pods("Fail Desk")]);
        });
    }

    #[test]
    fn renames_reach_bluez_in_order() {
        with_state_dir(|dir| {
            let (mut d, _out, _peer) = daemon(dir, shared(Default::default()));
            ALIASES.lock().unwrap().clear();
            for name in ["One", "Two", "Three"] {
                d.command("rename", &args(&[name]));
            }
            let got = aliases(3);
            assert_eq!(got.last().unwrap().1, "Three", "the newest name wins: {got:?}");
            assert_eq!(proto::load_alias("74:77:86:2D:57:28").as_deref(), Some("Three"));
        });
    }

    #[test]
    fn loop_publishes_pipewire_changes_and_packets() {
        with_state_dir(|dir| {
            let graph = shared(fixture("a2dp", "aac", Some(true)));
            let (mut d, out, peer) = daemon(dir, graph.clone());
            let (wake_rx, wake_tx) = pipe().unwrap();
            d.wake = Some(wake_rx);
            d.emit(true);
            d.step();
            assert_eq!(out.lines().last().unwrap()["audio"]["codec"], "aac");

            // WirePlumber switched because an app records: the PipeWire thread pokes.
            let mut g = fixture("headset", "lc3_a127", Some(true));
            add_recorder(&mut g, "Helium", "running");
            set_graph(&graph, g);
            let start = Instant::now();
            unsafe { libc::write(wake_tx.as_raw_fd(), b"x".as_ptr() as *const libc::c_void, 1) };
            while out.lines().last().unwrap()["audio"]["codec"] != "lc3_a127" {
                assert!(start.elapsed() < Duration::from_secs(1), "published within a second, not a poll interval");
                d.step();
            }
            assert_eq!(out.lines().last().unwrap()["audio"]["recording"][0]["app"], "Helium");

            // An AAP packet from the AirPods.
            let pkt = b"\x04\x00\x04\x00\x09\x00\x0d\x02\x00\x00\x00";
            unsafe { libc::send(peer.as_raw_fd(), pkt.as_ptr() as *const libc::c_void, pkt.len(), 0) };
            d.step();
            assert_eq!(out.lines().last().unwrap()["settings"]["listening_mode"], "anc");

            // The AirPods go away.
            drop(peer);
            d.step();
            let last = out.lines().last().unwrap().clone();
            assert_eq!((last["connected"].as_bool(), last.get("audio")), (Some(false), None));
            assert!(d.session.is_none());
        });
    }

    #[test]
    fn quiet_airpods_are_asked_and_silent_ones_reconnected() {
        with_state_dir(|dir| {
            let (mut d, out, peer) = daemon(dir, shared(Default::default()));
            let ago = |t: Duration| Instant::now().checked_sub(t).unwrap();
            let notifications = "040004000f00ffffffff";

            // A quiet channel gets asked for its state, and answering resets the count.
            d.step();
            assert!(sent(&peer).is_empty(), "no probe while packets are recent");
            d.last_rx = ago(PROBE_IDLE);
            d.step();
            assert_eq!(sent(&peer), [notifications]);
            let ear = b"\x04\x00\x04\x00\x06\x00\x00\x01";
            unsafe { libc::send(peer.as_raw_fd(), ear.as_ptr() as *const libc::c_void, ear.len(), 0) };
            d.probe_at = Instant::now(); // the answer came within PROBE_WAIT
            d.step();
            assert_eq!(d.probes, 0);

            // A silenced channel: ask, then repeat the handshake, then reconnect.
            d.last_rx = ago(PROBE_IDLE);
            d.step();
            assert_eq!(sent(&peer), [notifications]);
            d.probe_at = ago(PROBE_WAIT);
            d.step();
            assert_eq!(
                sent(&peer),
                ["00000400010002000000000000000000", "040004004d00d70000000000000000", notifications]
            );
            assert!(d.session.is_some());
            // A handshake ack alone doesn't count as an answer.
            let ack = b"\x01\x00\x04\x00\x00\x00";
            unsafe { libc::send(peer.as_raw_fd(), ack.as_ptr() as *const libc::c_void, ack.len(), 0) };
            d.probe_at = Instant::now();
            d.step();
            assert!(d.session.is_some());
            assert_eq!(d.probes, 2);
            d.probe_at = ago(PROBE_WAIT);
            d.step();
            assert!(d.session.is_none());
            assert_eq!(out.lines().last().unwrap()["connected"], false);
        });
    }

    #[test]
    fn an_answer_waiting_past_the_deadline_still_counts() {
        with_state_dir(|dir| {
            let (mut d, _out, peer) = daemon(dir, shared(Default::default()));
            // Asked for state; the answer arrived, but the loop was busy until
            // after the deadline.
            d.probes = 1;
            d.probe_at = Instant::now().checked_sub(PROBE_WAIT).unwrap();
            let ear = b"\x04\x00\x04\x00\x06\x00\x00\x01";
            unsafe { libc::send(peer.as_raw_fd(), ear.as_ptr() as *const libc::c_void, ear.len(), 0) };
            d.check_alive(Instant::now());
            assert_eq!(d.probes, 0);
            assert!(sent(&peer).is_empty(), "no handshake repeated");
            assert!(d.session.is_some());
        });
    }

    #[test]
    fn case_battery_comes_from_the_broadcasts_while_a_bud_is_in_the_case() {
        with_state_dir(|dir| {
            let (mut d, out, peer) = daemon(dir, shared(Default::default()));
            d.session.as_mut().unwrap().keys = Some(ble::tests::KEYS);
            let send = |hex: &str| {
                let p: Vec<u8> =
                    (0..hex.len()).step_by(2).map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap()).collect();
                unsafe { libc::send(peer.as_raw_fd(), p.as_ptr() as *const libc::c_void, p.len(), 0) };
            };
            // Right 90%, left 78%, case unknown to AAP; both buds in ears.
            send("040004000400030201 5a0201 04014e0201 0801ff0401".replace(' ', "").as_str());
            send("04000400060000 00".replace(' ', "").as_str());
            d.step();
            d.sync_scan(); // the loop does this at the start of the next step
            assert_eq!(ble::lock(&d.scan).want, None, "no bud in the case: no scan");

            // The right bud goes into the case.
            send("04000400060002 00".replace(' ', "").as_str());
            d.step();
            d.sync_scan();
            assert_eq!(ble::lock(&d.scan).want, Some((ble::tests::KEYS, "74:77:86:2D:57:28".into())));

            // The scanner reads the case: 54%, charging.
            ble::lock(&d.scan).case = Some((ble::CaseReading { level: 54, charging: true }, Instant::now()));
            d.step();
            let case = out.lines().last().unwrap()["battery"]["case"].clone();
            assert_eq!(case, json!({"level": 54, "charging": true, "available": true, "last_known": false}));

            // No broadcasts for a while: keep the level as the last known one.
            ble::lock(&d.scan).case =
                Some((ble::CaseReading { level: 54, charging: true }, Instant::now().checked_sub(CASE_FRESH).unwrap()));
            d.step();
            let case = out.lines().last().unwrap()["battery"]["case"].clone();
            assert_eq!(case, json!({"level": 54, "charging": false, "available": false, "last_known": true}));

            // Other AirPods connect: they don't get the last pair's reading.
            let pair = std::mem::replace(&mut d.session.as_mut().unwrap().dev.address, "11:22:33:44:55:66".into());
            assert_eq!(d.state()["battery"]["case"], json!({"level": null, "charging": false, "available": false}));
            d.session.as_mut().unwrap().dev.address = pair;

            // When AAP reports the case itself, that wins.
            send("040004000400030201 5a0201 04014e0201 0801400201".replace(' ', "").as_str());
            d.step();
            assert_eq!(out.lines().last().unwrap()["battery"]["case"]["level"], 64);

            // Back in the ear: stop scanning.
            send("04000400060000 00".replace(' ', "").as_str());
            d.step();
            d.sync_scan();
            assert_eq!(ble::lock(&d.scan).want, None);
        });
    }

    #[test]
    fn the_system_gets_the_lowest_bud_level() {
        with_state_dir(|dir| {
            let (mut d, _out, peer) = daemon(dir, shared(Default::default()));
            d.step();
            assert_eq!(*d.battery.lock().unwrap(), None, "no battery report yet");
            // Right 90%, left 78%, case 64%.
            let p: Vec<u8> = (0..44)
                .step_by(2)
                .map(|i| {
                    u8::from_str_radix(
                        &"040004000400030201 5a0201 04014e0201 0801400201".replace(' ', "")[i..i + 2],
                        16,
                    )
                    .unwrap()
                })
                .collect();
            unsafe { libc::send(peer.as_raw_fd(), p.as_ptr() as *const libc::c_void, p.len(), 0) };
            d.step();
            d.step();
            assert_eq!(*d.battery.lock().unwrap(), Some(("74:77:86:2D:57:28".to_string(), 78)));
            d.drop_session("gone");
            d.step();
            assert_eq!(*d.battery.lock().unwrap(), None, "disconnected: nothing to show");
        });
    }

    #[test]
    fn discovery_statuses() {
        with_state_dir(|_| {
            let mut d = Daemon::new(None, shared(Default::default()), None, None).unwrap();
            let out = Out::default();
            d.out = Box::new(out.clone());
            d.find = bt_off;
            d.step();
            assert_eq!(out.lines().last().unwrap()["status"], "bluetooth_off");
            assert_eq!(out.lines().last().unwrap()["bluetooth"], false);
            d.find = no_device;
            d.next_discover = Instant::now();
            d.step();
            let last = out.lines().last().unwrap().clone();
            assert_eq!(
                last,
                json!({"type": "state", "schema": 1, "status": "no_device", "error": "", "bluetooth": true, "connected": false})
            );
        });
    }

    #[test]
    fn socket_round_trip_and_takeover() {
        with_state_dir(|_| {
            let mut old = Daemon::new(None, shared(Default::default()), None, None).unwrap();
            old.find = no_device;
            old.out = Box::new(Out::default());
            let path = util::socket_path();
            assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
            let handle = std::thread::spawn(move || {
                old.run();
                old
            });
            // A client command over the socket.
            let mut c = UnixStream::connect(&path).unwrap();
            c.write_all(b"{\"cmd\": \"status\", \"args\": []}\n").unwrap();
            let mut reply = String::new();
            BufReader::new(&c).read_line(&mut reply).unwrap();
            let reply: Value = serde_json::from_str(&reply).unwrap();
            assert_eq!(reply["ok"], true);
            assert_eq!(reply["state"]["type"], "state");
            // A new daemon asks the old one to quit and takes the path over.
            let new = Daemon::new(None, shared(Default::default()), None, None).unwrap();
            let old = handle.join().unwrap();
            assert!(!old.running);
            assert!(path.exists(), "the old daemon left the new daemon's socket alone");
            assert_eq!(fs::read_to_string(util::owner_path()).unwrap(), new.owner_token);
            let mut new = new;
            new.running = false;
            new.run();
            assert!(!path.exists(), "the owner removes its socket on exit");
        });
    }

    #[test]
    fn bad_requests_get_errors() {
        with_state_dir(|dir| {
            let (mut d, _out, _peer) = daemon(dir, shared(Default::default()));
            for (req, want) in [
                ("[1]\n", "request must be a JSON object"),
                ("{\"cmd\": \"set\", \"args\": \"x\"}\n", "args must be a list"),
            ] {
                let (mut a, b) = UnixStream::pair().unwrap();
                a.write_all(req.as_bytes()).unwrap();
                d.on_client(b);
                let mut reply = String::new();
                BufReader::new(&a).read_line(&mut reply).unwrap();
                assert_eq!(serde_json::from_str::<Value>(&reply).unwrap(), json!({"ok": false, "error": want}));
            }
            let (mut a, b) = UnixStream::pair().unwrap();
            a.write_all(b"not json\n").unwrap();
            d.on_client(b);
            let mut reply = String::new();
            BufReader::new(&a).read_line(&mut reply).unwrap();
            assert_eq!(serde_json::from_str::<Value>(&reply).unwrap()["ok"], false);
            assert_eq!(ADDR, pods().address);
        });
    }
}
