//! HTTP/1 admission and request header deadlines for the gateway listener.
use axum::{Router, body::Body, extract::connect_info::IntoMakeServiceWithConnectInfo};
use hyper::{Request, body::Incoming, server::conn::http1};
use hyper_util::{
    rt::{TokioIo, TokioTimer},
    service::TowerToHyperService,
};
use sepia_gateway::{realtime::ReadProgress, snapshot::Snapshots};
use std::{
    io::{self, IoSlice},
    net::SocketAddr,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::TcpListener,
    sync::{OwnedSemaphorePermit, Semaphore},
};
use tower::ServiceExt;

const ACCEPT_ERROR_BACKOFF: Duration = Duration::from_secs(1);

pub async fn serve(listener: TcpListener, router: Router, snapshots: Arc<Snapshots>) -> ! {
    let slots = Arc::new(Semaphore::new(snapshots.get().inbound_max_connections));
    let service = router.into_make_service_with_connect_info::<SocketAddr>();
    loop {
        // Leave excess connections in the OS backlog. No waiting tasks or sockets.
        let permit = slots
            .clone()
            .acquire_owned()
            .await
            .expect("listener owns slots");
        let (stream, peer) = match listener.accept().await {
            Ok(connection) => connection,
            Err(error) => {
                drop(permit);
                if !matches!(
                    error.kind(),
                    io::ErrorKind::ConnectionRefused
                        | io::ErrorKind::ConnectionAborted
                        | io::ErrorKind::ConnectionReset
                ) {
                    eprintln!("Gateway accept failed ({:?})", error.kind());
                    tokio::time::sleep(ACCEPT_ERROR_BACKOFF).await;
                }
                continue;
            }
        };
        let timeout = Duration::from_secs(snapshots.get().inbound_header_timeout_seconds);
        let io = LimitedIo {
            stream,
            _permit: permit,
        };
        tokio::spawn(serve_one(io, peer, service.clone(), timeout));
    }
}

async fn serve_one<T: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    io: LimitedIo<T>,
    peer: SocketAddr,
    service: IntoMakeServiceWithConnectInfo<Router, SocketAddr>,
    timeout: Duration,
) {
    // Axum's WebSocket exposes only complete messages. The upgraded reader
    // also needs to see progress while the decoder is assembling a large one.
    let reads = ReadProgress::default();
    let io = reads.clone().track(io);
    let service = service
        .oneshot(peer)
        .await
        .unwrap_or_else(|never| match never {})
        .map_request(move |mut request: Request<Incoming>| {
            if request.headers().contains_key(hyper::header::UPGRADE) {
                request.extensions_mut().insert(reads.clone());
            }
            request.map(Body::new)
        });
    let result = http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(timeout)
        .keep_alive(true)
        .serve_connection(TokioIo::new(io), TowerToHyperService::new(service))
        .with_upgrades()
        .await;
    if let Err(error) = result
        && error.is_timeout()
    {
        eprintln!("inbound_header_timeout");
    }
}

// Hyper transfers the IO to the upgraded stream when its HTTP future completes.
// Keep the permit inside that IO until the final socket owner drops it.
struct LimitedIo<T> {
    stream: T,
    _permit: OwnedSemaphorePermit,
}

impl<T: AsyncRead + Unpin> AsyncRead for LimitedIo<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for LimitedIo<T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(cx, buf)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        extract::{ConnectInfo, WebSocketUpgrade},
        response::sse::{Event, Sse},
        routing::{get, post},
    };
    use std::{
        convert::Infallible,
        sync::atomic::{AtomicUsize, Ordering},
    };
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt, DuplexStream},
        net::TcpStream,
        task::JoinHandle,
        time::{advance, sleep, timeout},
    };

    const HEADER: Duration = Duration::from_secs(5);
    const GET: &[u8] = b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n";

    fn connection(router: Router) -> (DuplexStream, JoinHandle<()>, Arc<Semaphore>) {
        let (client, stream) = tokio::io::duplex(4096);
        let slots = Arc::new(Semaphore::new(1));
        let io = LimitedIo {
            stream,
            _permit: slots.clone().try_acquire_owned().unwrap(),
        };
        let server = tokio::spawn(serve_one(
            io,
            SocketAddr::from(([127, 0, 0, 1], 1234)),
            router.into_make_service_with_connect_info(),
            HEADER,
        ));
        (client, server, slots)
    }

    #[tokio::test(start_paused = true)]
    async fn header_deadline_is_absolute_and_restarts_on_keep_alive() {
        for (reuse, partial) in [(false, false), (false, true), (true, false), (true, true)] {
            let calls = Arc::new(AtomicUsize::new(0));
            let counter = calls.clone();
            let router = Router::new().route(
                "/",
                get(move || async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                    "ok"
                }),
            );
            let (mut client, server, slots) = connection(router);
            tokio::task::yield_now().await;
            if reuse {
                advance(HEADER - Duration::from_secs(1)).await;
                client.write_all(GET).await.unwrap();
                let mut response = [0; 1024];
                let n = client.read(&mut response).await.unwrap();
                assert!(response[..n].starts_with(b"HTTP/1.1 200"));
            }
            advance(HEADER - Duration::from_secs(1)).await;
            if partial {
                client.write_all(b"GET / HTTP/1.1\r\n").await.unwrap();
                tokio::task::yield_now().await;
            }
            assert!(!server.is_finished());
            timeout(Duration::from_secs(2), server)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(slots.available_permits(), 1);
            assert_eq!(calls.load(Ordering::SeqCst), usize::from(reuse));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn slow_upload_handler_and_sse_outlive_the_header_deadline() {
        let router = Router::new().route(
            "/",
            post(|body: String| async move {
                assert_eq!(body, "body");
                sleep(HEADER * 4).await;
                Sse::new(futures_util::stream::once(async {
                    sleep(HEADER * 4).await;
                    Ok::<_, Infallible>(Event::default().data("done"))
                }))
            }),
        );
        let (mut client, server, _) = connection(router);
        client.write_all(b"POST / HTTP/1.1\r\nHost: localhost\r\nContent-Length: 4\r\nConnection: close\r\n\r\n").await.unwrap();
        tokio::task::yield_now().await;
        advance(HEADER * 4).await;
        client.write_all(b"body").await.unwrap();
        let mut response = String::new();
        client.read_to_string(&mut response).await.unwrap();
        server.await.unwrap();
        assert!(response.contains("data: done"));
    }

    #[tokio::test]
    async fn cancelled_or_broken_connection_releases_slot() {
        for cancel in [true, false] {
            let (client, server, slots) = connection(Router::new());
            if cancel {
                server.abort();
                assert!(server.await.unwrap_err().is_cancelled());
            } else {
                drop(client);
                server.await.unwrap();
            }
            assert_eq!(slots.available_permits(), 1);
        }
    }

    #[tokio::test]
    async fn gateway_caps_live_sockets_including_upgrades_and_preserves_peer() {
        let dir = tempfile::tempdir().unwrap();
        let store = sepia_gateway::Store::connect(&dir.path().join("listener.db"))
            .await
            .unwrap();
        store
            .set_setting("inbound_max_connections", &2.into())
            .await
            .unwrap();
        let snapshots = Arc::new(Snapshots::load(&store).await.unwrap());
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, mut calls) = tokio::sync::mpsc::channel(4);
        let router = Router::new()
            .route(
                "/",
                get(
                    move |ConnectInfo(peer): ConnectInfo<SocketAddr>| async move {
                        tx.send(peer).await.unwrap();
                        "ok"
                    },
                ),
            )
            .route(
                "/ws",
                get(
                    |_: axum::Extension<ReadProgress>, ws: WebSocketUpgrade| async {
                        ws.on_upgrade(|mut socket| async move {
                            let _ = socket.recv().await;
                        })
                    },
                ),
            );
        let server = tokio::spawn(serve(listener, router, snapshots.clone()));
        let request = async || {
            let mut socket = TcpStream::connect(addr).await.unwrap();
            socket.write_all(GET).await.unwrap();
            socket
        };
        timeout(Duration::from_secs(10), async {
            let (ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws"))
                .await
                .unwrap();
            let first = request().await;
            assert_eq!(calls.recv().await, Some(first.local_addr().unwrap()));
            store
                .set_setting("inbound_max_connections", &3.into())
                .await
                .unwrap();
            snapshots.refresh(&store).await.unwrap();
            let second = request().await;
            assert!(
                timeout(Duration::from_millis(100), calls.recv())
                    .await
                    .is_err()
            );
            drop(first);
            assert_eq!(calls.recv().await, Some(second.local_addr().unwrap()));
            let third = request().await;
            assert!(
                timeout(Duration::from_millis(100), calls.recv())
                    .await
                    .is_err()
            );
            drop(ws);
            assert_eq!(calls.recv().await, Some(third.local_addr().unwrap()));
        })
        .await
        .unwrap();
        server.abort();
    }
}
