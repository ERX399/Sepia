//! One clock per peer. Its reader observes traffic and its writer sends probes.
use bytes::Bytes;
use std::time::Duration;
use tokio::{
    sync::watch,
    time::{Instant, sleep_until},
};

#[derive(Clone, Copy)]
pub(super) struct RealtimeLimits {
    pub probe_after: Duration,
    pub grace: Duration,
    pub write: Duration,
}

enum Phase {
    Idle(Instant),
    Sending,
    Waiting {
        deadline: Instant,
        forwarded_ping: Option<Bytes>,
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
                forwarded_ping: None,
            };
        }
    }

    fn forwarding_ping(&mut self, payload: &[u8]) {
        // RFC 6455 §5.5.3 permits replying only to the most recent Ping.
        // Sending another Ping must never extend our original deadline.
        if let Phase::Waiting { forwarded_ping, .. } = &mut self.phase {
            *forwarded_ping = Some(Bytes::copy_from_slice(payload));
        }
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
                Phase::Waiting { forwarded_ping: Some(ping), .. } if ping.as_ref() == payload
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

    pub fn forwarding_ping(&self, payload: &[u8]) {
        self.0.send_modify(|state| state.forwarding_ping(payload));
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
        peer.forwarding_ping(b"first");
        peer.forwarding_ping(b"last");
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
