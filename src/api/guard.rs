//! Keeps clients that never log in from holding connections open.

use std::{
    collections::HashMap,
    io,
    net::{IpAddr, Ipv6Addr, SocketAddr},
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
    task::{Context, Poll},
    time::Duration,
};

use axum::{
    extract::connect_info::Connected,
    serve::{IncomingStream, Listener},
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::{TcpListener, TcpStream},
    time::{Sleep, sleep},
};

use crate::lock;

/// How long a connection may take to send the right password.
const LOGIN_TIMEOUT: Duration = Duration::from_secs(10);
/// Connections per address that haven't logged in yet. Real clients do so right away.
const MAX_WAITING: usize = 64;

type Waiting = Arc<Mutex<HashMap<IpAddr, usize>>>;

pub struct Guarded {
    listener: TcpListener,
    waiting: Waiting,
    timeout: Duration,
}

impl Guarded {
    pub fn new(listener: TcpListener) -> Guarded {
        Guarded { listener, waiting: Waiting::default(), timeout: LOGIN_TIMEOUT }
    }
}

/// One IPv6 user usually has a whole /64, so count those as one address.
fn counted_as(ip: IpAddr) -> IpAddr {
    match ip.to_canonical() {
        IpAddr::V6(ip) => IpAddr::V6(Ipv6Addr::from(u128::from(ip) >> 64 << 64)),
        ip => ip,
    }
}

impl Listener for Guarded {
    type Io = Connection;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Connection, SocketAddr) {
        loop {
            let (stream, address) = Listener::accept(&mut self.listener).await;
            let ip = counted_as(address.ip());
            {
                let mut waiting = lock(&self.waiting);
                let count = waiting.entry(ip).or_default();
                if *count >= MAX_WAITING {
                    continue;
                }
                *count += 1;
            }
            let login = Login(Arc::new(Entry { done: AtomicBool::new(false), ip, waiting: self.waiting.clone() }));
            return (Connection { stream, login, deadline: Box::pin(sleep(self.timeout)) }, address);
        }
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
    }
}

struct Entry {
    done: AtomicBool,
    ip: IpAddr,
    waiting: Waiting,
}

/// Whether a connection has sent the right password.
#[derive(Clone)]
pub struct Login(Arc<Entry>);

impl Login {
    /// It did, or it's gone. Either way it no longer counts as waiting.
    pub fn done(&self) {
        if self.0.done.swap(true, Relaxed) {
            return;
        }
        let mut waiting = lock(&self.0.waiting);
        if let Some(count) = waiting.get_mut(&self.0.ip) {
            *count -= 1;
            if *count == 0 {
                waiting.remove(&self.0.ip);
            }
        }
    }
}

impl Connected<IncomingStream<'_, Guarded>> for Login {
    fn connect_info(stream: IncomingStream<'_, Guarded>) -> Login {
        stream.io().login.clone()
    }
}

pub struct Connection {
    stream: TcpStream,
    login: Login,
    deadline: Pin<Box<Sleep>>,
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.login.done();
    }
}

impl AsyncRead for Connection {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        if !self.login.0.done.load(Relaxed) && self.deadline.as_mut().poll(cx).is_ready() {
            return Poll::Ready(Err(io::ErrorKind::TimedOut.into()));
        }
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for Connection {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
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

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;
    use crate::api::{router, tests::state};

    async fn serve(timeout: Duration) -> (SocketAddr, Waiting) {
        let mut listener = Guarded::new(TcpListener::bind("127.0.0.1:0").await.unwrap());
        listener.timeout = timeout;
        let (address, waiting) = (listener.local_addr().unwrap(), listener.waiting.clone());
        let app = router(state()).into_make_service_with_connect_info::<Login>();
        tokio::spawn(axum::serve(listener, app).into_future());
        (address, waiting)
    }

    /// Whether the server closes the connection within a second.
    async fn is_closed(stream: &mut TcpStream) -> bool {
        let read = async { while stream.read(&mut [0; 512]).await.is_ok_and(|n| n > 0) {} };
        tokio::time::timeout(Duration::from_secs(1), read).await.is_ok()
    }

    #[tokio::test]
    async fn only_clients_with_the_password_may_stay_connected() {
        let (address, waiting) = serve(Duration::from_millis(200)).await;
        for (request, stays) in [
            ("", false),
            ("GET /version HTTP/1.1\r\nHost: x\r\n", false),
            ("GET /version HTTP/1.1\r\nHost: x\r\nAuthorization: wrong\r\n\r\n", false),
            ("GET /version HTTP/1.1\r\nHost: x\r\nAuthorization: pw\r\n\r\n", true),
        ] {
            let mut stream = TcpStream::connect(address).await.unwrap();
            stream.write_all(request.as_bytes()).await.unwrap();
            assert_eq!(is_closed(&mut stream).await, !stays, "{request:?}");
        }
        assert!(lock(&waiting).is_empty());
    }

    #[tokio::test]
    async fn an_address_can_only_have_so_many_waiting() {
        let (address, waiting) = serve(Duration::from_secs(60)).await;
        let mut held = Vec::new();
        for _ in 0..MAX_WAITING {
            held.push(TcpStream::connect(address).await.unwrap());
        }
        assert!(is_closed(&mut TcpStream::connect(address).await.unwrap()).await);
        assert!(!is_closed(&mut held[0]).await);
        // room again once they're gone
        held.clear();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(lock(&waiting).is_empty());
        assert!(!is_closed(&mut TcpStream::connect(address).await.unwrap()).await);
    }

    #[test]
    fn an_ipv6_network_counts_as_one_address() {
        let ip = |text: &str| counted_as(text.parse().unwrap());
        assert_eq!(ip("2a01:4f8:1:2::1"), ip("2a01:4f8:1:2:3:4:5:6"));
        assert_ne!(ip("2a01:4f8:1:2::1"), ip("2a01:4f8:1:3::1"));
        assert_eq!(ip("::ffff:1.2.3.4"), ip("1.2.3.4"));
    }
}
