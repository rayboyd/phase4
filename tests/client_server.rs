use futures_util::{SinkExt, StreamExt};
use phase4::app::AppState;
use phase4::config::DEFAULT_MAX_CLIENTS;
use phase4::dsp::DisplayPayload;
use phase4::managers::Server;
use std::io::ErrorKind;
use std::net::SocketAddr;
use std::sync::{atomic::Ordering, Arc};
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::sync::watch;
use tokio::time::{sleep, timeout};
use tokio_tungstenite::{
    tungstenite::{self, client::IntoClientRequest, protocol::frame::coding::CloseCode, Message},
    MaybeTlsStream, WebSocketStream,
};

fn free_local_address() -> SocketAddr {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);
    address
}

async fn connect_client(
    address: SocketAddr,
) -> WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>> {
    let url = format!("ws://{address}");

    for _ in 0..50 {
        if let Ok((stream, _response)) = tokio_tungstenite::connect_async(&url).await {
            return stream;
        }

        sleep(Duration::from_millis(10)).await;
    }

    panic!("failed to connect to WebSocket server at {address}");
}

async fn connect_raw_client(address: SocketAddr) -> tokio::net::TcpStream {
    tokio::net::TcpStream::connect(address)
        .await
        .unwrap_or_else(|e| panic!("failed to connect raw TCP client to {address}: {e}"))
}

/// Join the server thread with a hard deadline.
///
/// Wraps the blocking `JoinHandle::join` in `spawn_blocking` so the Tokio
/// runtime can drive a `timeout` alongside it. A hang in the server thread
/// surfaces as a fast, descriptive panic rather than a test-binary timeout.
async fn join_server_bounded(handle: std::thread::JoinHandle<()>) {
    const SHUTDOWN_BUDGET: Duration = Duration::from_secs(2);

    let join_task = tokio::task::spawn_blocking(move || handle.join());

    // timeout's Elapsed error carries no information beyond the fact of
    // elapsing, which the panic message already states.
    #[allow(clippy::match_wild_err_arm)]
    match tokio::time::timeout(SHUTDOWN_BUDGET, join_task).await {
        Ok(Ok(Ok(()))) => {}
        Ok(Ok(Err(panic))) => std::panic::resume_unwind(panic),
        Ok(Err(join_err)) => panic!("spawn_blocking task failed: {join_err}"),
        Err(_) => panic!("server thread did not shut down within {SHUTDOWN_BUDGET:?}"),
    }
}

async fn expect_text_payload(
    client: &mut WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>,
    expected_json: &str,
    label: &str,
) {
    let message = timeout(Duration::from_secs(1), client.next())
        .await
        .unwrap_or_else(|_| panic!("{label} timed out waiting for a text frame"))
        .expect("client should receive a text frame before the socket ends")
        .expect("client should not see a protocol error while waiting for a text frame");

    match message {
        Message::Text(json) => assert_eq!(json.as_str(), expected_json, "{label}"),
        other => panic!("{label}: expected text frame, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn client_receives_current_payload_immediately_on_connect() {
    let address = free_local_address();
    let mut payload = DisplayPayload::new(1);
    payload.channels[0].peak = 0.75;
    payload.channels[0].bins[0] = 0.25;
    payload.channels[0].bins[1] = 0.5;

    let initial_display = serde_json::to_string(&payload).expect("failed to serialise payload");
    let (_display_tx, display_rx) = watch::channel(payload);
    let state = Arc::new(AppState::new());

    let (_bound_addr, handle) = Server::new(address, false, DEFAULT_MAX_CLIENTS)
        .spawn(display_rx, state.clone())
        .unwrap();

    let mut client = connect_client(address).await;
    expect_text_payload(&mut client, &initial_display, "initial snapshot").await;

    state.keep_running.store(false, Ordering::Release);
    join_server_bounded(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn server_sends_close_frame_on_shutdown() {
    let address = free_local_address();
    let payload = DisplayPayload::new(0);
    let initial_display = serde_json::to_string(&payload).expect("failed to serialise payload");
    let (_display_tx, display_rx) = watch::channel(payload);
    let state = Arc::new(AppState::new());

    let (_bound_addr, handle) = Server::new(address, false, DEFAULT_MAX_CLIENTS)
        .spawn(display_rx, state.clone())
        .unwrap();

    let mut client = connect_client(address).await;
    expect_text_payload(&mut client, &initial_display, "initial snapshot").await;
    sleep(Duration::from_millis(100)).await;

    state.keep_running.store(false, Ordering::Release);
    join_server_bounded(handle).await;

    let message = timeout(Duration::from_secs(1), client.next())
        .await
        .expect("client should observe shutdown within the timeout")
        .expect("client should receive a close frame before the socket ends")
        .expect("client should not see a protocol error during shutdown");

    assert!(
        matches!(message, Message::Close(_)),
        "expected close frame, got {message:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_completes_well_under_the_old_accept_timeout() {
    let address = free_local_address();
    let (display_tx, display_rx) = watch::channel(DisplayPayload::new(0));
    let state = Arc::new(AppState::new());

    let (_bound_addr, handle) = Server::new(address, false, DEFAULT_MAX_CLIENTS)
        .spawn(display_rx, state.clone())
        .unwrap();

    // Let the server thread finish starting and enter its accept loop.
    sleep(Duration::from_millis(50)).await;

    drop(display_tx);

    let start = std::time::Instant::now();
    state.keep_running.store(false, Ordering::Release);
    join_server_bounded(handle).await;
    let elapsed = start.elapsed();

    assert!(
        elapsed < Duration::from_millis(300),
        "shutdown took {elapsed:?}, expected well under 300ms with a 100ms accept timeout, this likely means ACCEPT_TIMEOUT_MS has regressed back towards its old 500ms value"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn multiple_clients_receive_close_frames_on_shutdown() {
    let address = free_local_address();
    let payload = DisplayPayload::new(0);
    let initial_display = serde_json::to_string(&payload).expect("failed to serialise payload");
    let (_display_tx, display_rx) = watch::channel(payload);
    let state = Arc::new(AppState::new());

    let (_bound_addr, handle) = Server::new(address, false, DEFAULT_MAX_CLIENTS)
        .spawn(display_rx, state.clone())
        .unwrap();

    let mut client_a = connect_client(address).await;
    let mut client_b = connect_client(address).await;
    expect_text_payload(&mut client_a, &initial_display, "client a initial snapshot").await;
    expect_text_payload(&mut client_b, &initial_display, "client b initial snapshot").await;
    sleep(Duration::from_millis(100)).await;

    state.keep_running.store(false, Ordering::Release);
    join_server_bounded(handle).await;

    // Sequential iteration is deliberate. A timeout on client_b after
    // client_a passed distinguishes "one client was cancelled" from a
    // full shutdown failure.
    for (label, client) in [("a", &mut client_a), ("b", &mut client_b)] {
        let message = timeout(Duration::from_secs(1), client.next())
            .await
            .unwrap_or_else(|_| panic!("client {label} timed out"))
            .expect("client should receive a close frame before the socket ends")
            .expect("client should not see a protocol error during shutdown");
        assert!(
            matches!(message, Message::Close(_)),
            "client {label}: {message:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idle_tcp_client_is_closed_after_handshake_timeout() {
    let address = free_local_address();
    let (_display_tx, display_rx) = watch::channel(DisplayPayload::new(0));
    let state = Arc::new(AppState::new());

    let (_bound_addr, handle) = Server::new(address, false, DEFAULT_MAX_CLIENTS)
        .spawn(display_rx, state.clone())
        .unwrap();

    let mut client = connect_raw_client(address).await;

    // Longer than the server handshake timeout, with extra slack for scheduler jitter.
    sleep(Duration::from_millis(1_500)).await;

    let mut buffer = [0u8; 1];
    let read_result = timeout(Duration::from_millis(250), client.read(&mut buffer)).await;

    state.keep_running.store(false, Ordering::Release);
    join_server_bounded(handle).await;

    match read_result {
        Ok(Ok(0)) => {}
        Ok(Err(error))
            if matches!(
                error.kind(),
                ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted
            ) => {}
        Ok(Ok(count)) => {
            panic!("expected handshake timeout to close the socket, read {count} bytes")
        }
        Ok(Err(error)) => {
            panic!("unexpected raw client read error after handshake timeout: {error}")
        }
        Err(error) => {
            panic!("idle raw TCP client was not closed after the handshake timeout: {error}")
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn client_control_frames_are_serviced_without_display_updates() {
    const MAX_CONTROL_PAYLOAD_BYTES: usize = 125;
    const CONTROL_FRAME_TIMEOUT: Duration = Duration::from_millis(250);
    const RECONNECT_ATTEMPTS: usize = 50;
    const RECONNECT_RETRY_DELAY: Duration = Duration::from_millis(10);

    let address = free_local_address();
    let payload = DisplayPayload::new(0);
    let initial_display = serde_json::to_string(&payload).expect("failed to serialise payload");
    let (display_tx, display_rx) = watch::channel(payload);
    let state = Arc::new(AppState::new());

    let (_bound_addr, handle) = Server::new(address, false, 1)
        .spawn(display_rx, state.clone())
        .unwrap();

    let mut first_client = connect_client(address).await;
    expect_text_payload(&mut first_client, &initial_display, "initial snapshot").await;

    let ping_payload = vec![0x55; MAX_CONTROL_PAYLOAD_BYTES];
    first_client
        .send(Message::Ping(ping_payload.clone().into()))
        .await
        .expect("failed to send ping frame");

    let ping_response = timeout(CONTROL_FRAME_TIMEOUT, first_client.next()).await;
    let ping_was_answered = matches!(
        ping_response,
        Ok(Some(Ok(Message::Pong(ref payload)))) if payload.as_ref() == ping_payload
    );

    first_client
        .close(None)
        .await
        .expect("failed to send close frame");
    drop(first_client);

    let mut replacement_client = None;
    for _ in 0..RECONNECT_ATTEMPTS {
        if let Ok((client, _response)) =
            tokio_tungstenite::connect_async(format!("ws://{address}")).await
        {
            replacement_client = Some(client);
            break;
        }
        sleep(RECONNECT_RETRY_DELAY).await;
    }

    state.keep_running.store(false, Ordering::Release);
    drop(display_tx);
    join_server_bounded(handle).await;

    assert!(
        ping_was_answered && replacement_client.is_some(),
        "the server did not service client control frames without display updates: pong received = \
         {ping_was_answered}, replacement client connected = {}",
        replacement_client.is_some()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn client_application_messages_are_rejected() {
    const APPLICATION_MESSAGE_REJECTION_TIMEOUT: Duration = Duration::from_secs(1);

    let address = free_local_address();
    let payload = DisplayPayload::new(0);
    let initial_display = serde_json::to_string(&payload).expect("failed to serialise payload");
    let (display_tx, display_rx) = watch::channel(payload);
    let state = Arc::new(AppState::new());

    let (_bound_addr, handle) = Server::new(address, false, DEFAULT_MAX_CLIENTS)
        .spawn(display_rx, state.clone())
        .unwrap();

    let mut client = connect_client(address).await;
    expect_text_payload(&mut client, &initial_display, "initial snapshot").await;
    client
        .send(Message::Text("inbound data".into()))
        .await
        .expect("failed to send application message");

    let rejection = timeout(APPLICATION_MESSAGE_REJECTION_TIMEOUT, client.next()).await;

    state.keep_running.store(false, Ordering::Release);
    drop(display_tx);
    join_server_bounded(handle).await;

    assert!(
        matches!(
            rejection,
            Ok(Some(Ok(Message::Close(Some(ref frame))))) if frame.code == CloseCode::Policy
        ),
        "the server did not reject an inbound application message with a policy close: {rejection:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn client_with_origin_header_is_rejected_when_flag_set() {
    let address = free_local_address();
    let (_display_tx, display_rx) = watch::channel(DisplayPayload::new(0));
    let state = Arc::new(AppState::new());

    let (_bound_addr, handle) = Server::new(address, true, DEFAULT_MAX_CLIENTS)
        .spawn(display_rx, state.clone())
        .unwrap();

    let mut request = format!("ws://{address}")
        .into_client_request()
        .expect("failed to build base WebSocket request");
    request
        .headers_mut()
        .insert("Origin", "https://example.invalid".parse().unwrap());

    let connect_result = timeout(
        Duration::from_secs(1),
        tokio_tungstenite::connect_async(request),
    )
    .await;

    state.keep_running.store(false, Ordering::Release);
    join_server_bounded(handle).await;

    match connect_result {
        Ok(Err(tungstenite::Error::Http(response))) => {
            assert_eq!(response.status(), tungstenite::http::StatusCode::FORBIDDEN);
        }
        Ok(Err(error)) => panic!("expected an HTTP origin rejection, got {error}"),
        Ok(Ok((_stream, response))) => {
            panic!(
                "expected origin-bearing handshake to be rejected, got {}",
                response.status()
            )
        }
        Err(error) => {
            panic!("origin-bearing handshake timed out instead of being rejected: {error}")
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn extra_client_is_refused_while_existing_clients_keep_working() {
    let address = free_local_address();
    let max_clients = 2;
    let initial_payload = DisplayPayload::new(1);
    let initial_display =
        serde_json::to_string(&initial_payload).expect("failed to serialise payload");
    let (display_tx, display_rx) = watch::channel(initial_payload);
    let state = Arc::new(AppState::new());

    let (_bound_addr, handle) = Server::new(address, false, max_clients)
        .spawn(display_rx, state.clone())
        .unwrap();

    let mut clients = Vec::with_capacity(max_clients);
    for _ in 0..max_clients {
        clients.push(connect_client(address).await);
    }

    for (index, client) in clients.iter_mut().enumerate() {
        expect_text_payload(
            client,
            &initial_display,
            &format!("client {index} initial snapshot"),
        )
        .await;
    }

    let extra_connect = timeout(
        Duration::from_secs(1),
        tokio_tungstenite::connect_async(format!("ws://{address}")),
    )
    .await;

    match extra_connect {
        Ok(Err(_)) => {}
        Ok(Ok((_stream, _response))) => {
            panic!(
                "expected the extra client to be refused once {max_clients} clients are connected"
            )
        }
        Err(error) => {
            panic!("extra client connection timed out instead of being refused: {error}")
        }
    }

    let mut updated_payload = DisplayPayload::new(1);
    updated_payload.channels[0].peak = 0.5;
    updated_payload.channels[0].bins[0] = 0.25;
    updated_payload.channels[0].bins[1] = 0.75;
    let updated_display =
        serde_json::to_string(&updated_payload).expect("failed to serialise payload");

    display_tx
        .send(updated_payload)
        .expect("broadcast update should reach connected clients");

    for (index, client) in clients.iter_mut().enumerate() {
        expect_text_payload(
            client,
            &updated_display,
            &format!("client {index} broadcast"),
        )
        .await;
    }

    state.keep_running.store(false, Ordering::Release);
    join_server_bounded(handle).await;
}
