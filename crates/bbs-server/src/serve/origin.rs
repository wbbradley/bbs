//! Where a call comes from, when a proxy stands between the caller and this
//! server: the PROXY protocol listener (`--proxy-listen`), which learns the
//! caller's address from the proxy, and the lookup of a tailnet address's
//! device name in the proxy's tailscaled (`--tailscale-socket`).

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::Duration;

use bbs_core::db::Origin;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::{TcpListener, TcpStream, UnixStream};
use tokio::sync::mpsc;
use tokio::time::Instant;
use tonic::transport::server::{Connected, TcpConnectInfo};

/// How long a proxy has to send its header.
const HEADER_WAIT: Duration = Duration::from_secs(5);
/// Connections whose header is awaited or that the server has yet to take.
const PENDING: usize = 256;
const SIGNATURE: [u8; 12] = *b"\r\n\r\n\0\r\nQUIT\n";
/// Longest address block accepted; the longest address with room for TLVs.
const MAX_BLOCK: usize = 1024;

/// How long a lookup may hold up a call. The call goes on without a name.
const LOOKUP_WAIT: Duration = Duration::from_secs(1);
/// How long a name is reused, so a renamed device shows soon.
const NAME_TTL: Duration = Duration::from_secs(60);
/// How long a failed lookup is not repeated.
const FAILURE_TTL: Duration = Duration::from_secs(10);
const MAX_CACHED: usize = 1024;
const MAX_REPLY: u64 = 1 << 20;

/// A connection that knows its caller's address, proxied or not.
pub struct Conn {
    stream: TcpStream,
    info: TcpConnectInfo,
}

impl Conn {
    pub fn direct(stream: TcpStream) -> Conn {
        let info = stream.connect_info();
        Conn { stream, info }
    }
}

impl Connected for Conn {
    type ConnectInfo = TcpConnectInfo;
    fn connect_info(&self) -> TcpConnectInfo {
        self.info.clone()
    }
}

impl AsyncRead for Conn {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for Conn {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write_vectored(cx, bufs)
    }
    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }
}

/// Accept connections that open with a PROXY protocol v2 header; any other
/// is closed. Each header is read on its own task, so a slow one holds up
/// nobody else. Ends when the receiver is dropped.
pub fn accept_proxied(listener: TcpListener) -> mpsc::Receiver<io::Result<Conn>> {
    let (tx, rx) = mpsc::channel(PENDING);
    tokio::spawn(async move {
        loop {
            let Ok(permit) = tx.clone().reserve_owned().await else {
                return;
            };
            let accepted = tokio::select! {
                accepted = listener.accept() => accepted,
                () = tx.closed() => return,
            };
            let mut stream = match accepted {
                Ok((stream, _)) => stream,
                Err(err) => {
                    tracing::warn!("proxied listener: {err}");
                    // Out of file descriptors, for one, does not clear at once.
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            };
            tokio::spawn(async move {
                let header = tokio::time::timeout(HEADER_WAIT, read_header(&mut stream))
                    .await
                    .unwrap_or_else(|_| Err(io::ErrorKind::TimedOut.into()));
                match header {
                    Ok(source) => {
                        let mut info = stream.connect_info();
                        // A LOCAL connection is the proxy's own.
                        info.remote_addr = source.or(info.remote_addr);
                        permit.send(Ok(Conn { stream, info }));
                    }
                    Err(err) => tracing::warn!("proxied connection refused: {err}"),
                }
            });
        }
    });
    rx
}

/// Read one v2 header and nothing past it; the caller's address, or `None`
/// for a connection the proxy made itself.
async fn read_header(stream: &mut (impl AsyncRead + Unpin)) -> io::Result<Option<SocketAddr>> {
    let bad = |what: &str| io::Error::new(io::ErrorKind::InvalidData, what.to_string());
    let mut head = [0; 16];
    stream.read_exact(&mut head).await?;
    if head[..12] != SIGNATURE {
        return Err(bad("no PROXY protocol v2 header"));
    }
    let len = usize::from(u16::from_be_bytes([head[14], head[15]]));
    if len > MAX_BLOCK {
        return Err(bad("PROXY protocol header too long"));
    }
    let mut block = vec![0; len];
    stream.read_exact(&mut block).await?;
    match (head[12], head[13]) {
        (0x20, _) => Ok(None),
        (0x21, 0x11) if len >= 12 => {
            let ip = Ipv4Addr::from(<[u8; 4]>::try_from(&block[..4]).expect("4 bytes"));
            let port = u16::from_be_bytes([block[8], block[9]]);
            Ok(Some((ip, port).into()))
        }
        (0x21, 0x21) if len >= 36 => {
            let ip = Ipv6Addr::from(<[u8; 16]>::try_from(&block[..16]).expect("16 bytes"));
            let port = u16::from_be_bytes([block[32], block[33]]);
            Ok(Some((ip.to_canonical(), port).into()))
        }
        _ => Err(bad("unsupported PROXY protocol header")),
    }
}

/// Turns a caller's address into an [`Origin`].
#[derive(Default)]
pub struct Origins {
    tailscaled: Option<PathBuf>,
    names: Mutex<HashMap<IpAddr, (Instant, Option<String>)>>,
}

impl Origins {
    pub fn new(tailscaled: Option<PathBuf>) -> Origins {
        Origins {
            tailscaled,
            names: Default::default(),
        }
    }

    pub async fn of(&self, peer: SocketAddr) -> Origin {
        let ip = peer.ip().to_canonical();
        Origin {
            address: ip.to_string(),
            device: self.device(SocketAddr::new(ip, peer.port())).await,
        }
    }

    async fn device(&self, peer: SocketAddr) -> Option<String> {
        let socket = self.tailscaled.as_deref()?;
        let ip = peer.ip();
        if !is_tailnet(ip) {
            return None;
        }
        let names = || self.names.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((until, name)) = names().get(&ip)
            && Instant::now() < *until
        {
            return name.clone();
        }
        let found = tokio::time::timeout(LOOKUP_WAIT, whois(socket, peer))
            .await
            .unwrap_or_else(|_| Err(io::ErrorKind::TimedOut.into()));
        let (name, ttl) = match found {
            Ok(name) => (Some(name), NAME_TTL),
            Err(err) => {
                tracing::warn!(address = %ip, "no device name: {err}");
                (None, FAILURE_TTL)
            }
        };
        let now = Instant::now();
        let mut names = names();
        if names.len() >= MAX_CACHED {
            names.retain(|_, (until, _)| now < *until);
        }
        if names.len() < MAX_CACHED {
            names.insert(ip, (now + ttl, name.clone()));
        }
        name
    }
}

/// Tailscale's address ranges: 100.64.0.0/10 and fd7a:115c:a1e0::/48.
fn is_tailnet(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => ip.octets()[0] == 100 && ip.octets()[1] & 0xc0 == 64,
        IpAddr::V6(ip) => ip.segments()[..3] == [0xfd7a, 0x115c, 0xa1e0],
    }
}

/// Ask tailscaled which device has this address. HTTP/1.0, so the reply is
/// never chunked and ends with the connection.
async fn whois(socket: &Path, peer: SocketAddr) -> io::Result<String> {
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct Whois {
        node: Node,
    }
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct Node {
        name: String,
    }
    let bad = |what: String| io::Error::new(io::ErrorKind::InvalidData, what);
    let mut stream = UnixStream::connect(socket).await?;
    let request = format!(
        "GET /localapi/v0/whois?addr={peer} HTTP/1.0\r\nHost: local-tailscaled.sock\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).await?;
    let mut reply = Vec::new();
    stream.take(MAX_REPLY).read_to_end(&mut reply).await?;
    let end = reply
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| bad("tailscaled sent no HTTP reply".into()))?;
    let head = String::from_utf8_lossy(&reply[..end]);
    let status = head.lines().next().unwrap_or_default();
    if status.split(' ').nth(1) != Some("200") {
        return Err(bad(format!("tailscaled answered {status:?}")));
    }
    let whois: Whois = serde_json::from_slice(&reply[end + 4..])?;
    // "obsidian.tail1234.ts.net." is shown as "obsidian".
    match whois.node.name.split('.').next() {
        Some(name) if !name.is_empty() => Ok(name.to_string()),
        _ => Err(bad("tailscaled knows no name for it".into())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(command: u8, family: u8, block: &[u8]) -> Vec<u8> {
        let mut out = SIGNATURE.to_vec();
        out.extend([command, family]);
        out.extend((block.len() as u16).to_be_bytes());
        out.extend(block);
        out
    }

    async fn read(bytes: &[u8]) -> (io::Result<Option<SocketAddr>>, usize) {
        let mut rest = bytes;
        let got = read_header(&mut rest).await;
        (got, rest.len())
    }

    #[tokio::test]
    async fn headers_give_the_caller_and_leave_the_rest() {
        let v4 = [100, 113, 117, 122, 10, 0, 0, 1, 0x1f, 0x90, 0x1e, 0x61];
        let mut bytes = header(0x21, 0x11, &v4);
        bytes.extend(b"PRI *");
        let (got, rest) = read(&bytes).await;
        assert_eq!(got.unwrap(), Some("100.113.117.122:8080".parse().unwrap()));
        assert_eq!(rest, 5);

        let mut v6 = [0; 36];
        v6[..16].copy_from_slice(&"fd7a:115c:a1e0::1".parse::<Ipv6Addr>().unwrap().octets());
        v6[33] = 7;
        // Extensions after the addresses are skipped.
        let mut block = v6.to_vec();
        block.extend([0x04, 0, 1, 0]);
        let (got, rest) = read(&header(0x21, 0x21, &block)).await;
        assert_eq!(got.unwrap(), Some("[fd7a:115c:a1e0::1]:7".parse().unwrap()));
        assert_eq!(rest, 0);

        let (got, _) = read(&header(0x20, 0, &[])).await;
        assert_eq!(got.unwrap(), None);
    }

    #[tokio::test]
    async fn other_openings_are_refused() {
        for bytes in [
            b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n".to_vec(),
            header(0x21, 0x11, &[1; 4]),
            header(0x21, 0x31, &[1; 216]),
            header(0x21, 0x11, &[1; MAX_BLOCK + 1]),
            header(0x21, 0x11, &[1; 12])[..20].to_vec(),
        ] {
            assert!(read(&bytes).await.0.is_err(), "{bytes:?}");
        }
    }

    /// A tailscaled that gives each connection the next reply, then is gone.
    fn tailscaled(replies: Vec<&'static str>) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tailscaled.sock");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        tokio::spawn(async move {
            for reply in replies {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = [0; 512];
                let n = stream.read(&mut request).await.unwrap();
                assert!(request[..n].starts_with(b"GET /localapi/v0/whois?addr=100.64.0.9:5 "));
                stream.write_all(reply.as_bytes()).await.unwrap();
            }
        });
        (dir, path)
    }

    #[tokio::test]
    async fn a_tailnet_address_gets_its_device_name_once() {
        let (_dir, path) = tailscaled(vec![
            "HTTP/1.0 200 OK\r\n\r\n{\"Node\":{\"Name\":\"obsidian.tail1.ts.net.\"},\"UserProfile\":{}}",
        ]);
        let origins = Origins::new(Some(path));
        for _ in 0..2 {
            // The second comes from the cache; nothing would answer it.
            let origin = origins.of("[::ffff:100.64.0.9]:5".parse().unwrap()).await;
            assert_eq!(origin.address, "100.64.0.9");
            assert_eq!(origin.device.as_deref(), Some("obsidian"));
        }
        let pod = origins.of("10.79.1.119:5".parse().unwrap()).await;
        assert_eq!((pod.address.as_str(), pod.device), ("10.79.1.119", None));
    }

    #[tokio::test]
    async fn a_failed_lookup_leaves_the_address() {
        let (_dir, path) = tailscaled(vec!["HTTP/1.0 404 Not Found\r\n\r\nno match\n"]);
        for socket in [path, "/nonexistent/tailscaled.sock".into()] {
            let origin = Origins::new(Some(socket))
                .of("100.64.0.9:5".parse().unwrap())
                .await;
            assert_eq!(
                (origin.address.as_str(), origin.device),
                ("100.64.0.9", None)
            );
        }
    }
}
