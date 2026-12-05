use super::*;

fn code_of(message: &Message) -> u32 {
    u32::from_le_bytes(message.get_data()[0..4].try_into().unwrap())
}

#[test]
fn a_timed_out_connect_parks_the_actor_in_disconnected() {
    let mut actor = parked_actor(1);
    actor.connection_state = ConnectionState::Connecting {
        since: Instant::now().checked_sub(Duration::from_secs(21)).unwrap(),
    };

    actor.tick();

    assert!(
        matches!(actor.connection_state, ConnectionState::Disconnected),
        "a timed-out connect must leave Connecting"
    );
}

#[cfg(unix)]
#[test]
fn the_server_socket_keeps_itself_alive() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mut actor = parked_actor(listener.local_addr().unwrap().port());

    assert!(actor.initiate_connection());

    assert!(
        crate::utils::keepalive::keepalive_enabled(
            actor.stream.as_ref().unwrap()
        ),
        "an idle NAT mapping must be kept alive and a dead path noticed"
    );
}

fn parked_actor(port: u16) -> ServerActor {
    parked_actor_with_client(port).0
}

fn parked_actor_with_client(
    port: u16,
) -> (ServerActor, std::sync::mpsc::Receiver<ClientOperation>) {
    let (tx, rx) = std::sync::mpsc::channel();
    let actor = ServerActor::new(
        PeerAddress::new("127.0.0.1".to_string(), port),
        tx,
        0,
        false,
        0,
        0,
    );
    (actor, rx)
}

#[test]
fn dropping_the_connection_forgets_the_dispatcher_and_an_acceptance() {
    let mut actor = parked_actor(1);
    actor.initialize_dispatcher();
    actor.connection_state = ConnectionState::Connected;
    actor.handle_login_status(true);

    actor.disconnect_with_error();

    assert_eq!(actor.session.loss(), Some(SessionLoss::Disconnected));
    assert!(
        actor.dispatcher_sender.is_none(),
        "a login queued now must wait in the buffer, not in a channel \
         the next connection replaces"
    );
    assert_eq!(
        actor.context.read().unwrap().logged_in,
        None,
        "a login accepted on a line that then dropped must not report \
         success"
    );
}

#[test]
fn disconnect_clears_a_partial_frame_so_the_next_session_reframes_clean() {
    use std::io::Write;

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let client = TcpStream::connect(addr).unwrap();
    let (mut server_side, _) = listener.accept().unwrap();
    let partial_frame = [10u8, 0, 0, 0, 1, 2, 3];
    server_side.write_all(&partial_frame).unwrap();
    server_side.flush().unwrap();
    client.set_nonblocking(true).unwrap();

    let mut actor = parked_actor(addr.port());
    actor.stream = Some(client);
    actor.connection_state = ConnectionState::Connected;
    for _ in 0..50 {
        actor.process_read();
        if actor.reader.buffer_len() > 0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        actor.reader.buffer_len() > 0,
        "an incomplete frame should be waiting for its rest"
    );

    actor.disconnect();

    assert_eq!(
        actor.reader.buffer_len(),
        0,
        "a stale partial frame carried across a reconnect reads the next \
         session's bytes as a length prefix and wedges recovery"
    );
}

#[test]
fn a_login_on_a_parked_actor_dials_again_and_queues_the_login() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mut actor = parked_actor(listener.local_addr().unwrap().port());
    actor.session.record(SessionLoss::Disconnected);
    let (response, _verdict) = std::sync::mpsc::channel();

    actor.handle_login(
        "u".into(),
        "p".into(),
        ClientVersion::default(),
        response,
    );

    assert!(
        matches!(actor.connection_state, ConnectionState::Connecting { .. }),
        "a parked actor must dial again on login"
    );
    assert_eq!(
        actor.queued_messages.len(),
        1,
        "the login waits for the connection to come up"
    );
}

#[test]
fn a_parked_actor_handles_login_rather_than_queueing_it() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mut actor = parked_actor(listener.local_addr().unwrap().port());
    actor.session.record(SessionLoss::Disconnected);
    let (response, _verdict) = std::sync::mpsc::channel();

    actor.handle_message(ServerMessage::Login {
        username: "u".into(),
        password: "p".into(),
        version: ClientVersion::default(),
        response,
    });

    assert!(
        matches!(actor.connection_state, ConnectionState::Connecting { .. }),
        "a parked actor must act on a login, not park it in the queue"
    );
    assert!(
        actor
            .queued_messages
            .iter()
            .all(|m| !matches!(m, ServerMessage::Login { .. })),
        "the login must not be sitting unhandled in the queue"
    );
}

#[test]
fn work_sent_while_offline_is_dropped_so_the_login_goes_first() {
    use std::io::Read;

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mut actor = parked_actor(listener.local_addr().unwrap().port());

    actor.handle_message(ServerMessage::GetPeerAddress("someone".into()));
    assert!(
        actor.queued_messages.is_empty(),
        "nothing is coming to send this"
    );

    let (response, _verdict) = std::sync::mpsc::channel();
    actor.handle_login(
        "u".into(),
        "p".into(),
        ClientVersion::default(),
        response,
    );
    let (mut server_side, _) = listener.accept().unwrap();
    actor.tick();

    server_side
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut frame = [0u8; 8];
    server_side.read_exact(&mut frame).unwrap();
    assert_eq!(
        u32::from_le_bytes(frame[4..8].try_into().unwrap()),
        1,
        "the first thing a new connection carries is the login"
    );
    actor.on_stop();
}

#[test]
fn a_login_with_nobody_listening_is_refused_at_once() {
    let mut actor = parked_actor(1);
    let (response, verdict) = std::sync::mpsc::channel();

    actor.handle_login(
        "u".into(),
        "p".into(),
        ClientVersion::default(),
        response,
    );

    assert!(
        matches!(
            verdict.recv_timeout(Duration::from_secs(5)),
            Ok(Err(SoulseekRs::NotConnected))
        ),
        "a refused dial must not make the caller wait out the verdict \
         timeout"
    );
}

/// What a waiting login is told, with the actor ticking so it reads what
/// the far end sent.
fn verdict_while_ticking(
    actor: &mut ServerActor,
    verdict: &std::sync::mpsc::Receiver<Result<bool, SoulseekRs>>,
) -> Option<Result<bool, SoulseekRs>> {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        actor.tick();
        match verdict.recv_timeout(Duration::from_millis(10)) {
            Ok(answer) => return Some(answer),
            Err(_) if Instant::now() < deadline => {}
            Err(_) => return None,
        }
    }
}

#[test]
fn a_login_whose_connection_drops_before_the_verdict_is_answered_at_once() {
    use std::io::Read;

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mut actor = parked_actor(listener.local_addr().unwrap().port());
    let (response, verdict) = std::sync::mpsc::channel();
    actor.handle_login(
        "u".into(),
        "p".into(),
        ClientVersion::default(),
        response,
    );
    let (mut server_side, _) = listener.accept().unwrap();
    actor.tick();
    server_side
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut login = [0u8; 8];
    server_side.read_exact(&mut login).unwrap();
    drop(server_side);

    let answer = verdict_while_ticking(&mut actor, &verdict);
    assert!(
        matches!(answer, Some(Err(SoulseekRs::NotConnected))),
        "a login the connection died under must not wait out the verdict \
         timeout, got {answer:?}"
    );
}

#[test]
fn a_login_the_server_refuses_and_hangs_up_on_is_answered_with_the_refusal() {
    use std::io::{Read, Write};

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mut actor = parked_actor(listener.local_addr().unwrap().port());
    let (response, verdict) = std::sync::mpsc::channel();
    actor.handle_login(
        "u".into(),
        "p".into(),
        ClientVersion::default(),
        response,
    );
    let (mut server_side, _) = listener.accept().unwrap();
    actor.tick();
    server_side
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut length = [0u8; 4];
    server_side.read_exact(&mut length).unwrap();
    let mut login = vec![0u8; u32::from_le_bytes(length) as usize];
    server_side.read_exact(&mut login).unwrap();

    let refusal = Message::new()
        .write_int32(1)
        .write_bool(false)
        .write_string("INVALIDPASS")
        .get_buffer();
    server_side.write_all(&refusal).unwrap();
    drop(server_side);

    let answer = verdict_while_ticking(&mut actor, &verdict);
    assert!(
        matches!(
            &answer,
            Some(Err(SoulseekRs::LoginRejected { reason, .. }))
                if reason == "INVALIDPASS"
        ),
        "the caller must hear the server's reason, got {answer:?}"
    );
}

#[test]
fn a_cancelled_actor_never_writes_the_login_it_queued() {
    use std::io::Read;

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let client = TcpStream::connect(addr).unwrap();
    let (mut server_side, _) = listener.accept().unwrap();
    client.set_nonblocking(true).unwrap();

    let cancel = CancelHandle::new();
    let mut actor = parked_actor(addr.port());
    actor.set_cancel(cancel.clone());
    actor.stream = Some(client);
    actor.connection_state = ConnectionState::Connecting {
        since: Instant::now(),
    };
    let (response, _verdict) = std::sync::mpsc::channel();
    actor.handle_login(
        "u".into(),
        "p".into(),
        ClientVersion::default(),
        response,
    );
    assert_eq!(actor.queued_messages.len(), 1);

    cancel.cancel();
    actor.tick();
    assert!(matches!(actor.connection_state, ConnectionState::Connected));
    actor.on_stop();

    server_side
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut written = Vec::new();
    assert_eq!(server_side.read_to_end(&mut written).unwrap(), 0);
}

// The server accepts the login and the connection dies under the
// announcements that follow.
#[test]
fn a_failed_post_login_write_keeps_the_session_lost_and_never_reports_success()
{
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let stream = TcpStream::connect(addr).unwrap();
    let (_server_side, _) = listener.accept().unwrap();
    stream.shutdown(std::net::Shutdown::Write).unwrap();

    let (mut actor, client) = parked_actor_with_client(addr.port());
    actor.stream = Some(stream);
    actor.connection_state = ConnectionState::Connected;

    actor.handle_message(ServerMessage::LoginStatus(true));

    assert_eq!(
        (
            actor.session.loss(),
            actor.context.read().unwrap().logged_in
        ),
        (Some(SessionLoss::Disconnected), None),
        "a failed announcement must preserve the loss and leave login unfinished"
    );
    assert!(
        client.try_recv().is_err(),
        "a failed login must not announce an established session"
    );
}

#[test]
fn a_successful_login_marks_the_session_live_again() {
    let mut actor = parked_actor(1);
    actor.session.record(SessionLoss::Disconnected);

    actor.handle_login_status(true);

    assert_eq!(actor.session.loss(), None);
}

// A new session starts without a parent: the leaf drops whatever tree it
// hung from and announces its parentless stance from there.
#[test]
fn a_successful_login_resets_the_distributed_leaf() {
    let (mut actor, client) = parked_actor_with_client(1);

    actor.handle_login_status(true);

    assert!(matches!(
        client.try_recv(),
        Ok(ClientOperation::ResetDistributed)
    ));
    // A new session also has to be told what only the session held: our
    // interests, which the server forgets when the old one ended.
    assert!(matches!(
        client.try_recv(),
        Ok(ClientOperation::SessionEstablished)
    ));
    actor.handle_login_status(false);
    assert!(client.try_recv().is_err(), "a failed login resets nothing");
}

#[test]
fn share_counts_changed_while_offline_are_what_the_next_login_announces() {
    use std::io::Read;

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let mut actor = parked_actor(addr.port());
    actor.handle_message(ServerMessage::SharedCounts {
        folders: 2,
        files: 5,
    });

    actor.stream = Some(TcpStream::connect(addr).unwrap());
    let (mut server_side, _) = listener.accept().unwrap();
    actor.connection_state = ConnectionState::Connected;
    actor.handle_login_status(true);

    server_side
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut frame = [0u8; 16];
    server_side.read_exact(&mut frame).unwrap();
    let field =
        |at: usize| u32::from_le_bytes(frame[at..at + 4].try_into().unwrap());
    assert_eq!(
        (field(4), field(8), field(12)),
        (35, 2, 5),
        "the first announcement is SharedFoldersFiles with the new counts"
    );
}

#[test]
fn post_login_messages_carry_counts_and_conditional_wait_port() {
    let messages = post_login_messages(true, 4321, 3, 7);
    let codes: Vec<u32> = messages.iter().map(code_of).collect();
    // SharedFolders; SetStatus; SetWaitPort.
    assert_eq!(codes, vec![35, 28, 2]);

    // The SharedFolders message (code 35) carries the real counts.
    let shared = messages[0].get_data();
    assert_eq!(u32::from_le_bytes(shared[4..8].try_into().unwrap()), 3);
    assert_eq!(u32::from_le_bytes(shared[8..12].try_into().unwrap()), 7);

    // Not listening omits SetWaitPort (code 2).
    let no_listen = post_login_messages(false, 4321, 3, 7);
    let codes: Vec<u32> = no_listen.iter().map(code_of).collect();
    assert_eq!(codes, vec![35, 28]);
}

/// A connected actor over a real local socket the "server" side never reads,
/// so the client's send buffer fills. Returns the server side to keep it open.
fn actor_with_a_server_that_never_reads() -> (ServerActor, std::net::TcpStream)
{
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let client = std::net::TcpStream::connect(addr).unwrap();
    let (server_side, _) = listener.accept().unwrap();
    client.set_nonblocking(true).unwrap();

    let mut actor = parked_actor(addr.port());
    actor.stream = Some(client);
    actor.initialize_dispatcher();
    let (tx, rx) = std::sync::mpsc::channel();
    actor.dispatcher_receiver = Some(rx);
    actor.dispatcher_sender = Some(tx);
    actor.connection_state = ConnectionState::Connected;
    (actor, server_side)
}

fn numbered_frame(n: u32, padding: usize) -> Message {
    let mut message = Message::new();
    message.write_int32(n).write_string(&"x".repeat(padding));
    message
}

#[test]
fn a_full_send_buffer_is_backpressure_not_a_dropped_session() {
    let (mut actor, _server_side) = actor_with_a_server_that_never_reads();

    for n in 0..1000u32 {
        actor.send_message(numbered_frame(n, 4096));
        assert!(
            matches!(actor.connection_state, ConnectionState::Connected),
            "session dropped after {n} messages"
        );
    }
    assert!(
        actor.pending_write_len() > 0,
        "what the socket would not take must stay queued"
    );
}

#[test]
fn queued_frames_reach_the_server_whole_and_in_order() {
    let (mut actor, mut server_side) = actor_with_a_server_that_never_reads();
    let count = 1000u32;
    for n in 0..count {
        actor.send_message(numbered_frame(n, 4096));
    }

    // Now the server starts reading; ticks drain what is queued.
    server_side
        .set_read_timeout(Some(Duration::from_millis(50)))
        .unwrap();
    let mut received = Vec::new();
    let mut buf = vec![0u8; 64 * 1024];
    let deadline = Instant::now() + Duration::from_secs(20);
    let expected_frame = numbered_frame(0, 4096).get_buffer().len();
    while received.len() < expected_frame * count as usize {
        assert!(Instant::now() < deadline, "queue never drained");
        actor.tick();
        match std::io::Read::read(&mut server_side, &mut buf) {
            Ok(0) => panic!("client closed the connection"),
            Ok(n) => received.extend_from_slice(&buf[..n]),
            Err(_) => {}
        }
    }
    assert!(matches!(actor.connection_state, ConnectionState::Connected));
    assert_eq!(actor.pending_write_len(), 0);

    for (n, frame) in received.chunks(expected_frame).enumerate() {
        assert_eq!(
            frame,
            &numbered_frame(n as u32, 4096).get_buffer()[..],
            "frame {n} arrived out of order or torn"
        );
    }
}

#[test]
fn a_server_that_never_reads_cannot_grow_the_queue_without_bound() {
    let (mut actor, _server_side) = actor_with_a_server_that_never_reads();

    let frame = 1024 * 1024;
    let mut sent = 0;
    while matches!(actor.connection_state, ConnectionState::Connected) {
        assert!(
            sent <= MAX_PENDING_WRITE + 8 * frame,
            "queue grew past the ceiling without dropping the session"
        );
        actor.send_message(numbered_frame(0, frame));
        sent += frame;
    }
    assert_eq!(actor.session.loss(), Some(SessionLoss::Disconnected));
    assert_eq!(
        actor.pending_write_len(),
        0,
        "a dropped session queues nothing"
    );
}
