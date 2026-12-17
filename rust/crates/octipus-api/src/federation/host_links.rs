//! Admission budgets and active inbound federation connections.
use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, Ipv6Addr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::oneshot;

use super::lock;

type Shutdown = (u16, &'static str);

#[derive(Default)]
pub(crate) struct HostLinks(Mutex<State>);

#[derive(Default)]
struct State {
    pending: HashMap<IpAddr, usize>,
    attempts: HashMap<IpAddr, VecDeque<Instant>>,
    joins_by_ip: HashMap<IpAddr, VecDeque<Instant>>,
    links: HashMap<String, Link>,
    serial: u64,
}

struct Link {
    bucket: IpAddr,
    known: bool,
    serial: u64,
    joins: VecDeque<Instant>,
    close: oneshot::Sender<Shutdown>,
}

impl HostLinks {
    pub(super) fn admit(self: &Arc<Self>, ip: IpAddr) -> Result<Pending, &'static str> {
        let bucket = match ip {
            IpAddr::V6(v6) => {
                let [a, b, c, d, ..] = v6.segments();
                IpAddr::V6(Ipv6Addr::new(a, b, c, d, 0, 0, 0, 0))
            }
            IpAddr::V4(_) => ip,
        };
        let mut state = lock(&self.0);
        if state.pending.values().sum::<usize>() >= 256 {
            return Err("too many pending handshakes on this install");
        }
        let count = state.pending.get(&bucket).copied().unwrap_or_default();
        if count >= 10 {
            return Err("too many pending handshakes from this address");
        }
        let now = Instant::now();
        state.attempts.retain(|_, times| {
            times.retain(|time| now.duration_since(*time) < Duration::from_mins(1));
            !times.is_empty()
        });
        let times = state.attempts.entry(bucket).or_default();
        if times.len() >= 30 {
            return Err("handshake rate exceeded");
        }
        times.push_back(now);
        state.pending.insert(bucket, count + 1);
        Ok(Pending {
            book: Arc::clone(self),
            bucket,
        })
    }

    pub(super) fn admit_join(&self, host: &str, ip: IpAddr) -> Result<(), &'static str> {
        let mut state = lock(&self.0);
        let now = Instant::now();
        state.joins_by_ip.retain(|_, times| {
            times.retain(|time| now.duration_since(*time) < Duration::from_hours(1));
            !times.is_empty()
        });
        if state
            .joins_by_ip
            .get(&ip)
            .is_some_and(|times| times.len() >= 20)
        {
            return Err("At most 20 joins an hour from one address");
        }
        let link = state
            .links
            .get_mut(host)
            .ok_or("The federation link is closed")?;
        link.joins
            .retain(|time| now.duration_since(*time) < Duration::from_mins(1));
        if link.joins.len() >= 5 {
            return Err("At most 5 joins a minute on one link");
        }
        link.joins.push_back(now);
        state.joins_by_ip.entry(ip).or_default().push_back(now);
        Ok(())
    }

    pub(super) fn is_up(&self, host: &str) -> bool {
        lock(&self.0).links.contains_key(host)
    }

    pub(super) fn close(&self, host: &str, code: u16, reason: &'static str) {
        if let Some(link) = lock(&self.0).links.remove(host) {
            let _ = link.close.send((code, reason));
        }
    }

    pub(super) fn close_all(&self, code: u16, reason: &'static str) {
        for (_, link) in std::mem::take(&mut lock(&self.0).links) {
            let _ = link.close.send((code, reason));
        }
    }

    pub(super) fn mark_joined(&self, host: &str) {
        if let Some(link) = lock(&self.0).links.get_mut(host) {
            link.known = true;
        }
    }
}

pub(super) struct Pending {
    book: Arc<HostLinks>,
    bucket: IpAddr,
}

impl Pending {
    pub(super) fn open(
        self,
        host: &str,
        known: bool,
    ) -> Result<(Open, oneshot::Receiver<Shutdown>), &'static str> {
        let mut state = lock(&self.book.0);
        let other = || state.links.iter().filter(|(id, _)| id.as_str() != host);
        if other().count() >= 1024 {
            return Err("too many federation links on this install");
        }
        if other().filter(|(_, l)| l.bucket == self.bucket).count() >= 16 {
            return Err("too many federation links from this address");
        }
        if !known && other().filter(|(_, l)| !l.known).count() >= 64 {
            return Err("too many links from instances that joined nothing here");
        }
        let (close, receiver) = oneshot::channel();
        state.serial = state.serial.wrapping_add(1);
        let serial = state.serial;
        let old = state.links.insert(
            host.to_owned(),
            Link {
                bucket: self.bucket,
                known,
                serial,
                joins: VecDeque::new(),
                close,
            },
        );
        drop(state);
        if let Some(old) = old {
            let _ = old
                .close
                .send((super::link::CLOSE_NORMAL, "replaced by a new link"));
        }
        Ok((
            Open {
                book: Arc::clone(&self.book),
                host: host.to_owned(),
                serial,
            },
            receiver,
        ))
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        let mut state = lock(&self.book.0);
        if let Some(count) = state.pending.get_mut(&self.bucket) {
            *count -= 1;
            if *count == 0 {
                state.pending.remove(&self.bucket);
            }
        }
    }
}

pub(super) struct Open {
    book: Arc<HostLinks>,
    host: String,
    serial: u64,
}

impl Drop for Open {
    fn drop(&mut self) {
        let mut state = lock(&self.book.0);
        if state
            .links
            .get(&self.host)
            .is_some_and(|l| l.serial == self.serial)
        {
            state.links.remove(&self.host);
        }
    }
}
