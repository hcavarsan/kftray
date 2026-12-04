use std::{
    net::SocketAddr,
    sync::Arc,
    time::Duration,
};

use async_trait::async_trait;
use log::{
    error,
    info,
    warn,
};
use socket2::SockRef;
use tokio::{
    io::copy_bidirectional,
    net::{
        TcpListener,
        TcpStream,
    },
    sync::Notify,
    time::timeout,
};

use crate::proxy::{
    config::ProxyConfig,
    error::ProxyError,
    traits::ProxyHandler,
};

#[derive(Clone)]
pub struct TcpProxy;

impl TcpProxy {
    pub fn new() -> Self {
        Self
    }

    async fn connect_to_target(&self, config: &ProxyConfig) -> Result<TcpStream, ProxyError> {
        const CONNECTION_TIMEOUT: Duration = Duration::from_secs(5);

        if let Some(ref resolved_ip) = config.resolved_ip {
            info!(
                "Attempting connection to resolved IP {}:{}",
                resolved_ip, config.target_port
            );
            match timeout(
                CONNECTION_TIMEOUT,
                TcpStream::connect(format!("{}:{}", resolved_ip, config.target_port)),
            )
            .await
            {
                Ok(Ok(stream)) => {
                    info!(
                        "Connected to target via IP {}:{}",
                        resolved_ip, config.target_port
                    );
                    apply_keepalive(&stream);
                    return Ok(stream);
                }
                Ok(Err(e)) => {
                    warn!(
                        "Failed to connect to resolved IP {}: {}. Trying hostname fallback.",
                        resolved_ip, e
                    );
                }
                Err(_) => {
                    warn!(
                        "Connection timeout to resolved IP {}. Trying hostname fallback.",
                        resolved_ip
                    );
                }
            }
        }

        info!(
            "Attempting connection to hostname {}:{}",
            config.target_host, config.target_port
        );
        match timeout(
            CONNECTION_TIMEOUT,
            TcpStream::connect(format!("{}:{}", config.target_host, config.target_port)),
        )
        .await
        {
            Ok(Ok(stream)) => {
                info!(
                    "Connected to target via hostname {}:{}",
                    config.target_host, config.target_port
                );
                apply_keepalive(&stream);
                Ok(stream)
            }
            Ok(Err(e)) => {
                error!("Failed to connect to target: {e}");
                Err(ProxyError::Connection(format!(
                    "Failed to connect to target: {e}"
                )))
            }
            Err(_) => Err(ProxyError::Connection("Connection timeout".into())),
        }
    }

    async fn handle_tcp_connection(
        &self, mut inbound: TcpStream, config: &ProxyConfig,
    ) -> Result<(), ProxyError> {
        let mut outbound = self.connect_to_target(config).await?;
        inbound.set_nodelay(true)?;
        outbound.set_nodelay(true)?;

        match copy_bidirectional(&mut inbound, &mut outbound).await {
            Ok((from_client, from_server)) => {
                info!(
                    "Connection closed. Bytes from client: {from_client}, from server: {from_server}"
                );
                Ok(())
            }
            Err(e) if Self::is_connection_reset(&e) => {
                info!("Connection closed by peer");
                Ok(())
            }
            Err(e) => {
                error!("Connection error: {e}");
                Err(ProxyError::Io(e))
            }
        }
    }

    fn is_connection_reset(error: &std::io::Error) -> bool {
        matches!(
            error.kind(),
            std::io::ErrorKind::BrokenPipe
                | std::io::ErrorKind::ConnectionReset
                | std::io::ErrorKind::ConnectionAborted
        )
    }
}

fn apply_keepalive(stream: &TcpStream) {
    let sock_ref = SockRef::from(stream);

    let keepalive = socket2::TcpKeepalive::new()
        .with_time(Duration::from_secs(60))
        .with_interval(Duration::from_secs(10));

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let keepalive = keepalive.with_retries(3);

    if let Err(e) = sock_ref.set_tcp_keepalive(&keepalive) {
        warn!("Failed to set TCP keepalive on target connection: {}", e);
    }
}

#[async_trait]
impl ProxyHandler for TcpProxy {
    async fn start(&self, config: ProxyConfig, shutdown: Arc<Notify>) -> Result<(), ProxyError> {
        let addr: SocketAddr = format!("0.0.0.0:{}", config.proxy_port).parse()?;
        let listener = TcpListener::bind(addr).await?;

        info!("TCP Proxy started on port {}", config.proxy_port);

        let mut backoff_ms: u64 = 10;

        loop {
            tokio::select! {
                accept_result = listener.accept() => {
                    match accept_result {
                        Ok((stream, addr)) => {
                            info!("Accepted connection from {addr}");
                            let config = config.clone();
                            let proxy = self.clone();
                            backoff_ms = 10;

                            tokio::spawn(async move {
                                if let Err(e) = proxy.handle_tcp_connection(stream, &config).await {
                                    error!("Connection error for {addr}: {e}");
                                }
                            });
                        }
                        Err(e) => {
                            warn!("Accept error (retrying in {}ms): {}", backoff_ms, e);
                            tokio::select! {
                                _ = tokio::time::sleep(Duration::from_millis(backoff_ms)) => {
                                    backoff_ms = (backoff_ms * 2).min(5000);
                                }
                                _ = shutdown.notified() => {
                                    info!("Shutdown signal received during backoff, stopping TCP proxy");
                                    return Ok(());
                                }
                            }
                            continue;
                        }
                    }
                }
                _ = shutdown.notified() => {
                    info!("Shutdown signal received, stopping TCP proxy");
                    break;
                }
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{
        net::SocketAddr,
        time::Duration,
    };

    use tokio::{
        io::{
            AsyncReadExt,
            AsyncWriteExt,
        },
        net::TcpStream,
    };

    use super::*;
    use crate::proxy::{
        config::ProxyType,
        test_utils::{
            self,
            TestServer,
        },
    };

    const TEST_TIMEOUT: Duration = Duration::from_secs(5);

    async fn setup_proxy() -> (TestServer, Arc<Notify>, SocketAddr) {
        let echo_server = test_utils::setup_test_tcp_echo_server().await;
        let (shutdown, addr) = start_proxy(echo_server.addr()).await;
        (echo_server, shutdown, addr)
    }

    async fn start_proxy(target: SocketAddr) -> (Arc<Notify>, SocketAddr) {
        let proxy = TcpProxy::new();
        let shutdown = Arc::new(Notify::new());
        let shutdown_clone = shutdown.clone();

        // Bind to 127.0.0.1:0 first to get an available port
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);

        let config = ProxyConfig::builder()
            .target_host(target.ip().to_string())
            .target_port(target.port())
            .proxy_port(addr.port())
            .proxy_type(ProxyType::Tcp)
            .build()
            .unwrap();

        tokio::spawn(async move {
            let _ = proxy.start(config, shutdown).await;
        });

        // Wait for the proxy to be ready
        assert!(
            test_utils::wait_for_port(addr).await,
            "Proxy failed to start"
        );

        (shutdown_clone, addr)
    }

    #[tokio::test]
    async fn test_tcp_proxy_echo() {
        // Arrange
        let (echo_server, shutdown, proxy_addr) = setup_proxy().await;
        let test_data = b"Hello, proxy!";
        let mut response = vec![0; test_data.len()];

        // Act
        let mut stream = TcpStream::connect(proxy_addr).await.unwrap();
        stream.write_all(test_data).await.unwrap();
        stream.flush().await.unwrap();

        let n = tokio::time::timeout(TEST_TIMEOUT, stream.read_exact(&mut response))
            .await
            .unwrap()
            .unwrap();

        // Assert
        assert_eq!(n, test_data.len());
        assert_eq!(&response, test_data);

        // Cleanup
        shutdown.notify_one();
        echo_server.shutdown();
    }

    #[tokio::test]
    async fn test_tcp_proxy_large_data() {
        // Arrange
        let (echo_server, shutdown, proxy_addr) = setup_proxy().await;
        let test_data = vec![0x55; 1024 * 1024]; // 1MB of data
        let mut response = vec![0; test_data.len()];

        // Act
        let mut stream = TcpStream::connect(proxy_addr).await.unwrap();
        stream.write_all(&test_data).await.unwrap();
        stream.flush().await.unwrap();

        let n = tokio::time::timeout(TEST_TIMEOUT, stream.read_exact(&mut response))
            .await
            .unwrap()
            .unwrap();

        // Assert
        assert_eq!(n, test_data.len());
        assert_eq!(response, test_data);

        // Cleanup
        shutdown.notify_one();
        echo_server.shutdown();
    }

    #[tokio::test]
    async fn test_tcp_proxy_multiple_clients() {
        // Arrange
        let (echo_server, shutdown, proxy_addr) = setup_proxy().await;
        let test_data = b"Hello from client";
        let client_count = 5;
        let mut handles = Vec::new();

        // Act
        for i in 0..client_count {
            let addr = proxy_addr;
            let data = test_data.to_vec();
            handles.push(tokio::spawn(async move {
                let mut stream = TcpStream::connect(addr).await.unwrap();
                stream.write_all(&data).await.unwrap();
                stream.flush().await.unwrap();

                let mut response = vec![0; data.len()];
                let n = stream.read_exact(&mut response).await.unwrap();
                (i, n, response)
            }));
        }

        // Assert
        for handle in handles {
            let (client_id, n, response) = handle.await.unwrap();
            assert_eq!(
                n,
                test_data.len(),
                "Client {client_id} received wrong data length"
            );
            assert_eq!(
                &response, test_data,
                "Client {client_id} received incorrect data"
            );
        }

        // Cleanup
        shutdown.notify_one();
        echo_server.shutdown();
    }

    fn echo_target_config(echo_server: &TestServer, resolved_ip: Option<&str>) -> ProxyConfig {
        ProxyConfig::builder()
            .target_host("localhost".to_string())
            .resolved_ip(resolved_ip.map(str::to_string))
            .target_port(echo_server.addr().port())
            .proxy_port(1)
            .proxy_type(ProxyType::Tcp)
            .build()
            .unwrap()
    }

    #[tokio::test]
    async fn target_connections_have_keepalive_on() {
        let echo_server = test_utils::setup_test_tcp_echo_server().await;

        for resolved_ip in [Some("127.0.0.1"), None] {
            let stream = TcpProxy::new()
                .connect_to_target(&echo_target_config(&echo_server, resolved_ip))
                .await
                .unwrap();
            assert!(
                SockRef::from(&stream).keepalive().unwrap(),
                "no keepalive with resolved ip {resolved_ip:?}"
            );
        }

        echo_server.shutdown();
    }

    #[tokio::test]
    async fn a_reply_split_in_two_writes_is_not_held_back() {
        let target = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target_addr = target.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let (mut stream, _) = target.accept().await.unwrap();
                stream.set_nodelay(true).unwrap();
                tokio::spawn(async move {
                    let mut request = [0u8; 1];
                    while stream.read_exact(&mut request).await.is_ok() {
                        stream.write_all(&[1u8; 200]).await.unwrap();
                        tokio::time::sleep(Duration::from_millis(1)).await;
                        stream.write_all(&[2u8; 200]).await.unwrap();
                    }
                });
            }
        });
        let (shutdown, proxy_addr) = start_proxy(target_addr).await;

        let mut client = TcpStream::connect(proxy_addr).await.unwrap();
        client.set_nodelay(true).unwrap();
        let mut reply = [0u8; 400];
        let started = std::time::Instant::now();
        for _ in 0..10 {
            client.write_all(&[0u8]).await.unwrap();
            tokio::time::timeout(TEST_TIMEOUT, client.read_exact(&mut reply))
                .await
                .unwrap()
                .unwrap();
        }
        let elapsed = started.elapsed();

        assert!(
            elapsed < Duration::from_millis(200),
            "10 round trips took {elapsed:?}"
        );
        shutdown.notify_one();
    }

    #[tokio::test]
    async fn a_stale_resolved_ip_falls_back_to_the_hostname() {
        let echo_server = test_utils::setup_test_tcp_echo_server().await;
        let free = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = free.local_addr().unwrap();
        drop(free);
        let config = ProxyConfig {
            proxy_port: proxy_addr.port(),
            ..echo_target_config(&echo_server, Some("127.0.0.2"))
        };
        let shutdown = Arc::new(Notify::new());
        let proxy_shutdown = shutdown.clone();
        tokio::spawn(async move {
            let _ = TcpProxy::new().start(config, proxy_shutdown).await;
        });
        assert!(test_utils::wait_for_port(proxy_addr).await);

        let mut stream = TcpStream::connect(proxy_addr).await.unwrap();
        stream.write_all(b"ping").await.unwrap();
        let mut buf = [0u8; 4];
        timeout(Duration::from_secs(15), stream.read_exact(&mut buf))
            .await
            .expect("no reply within 15s")
            .expect("relay closed the connection instead of falling back to the hostname");
        assert_eq!(&buf, b"ping");

        shutdown.notify_one();
        echo_server.shutdown();
    }

    #[test]
    fn test_tcp_backoff_calculation() {
        let mut backoff_ms: u64 = 10;
        for _ in 0..9 {
            backoff_ms = (backoff_ms * 2).min(5000);
        }
        assert_eq!(backoff_ms, 5000);
    }
}
