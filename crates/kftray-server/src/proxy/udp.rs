use std::{
    sync::Arc,
    time::Duration,
};

use async_trait::async_trait;
use log::{
    debug,
    error,
    info,
    warn,
};
use tokio::{
    io::{
        AsyncReadExt,
        AsyncWriteExt,
    },
    net::{
        TcpListener,
        TcpStream,
        UdpSocket,
        tcp::{
            ReadHalf,
            WriteHalf,
        },
    },
    sync::{
        Mutex,
        Notify,
    },
};

use crate::proxy::{
    config::ProxyConfig,
    error::ProxyError,
    traits::ProxyHandler,
};

const MAX_UDP_PAYLOAD_SIZE: usize = 65507;

#[derive(Clone)]
pub struct UdpProxy;

impl UdpProxy {
    pub fn new() -> Self {
        Self
    }

    async fn create_udp_socket(&self, config: &ProxyConfig) -> Result<UdpSocket, ProxyError> {
        let socket = UdpSocket::bind("0.0.0.0:0").await?;
        socket
            .connect((config.target_host.as_str(), config.target_port))
            .await?;

        debug!(
            "Connected UDP socket to {}:{}",
            config.target_host, config.target_port
        );
        Ok(socket)
    }

    async fn handle_udp_connection(
        &self, mut tcp_stream: TcpStream, config: &ProxyConfig,
    ) -> Result<(), ProxyError> {
        let udp_socket = self.create_udp_socket(config).await?;
        tcp_stream.set_nodelay(true)?;
        let (mut reader, writer) = tcp_stream.split();
        let writer = Mutex::new(writer);

        tokio::select! {
            result = Self::relay_to_target(&mut reader, &writer, &udp_socket) => result,
            result = Self::relay_to_client(&udp_socket, &writer) => result,
        }
    }

    async fn relay_to_target(
        reader: &mut ReadHalf<'_>, writer: &Mutex<WriteHalf<'_>>, udp_socket: &UdpSocket,
    ) -> Result<(), ProxyError> {
        let mut size_buf = [0u8; 4];
        let mut buffer = vec![0u8; MAX_UDP_PAYLOAD_SIZE];

        loop {
            match reader.read_exact(&mut size_buf).await {
                Ok(_) => {
                    let size = u32::from_be_bytes(size_buf);
                    debug!("Read size: {size}");

                    if size as usize > MAX_UDP_PAYLOAD_SIZE {
                        let err = ProxyError::InvalidData(format!(
                            "UDP packet size {size} exceeds maximum allowed {MAX_UDP_PAYLOAD_SIZE}"
                        ));
                        let mut writer = writer.lock().await;
                        writer.write_all(&0u32.to_be_bytes()).await?;
                        writer.flush().await?;
                        return Err(err);
                    }

                    let payload = &mut buffer[..size as usize];
                    match reader.read_exact(payload).await {
                        Ok(_) => {
                            debug!("Received {size} bytes from TCP");
                            Self::send_to_target(udp_socket, payload).await?;
                            debug!("Sent {size} bytes to UDP");
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                            debug!("TCP connection closed while reading payload");
                            return Ok(());
                        }
                        Err(e) => {
                            error!("Error reading TCP payload: {e}");
                            return Err(ProxyError::Io(e));
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                    debug!("TCP connection closed");
                    return Ok(());
                }
                Err(e) => {
                    error!("TCP read error: {e}");
                    return Err(ProxyError::Io(e));
                }
            }
        }
    }

    async fn send_to_target(udp_socket: &UdpSocket, payload: &[u8]) -> std::io::Result<()> {
        match udp_socket.send(payload).await {
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => {
                debug!("UDP target refused an earlier datagram: {e}");
                match udp_socket.send(payload).await {
                    Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => {
                        debug!("UDP target refused the datagram, dropping it: {e}");
                        Ok(())
                    }
                    result => result.map(|_| ()),
                }
            }
            result => result.map(|_| ()),
        }
    }

    async fn relay_to_client(
        udp_socket: &UdpSocket, writer: &Mutex<WriteHalf<'_>>,
    ) -> Result<(), ProxyError> {
        let mut response = vec![0u8; MAX_UDP_PAYLOAD_SIZE];

        loop {
            let n = match udp_socket.recv(&mut response).await {
                Ok(n) => n,
                Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => {
                    debug!("UDP target refused an earlier datagram: {e}");
                    continue;
                }
                Err(e) => {
                    error!("UDP receive error: {e}");
                    return Err(ProxyError::Io(e));
                }
            };
            debug!("Received {n} bytes from UDP");

            let mut writer = writer.lock().await;
            writer.write_all(&(n as u32).to_be_bytes()).await?;
            writer.write_all(&response[..n]).await?;
            writer.flush().await?;
            debug!("Sent response back to TCP client");
        }
    }
}

#[async_trait]
impl ProxyHandler for UdpProxy {
    async fn start(&self, config: ProxyConfig, shutdown: Arc<Notify>) -> Result<(), ProxyError> {
        let listener = TcpListener::bind(format!("0.0.0.0:{}", config.proxy_port)).await?;
        info!("UDP-over-TCP Proxy started on port {}", config.proxy_port);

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
                                if let Err(e) = proxy.handle_udp_connection(stream, &config).await {
                                    error!("Error handling client: {e}");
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
                                    info!("Shutdown signal received during backoff, stopping UDP proxy");
                                    return Ok(());
                                }
                            }
                            continue;
                        }
                    }
                }
                _ = shutdown.notified() => {
                    info!("Shutdown signal received, stopping UDP proxy");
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
        let echo_server = test_utils::setup_test_udp_echo_server().await;
        let (shutdown, addr) = start_proxy(echo_server.addr()).await;
        (echo_server, shutdown, addr)
    }

    async fn start_proxy(target: SocketAddr) -> (Arc<Notify>, SocketAddr) {
        let proxy = UdpProxy::new();
        let shutdown = Arc::new(Notify::new());
        let shutdown_clone = shutdown.clone();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);

        let config = ProxyConfig::builder()
            .target_host(target.ip().to_string())
            .target_port(target.port())
            .proxy_port(addr.port())
            .proxy_type(ProxyType::Udp)
            .build()
            .unwrap();

        tokio::spawn(async move {
            let _ = proxy.start(config, shutdown).await;
        });

        assert!(
            test_utils::wait_for_port(addr).await,
            "Proxy failed to start"
        );

        (shutdown_clone, addr)
    }

    async fn write_frame(stream: &mut TcpStream, data: &[u8]) {
        stream
            .write_all(&(data.len() as u32).to_be_bytes())
            .await
            .unwrap();
        stream.write_all(data).await.unwrap();
        stream.flush().await.unwrap();
    }

    async fn read_frame(stream: &mut TcpStream) -> Vec<u8> {
        let mut size_buf = [0u8; 4];
        stream.read_exact(&mut size_buf).await.unwrap();
        let mut frame = vec![0u8; u32::from_be_bytes(size_buf) as usize];
        stream.read_exact(&mut frame).await.unwrap();
        frame
    }

    async fn send_udp_packet(stream: &mut TcpStream, data: &[u8]) -> Result<Vec<u8>, ProxyError> {
        // Send packet size and data
        stream.write_all(&(data.len() as u32).to_be_bytes()).await?;
        stream.write_all(data).await?;
        stream.flush().await?;

        // Read response size
        let mut size_buf = [0u8; 4];
        stream.read_exact(&mut size_buf).await?;
        let response_size = u32::from_be_bytes(size_buf) as usize;

        // If response size is 0, this indicates an error
        if response_size == 0 {
            return Err(ProxyError::InvalidData("Oversized packet".into()));
        }

        // Read response data
        let mut response = vec![0u8; response_size];
        stream.read_exact(&mut response).await?;

        Ok(response)
    }

    #[tokio::test]
    async fn test_udp_proxy_echo() {
        // Arrange
        let (echo_server, shutdown, proxy_addr) = setup_proxy().await;
        let test_data = b"Hello, UDP proxy!";

        // Act
        let mut stream = TcpStream::connect(proxy_addr).await.unwrap();
        let response = tokio::time::timeout(TEST_TIMEOUT, send_udp_packet(&mut stream, test_data))
            .await
            .unwrap()
            .unwrap();

        // Assert
        assert_eq!(response, test_data);

        // Cleanup
        shutdown.notify_one();
        echo_server.shutdown();
    }

    #[tokio::test]
    async fn a_reply_is_not_held_back_behind_its_length() {
        let (echo_server, shutdown, proxy_addr) = setup_proxy().await;
        let mut stream = TcpStream::connect(proxy_addr).await.unwrap();
        stream.set_nodelay(true).unwrap();

        let started = std::time::Instant::now();
        for _ in 0..10 {
            let response =
                tokio::time::timeout(TEST_TIMEOUT, send_udp_packet(&mut stream, &[7u8; 100]))
                    .await
                    .unwrap()
                    .unwrap();
            assert_eq!(response, [7u8; 100]);
        }
        let elapsed = started.elapsed();

        assert!(
            elapsed < Duration::from_millis(200),
            "10 round trips took {elapsed:?}"
        );
        shutdown.notify_one();
        echo_server.shutdown();
    }

    #[tokio::test]
    async fn test_udp_proxy_large_packet() {
        // Arrange
        let (echo_server, shutdown, proxy_addr) = setup_proxy().await;
        let test_data = vec![0x55; 1024]; // 1KB packet

        // Act
        let mut stream = TcpStream::connect(proxy_addr).await.unwrap();
        let response = tokio::time::timeout(TEST_TIMEOUT, send_udp_packet(&mut stream, &test_data))
            .await
            .unwrap()
            .unwrap();

        // Assert
        assert_eq!(response, test_data);

        // Cleanup
        shutdown.notify_one();
        echo_server.shutdown();
    }

    #[tokio::test]
    async fn test_udp_proxy_multiple_packets() {
        // Arrange
        let (echo_server, shutdown, proxy_addr) = setup_proxy().await;
        let test_data = b"Packet";
        let packet_count = 5;

        // Act
        let mut stream = TcpStream::connect(proxy_addr).await.unwrap();

        for i in 0..packet_count {
            let response =
                tokio::time::timeout(TEST_TIMEOUT, send_udp_packet(&mut stream, test_data))
                    .await
                    .unwrap()
                    .unwrap();

            // Assert
            assert_eq!(response, test_data, "Packet {i} was not echoed correctly");
        }

        // Cleanup
        shutdown.notify_one();
        echo_server.shutdown();
    }

    #[tokio::test]
    async fn test_udp_proxy_oversized_packet() {
        // Arrange
        let (echo_server, shutdown, proxy_addr) = setup_proxy().await;
        let oversized_data = vec![0; MAX_UDP_PAYLOAD_SIZE + 1];

        // Act
        let mut stream = TcpStream::connect(proxy_addr).await.unwrap();
        let result = send_udp_packet(&mut stream, &oversized_data).await;

        // Assert
        assert!(matches!(result, Err(ProxyError::InvalidData(_))));

        // Cleanup
        shutdown.notify_one();
        echo_server.shutdown();
    }

    #[tokio::test]
    async fn datagrams_without_replies_reach_the_target_at_once() {
        let target = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let (shutdown, proxy_addr) = start_proxy(target.local_addr().unwrap()).await;
        let mut stream = TcpStream::connect(proxy_addr).await.unwrap();

        for data in [b"one", b"two", b"thr"] {
            write_frame(&mut stream, data).await;
        }

        let mut buf = [0u8; 16];
        for expected in [b"one", b"two", b"thr"] {
            let n = tokio::time::timeout(Duration::from_secs(1), target.recv(&mut buf))
                .await
                .expect("the relay held a datagram back while waiting for a reply")
                .unwrap();
            assert_eq!(&buf[..n], expected);
        }

        shutdown.notify_one();
    }

    #[tokio::test]
    async fn every_reply_reaches_the_client_without_a_new_datagram() {
        let target = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let (shutdown, proxy_addr) = start_proxy(target.local_addr().unwrap()).await;
        let mut stream = TcpStream::connect(proxy_addr).await.unwrap();

        write_frame(&mut stream, b"subscribe").await;
        let mut buf = [0u8; 16];
        let (_, relay) = target.recv_from(&mut buf).await.unwrap();
        for reply in [b"first", b"again"] {
            target.send_to(reply, relay).await.unwrap();
        }

        for expected in [b"first", b"again"] {
            let frame = tokio::time::timeout(Duration::from_secs(1), read_frame(&mut stream))
                .await
                .expect("the relay held a reply back until the client sent again");
            assert_eq!(frame, expected);
        }

        shutdown.notify_one();
    }

    #[tokio::test]
    async fn a_datagram_to_a_closed_port_keeps_the_tunnel_open() {
        let target = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let target_addr = target.local_addr().unwrap();
        let (shutdown, proxy_addr) = start_proxy(target_addr).await;
        let mut stream = TcpStream::connect(proxy_addr).await.unwrap();

        write_frame(&mut stream, b"one").await;
        let mut buf = [0u8; 16];
        let n = target.recv(&mut buf).await.unwrap();
        assert_eq!(&buf[..n], b"one");

        drop(target);
        write_frame(&mut stream, b"two").await;
        tokio::time::sleep(Duration::from_millis(300)).await;

        let target = UdpSocket::bind(target_addr).await.unwrap();
        write_frame(&mut stream, b"thr").await;
        let n = tokio::time::timeout(Duration::from_secs(1), target.recv(&mut buf))
            .await
            .expect("the relay closed the tunnel after the target refused a datagram")
            .unwrap();
        assert_eq!(&buf[..n], b"thr");

        shutdown.notify_one();
    }

    #[tokio::test]
    async fn a_send_after_a_refused_datagram_reaches_the_target() {
        let target = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let target_addr = target.local_addr().unwrap();
        drop(target);
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        socket.connect(target_addr).await.unwrap();

        socket.send(b"two").await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        let target = UdpSocket::bind(target_addr).await.unwrap();

        UdpProxy::send_to_target(&socket, b"thr").await.unwrap();
        let mut buf = [0u8; 16];
        let n = tokio::time::timeout(Duration::from_secs(1), target.recv(&mut buf))
            .await
            .expect("the relay dropped the datagram sent after the refused one")
            .unwrap();
        assert_eq!(&buf[..n], b"thr");
    }

    #[test]
    fn test_udp_backoff_calculation() {
        let mut backoff_ms: u64 = 10;
        for _ in 0..9 {
            backoff_ms = (backoff_ms * 2).min(5000);
        }
        assert_eq!(backoff_ms, 5000);
    }
}
