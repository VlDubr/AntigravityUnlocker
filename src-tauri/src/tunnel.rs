use futures_util::{SinkExt, StreamExt};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::watch;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::Message;
use tokio_tungstenite::tungstenite::Error as WsError;
use tokio_tungstenite::connect_async;

fn build_tunnel_ws_url(server_url: &str) -> Result<String, String> {
    let trimmed = server_url.trim().trim_end_matches('/');
    let ws_base = if let Some(rest) = trimmed.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = trimmed.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        return Err(format!("unsupported server URL scheme: {server_url}"));
    };
    Ok(format!("{ws_base}/v1/tunnel"))
}

fn is_permanent_reject(err: &WsError) -> bool {
    matches!(err, WsError::Http(resp) if matches!(resp.status().as_u16(), 401 | 403 | 404))
}

pub async fn start_tunnel_worker(
    server_url: String,
    token: String,
    shutdown_rx: watch::Receiver<bool>,
) {
    eprintln!("[Tunnel] Initializing tunnel worker pool");
    for _ in 0..12 {
        let url = server_url.clone();
        let tok = token.clone();
        let rx = shutdown_rx.clone();
        tokio::spawn(async move {
            tunnel_loop(url, tok, rx).await;
        });
    }
}

async fn tunnel_loop(server_url: String, token: String, mut shutdown_rx: watch::Receiver<bool>) {
    let ws_url = match build_tunnel_ws_url(&server_url) {
        Ok(u) => u,
        Err(e) => {
            eprintln!("[Tunnel] {e}");
            return;
        }
    };
    let auth_header: tokio_tungstenite::tungstenite::http::HeaderValue =
        match format!("Bearer {}", token.trim()).parse() {
            Ok(h) => h,
            Err(e) => {
                eprintln!("[Tunnel] Invalid bearer token characters: {e}");
                return;
            }
        };

    loop {
        if *shutdown_rx.borrow() {
            break;
        }

        let mut request = match ws_url.as_str().into_client_request() {
            Ok(req) => req,
            Err(e) => {
                eprintln!("[Tunnel] Invalid WebSocket request for {ws_url}: {e}");
                return;
            }
        };
        request.headers_mut().insert("Authorization", auth_header.clone());
        request.headers_mut().insert(
            "User-Agent",
            "Antigravity-Client/1.0".parse().expect("valid static header"),
        );

        let connect_result = tokio::select! {
            biased;
            res = shutdown_rx.changed() => {
                if res.is_err() || *shutdown_rx.borrow() {
                    break;
                }
                continue;
            }
            res = connect_async(request) => res,
        };

        match connect_result {
            Ok((ws_stream, _)) => {
                eprintln!("[Tunnel] Connected to Gateway WebSocket");
                let (mut write, mut read) = ws_stream.split();

                // Wait for CONNECT command with keepalive ping
                let mut command_received = None;
                let mut interval = tokio::time::interval(std::time::Duration::from_secs(10));
                interval.tick().await; // Consume the first immediate tick

                loop {
                    tokio::select! {
                        biased;
                        res = shutdown_rx.changed() => {
                            if res.is_err() || *shutdown_rx.borrow() {
                                let _ = write.send(Message::Close(None)).await;
                                return;
                            }
                        }
                        msg = read.next() => {
                            match msg {
                                Some(Ok(Message::Text(cmd))) => {
                                    if cmd.starts_with("CONNECT ") {
                                        command_received = Some(cmd);
                                        break;
                                    }
                                }
                                Some(Ok(Message::Ping(_))) => {
                                    let _ = write.send(Message::Pong(vec![].into())).await;
                                }
                                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => {
                                    eprintln!("[Tunnel] Connection closed or error");
                                    break;
                                }
                                _ => {}
                            }
                        }
                        _ = interval.tick() => {
                            if write.send(Message::Ping(vec![].into())).await.is_err() {
                                eprintln!("[Tunnel] Ping failed, connection dead");
                                break;
                            }
                        }
                    }
                }

                if let Some(cmd) = command_received {
                    let cmd_str = cmd.as_str();
                    if cmd_str.starts_with("CONNECT ") {
                        let parts: Vec<&str> = cmd_str.split_whitespace().collect();
                        if parts.len() == 3 {
                            let host = parts[1];
                            let port: u16 = parts[2].parse().unwrap_or(443);
                            eprintln!("[Tunnel] Gateway requested connection to {}:{}", host, port);

                            let ip = if let Ok(parsed_ip) = host.parse::<std::net::IpAddr>() {
                                parsed_ip
                            } else {
                                match tokio::net::lookup_host(format!("{}:{}", host, port)).await {
                                    Ok(mut response) => {
                                        if let Some(socket_addr) = response.next() {
                                            socket_addr.ip()
                                        } else {
                                            let _ = write.send(Message::Text("ERROR No IP found".to_string().into())).await;
                                            continue;
                                        }
                                    }
                                    Err(e) => {
                                        eprintln!("[Tunnel] DNS resolution failed: {}", e);
                                        let _ = write.send(Message::Text(format!("ERROR DNS failed: {}", e).into())).await;
                                        continue;
                                    }
                                }
                            };

                            match tokio::net::TcpStream::connect(std::net::SocketAddr::new(ip, port)).await {
                                Ok(target_stream) => {
                                    let _ = write.send(Message::Text("CONNECTED".to_string().into())).await;
                                    eprintln!("[Tunnel] Target connected, bridging data streams...");

                                    // Bridge WS and TCP
                                    let (mut target_read, mut target_write) = target_stream.into_split();

                                    let mut ws_to_tcp = tokio::spawn(async move {
                                        while let Some(Ok(Message::Binary(data))) = read.next().await {
                                            if target_write.write_all(&data).await.is_err() {
                                                break;
                                            }
                                        }
                                    });

                                    let mut tcp_to_ws = tokio::spawn(async move {
                                        let mut buf = vec![0u8; 8192];
                                        loop {
                                            match target_read.read(&mut buf).await {
                                                Ok(0) => break,
                                                Ok(n) => {
                                                    if write.send(Message::Binary(buf[..n].to_vec().into())).await.is_err() {
                                                        break;
                                                    }
                                                }
                                                Err(_) => break,
                                            }
                                        }
                                    });

                                    tokio::select! {
                                        _ = &mut ws_to_tcp => {
                                            tcp_to_ws.abort();
                                        }
                                        _ = &mut tcp_to_ws => {
                                            ws_to_tcp.abort();
                                        }
                                        res = shutdown_rx.changed() => {
                                            if res.is_err() || *shutdown_rx.borrow() {
                                                ws_to_tcp.abort();
                                                tcp_to_ws.abort();
                                                return;
                                            }
                                        }
                                    }
                                }
                                Err(e) => {
                                    eprintln!("[Tunnel] Failed to connect to target: {}", e);
                                    let _ = write.send(Message::Text("ERROR".to_string().into())).await;
                                }
                            }
                        }
                    }
                    continue;
                }
            }
            Err(e) => {
                if is_permanent_reject(&e) {
                    eprintln!("[Tunnel] Server rejected tunnel worker ({e}); stopping worker");
                    return;
                }
                eprintln!("[Tunnel] Failed to connect: {}. Retrying in 5s...", e);
            }
        }

        tokio::select! {
            biased;
            res = shutdown_rx.changed() => {
                if res.is_err() || *shutdown_rx.borrow() {
                    break;
                }
            }
            _ = tokio::time::sleep(std::time::Duration::from_secs(5)) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_tunnel_ws_url_strips_slash_and_omits_query_token() {
        assert_eq!(
            build_tunnel_ws_url("https://example.com/").unwrap(),
            "wss://example.com/v1/tunnel"
        );
        assert_eq!(
            build_tunnel_ws_url("http://127.0.0.1:8045").unwrap(),
            "ws://127.0.0.1:8045/v1/tunnel"
        );
        assert!(build_tunnel_ws_url("ftp://example.com").is_err());
        assert!(build_tunnel_ws_url("").is_err());
    }

    #[tokio::test]
    async fn tunnel_loop_exits_on_shutdown_and_permanent_http_reject() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        // 1. Immediate shutdown exits cleanly without connecting.
        let (tx, rx) = watch::channel(true);
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            tunnel_loop("http://127.0.0.1:1".to_string(), "tok".to_string(), rx),
        )
        .await
        .expect("should exit immediately when already shut down");
        drop(tx);

        // 2. HTTP 404 (tunnel disabled on server) stops worker cleanly and sends Bearer header, not ?token=.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 2048];
            let n = sock.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            let _ = sock
                .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 15\r\n\r\ntunnel disabled")
                .await;
            req
        });

        let (_tx2, rx2) = watch::channel(false);
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            tunnel_loop(format!("http://{addr}"), "secret-key".to_string(), rx2),
        )
        .await
        .expect("404 must terminate worker without retrying");

        let captured_req = server_task.await.unwrap();
        assert!(
            captured_req.starts_with("GET /v1/tunnel HTTP/1.1"),
            "token must not appear in URL query: {captured_req}"
        );
        assert!(
            !captured_req.contains("?token="),
            "query token leaked: {captured_req}"
        );
        assert!(
            captured_req
                .to_ascii_lowercase()
                .contains("authorization: bearer secret-key"),
            "missing Bearer header: {captured_req}"
        );
    }
}
