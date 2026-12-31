//! A router served over TCP.

use std::{net::SocketAddr, time::Duration};

use axum::{Router, routing::get};
use tokio::{
    io::{AsyncRead, AsyncReadExt as _, AsyncWriteExt as _},
    net::{TcpStream, UnixStream},
    task::JoinHandle,
};
use web_server::{BindAddr, BindStreamAddr, CancellationToken, ServerError, StandardLayers};

struct Running {
    address: SocketAddr,
    shutdown: CancellationToken,
    server: JoinHandle<Result<(), ServerError>>,
}

async fn start(router: Router, drain: Duration) -> Running {
    let listener = web_server::bind(&"ip/127.0.0.1:0".parse().unwrap())
        .await
        .unwrap();
    let BindStreamAddr::Tcp(address) = listener.local_addr().unwrap() else {
        panic!("expected a TCP listener");
    };
    let shutdown = CancellationToken::new();
    let router = StandardLayers::new().apply(router);
    let server = tokio::spawn(web_server::serve(listener, router, shutdown.clone(), drain));
    Running {
        address,
        shutdown,
        server,
    }
}

async fn send(address: SocketAddr, path: &str) -> TcpStream {
    let mut stream = TcpStream::connect(address).await.unwrap();
    let request = format!("GET {path} HTTP/1.1\r\nhost: test\r\nconnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).await.unwrap();
    stream
}

/// Everything the server sends before closing, in lowercase.
async fn read(mut stream: impl AsyncRead + Unpin) -> String {
    let mut response = String::new();
    stream.read_to_string(&mut response).await.unwrap();
    response.to_lowercase()
}

async fn panics() {
    panic!("handler panicked");
}

#[tokio::test]
async fn responses_have_the_standard_headers() {
    let running = start(
        Router::new().route("/", get(|| async { "hello" })),
        Duration::from_secs(5),
    )
    .await;

    let response = read(send(running.address, "/").await).await;

    for expected in [
        "200 ok",
        "x-content-type-options: nosniff",
        "x-frame-options: deny",
        "referrer-policy: same-origin",
        "x-request-id: ",
        "hello",
    ] {
        assert!(response.contains(expected), "{expected} not in {response}");
    }
}

#[tokio::test]
async fn a_panic_is_an_ordinary_500() {
    let running = start(
        Router::new().route("/", get(panics)),
        Duration::from_secs(5),
    )
    .await;

    let response = read(send(running.address, "/").await).await;

    for expected in ["500", "x-request-id: ", "x-frame-options: deny"] {
        assert!(response.contains(expected), "{expected} not in {response}");
    }
}

#[tokio::test]
async fn shutdown_lets_a_request_finish() {
    let slow = get(|| async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        "finished"
    });
    let running = start(Router::new().route("/", slow), Duration::from_secs(5)).await;
    let stream = send(running.address, "/").await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    running.shutdown.cancel();

    assert!(read(stream).await.contains("finished"));
    running.server.await.unwrap().unwrap();
}

#[tokio::test]
async fn shutdown_does_not_wait_past_the_drain_time() {
    let endless = get(std::future::pending::<()>);
    let running = start(
        Router::new().route("/", endless),
        Duration::from_millis(100),
    )
    .await;
    let _stream = send(running.address, "/").await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    running.shutdown.cancel();

    tokio::time::timeout(Duration::from_secs(5), running.server)
        .await
        .expect("the server stopped")
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn a_unix_socket_is_served_then_removed() {
    let path = std::env::temp_dir().join(format!("web-server-{}.sock", std::process::id()));
    let address: BindAddr = format!("unix/{}", path.display()).parse().unwrap();
    let listener = web_server::bind(&address).await.unwrap();
    let shutdown = CancellationToken::new();
    let router = Router::new().route("/", get(|| async { "hello" }));
    let server = tokio::spawn(web_server::serve(
        listener,
        router,
        shutdown.clone(),
        Duration::from_secs(5),
    ));

    let mut stream = UnixStream::connect(&path).await.unwrap();
    stream
        .write_all(b"GET / HTTP/1.1\r\nhost: test\r\nconnection: close\r\n\r\n")
        .await
        .unwrap();
    assert!(read(stream).await.contains("hello"));

    shutdown.cancel();
    server.await.unwrap().unwrap();
    assert!(!path.exists());
}
