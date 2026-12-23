//! `--hl-node-compliant-multiplexed` replaces reth's RPC servers with its own. The replacements
//! must keep feeding the `reth_rpc_server_*` metrics that reth's servers record.
//!
//! The metrics recorder is process-global, so every test uses its own method names.

use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    time::Duration,
};

use jsonrpsee::{RpcModule, server::ServerConfigBuilder, types::ErrorObjectOwned};
use reth_hl::addons::hl_node_compliance::server_restart::restart_servers;
use reth_node_core::args::RpcServerArgs;
use reth_node_metrics::recorder::install_prometheus_recorder;
use reth_rpc_builder::{IpcServerBuilder, RpcServerConfig, TransportRpcModules};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::TcpStream,
};

const LOCALHOST: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);

/// Current value of a counter as exposed on `/metrics`, or `None` if the series does not exist.
fn metric(name: &str, label: &str, value: &str) -> Option<u64> {
    let series = format!("reth_rpc_server_{name}{{{label}=\"{value}\"}} ");
    let rendered = install_prometheus_recorder().handle().render();
    rendered.lines().find_map(|line| line.strip_prefix(&series)?.parse().ok())
}

fn calls(name: &str, method: &str) -> Option<u64> {
    metric(&format!("calls_{name}"), "method", method)
}

/// A module serving `ok` and `err`, plus `marker` if given. Only the replacement server gets a
/// marker, so an answer to it proves which server replied.
fn module(ok: &'static str, err: &'static str, marker: Option<&'static str>) -> RpcModule<()> {
    let mut module = RpcModule::new(());
    module.register_method(ok, |_, _, _| "pong").unwrap();
    module
        .register_method(err, |_, _, _| {
            Err::<(), _>(ErrorObjectOwned::owned(-32000, "nope", None::<()>))
        })
        .unwrap();
    if let Some(marker) = marker {
        module.register_method(marker, |_, _, _| "restarted").unwrap();
    }
    module
}

fn request(method: &str) -> String {
    format!(r#"{{"jsonrpc":"2.0","id":1,"method":"{method}","params":[]}}"#)
}

/// Reads until the response contains `needle`.
async fn read_until(stream: &mut (impl AsyncRead + Unpin), needle: &str) -> Option<String> {
    let mut raw = Vec::new();
    let mut chunk = [0u8; 4096];
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let n = stream.read(&mut chunk).await.ok().filter(|n| *n > 0)?;
            raw.extend_from_slice(&chunk[..n]);
            let response = String::from_utf8_lossy(&raw);
            if response.contains(needle) {
                return Some(response.into_owned());
            }
        }
    })
    .await
    .ok()?
}

async fn http(addr: SocketAddr, body: &str, needle: &str) -> Option<String> {
    let mut stream = TcpStream::connect(addr).await.ok()?;
    let request = format!(
        "POST / HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len(),
    );
    stream.write_all(request.as_bytes()).await.ok()?;
    read_until(&mut stream, needle).await
}

/// Opens a WebSocket and sends one call, returning the still open connection.
async fn ws(addr: SocketAddr, method: &str, needle: &str) -> Option<TcpStream> {
    let mut stream = TcpStream::connect(addr).await.ok()?;
    let handshake = format!(
        "GET / HTTP/1.1\r\nHost: {addr}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\
         Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n",
    );
    stream.write_all(handshake.as_bytes()).await.ok()?;
    read_until(&mut stream, "\r\n\r\n").await.filter(|r| r.contains(" 101 "))?;

    // A final text frame, masked with an all-zero key so that the payload stays as is.
    let body = request(method);
    assert!(body.len() < 126, "needs an extended length");
    let mut frame = vec![0x81, 0x80 | body.len() as u8, 0, 0, 0, 0];
    frame.extend_from_slice(body.as_bytes());
    stream.write_all(&frame).await.ok()?;
    read_until(&mut stream, needle).await?;
    Some(stream)
}

async fn ipc(stream: &mut (impl AsyncRead + AsyncWrite + Unpin), method: &str, needle: &str) {
    stream.write_all(request(method).as_bytes()).await.unwrap();
    read_until(stream, needle).await.expect("IPC answered");
}

/// Retries `attempt` until it returns something.
async fn wait_for<T, F: Future<Output = Option<T>>>(what: &str, attempt: impl Fn() -> F) -> T {
    for _ in 0..200 {
        if let Some(value) = attempt().await {
            return value;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out waiting for {what}");
}

#[tokio::test(flavor = "multi_thread")]
async fn restart_keeps_recording_http_metrics() {
    install_prometheus_recorder();

    let handle = RpcServerConfig::default()
        .with_http_address(LOCALHOST)
        .with_http(ServerConfigBuilder::new())
        .start(&TransportRpcModules::default().with_http(module("http_ok", "http_err", None)))
        .await
        .unwrap();
    let addr = handle.http_local_addr().unwrap();

    http(addr, &request("http_ok"), "pong").await.unwrap();
    assert_eq!(calls("started_total", "http_ok"), Some(1), "recorded by reth's own server");

    let methods = module("http_ok", "http_err", Some("http_marker")).into();
    tokio::spawn(restart_servers(
        handle,
        RpcServerArgs::default(),
        Some(methods),
        None,
        None,
        false,
    ));
    let marker = request("http_marker");
    wait_for("the HTTP replacement", || http(addr, &marker, "restarted")).await;
    let opened = metric("connections_connections_opened_total", "transport", "http").unwrap();

    http(addr, &request("http_ok"), "pong").await.unwrap();
    http(addr, &request("http_err"), "nope").await.unwrap();

    // The replacement continues the series that reth's server started.
    assert_eq!(calls("started_total", "http_ok"), Some(2));
    assert_eq!(calls("successful_total", "http_ok"), Some(2));
    assert_eq!(calls("time_seconds_count", "http_ok"), Some(2));
    assert_eq!(calls("failed_total", "http_ok"), Some(0));
    assert_eq!(calls("failed_total", "http_err"), Some(1));
    assert_eq!(calls("successful_total", "http_err"), Some(0));
    assert!(
        metric("connections_connections_opened_total", "transport", "http").unwrap() >= opened + 2
    );

    // Batch entries are only counted by volume, as in reth.
    let batch = format!("[{},{}]", request("http_ok"), request("http_ok"));
    http(addr, &batch, "pong").await.unwrap();
    assert_eq!(calls("batched_total", "http_ok"), Some(2));
    assert_eq!(calls("started_total", "http_ok"), Some(2));
    assert_eq!(metric("connections_batches_finished_total", "transport", "http"), Some(1));
}

#[tokio::test(flavor = "multi_thread")]
async fn restart_keeps_recording_ws_and_ipc_metrics() {
    install_prometheus_recorder();

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("reth.ipc").to_str().unwrap().to_owned();
    let handle = RpcServerConfig::default()
        .with_ws_address(LOCALHOST)
        .with_ws(ServerConfigBuilder::new())
        .with_ipc(IpcServerBuilder::default())
        .with_ipc_endpoint(path.clone())
        .start(
            &TransportRpcModules::default()
                .with_ws(module("ws_ok", "ws_err", None))
                .with_ipc(module("ipc_ok", "ipc_err", None)),
        )
        .await
        .unwrap();
    let addr = handle.ws_local_addr().unwrap();

    // A stopping IPC server deletes its socket file, which may by then belong to the replacement.
    // Let it finish first: that race is not what this test is about.
    let _ = handle.clone().stop();
    wait_for("the IPC server to stop", || async {
        (!std::path::Path::new(&path).exists()).then_some(())
    })
    .await;

    tokio::spawn(restart_servers(
        handle,
        RpcServerArgs::default(),
        None,
        Some(module("ws_ok", "ws_err", Some("ws_marker")).into()),
        Some(module("ipc_ok", "ipc_err", Some("ipc_marker")).into()),
        false,
    ));

    drop(wait_for("the WS replacement", || ws(addr, "ws_marker", "restarted")).await);
    drop(ws(addr, "ws_ok", "pong").await.unwrap());
    assert_eq!(calls("successful_total", "ws_ok"), Some(1));
    assert!(metric("connections_connections_opened_total", "transport", "ws").unwrap() >= 2);
    // Counted once the server has noticed that the peer is gone.
    wait_for("closed WS connections", || async {
        metric("connections_connections_closed_total", "transport", "ws").filter(|n| *n >= 2)
    })
    .await;

    #[cfg(unix)]
    {
        let mut stream = wait_for("the IPC replacement", || async {
            let mut stream = tokio::net::UnixStream::connect(&path).await.ok()?;
            stream.write_all(request("ipc_marker").as_bytes()).await.ok()?;
            read_until(&mut stream, "restarted").await?;
            Some(stream)
        })
        .await;
        ipc(&mut stream, "ipc_ok", "pong").await;
        ipc(&mut stream, "ipc_err", "nope").await;
        assert_eq!(calls("successful_total", "ipc_ok"), Some(1));
        assert_eq!(calls("failed_total", "ipc_err"), Some(1));
        assert!(metric("connections_requests_finished_total", "transport", "ipc").unwrap() >= 3);
    }
}

/// `--rpc.disable-metrics` turns the metrics off in reth, so it must do the same here.
#[tokio::test(flavor = "multi_thread")]
async fn restart_respects_disabled_metrics() {
    install_prometheus_recorder();

    let handle = RpcServerConfig::default()
        .with_rpc_metrics_enabled(false)
        .with_http_address(LOCALHOST)
        .with_http(ServerConfigBuilder::new())
        .start(&TransportRpcModules::default().with_http(module("off_ok", "off_err", None)))
        .await
        .unwrap();
    let addr = handle.http_local_addr().unwrap();

    let rpc = RpcServerArgs { rpc_disable_metrics: true, ..Default::default() };
    let methods = module("off_ok", "off_err", Some("off_marker")).into();
    tokio::spawn(restart_servers(handle, rpc, Some(methods), None, None, false));
    let marker = request("off_marker");
    wait_for("the HTTP replacement", || http(addr, &marker, "restarted")).await;

    http(addr, &request("off_ok"), "pong").await.unwrap();
    assert_eq!(calls("started_total", "off_ok"), None);
}
