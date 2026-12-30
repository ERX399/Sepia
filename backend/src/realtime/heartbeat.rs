//! One clock per peer. Its reader observes traffic and its writer sends probes.
use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use std::{
    collections::HashSet,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    sync::watch,
    time::{Instant, sleep_until},
};

/// Shared by a socket and its WebSocket decoder. Keep only byte counts.
#[derive(Clone, Default)]
pub struct ReadProgress(Arc<AtomicUsize>);

/// Transport whose reads credit the shared counter. Named so the egress
/// transports can expose the wrapped stream type.
pub struct Tracked<T> {
    inner: T,
    reads: Arc<AtomicUsize>,
}

impl<T: AsyncRead + Unpin> AsyncRead for Tracked<T> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let this = self.get_mut();
        let filled = buf.filled().len();
        let result = Pin::new(&mut this.inner).poll_read(cx, buf);
        if let std::task::Poll::Ready(Ok(())) = &result {
            this.reads
                .fetch_add(buf.filled().len() - filled, Ordering::Relaxed);
        }
        result
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for Tracked<T> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        Pin::new(&mut self.get_mut().inner).poll_write(cx, buf)
    }

    fn poll_flush(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

impl ReadProgress {
    pub fn track<T>(self, inner: T) -> Tracked<T> {
        Tracked {
            inner,
            reads: self.0,
        }
    }

    pub(super) fn observe<S: Stream + Unpin>(
        &self,
        mut stream: S,
        heartbeat: &Heartbeat,
    ) -> impl Stream<Item = S::Item> + Unpin {
        // Start after the handshake. Only credit new bytes while decoding is
        // pending. A completed message (including any Pong) is classified by
        // the relay. Require a substantial chunk beyond a split control frame.
        const PROGRESS_BYTES: usize = 4096;
        let mut baseline = self.0.load(Ordering::Relaxed);
        futures_util::stream::poll_fn(move |cx| {
            let frame = stream.poll_next_unpin(cx);
            let total = self.0.load(Ordering::Relaxed);
            if frame.is_ready() {
                baseline = total;
            } else if total.wrapping_sub(baseline) >= PROGRESS_BYTES {
                baseline = total;
                heartbeat.read_progress();
            }
            frame
        })
    }
}

#[derive(Clone, Copy)]
pub(super) struct RealtimeLimits {
    pub probe_after: Duration,
    pub grace: Duration,
    pub write: Duration,
}

// At most 32 distinct WebSocket Ping payloads (4,000 bytes) per pending probe.
const MAX_FORWARDED_PINGS: usize = 32;

enum Phase {
    Idle(Instant),
    Sending,
    Waiting {
        deadline: Instant,
        forwarded_pings: HashSet<Bytes>,
    },
}

struct PeerLiveness {
    limits: RealtimeLimits,
    phase: Phase,
    paused: Option<Instant>,
    tag: uuid::Uuid,
    sequence: u64,
}

impl PeerLiveness {
    fn new(limits: RealtimeLimits, now: Instant) -> Self {
        Self {
            limits,
            phase: Phase::Idle(now + limits.probe_after),
            paused: None,
            tag: uuid::Uuid::new_v4(),
            sequence: 0,
        }
    }

    fn probe_due(&self) -> Option<Instant> {
        match self.phase {
            Phase::Idle(at) => Some(at),
            _ => None,
        }
    }

    fn expires_at(&self) -> Option<Instant> {
        match self.phase {
            Phase::Waiting { deadline, .. } if self.paused.is_none() => Some(deadline),
            _ => None,
        }
    }

    fn begin_probe(&mut self, now: Instant) -> Option<Bytes> {
        if self.probe_due()? > now {
            return None;
        }
        self.sequence += 1;
        self.phase = Phase::Sending;
        let mut payload = Vec::with_capacity(24);
        payload.extend_from_slice(self.tag.as_bytes());
        payload.extend_from_slice(&self.sequence.to_be_bytes());
        Some(payload.into())
    }

    fn on_probe_flushed(&mut self, now: Instant) {
        // The reader can already have observed the reply while send was flushing.
        if matches!(self.phase, Phase::Sending) {
            self.phase = Phase::Waiting {
                deadline: now + self.limits.grace,
                forwarded_pings: HashSet::new(),
            };
        }
    }

    fn try_register_ping(&mut self, payload: &[u8]) -> bool {
        // RFC 6455 §5.5.3 allows a peer to answer only the latest Ping it
        // has seen. Earlier replies can still be in flight when we send more.
        let Phase::Waiting {
            forwarded_pings, ..
        } = &mut self.phase
        else {
            return true;
        };
        if forwarded_pings.contains(payload) {
            return true;
        }
        if forwarded_pings.len() == MAX_FORWARDED_PINGS {
            return false;
        }
        forwarded_pings.insert(Bytes::copy_from_slice(payload));
        true
    }

    // Consume our replies locally, including duplicates from older probes.
    // An unrelated Pong is forwarded and cannot acknowledge a probe.
    fn on_receive(&mut self, pong: Option<&[u8]>, now: Instant) -> bool {
        let mut local = false;
        if let Some(payload) = pong {
            local = payload.len() == 24 && payload.starts_with(self.tag.as_bytes());
            if local {
                if payload[16..] != self.sequence.to_be_bytes()
                    || matches!(self.phase, Phase::Idle(_))
                {
                    return true;
                }
            } else if !matches!(
                &self.phase,
                Phase::Waiting { forwarded_pings, .. } if forwarded_pings.contains(payload)
            ) {
                return false;
            }
        }
        self.phase = Phase::Idle(now + self.limits.probe_after);
        local
    }

    fn resume(&mut self, now: Instant) {
        // Do not charge the peer for time we couldn't read its response, even
        // if the probe finished flushing in the middle of local backpressure.
        if let Some(start) = self.paused.take()
            && let Phase::Waiting { deadline, .. } = &mut self.phase
        {
            *deadline += now.duration_since(start.max(*deadline - self.limits.grace));
        }
    }
}

// The two forwarding futures share the latest state only. No timer tasks or
// queued per-frame notifications survive the forwarding select.
pub(super) struct Heartbeat(watch::Sender<PeerLiveness>);

impl Heartbeat {
    pub fn new(limits: RealtimeLimits) -> Self {
        Self(watch::Sender::new(PeerLiveness::new(
            limits,
            Instant::now(),
        )))
    }

    pub fn begin_probe(&self) -> Option<Bytes> {
        let mut probe = None;
        self.0.send_if_modified(|state| {
            probe = state.begin_probe(Instant::now());
            probe.is_some()
        });
        probe
    }

    pub fn flushed(&self) {
        self.0
            .send_modify(|state| state.on_probe_flushed(Instant::now()));
    }

    pub async fn forwarding_ping(&self, payload: &[u8]) {
        let mut ready = false;
        self.0
            .send_modify(|state| ready = state.try_register_ping(payload));
        if !ready {
            // Only this writer can start the next probe. Wait for the reader
            // to clear this one without evicting a reply or moving its deadline.
            let _ = self
                .0
                .subscribe()
                .wait_for(|state| matches!(state.phase, Phase::Idle(_)))
                .await;
        }
    }

    fn read_progress(&self) {
        // A Pong cannot interrupt a single frame. Progress postpones a
        // pending probe's deadline without acknowledging the probe.
        self.0.send_modify(|state| {
            let now = Instant::now();
            match &mut state.phase {
                Phase::Idle(at) => *at = now + state.limits.probe_after,
                Phase::Waiting { deadline, .. } => *deadline = now + state.limits.grace,
                Phase::Sending => (),
            }
        });
    }

    pub fn received(&self, pong: Option<&[u8]>) -> bool {
        let mut local = false;
        self.0
            .send_modify(|state| local = state.on_receive(pong, Instant::now()));
        local
    }

    pub fn pause(&self) {
        self.0
            .send_modify(|state| state.paused = Some(Instant::now()));
    }

    pub fn resume(&self) {
        self.0.send_modify(|state| state.resume(Instant::now()));
    }

    async fn wait_for(&self, deadline: fn(&PeerLiveness) -> Option<Instant>) {
        let mut updates = self.0.subscribe();
        loop {
            let next = deadline(&updates.borrow_and_update());
            if let Some(at) = next {
                if at <= Instant::now() {
                    return;
                }
                tokio::select! {
                    _ = sleep_until(at) => (),
                    _ = updates.changed() => (),
                }
            } else {
                let _ = updates.changed().await;
            }
        }
    }

    pub async fn probe_due(&self) {
        self.wait_for(PeerLiveness::probe_due).await;
    }

    pub async fn expired(&self) {
        self.wait_for(PeerLiveness::expires_at).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::{io::AsyncWriteExt, time::advance};
    use tokio_tungstenite::{
        WebSocketStream,
        tungstenite::protocol::{Message, Role},
    };

    const LIMITS: RealtimeLimits = RealtimeLimits {
        probe_after: Duration::from_secs(60),
        grace: Duration::from_secs(30),
        write: Duration::from_secs(120),
    };

    #[test]
    fn only_current_replies_or_incoming_traffic_clear_a_probe() {
        let start = Instant::now();
        let mut peer = PeerLiveness::new(LIMITS, start);
        let due = start + LIMITS.probe_after;
        assert!(peer.begin_probe(due - Duration::from_secs(1)).is_none());
        let early = peer.begin_probe(due).unwrap();
        assert!(peer.expires_at().is_none());
        assert!(peer.on_receive(Some(&early), due));
        peer.on_probe_flushed(due);
        assert_eq!(peer.probe_due(), Some(due + LIMITS.probe_after));
        assert!(peer.expires_at().is_none());

        let next = due + LIMITS.probe_after;
        let current = peer.begin_probe(next).unwrap();
        assert_ne!(current, early);
        assert!(peer.begin_probe(next + LIMITS.probe_after).is_none());
        let flushed = next + Duration::from_secs(4);
        peer.on_probe_flushed(flushed);
        assert!(!peer.on_receive(Some(&[]), flushed));
        assert!(peer.on_receive(Some(&early), flushed));
        assert_eq!(peer.expires_at(), Some(flushed + LIMITS.grace));
        assert!(peer.on_receive(Some(&current), flushed));
        assert!(peer.expires_at().is_none());

        let last = flushed + LIMITS.probe_after;
        peer.begin_probe(last).unwrap();
        peer.on_probe_flushed(last);
        assert!(!peer.on_receive(None, last));
        assert!(peer.expires_at().is_none());
        assert_eq!(peer.probe_due(), Some(last + LIMITS.probe_after));
    }

    #[test]
    fn reply_to_only_the_latest_forwarded_ping_also_proves_liveness() {
        let start = Instant::now();
        let mut peer = PeerLiveness::new(LIMITS, start);
        let due = start + LIMITS.probe_after;
        let probe = peer.begin_probe(due).unwrap();
        peer.on_probe_flushed(due);
        assert!(peer.try_register_ping(b"first"));
        assert!(peer.try_register_ping(b"last"));
        let reply = due + Duration::from_secs(2);
        assert!(!peer.on_receive(Some(b"other"), reply));
        assert_eq!(peer.expires_at(), Some(due + LIMITS.grace));
        // Relay this Pong to its sender, and consume a late local reply.
        assert!(!peer.on_receive(Some(b"last"), reply));
        assert!(peer.expires_at().is_none());
        assert!(peer.on_receive(Some(&probe), reply + Duration::from_secs(1)));
        assert_eq!(peer.probe_due(), Some(reply + LIMITS.probe_after));

        let next = reply + LIMITS.probe_after;
        peer.begin_probe(next).unwrap();
        peer.on_probe_flushed(next);
        assert!(!peer.on_receive(Some(b"last"), next));
        assert_eq!(peer.expires_at(), Some(next + LIMITS.grace));
    }

    #[test]
    fn delayed_reply_to_an_earlier_ping_clears_only_the_current_probe() {
        let start = Instant::now();
        let mut peer = PeerLiveness::new(LIMITS, start);
        let due = start + LIMITS.probe_after;
        peer.begin_probe(due).unwrap();
        peer.on_probe_flushed(due);
        assert!(peer.try_register_ping(b"A"));
        assert!(peer.try_register_ping(b"B"));

        let reply = due + Duration::from_millis(1500);
        assert!(!peer.on_receive(Some(b"A"), reply));
        let next = reply + LIMITS.probe_after;
        assert_eq!(peer.probe_due(), Some(next));
        assert!(peer.try_register_ping(b"C"));
        assert!(!peer.on_receive(Some(b"B"), reply + Duration::from_secs(1)));
        assert_eq!(peer.probe_due(), Some(next));

        peer.begin_probe(next).unwrap();
        peer.on_probe_flushed(next);
        assert!(!peer.on_receive(Some(b"B"), next));
        assert!(!peer.on_receive(Some(b"C"), next));
        assert_eq!(peer.expires_at(), Some(next + LIMITS.grace));
    }

    #[tokio::test(start_paused = true)]
    async fn full_ping_set_preserves_the_first_reply_and_the_deadline() {
        let heartbeat = Heartbeat::new(LIMITS);
        heartbeat.probe_due().await;
        heartbeat.begin_probe().unwrap();
        heartbeat.flushed();
        let deadline = Instant::now() + LIMITS.grace;
        advance(LIMITS.grace / 2).await;
        for n in 0..MAX_FORWARDED_PINGS {
            heartbeat.forwarding_ping(&n.to_be_bytes()).await;
        }
        let first = 0usize.to_be_bytes();
        assert!(futures_util::poll!(Box::pin(heartbeat.forwarding_ping(&first))).is_ready());
        let pending = heartbeat.forwarding_ping(b"extra");
        tokio::pin!(pending);
        assert!(futures_util::poll!(&mut pending).is_pending());
        assert!(!heartbeat.received(Some(b"extra")));
        assert!(futures_util::poll!(&mut pending).is_pending());
        assert_eq!(heartbeat.0.borrow().expires_at(), Some(deadline));
        assert!(!heartbeat.received(Some(&first)));
        assert!(futures_util::poll!(&mut pending).is_ready());
        assert!(heartbeat.0.borrow().expires_at().is_none());
    }

    #[test]
    fn sustained_one_way_data_does_not_renew_the_other_peer() {
        let mut now = Instant::now();
        let mut client = PeerLiveness::new(LIMITS, now);
        let mut upstream = PeerLiveness::new(LIMITS, now);
        for cycle in 0..12 {
            for _ in 0..6 {
                now += Duration::from_secs(10);
                client.on_receive(None, now);
                assert!(client.begin_probe(now).is_none());
            }
            let probe = upstream.begin_probe(now).unwrap();
            upstream.on_probe_flushed(now);
            if cycle < 11 {
                assert!(upstream.on_receive(Some(&probe), now));
            }
        }
        now += LIMITS.grace;
        client.on_receive(None, now);
        assert_eq!(upstream.expires_at(), Some(now));
    }

    #[tokio::test(start_paused = true)]
    async fn slow_binary_frame_stays_live_but_a_stalled_read_expires() {
        const CHUNK: usize = 128 * 1024;
        let payload = vec![0; CHUNK];
        for role in [Role::Server, Role::Client] {
            let (mut writer, reader) = tokio::io::duplex(CHUNK * 2);
            let reads = ReadProgress::default();
            let socket =
                WebSocketStream::from_raw_socket(reads.clone().track(reader), role, None).await;
            let heartbeat = Heartbeat::new(LIMITS);
            let mut frames = reads.observe(socket, &heartbeat);
            // A single 12 MiB frame at 128 KiB/s outlasts idle + grace.
            let mut header = vec![0x82, 127];
            header.extend_from_slice(&(96 * CHUNK as u64).to_be_bytes());
            if role == Role::Server {
                header[1] |= 0x80;
                header.extend_from_slice(&[0; 4]);
            }
            writer.write_all(&header).await.unwrap();
            for _ in 0..95 {
                advance(Duration::from_secs(1)).await;
                writer.write_all(&payload).await.unwrap();
                assert!(futures_util::poll!(frames.next()).is_pending());
                assert!(heartbeat.begin_probe().is_none());
            }
            advance(Duration::from_secs(1)).await;
            writer.write_all(&payload).await.unwrap();
            let Message::Binary(data) = frames.next().await.unwrap().unwrap() else {
                panic!("expected binary frame")
            };
            assert_eq!(data.len(), 96 * CHUNK);
            heartbeat.received(None);

            // Resume mid-probe, then stop entirely. Re-polling a pending
            // decoder without new bytes must not refresh the grace period.
            writer.write_all(&header).await.unwrap();
            assert!(futures_util::poll!(frames.next()).is_pending());
            heartbeat.probe_due().await;
            heartbeat.begin_probe().unwrap();
            heartbeat.flushed();
            advance(LIMITS.grace / 2).await;
            writer.write_all(&payload).await.unwrap();
            assert!(futures_util::poll!(frames.next()).is_pending());
            advance(LIMITS.grace / 2).await;
            assert!(futures_util::poll!(frames.next()).is_pending());
            assert!(futures_util::poll!(Box::pin(heartbeat.expired())).is_pending());
            advance(LIMITS.grace / 2).await;
            assert!(futures_util::poll!(Box::pin(heartbeat.expired())).is_ready());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn split_unrelated_pongs_do_not_count_as_partial_data() {
        let (mut writer, reader) = tokio::io::duplex(256);
        let reads = ReadProgress::default();
        let socket =
            WebSocketStream::from_raw_socket(reads.clone().track(reader), Role::Client, None).await;
        let heartbeat = Heartbeat::new(LIMITS);
        let mut frames = reads.observe(socket, &heartbeat);
        heartbeat.probe_due().await;
        heartbeat.begin_probe().unwrap();
        heartbeat.flushed();
        for _ in 0..60 {
            advance(LIMITS.grace / 60).await;
            writer.write_all(&[0x8a, 125]).await.unwrap();
            writer.write_all(&[0; 124]).await.unwrap();
            assert!(futures_util::poll!(frames.next()).is_pending());
            writer.write_all(&[0]).await.unwrap();
            let Message::Pong(payload) = frames.next().await.unwrap().unwrap() else {
                panic!("expected Pong")
            };
            assert!(!heartbeat.received(Some(&payload)));
        }
        assert!(futures_util::poll!(Box::pin(heartbeat.expired())).is_ready());
    }

    #[tokio::test(start_paused = true)]
    async fn local_backpressure_suspends_only_the_affected_read_clock() {
        let client = Heartbeat::new(LIMITS);
        let upstream = Heartbeat::new(LIMITS);
        client.probe_due().await;
        client.begin_probe().unwrap();
        upstream.begin_probe().unwrap();
        client.pause();
        client.flushed();
        upstream.flushed();
        upstream.expired().await;
        assert!(futures_util::poll!(Box::pin(client.expired())).is_pending());
        client.resume();
        let resumed = Instant::now();
        client.expired().await;
        let elapsed = Instant::now() - resumed;
        assert!((LIMITS.grace..=LIMITS.grace + Duration::from_millis(1)).contains(&elapsed));
    }
}
