//! The control protocol as a third party meets it: a socket, JSON-RPC lines,
//! and the gate that decides who gets past `auth`.
//!
//! The CLI suite drives the daemon through this binary, which means it only
//! ever sends well-formed requests over a Unix socket. Everything here is the
//! other half — the TCP transport and its token, and what happens to a caller
//! who is hostile, broken, or simply not authenticated. None of it is
//! reachable through the command surface, and all of it is load-bearing: on
//! the socket, connecting *is* authenticating.
//!
//! Like the rest of the e2e suite this needs a Soulfind server and skips
//! without one; `SOULSEEK_E2E_REQUIRED=1` turns that skip into a failure.

mod common;

use common::{
    BusyPeer, CLI_ENV_VARS, Soulfind, busy_peer, free_port, silent_peer,
};
use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_soulseek-rs");

/// Everything the daemon writes to stderr, in its state directory. Printed
/// when a test fails, because assertions only show the client's side.
const DAEMON_LOG: &str = "daemon.log";

/// A daemon bound to loopback TCP as well as its socket, so both transports
/// can be exercised against one session.
struct Daemon {
    child: Child,
    state: TempDir,
    port: u16,
    server: Soulfind,
}

/// The binary with a scrubbed environment: no test may see the developer's
/// real daemon, and `state` decides which one it does see.
fn cli_command(state: &Path) -> Command {
    let mut command = Command::new(BIN);
    for name in CLI_ENV_VARS {
        command.env_remove(name);
    }
    command.env("SOULSEEK_STATE_DIR", state);
    command.current_dir(std::env::temp_dir());
    command
}

impl Daemon {
    fn start() -> Option<Self> {
        Self::start_with_config(None)
    }

    /// Start against `config` in place of `--no-config`, for settings that
    /// only a config file carries.
    fn start_with_config(config: Option<&Path>) -> Option<Self> {
        Self::start_with(config, &[])
    }

    /// Start with `extra` global options ahead of the `daemon` subcommand.
    fn start_with(config: Option<&Path>, extra: &[&str]) -> Option<Self> {
        let server = Soulfind::start()?;
        let state = tempfile::tempdir().ok()?;
        let port = free_port()?;

        let mut command = cli_command(state.path());
        match config {
            Some(file) => command.arg("--config").arg(file),
            None => command.arg("--no-config"),
        };
        command.args([
            "--server",
            &server.address(),
            "--username",
            "cli_e2e_proto",
            "--password",
            "pw",
            "--listener-port",
            "0",
            "--download-dir",
            state.path().join("downloads").to_str()?,
        ]);
        command.args(extra);
        command.args([
            "-vvvv",
            "daemon",
            "--bind",
            &format!("127.0.0.1:{port}"),
            // Exercised on every boot: the limit must parse and apply
            // without disturbing anything else the suite observes.
            "--upload-slots",
            "8",
        ]);
        let log = std::fs::File::create(state.path().join(DAEMON_LOG)).ok()?;
        command.stdout(Stdio::null()).stderr(log);
        let child = command.spawn().ok()?;

        let daemon = Self {
            child,
            state,
            port,
            server,
        };
        daemon
            .wait_until_ready()
            .expect("the daemon never became ready");
        Some(daemon)
    }

    /// Ready means logged in, not merely bound: the daemon binds before it
    /// logs in, and a client that connects between the two would be asking
    /// about a session that is not there yet.
    fn wait_until_ready(&self) -> Option<()> {
        let deadline = Instant::now() + Duration::from_mins(1);
        while Instant::now() < deadline {
            if let Some(mut connection) = self.connect_tcp()
                && let Some(reply) = connection.call(&format!(
                    r#"{{"jsonrpc":"2.0","id":1,"method":"auth","params":{{"protocol":1,"token":"{}"}}}}"#,
                    self.token()
                ))
                && reply.contains("\"username\"")
            {
                return Some(());
            }
            std::thread::sleep(Duration::from_millis(250));
        }
        None
    }

    fn token(&self) -> String {
        std::fs::read_to_string(self.state.path().join("daemon.token"))
            .map(|token| token.trim().to_string())
            .unwrap_or_default()
    }

    fn socket_path(&self) -> PathBuf {
        self.state.path().join("daemon.sock")
    }

    fn connect_tcp(&self) -> Option<Connection> {
        TcpStream::connect(("127.0.0.1", self.port))
            .ok()
            .map(|stream| {
                let read = stream.try_clone().expect("a second handle");
                Connection::from_parts(Box::new(read), Box::new(stream))
            })
    }

    #[cfg(unix)]
    fn connect_socket(&self) -> Option<Connection> {
        let stream =
            std::os::unix::net::UnixStream::connect(self.socket_path()).ok()?;
        let read = stream.try_clone().expect("a second handle");
        Some(Connection::from_parts(Box::new(read), Box::new(stream)))
    }

    /// Where peers reach the daemon, as opposed to control clients. Asked of
    /// the daemon because it binds port 0, so only it knows which port it got.
    fn listener_port(&self) -> u16 {
        self.status()
            .and_then(|status| status["listen_port"].as_u64())
            .and_then(|port| u16::try_from(port).ok())
            .expect("the port the daemon listens for peers on")
    }

    fn status(&self) -> Option<serde_json::Value> {
        let mut connection = self.connect_tcp()?;
        connection.authenticate(Some(&self.token()))?;
        let reply = connection
            .call(r#"{"jsonrpc":"2.0","id":1,"method":"daemon.status"}"#)?;
        serde_json::from_str::<serde_json::Value>(&reply)
            .ok()?
            .get_mut("result")
            .map(serde_json::Value::take)
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if std::thread::panicking() {
            let log =
                std::fs::read_to_string(self.state.path().join(DAEMON_LOG))
                    .unwrap_or_else(|e| format!("unreadable: {e}"));
            eprintln!("--- daemon log of the failed test ---\n{log}");
        }
    }
}

/// One control connection, spoken to by hand.
struct Connection {
    reader: BufReader<Box<dyn std::io::Read + Send>>,
    writer: Box<dyn Write + Send>,
}

impl Connection {
    /// Boxed halves, so one type covers both transports.
    fn from_parts(
        read: Box<dyn std::io::Read + Send>,
        write: Box<dyn Write + Send>,
    ) -> Self {
        Self {
            reader: BufReader::new(read),
            writer: write,
        }
    }

    /// Send one line and read the reply, `None` if the daemon hung up first.
    ///
    /// Events share the socket with replies, so a subscribed connection can
    /// have a notification land between the request and its answer. Only a
    /// reply carries an `id`; skip everything that does not.
    fn call(&mut self, line: &str) -> Option<String> {
        self.send(line)?;
        loop {
            let reply = self.read()?;
            let is_notification =
                serde_json::from_str::<serde_json::Value>(&reply)
                    .is_ok_and(|parsed| parsed.get("id").is_none());
            if !is_notification {
                return Some(reply);
            }
        }
    }

    fn send(&mut self, line: &str) -> Option<()> {
        writeln!(self.writer, "{line}").ok()?;
        self.writer.flush().ok()
    }

    fn read(&mut self) -> Option<String> {
        let mut reply = String::new();
        match self.reader.read_line(&mut reply) {
            Ok(0) | Err(_) => None,
            Ok(_) => Some(reply),
        }
    }

    fn authenticate(&mut self, token: Option<&str>) -> Option<String> {
        let params = match token {
            Some(token) => format!(r#"{{"protocol":1,"token":"{token}"}}"#),
            None => r#"{"protocol":1}"#.to_string(),
        };
        self.call(&format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"auth","params":{params}}}"#
        ))
    }
}

macro_rules! daemon_or_skip {
    () => {
        match Daemon::start() {
            Some(daemon) => daemon,
            None => {
                common::no_server("daemon protocol e2e");
                return;
            }
        }
    };
}

#[test]
fn tcp_needs_the_token_and_the_socket_does_not() {
    let daemon = daemon_or_skip!();

    let mut anonymous = daemon.connect_tcp().expect("connect");
    let refused = anonymous.authenticate(None).expect("an answer");
    assert!(
        refused.contains("\"error\""),
        "TCP without a token must be refused: {refused}"
    );

    let mut wrong = daemon.connect_tcp().expect("connect");
    let bad = wrong
        .authenticate(Some(&"0".repeat(64)))
        .expect("an answer");
    assert!(
        bad.contains("\"error\""),
        "a wrong token must be refused: {bad}"
    );

    let mut good = daemon.connect_tcp().expect("connect");
    let accepted = good.authenticate(Some(&daemon.token())).expect("an answer");
    assert!(
        accepted.contains("\"result\"") && accepted.contains("cli_e2e_proto"),
        "the right token must be accepted: {accepted}"
    );

    #[cfg(unix)]
    {
        // The socket's permissions have already answered the question.
        let mut local = daemon.connect_socket().expect("connect");
        let reply = local.authenticate(None).expect("an answer");
        assert!(
            reply.contains("\"result\""),
            "a Unix socket needs no token: {reply}"
        );
    }
}

#[test]
fn nothing_can_be_asked_before_authenticating() {
    let daemon = daemon_or_skip!();
    let mut connection = daemon.connect_tcp().expect("connect");

    let reply = connection
        .call(r#"{"jsonrpc":"2.0","id":1,"method":"daemon.status"}"#)
        .expect("an answer");
    assert!(
        reply.contains("\"error\""),
        "a request before auth must be refused: {reply}"
    );
    assert!(
        !reply.contains("cli_e2e_proto"),
        "an unauthenticated caller must learn nothing about the session: \
         {reply}"
    );
    assert!(
        connection
            .call(r#"{"jsonrpc":"2.0","id":2,"method":"daemon.status"}"#)
            .is_none(),
        "the connection must be dropped, not left open to try again"
    );
}

#[test]
fn an_error_carries_an_id_so_a_client_can_match_it() {
    let daemon = daemon_or_skip!();
    let mut connection = daemon.connect_tcp().expect("connect");
    connection
        .authenticate(Some(&daemon.token()))
        .expect("authenticated");

    let reply = connection
        .call(r#"{"jsonrpc":"2.0","id":7,"method":"no.such.method"}"#)
        .expect("an answer");
    assert!(reply.contains("\"id\":7"), "{reply}");
    assert!(reply.contains("-32601"), "{reply}");

    // A malformed line still gets an id — null — rather than looking like a
    // notification the client should ignore.
    let malformed = connection.call("{ this is not json").expect("an answer");
    assert!(malformed.contains("\"id\":null"), "{malformed}");
    assert!(malformed.contains("-32700"), "{malformed}");
}

#[test]
fn a_notification_is_answered_with_silence() {
    let daemon = daemon_or_skip!();
    let mut connection = daemon.connect_tcp().expect("connect");
    connection
        .authenticate(Some(&daemon.token()))
        .expect("authenticated");

    // No id, so no reply — the next line read must be the answer to the
    // request that follows it, not a reply to this one.
    connection
        .send(r#"{"jsonrpc":"2.0","method":"no.such.method"}"#)
        .expect("sent");
    let reply = connection
        .call(r#"{"jsonrpc":"2.0","id":9,"method":"daemon.status"}"#)
        .expect("an answer");
    assert!(
        reply.contains("\"id\":9"),
        "a notification must not produce a reply of its own: {reply}"
    );
}

#[test]
fn an_oversized_line_cannot_make_the_daemon_allocate() {
    let daemon = daemon_or_skip!();
    let mut connection = daemon.connect_tcp().expect("connect");

    // Over the 1 MiB cap, and never terminated: an unauthenticated peer must
    // not be able to make the daemon buffer without bound.
    let flood = "x".repeat(2 * 1024 * 1024);
    let _ = connection.send(&flood);
    assert!(
        connection.read().is_none(),
        "an oversized request must end the connection"
    );

    // The daemon is still serving everyone else.
    let mut healthy = daemon.connect_tcp().expect("connect");
    let reply = healthy
        .authenticate(Some(&daemon.token()))
        .expect("an answer");
    assert!(reply.contains("\"result\""), "{reply}");
}

#[test]
fn a_silent_connection_is_closed_rather_than_held_open() {
    let daemon = daemon_or_skip!();
    let mut connection = daemon.connect_tcp().expect("connect");

    // Says nothing at all. The handshake timeout is 30s; well inside a minute.
    let deadline = Instant::now() + Duration::from_mins(1);
    let mut closed = false;
    while Instant::now() < deadline {
        if connection.read().is_none() {
            closed = true;
            break;
        }
    }
    assert!(
        closed,
        "a peer that connects and never authenticates must not hold a thread \
         forever"
    );
}

#[test]
fn discover_serves_a_contract_whose_parameters_match_what_is_accepted() {
    let daemon = daemon_or_skip!();
    let mut connection = daemon.connect_tcp().expect("connect");
    connection
        .authenticate(Some(&daemon.token()))
        .expect("authenticated");

    let reply = connection
        .call(r#"{"jsonrpc":"2.0","id":1,"method":"rpc.discover"}"#)
        .expect("an answer");
    let document: serde_json::Value =
        serde_json::from_str(&reply).expect("valid JSON");
    let methods = document["result"]["methods"]
        .as_array()
        .expect("the contract lists methods");

    // The published parameter names have to be the keys the daemon reads.
    // Published as one descriptor named `params`, a generated client would
    // send {"params":{"params":{…}}} and every call would fail -32602 — which
    // is exactly what this asserts cannot happen.
    let join = methods
        .iter()
        .find(|m| m["name"] == "room.join")
        .expect("room.join is published");
    let names: Vec<&str> = join["params"]
        .as_array()
        .expect("params is an array")
        .iter()
        .map(|p| p["name"].as_str().expect("a name"))
        .collect();
    assert_eq!(names, ["room"], "{join}");

    // And a call built from that description is accepted.
    let accepted = connection
        .call(
            r#"{"jsonrpc":"2.0","id":2,"method":"room.join","params":{"room":"cli_e2e_proto_room"}}"#,
        )
        .expect("an answer");
    assert!(
        accepted.contains("\"result\""),
        "a call shaped by the published contract must be accepted: {accepted}"
    );
}

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

fn wait_until(timeout: Duration, mut f: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    false
}

#[test]
fn the_daemon_logs_back_in_after_the_server_drops_it() {
    let mut daemon = daemon_or_skip!();
    assert!(
        daemon.status().expect("a status")["session_loss"].is_null(),
        "the daemon starts with a live session"
    );

    daemon.server.stop();
    assert!(
        wait_until(Duration::from_secs(15), || daemon
            .status()
            .is_some_and(|status| status["session_loss"] == "disconnected")),
        "the daemon never noticed the server going away"
    );

    daemon
        .server
        .restart()
        .expect("Soulfind comes back on the same port");
    assert!(
        wait_until(Duration::from_secs(45), || daemon
            .status()
            .is_some_and(|status| status["session_loss"].is_null())),
        "the daemon never logged back in once the server was reachable again"
    );
}

/// A client configured for a remote daemon reports the *daemon's* world.
///
/// This is the download-box workflow: the token lives in the client's config
/// file rather than on its command line, and it has no Soulseek account of its
/// own. Reading the token from the flag alone made the status probe fail
/// silently, and every command that names a path or a server then quietly fell
/// back to this machine's defaults — `whoami` claiming downloads land in the
/// laptop's home directory when they land on the box.
#[test]
fn a_config_driven_remote_client_reports_the_daemons_world() {
    let daemon = daemon_or_skip!();
    let config = tempfile::tempdir().expect("config directory");
    let state = tempfile::tempdir().expect("state directory");

    // A laptop that knows only where the daemon is. No username, no password,
    // no server — exactly what the documented setup produces.
    std::fs::write(
        config.path().join("config.toml"),
        format!(
            "daemon = \"127.0.0.1:{}\"\ndaemon_token = \"{}\"\n",
            daemon.port,
            daemon.token()
        ),
    )
    .expect("config file");

    let mut command = cli_command(state.path());
    command.env("SOULSEEK_CONFIG_DIR", config.path());
    command.args(["--json", "whoami"]);
    let output = command.output().expect("the binary should run");

    assert!(
        output.status.success(),
        "a client configured for a remote daemon should just work: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let record: serde_json::Value = serde_json::from_str(
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .find(|line| !line.trim().is_empty())
            .expect("one record"),
    )
    .expect("valid JSON");

    assert_eq!(
        record["user"], "cli_e2e_proto",
        "the daemon's account, not this machine's"
    );
    assert!(
        record["server"]
            .as_str()
            .is_some_and(|server| server.starts_with("127.0.0.1:")),
        "the server the daemon is connected to, not a local default: {record}"
    );
    assert!(
        record["download_dir"].as_str().is_some_and(
            |dir| dir.starts_with(std::env::temp_dir().to_str().unwrap())
        ),
        "the directory the bytes actually land in, on the daemon's host, not \
         this machine's Downloads folder: {record}"
    );
}

/// Several clients at once, all seeing the same session.
///
/// This is the promise daemon mode makes and the reason the fan-out exists:
/// the server allows one login, so the alternative to sharing is displacing.
/// Each client gets its own connection, its own event queue, and the same
/// answers.
#[test]
fn many_clients_share_one_session_and_agree_about_it() {
    let daemon = daemon_or_skip!();

    // Held open together, not one after another: the point is concurrency.
    let mut clients: Vec<Connection> = (0..8)
        .map(|_| {
            let mut connection = daemon.connect_tcp().expect("connect");
            let reply = connection
                .authenticate(Some(&daemon.token()))
                .expect("an answer");
            assert!(reply.contains("\"result\""), "client rejected: {reply}");
            connection
        })
        .collect();

    // Every one of them is told the same thing about the same session.
    let mut seen = Vec::new();
    for (i, client) in clients.iter_mut().enumerate() {
        let reply = client
            .call(&format!(
                r#"{{"jsonrpc":"2.0","id":{},"method":"daemon.status"}}"#,
                100 + i
            ))
            .unwrap_or_else(|| panic!("client {i} lost its connection"));
        let status: serde_json::Value =
            serde_json::from_str(&reply).expect("valid JSON");
        assert_eq!(
            status["id"],
            serde_json::json!(100 + i),
            "replies must not be crossed between clients: {reply}"
        );
        seen.push((
            status["result"]["username"].clone(),
            status["result"]["server"].clone(),
        ));
    }
    assert!(
        seen.windows(2).all(|pair| pair[0] == pair[1]),
        "every client should describe the same session: {seen:?}"
    );

    // And the daemon counts them all, rather than having quietly dropped some.
    let reply = clients[0]
        .call(r#"{"jsonrpc":"2.0","id":200,"method":"daemon.status"}"#)
        .expect("still connected");
    let status: serde_json::Value =
        serde_json::from_str(&reply).expect("valid JSON");
    assert_eq!(
        status["result"]["clients"],
        serde_json::json!(8),
        "all eight should still be attached: {reply}"
    );
}

/// Connecting and dropping, over and over, must not degrade the daemon.
///
/// Every command makes at least one throwaway connection while it works out
/// whether a daemon is there, so a per-connection resource that is not
/// released shows up as a daemon that works for a while and then refuses
/// everyone.
#[test]
fn rapid_connect_and_drop_does_not_wear_the_daemon_out() {
    let daemon = daemon_or_skip!();

    // Comfortably more than the connection cap, so a leak of one slot per
    // connection would have exhausted it well before the end.
    for _ in 0..200 {
        drop(daemon.connect_tcp().expect("connect"));
    }
    // Half-open ones too: authenticated, then abandoned mid-conversation.
    for _ in 0..50 {
        let mut connection = daemon.connect_tcp().expect("connect");
        connection.authenticate(Some(&daemon.token()));
        drop(connection);
    }

    // Give the daemon a moment to notice the hangups, then prove it is well.
    std::thread::sleep(Duration::from_secs(2));
    let mut connection = daemon.connect_tcp().expect("connect");
    let reply = connection
        .authenticate(Some(&daemon.token()))
        .expect("the daemon should still be answering");
    assert!(reply.contains("\"result\""), "{reply}");
    let status = connection
        .call(r#"{"jsonrpc":"2.0","id":1,"method":"daemon.status"}"#)
        .expect("an answer");
    let parsed: serde_json::Value =
        serde_json::from_str(&status).expect("valid JSON");
    assert_eq!(
        parsed["result"]["clients"],
        serde_json::json!(1),
        "abandoned connections must not still be counted: {status}"
    );
}

/// What one client does, the other sees.
///
/// Two TUIs on one daemon are two views of a single session, not two sessions
/// that happen to share a login. A search run in one appears in the other's
/// list, and a transfer queued in one appears in the other's queue — which is
/// what makes closing one window harmless.
#[test]
fn one_clients_work_shows_up_in_another() {
    let daemon = daemon_or_skip!();
    let mut first = daemon.connect_tcp().expect("connect");
    first.authenticate(Some(&daemon.token())).expect("first in");
    let mut second = daemon.connect_tcp().expect("connect");
    second
        .authenticate(Some(&daemon.token()))
        .expect("second in");

    // Nothing searched yet, so neither sees anything.
    let queries = |connection: &mut Connection, id: u32| -> Vec<String> {
        let reply = connection
            .call(&format!(
                r#"{{"jsonrpc":"2.0","id":{id},"method":"search.list"}}"#
            ))
            .expect("an answer");
        let parsed: serde_json::Value =
            serde_json::from_str(&reply).expect("valid JSON");
        parsed["result"]["searches"]
            .as_array()
            .expect("searches is an array")
            .iter()
            .filter_map(|search| search["query"].as_str().map(String::from))
            .collect()
    };
    assert!(!queries(&mut second, 1).contains(&"shared_probe".to_string()));

    // The first client searches.
    first
        .call(
            r#"{"jsonrpc":"2.0","id":2,"method":"search.start","params":{"query":"shared_probe"}}"#,
        )
        .expect("an answer");

    // The second client sees that search without having run it.
    assert!(
        queries(&mut second, 3).contains(&"shared_probe".to_string()),
        "a search in one window must appear in the other"
    );

    // And its results are the same set, because there is one search cache.
    let results = |connection: &mut Connection, id: u32| -> usize {
        let reply = connection
            .call(&format!(
                r#"{{"jsonrpc":"2.0","id":{id},"method":"search.results","params":{{"query":"shared_probe"}}}}"#
            ))
            .expect("an answer");
        let parsed: serde_json::Value =
            serde_json::from_str(&reply).expect("valid JSON");
        parsed["result"]["results"]
            .as_array()
            .expect("results is an array")
            .len()
    };
    assert_eq!(
        results(&mut first, 4),
        results(&mut second, 5),
        "both windows read one search cache"
    );
}

#[test]
fn search_results_carry_a_peers_queue_length_and_locked_files() {
    let daemon = daemon_or_skip!();
    let mut peer = busy_peer("127.0.0.1", daemon.server.port(), "busy_peer");
    let mut connection = daemon.connect_tcp().expect("tcp");
    connection
        .authenticate(Some(&daemon.token()))
        .expect("an answer");
    connection
        .call(
            r#"{"jsonrpc":"2.0","id":2,"method":"search.start","params":{"query":"busy_probe"}}"#,
        )
        .expect("an answer");
    peer.answer("busy_probe", 3);

    let mut result = serde_json::Value::Null;
    assert!(
        wait_until(Duration::from_secs(20), || {
            let reply = connection
                .call(
                    r#"{"jsonrpc":"2.0","id":3,"method":"search.results","params":{"query":"busy_probe"}}"#,
                )
                .expect("an answer");
            let parsed: serde_json::Value =
                serde_json::from_str(&reply).expect("valid JSON");
            result = parsed["result"]["results"][0].clone();
            !result.is_null()
        }),
        "the peer's reply never reached the daemon"
    );
    assert_eq!(result["username"], "busy_peer");
    assert_eq!(result["queue_length"], 3);
    assert_eq!(result["files"].as_array().map(Vec::len), Some(1));
    assert_eq!(result["files"][0]["name"], BusyPeer::OPEN_FILE);
    assert_eq!(result["locked_files"].as_array().map(Vec::len), Some(1));
    assert_eq!(result["locked_files"][0]["name"], BusyPeer::LOCKED_FILE);
    assert_eq!(result["locked_files"][0]["size"], 2000);
}

/// A client that attaches later starts from the session's state.
///
/// This is what makes a second window useful at all: it opens showing what is
/// already going on rather than a blank slate that fills only with what it
/// does itself.
#[test]
fn a_client_that_attaches_later_sees_what_is_already_there() {
    let daemon = daemon_or_skip!();

    // An early client does some work.
    let mut early = daemon.connect_tcp().expect("connect");
    early.authenticate(Some(&daemon.token())).expect("in");
    early
        .call(
            r#"{"jsonrpc":"2.0","id":1,"method":"search.start","params":{"query":"earlier_probe"}}"#,
        )
        .expect("an answer");
    early
        .call(
            r#"{"jsonrpc":"2.0","id":2,"method":"room.join","params":{"room":"cli_e2e_late_room"}}"#,
        )
        .expect("an answer");

    // A window opened afterwards is told about it.
    let mut late = daemon.connect_tcp().expect("connect");
    late.authenticate(Some(&daemon.token())).expect("in");

    let reply = late
        .call(r#"{"jsonrpc":"2.0","id":3,"method":"search.list"}"#)
        .expect("an answer");
    let parsed: serde_json::Value =
        serde_json::from_str(&reply).expect("valid JSON");
    let mut queries = parsed["result"]["searches"]
        .as_array()
        .expect("searches is an array")
        .iter()
        .filter_map(|search| search["query"].as_str());
    assert!(
        queries.any(|query| query == "earlier_probe"),
        "a window that opens later must see the searches already run: {reply}"
    );

    // The transfer queue is the session's, so both read the same one.
    for (connection, id) in [(&mut early, 4), (&mut late, 5)] {
        let reply = connection
            .call(&format!(
                r#"{{"jsonrpc":"2.0","id":{id},"method":"download.list"}}"#
            ))
            .expect("an answer");
        let parsed: serde_json::Value =
            serde_json::from_str(&reply).expect("valid JSON");
        assert!(
            parsed["result"]["downloads"].is_array(),
            "both windows read one queue: {reply}"
        );
    }
}

/// The download folder is a session setting, settable over the wire.
///
/// `download.start` deliberately refuses a per-transfer destination, so
/// `download.set_dir` is the only way a remote owner can move where bytes
/// land — and `daemon.status` has to report the move, because that status is
/// what every attached client trusts for "where did my file go".
#[test]
#[cfg(unix)]
fn the_download_folder_moves_when_asked_and_status_says_so() {
    let daemon = daemon_or_skip!();
    let mut connection = daemon.connect_socket().expect("socket");
    connection.authenticate(None).expect("an answer");

    let downloads = tempfile::tempdir().expect("downloads directory");
    let moved = downloads.path().join("deeper");
    let reply = connection
        .call(&format!(
            r#"{{"jsonrpc":"2.0","id":2,"method":"download.set_dir","params":{{"directory":{}}}}}"#,
            serde_json::json!(moved.to_str().expect("utf-8 path"))
        ))
        .expect("an answer");
    assert!(reply.contains(r#""ok":true"#), "got {reply}");
    assert!(
        moved.is_dir(),
        "the daemon creates the folder it will download into"
    );

    let status = connection
        .call(r#"{"jsonrpc":"2.0","id":3,"method":"daemon.status"}"#)
        .expect("an answer");
    let parsed: serde_json::Value =
        serde_json::from_str(&status).expect("valid JSON");
    assert_eq!(
        parsed["result"]["download_dir"],
        moved.to_str().expect("utf-8 path"),
        "status must name the folder transfers now land in: {status}"
    );

    // An empty path is refused as bad parameters, not applied as "here".
    let refused = connection
        .call(
            r#"{"jsonrpc":"2.0","id":4,"method":"download.set_dir","params":{"directory":"  "}}"#,
        )
        .expect("an answer");
    assert!(refused.contains("-32602"), "got {refused}");
}

/// `preserve_remote_dirs` keeps the sharer's folders under the download root.
///
/// The daemon resolves a destination for every `download.start`, so a client
/// that only speaks the protocol gets the same layout the CLI and TUI do.
#[test]
fn a_download_keeps_the_remote_folders_when_configured_to() {
    let config_dir = tempfile::tempdir().expect("config directory");
    let config = config_dir.path().join("config.toml");
    std::fs::write(&config, "preserve_remote_dirs = true\n").expect("config");
    let Some(daemon) = Daemon::start_with_config(Some(&config)) else {
        common::no_server("daemon protocol e2e");
        return;
    };

    let share = tempfile::tempdir().expect("share");
    let album = share.path().join("Some Album");
    std::fs::create_dir_all(&album).expect("album folder");
    let bytes: Vec<u8> = (0..4096u32).map(|i| (i % 251) as u8).collect();
    std::fs::write(album.join("track.bin"), &bytes).expect("share file");
    let root = share
        .path()
        .file_name()
        .and_then(|name| name.to_str())
        .expect("share root name");
    let _sharer = daemon.server.client(
        "cli_e2e_preserve_sharer",
        vec![share.path().display().to_string()],
    );
    common::settle();

    let mut connection = daemon.connect_tcp().expect("tcp");
    connection
        .authenticate(Some(&daemon.token()))
        .expect("an answer");
    let params = serde_json::json!({
        "username": "cli_e2e_preserve_sharer",
        "filename": format!("{root}\\Some Album\\track.bin"),
        "size": bytes.len(),
    });
    let started = connection
        .call(&format!(
            r#"{{"jsonrpc":"2.0","id":2,"method":"download.start","params":{params}}}"#
        ))
        .expect("an answer");
    assert!(!started.contains("error"), "got {started}");

    let landed = daemon
        .state
        .path()
        .join("downloads")
        .join(root)
        .join("Some Album")
        .join("track.bin");
    assert!(
        wait_until(Duration::from_secs(30), || std::fs::read(&landed)
            .is_ok_and(|got| got == bytes)),
        "the file must land under its remote folders at {}",
        landed.display()
    );
}

/// `preserve_remote_folder` keeps only the immediate parent folder under the download root.
#[test]
fn a_download_keeps_only_the_remote_folder_when_configured_to() {
    let config_dir = tempfile::tempdir().expect("config directory");
    let config = config_dir.path().join("config.toml");
    std::fs::write(&config, "preserve_remote_folder = true\n").expect("config");
    let Some(daemon) = Daemon::start_with_config(Some(&config)) else {
        common::no_server("daemon protocol e2e");
        return;
    };

    let share = tempfile::tempdir().expect("share");
    let album = share.path().join("Some Album");
    std::fs::create_dir_all(&album).expect("album folder");
    let bytes: Vec<u8> = (0..4096u32).map(|i| (i % 251) as u8).collect();
    std::fs::write(album.join("track.bin"), &bytes).expect("share file");
    let root = share
        .path()
        .file_name()
        .and_then(|name| name.to_str())
        .expect("share root name");
    let _sharer = daemon.server.client(
        "cli_e2e_folder_sharer",
        vec![share.path().display().to_string()],
    );
    common::settle();

    let mut connection = daemon.connect_tcp().expect("tcp");
    connection
        .authenticate(Some(&daemon.token()))
        .expect("an answer");
    let params = serde_json::json!({
        "username": "cli_e2e_folder_sharer",
        "filename": format!("{root}\\Some Album\\track.bin"),
        "size": bytes.len(),
    });
    let started = connection
        .call(&format!(
            r#"{{"jsonrpc":"2.0","id":2,"method":"download.start","params":{params}}}"#
        ))
        .expect("an answer");
    assert!(!started.contains("error"), "got {started}");

    let landed = daemon
        .state
        .path()
        .join("downloads")
        .join("Some Album")
        .join("track.bin");
    assert!(
        wait_until(Duration::from_secs(30), || std::fs::read(&landed)
            .is_ok_and(|got| got == bytes)),
        "the file must land under its immediate remote folder at {}",
        landed.display()
    );
}

/// A wishlist search must read as *running* to the other windows.
///
/// The daemon can only tell a running search from a finished one by the start
/// time it recorded; a wishlist search that never records one renders as
/// completed everywhere the moment it goes out.
#[test]
#[cfg(unix)]
fn a_wishlist_search_is_reported_as_just_started() {
    let daemon = daemon_or_skip!();
    let mut connection = daemon.connect_socket().expect("socket");
    connection.authenticate(None).expect("an answer");

    let sent = connection
        .call(
            r#"{"jsonrpc":"2.0","id":2,"method":"search.wishlist","params":{"query":"wishlist_probe"}}"#,
        )
        .expect("an answer");
    assert!(sent.contains(r#""ok":true"#), "got {sent}");

    let listed = connection
        .call(r#"{"jsonrpc":"2.0","id":3,"method":"search.list"}"#)
        .expect("an answer");
    let parsed: serde_json::Value =
        serde_json::from_str(&listed).expect("valid JSON");
    let age = parsed["result"]["searches"]
        .as_array()
        .expect("searches is an array")
        .iter()
        .find(|search| search["query"] == "wishlist_probe")
        .and_then(|search| search["started_secs_ago"].as_u64())
        .expect("the wishlist search is listed with an age");
    assert!(
        age < 60,
        "a search sent moments ago must read as just started, got {age}s"
    );
}

#[test]
fn a_queued_download_is_cancelled_and_listed_as_such() {
    let daemon = daemon_or_skip!();
    let _peer =
        silent_peer("127.0.0.1", daemon.server.port(), "cli_e2e_silent_peer");
    let mut connection = daemon.connect_tcp().expect("tcp");
    connection
        .authenticate(Some(&daemon.token()))
        .expect("an answer");
    let started = connection
        .call(
            r#"{"jsonrpc":"2.0","id":2,"method":"download.start","params":{"username":"cli_e2e_silent_peer","filename":"@@silent\\never.mp3","size":10}}"#,
        )
        .expect("an answer");
    assert!(!started.contains("error"), "got {started}");
    let reply = connection
        .call(
            r#"{"jsonrpc":"2.0","id":3,"method":"download.cancel","params":{"username":"cli_e2e_silent_peer","filename":"@@silent\\never.mp3"}}"#,
        )
        .expect("an answer");
    assert!(reply.contains(r#""ok":true"#), "got {reply}");
    let listed = connection
        .call(
            r#"{"jsonrpc":"2.0","id":4,"method":"download.list","params":{}}"#,
        )
        .expect("an answer");
    assert!(listed.contains(r#""state":"cancelled""#), "got {listed}");
}

/// Every attached client tracks a download until it hears how it ended, so
/// one that is removed from the queue has to be announced like any other end.
#[test]
fn removing_a_queued_download_is_announced_to_attached_clients() {
    let daemon = daemon_or_skip!();
    let _peer =
        silent_peer("127.0.0.1", daemon.server.port(), "cli_e2e_silent_peer");
    let stream = TcpStream::connect(("127.0.0.1", daemon.port)).expect("tcp");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("a read timeout");
    let mut connection = Connection::from_parts(
        Box::new(stream.try_clone().expect("a second handle")),
        Box::new(stream),
    );
    connection
        .authenticate(Some(&daemon.token()))
        .expect("an answer");
    let started = connection
        .call(
            r#"{"jsonrpc":"2.0","id":2,"method":"download.start","params":{"username":"cli_e2e_silent_peer","filename":"@@silent\\gone.mp3","size":10}}"#,
        )
        .expect("an answer");
    assert!(!started.contains("error"), "got {started}");

    connection
        .send(
            r#"{"jsonrpc":"2.0","id":3,"method":"download.remove_queued","params":{"username":"cli_e2e_silent_peer","filename":"@@silent\\gone.mp3"}}"#,
        )
        .expect("sent");
    loop {
        let line = connection
            .read()
            .expect("no cancelled event before the read timeout");
        if line.contains("event.download_status")
            && line.contains("gone.mp3")
            && line.contains(r#""state":"cancelled""#)
        {
            break;
        }
    }
}

#[test]
fn cancelling_an_unknown_download_is_answered_with_a_plain_no() {
    let daemon = daemon_or_skip!();
    let mut connection = daemon.connect_tcp().expect("tcp");
    connection
        .authenticate(Some(&daemon.token()))
        .expect("an answer");
    let reply = connection
        .call(
            r#"{"jsonrpc":"2.0","id":2,"method":"download.cancel","params":{"username":"nobody","filename":"nothing.mp3"}}"#,
        )
        .expect("an answer");
    assert!(reply.contains(r#""ok":false"#), "got {reply}");
}

/// The upload-slot limit is retunable on a live session.
#[test]
fn the_upload_slot_limit_can_be_retuned_live() {
    let daemon = daemon_or_skip!();
    let mut connection = daemon.connect_tcp().expect("tcp");
    connection
        .authenticate(Some(&daemon.token()))
        .expect("an answer");
    let reply = connection
        .call(
            r#"{"jsonrpc":"2.0","id":2,"method":"upload.slots","params":{"slots":3}}"#,
        )
        .expect("an answer");
    assert!(reply.contains(r#""ok":true"#), "got {reply}");
}

/// The uploads the daemon lists, as `(username, filename, state)`.
fn listed_uploads(
    connection: &mut Connection,
) -> Vec<(String, String, String)> {
    let reply = connection
        .call(r#"{"jsonrpc":"2.0","id":7,"method":"upload.list"}"#)
        .expect("an answer");
    let parsed: serde_json::Value = serde_json::from_str(&reply).expect("json");
    parsed["result"]["uploads"]
        .as_array()
        .expect("an uploads array")
        .iter()
        .map(|upload| {
            let field = |value: &serde_json::Value| {
                value.as_str().unwrap_or_default().to_string()
            };
            (
                field(&upload["username"]),
                field(&upload["filename"]),
                field(&upload["status"]["state"]),
            )
        })
        .collect()
}

/// A peer that asks for the same files over and over must end up with one
/// queue row per file, and a queued row must be cancellable.
///
/// Clients repeat `QueueUpload` routinely. Each repeat used to add a row:
/// after ten hours a daemon listed 8,013 of them for 2,131 distinct requests,
/// `upload.cancel` answered `ok: false` for every one, and the events they
/// generated disconnected any client that attached.
#[test]
fn a_repeated_upload_request_keeps_one_row_and_can_be_cancelled() {
    const SLOTS: usize = 8; // what `Daemon::start_with` asks for
    const FILES: usize = SLOTS + 4;
    const REPEATS: usize = 5;

    let shared = tempfile::tempdir().expect("a share root");
    let music = shared.path().join("music");
    std::fs::create_dir(&music).expect("a shared folder");
    for index in 0..FILES {
        std::fs::write(music.join(format!("{index:02}.mp3")), [0u8; 512])
            .expect("a shared file");
    }
    let Some(daemon) = Daemon::start_with(
        None,
        &["--shared-dir", music.to_str().expect("utf-8 path")],
    ) else {
        common::no_server("daemon protocol e2e");
        return;
    };

    // Online so the daemon can look the peer up, and deaf to every offer so
    // the queue stays exactly as the requests left it.
    let host = "127.0.0.1";
    let _online = silent_peer(host, daemon.server.port(), "repeater");
    let mut peer = TcpStream::connect((host, daemon.listener_port()))
        .expect("the daemon's peer listener");
    let init =
        soulseek_rs::message::server::MessageFactory::build_peer_init_message(
            "repeater",
            soulseek_rs::ConnectionType::P,
            0,
        );
    peer.write_all(&init.get_buffer()).expect("peer init");
    for _ in 0..REPEATS {
        for index in 0..FILES {
            let request = soulseek_rs::message::server::MessageFactory::build_queue_upload_message(
                &format!("music\\{index:02}.mp3"),
            );
            peer.write_all(&request.get_buffer()).expect("queue upload");
        }
    }

    let mut connection = daemon.connect_tcp().expect("tcp");
    connection
        .authenticate(Some(&daemon.token()))
        .expect("an answer");

    // The first SLOTS requests are out on offer; the rest wait.
    let waiting = FILES - SLOTS;
    let mut uploads = Vec::new();
    assert!(
        wait_until(Duration::from_secs(20), || {
            uploads = listed_uploads(&mut connection);
            uploads.len() >= waiting
        }),
        "the requests never reached the queue: {uploads:?}"
    );
    // Let any stragglers land before counting: the bug is rows appearing.
    std::thread::sleep(Duration::from_secs(1));
    uploads = listed_uploads(&mut connection);
    assert_eq!(
        uploads.len(),
        waiting,
        "{REPEATS} requests per file must leave one row per file: {uploads:?}"
    );
    assert!(uploads.iter().all(|(_, _, state)| state == "queued"));

    let (username, filename, _) = uploads.last().expect("a queued row").clone();
    let cancel = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 8,
        "method": "upload.cancel",
        "params": { "username": username, "filename": filename },
    });
    let reply = connection.call(&cancel.to_string()).expect("an answer");
    assert!(reply.contains(r#""ok":true"#), "got {reply}");

    let after = listed_uploads(&mut connection);
    assert_eq!(after.len(), waiting - 1, "the row must be gone: {after:?}");
    assert!(
        !after.iter().any(|(_, listed, _)| *listed == filename),
        "the cancelled file is still listed: {after:?}"
    );
}

const SERVED: &str = "music\\done.mp3";
const FETCHER: &str = "cli_e2e_fetcher";

/// The states the daemon lists for the upload of [`SERVED`] to [`FETCHER`].
fn served_states(connection: &mut Connection) -> Vec<String> {
    listed_uploads(connection)
        .into_iter()
        .filter(|(user, file, _)| user == FETCHER && file == SERVED)
        .map(|(_, _, state)| state)
        .collect()
}

/// A daemon that has served [`SERVED`] to [`FETCHER`] in full, with a
/// connection to it.
fn serve_one_upload() -> Option<(Daemon, Connection, TempDir)> {
    let share = tempfile::tempdir().expect("a share root");
    let music = share.path().join("music");
    std::fs::create_dir(&music).expect("a shared folder");
    let bytes = [7u8; 4096];
    std::fs::write(music.join("done.mp3"), bytes).expect("a shared file");
    let daemon = Daemon::start_with(
        None,
        &["--shared-dir", music.to_str().expect("utf-8 path")],
    )?;

    let fetcher = daemon.server.client(FETCHER, Vec::new());
    common::settle();
    let downloads = tempfile::tempdir().expect("downloads");
    let (_download, _status) = fetcher
        .download(
            SERVED.to_string(),
            "cli_e2e_proto".to_string(),
            bytes.len() as u64,
            downloads.path().display().to_string(),
        )
        .expect("start download");

    let mut connection = daemon.connect_tcp().expect("tcp");
    connection
        .authenticate(Some(&daemon.token()))
        .expect("an answer");
    assert!(
        wait_until(Duration::from_secs(30), || {
            served_states(&mut connection) == ["completed"]
        }),
        "the upload never completed"
    );
    Some((daemon, connection, share))
}

#[test]
fn a_finished_upload_is_removed_once_and_stays_gone() {
    let Some((_daemon, mut connection, _share)) = serve_one_upload() else {
        common::no_server("daemon protocol e2e");
        return;
    };

    let remove = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 8,
        "method": "upload.remove",
        "params": { "username": FETCHER, "filename": SERVED },
    })
    .to_string();
    let reply = connection.call(&remove).expect("an answer");
    assert!(reply.contains(r#""ok":true"#), "got {reply}");
    let again = connection.call(&remove).expect("an answer");
    assert!(again.contains(r#""ok":false"#), "got {again}");
    assert!(
        served_states(&mut connection).is_empty(),
        "the row must be gone"
    );
}

/// `transfer clear` is the scripted twin of the TUI's `c`, and running it
/// again with nothing left to clear is still a success.
#[test]
fn transfer_clear_forgets_a_finished_upload_on_the_daemon() {
    let Some((daemon, mut connection, _share)) = serve_one_upload() else {
        common::no_server("daemon protocol e2e");
        return;
    };
    let state = tempfile::tempdir().expect("state directory");

    for expected in [
        "finished transfers cleared: 1",
        "finished transfers cleared: 0",
    ] {
        let run = cli_command(state.path())
            .args(["--no-config", "--daemon"])
            .arg(format!("127.0.0.1:{}", daemon.port))
            .args(["--daemon-token", &daemon.token(), "transfer", "clear"])
            .output()
            .expect("the binary should run");
        let stderr = String::from_utf8_lossy(&run.stderr);
        assert_eq!(run.status.code(), Some(0), "{stderr}");
        assert!(stderr.contains(expected), "{stderr}");
        assert!(run.stdout.is_empty(), "a bulk action prints no records");
    }
    assert!(
        served_states(&mut connection).is_empty(),
        "the row must be gone"
    );
}

/// A wrong or missing token is the CLI's problem to explain, not just the
/// wire's: the user typed `--daemon-token`, so the failure has to come back
/// as a connection error rather than a hang or a fallback to local defaults.
#[test]
fn the_cli_reports_a_bad_token_as_a_connection_error() {
    let daemon = daemon_or_skip!();
    let state = tempfile::tempdir().expect("state directory");
    let run = |token: Option<&str>| {
        let mut command = cli_command(state.path());
        command.args([
            "--no-config",
            "--daemon",
            &format!("127.0.0.1:{}", daemon.port),
        ]);
        if let Some(token) = token {
            command.args(["--daemon-token", token]);
        }
        command.arg("whoami");
        command.output().expect("the binary should run")
    };

    let wrong = run(Some(&"0".repeat(64)));
    assert_eq!(
        wrong.status.code(),
        Some(3),
        "a rejected token is a connection error: {}",
        String::from_utf8_lossy(&wrong.stderr)
    );
    assert!(
        String::from_utf8_lossy(&wrong.stdout).trim().is_empty(),
        "a failing command must write nothing to stdout"
    );

    // No token at all: this state dir never ran a daemon, so there is no
    // cookie file to fall back on, and TCP without a token is a hard no.
    let missing = run(None);
    assert_eq!(
        missing.status.code(),
        Some(3),
        "TCP with no token to offer is a connection error: {}",
        String::from_utf8_lossy(&missing.stderr)
    );

    // The right token still works from the same machine state.
    let right = run(Some(&daemon.token()));
    assert_eq!(
        right.status.code(),
        Some(0),
        "the real token must keep working: {}",
        String::from_utf8_lossy(&right.stderr)
    );
}
