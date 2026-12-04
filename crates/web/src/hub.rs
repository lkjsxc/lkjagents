//! The patch ring and the per-connection queues. One SSE connection carries a fixed set of views (one page's live
//! views). Patches go out once, in global sequence order, naming the views they are for. A gap stops one view and
//! leaves the others streaming; only a new generation ends the whole connection. Screen frames bypass the patch
//! queue: each screen view holds its latest frame only, delivered ahead of queued patches and never replayed.
use crate::dto::{Patch, View};
use rand::Rng;
use serde_json::Value;
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex, Weak},
};
use tokio::sync::Notify;

const RING_COUNT: usize = 8192;
const RING_BYTES: usize = 8 * 1024 * 1024;
const QUEUE_COUNT: usize = 1024;
const QUEUE_BYTES: usize = 1024 * 1024;
/// Views one connection may carry (a view mask is a `u64`, and the URL stays well under proxy limits).
pub const MAX_VIEWS: usize = 32;

/// One view a connection asks for, and the sequence its client already holds for it.
#[derive(Clone, Debug)]
pub struct Want {
    pub view: View,
    pub after: u64,
}

#[derive(Clone, Debug)]
pub enum Message {
    /// A patch and the keys of this connection's views it is for.
    Patch(Arc<Patch>, Vec<String>),
    Screen(Value),
    /// One view stopped (`Some(key)`), or the whole connection did (`None`).
    Gap(Option<String>, &'static str),
}

struct Item {
    patch: Arc<Patch>,
    mask: u64,
    bytes: usize,
}

struct Pending {
    items: VecDeque<Item>,
    bytes: usize,
    /// Queued bytes counted against each view, for choosing which view an overflow stops.
    view_bytes: Vec<usize>,
    /// Views still streaming.
    live: u64,
    gaps: VecDeque<(usize, &'static str)>,
    screens: Vec<Option<Value>>,
    fatal: Option<&'static str>,
    done: bool,
    /// Every patch up to this sequence has been offered to this queue.
    seen: u64,
}

pub struct Queue {
    views: Vec<View>,
    keys: Vec<String>,
    pending: Mutex<Pending>,
    notify: Notify,
}

fn patch_bytes(p: &Patch) -> usize {
    serde_json::to_vec(p).map_or(0, |v| v.len()) + 128
}

impl Pending {
    fn drop_view(&mut self, v: usize, reason: &'static str) {
        let bit = 1u64 << v;
        if self.live & bit == 0 {
            return;
        }
        self.live &= !bit;
        let mut freed = 0;
        self.items.retain_mut(|item| {
            if item.mask & bit == 0 {
                return true;
            }
            item.mask &= !bit;
            if item.mask == 0 {
                freed += item.bytes;
                false
            } else {
                true
            }
        });
        self.bytes -= freed;
        self.view_bytes[v] = 0;
        self.screens[v] = None;
        self.gaps.push_back((v, reason));
    }
    fn push(&mut self, patch: Arc<Patch>, mask: u64) {
        let bytes = patch_bytes(&patch);
        for (v, total) in self.view_bytes.iter_mut().enumerate() {
            if mask & (1 << v) != 0 {
                *total += bytes;
            }
        }
        self.bytes += bytes;
        self.items.push_back(Item { patch, mask, bytes });
        // Over budget: stop the view holding the most queued bytes, until the rest fits.
        while self.items.len() > QUEUE_COUNT || self.bytes > QUEUE_BYTES {
            let Some((heaviest, _)) = self
                .view_bytes
                .iter()
                .enumerate()
                .filter(|(v, b)| **b > 0 && self.live & (1 << v) != 0)
                .max_by_key(|(_, b)| **b)
            else {
                break;
            };
            self.drop_view(heaviest, "overflow");
        }
    }
}

impl Queue {
    fn new(wants: &[Want]) -> Self {
        let n = wants.len();
        Self {
            views: wants.iter().map(|w| w.view.clone()).collect(),
            keys: wants.iter().map(|w| w.view.key()).collect(),
            pending: Mutex::new(Pending {
                items: VecDeque::new(),
                bytes: 0,
                view_bytes: vec![0; n],
                live: if n == 64 { u64::MAX } else { (1u64 << n) - 1 },
                gaps: VecDeque::new(),
                screens: vec![None; n],
                fatal: None,
                done: false,
                seen: 0,
            }),
            notify: Notify::new(),
        }
    }
    fn mask(&self, live: u64, p: &Patch) -> u64 {
        self.views
            .iter()
            .enumerate()
            .filter(|(i, v)| live & (1 << i) != 0 && v.accepts(p))
            .fold(0, |m, (i, _)| m | 1 << i)
    }
    fn offer(&self, patch: &Arc<Patch>) {
        let mut p = self.pending.lock().unwrap();
        if p.done || p.fatal.is_some() {
            return;
        }
        p.seen = patch.seq;
        let mask = self.mask(p.live, patch);
        if mask == 0 {
            return;
        }
        p.push(patch.clone(), mask);
        drop(p);
        self.notify.notify_one();
    }
    fn gap_where(&self, reason: &'static str, hit: impl Fn(&View) -> bool) {
        let mut p = self.pending.lock().unwrap();
        let mut any = false;
        for (i, v) in self.views.iter().enumerate() {
            if p.live & (1 << i) != 0 && hit(v) {
                p.drop_view(i, reason);
                any = true;
            }
        }
        drop(p);
        if any {
            self.notify.notify_one();
        }
    }
    fn fatal(&self, reason: &'static str) {
        let mut p = self.pending.lock().unwrap();
        p.items.clear();
        p.gaps.clear();
        p.bytes = 0;
        p.view_bytes.iter_mut().for_each(|b| *b = 0);
        p.live = 0;
        p.fatal = Some(reason);
        drop(p);
        self.notify.notify_one();
    }
    fn screen(&self, name: &str, frame: &Value) {
        let mut p = self.pending.lock().unwrap();
        let mut any = false;
        for (i, v) in self.views.iter().enumerate() {
            if p.live & (1 << i) != 0 && v.kind == "screen" && v.name.as_deref() == Some(name) {
                p.screens[i] = Some(frame.clone());
                any = true;
            }
        }
        drop(p);
        if any {
            self.notify.notify_one();
        }
    }
    /// The views still streaming.
    pub fn live(&self) -> Vec<View> {
        let live = self.pending.lock().unwrap().live;
        self.views
            .iter()
            .enumerate()
            .filter(|(i, _)| live & (1 << i) != 0)
            .map(|(_, v)| v.clone())
            .collect()
    }
    /// With nothing queued: the sequence through which every patch for this connection's views has been sent.
    pub fn idle_seq(&self) -> Option<u64> {
        let p = self.pending.lock().unwrap();
        (p.items.is_empty() && p.gaps.is_empty() && p.fatal.is_none() && !p.done).then_some(p.seen)
    }
    pub async fn next(&self) -> Option<Message> {
        loop {
            let notified = self.notify.notified();
            {
                let mut p = self.pending.lock().unwrap();
                if let Some(reason) = p.fatal.take() {
                    p.done = true;
                    return Some(Message::Gap(None, reason));
                }
                if p.done {
                    return None;
                }
                if let Some((v, reason)) = p.gaps.pop_front() {
                    return Some(Message::Gap(Some(self.keys[v].clone()), reason));
                }
                if let Some(frame) = p.screens.iter_mut().find_map(Option::take) {
                    return Some(Message::Screen(frame));
                }
                if let Some(item) = p.items.pop_front() {
                    p.bytes -= item.bytes;
                    let mut to = Vec::new();
                    for (v, total) in p.view_bytes.iter_mut().enumerate() {
                        if item.mask & (1 << v) != 0 {
                            *total -= item.bytes;
                            to.push(self.keys[v].clone());
                        }
                    }
                    return Some(Message::Patch(item.patch, to));
                }
                if p.live == 0 {
                    p.done = true;
                    return None;
                }
            }
            notified.await;
        }
    }
}

struct Ring {
    seq: u64,
    evicted_through: u64,
    items: VecDeque<(Arc<Patch>, usize)>,
    bytes: usize,
    clients: Vec<Weak<Queue>>,
    barriers: HashMap<String, u64>,
}

pub struct Hub {
    pub generation: String,
    inner: Mutex<Ring>,
}
impl Default for Hub {
    fn default() -> Self {
        Self::new()
    }
}
impl Hub {
    pub fn new() -> Self {
        Self {
            generation: format!("{:016x}", rand::rng().random::<u64>()),
            inner: Mutex::new(Ring {
                seq: 0,
                evicted_through: 0,
                items: VecDeque::new(),
                bytes: 0,
                clients: Vec::new(),
                barriers: HashMap::new(),
            }),
        }
    }
    pub fn seq(&self) -> u64 {
        self.inner.lock().unwrap().seq
    }
    fn clients(r: &mut Ring) -> Vec<Arc<Queue>> {
        r.clients.retain(|w| w.strong_count() > 0);
        r.clients.iter().filter_map(Weak::upgrade).collect()
    }
    pub fn publish(&self, source: &str, op: &str, key: &str, value: Value) {
        self.publish_for(source, op, key, value, None);
    }
    /// Agent details remain live after that agent leaves the running list.
    pub fn agent_detail(&self, name: &str, value: Value) {
        self.publish_for(
            "agents",
            "upsert",
            name,
            value,
            Some(format!("agent:{name}")),
        );
    }
    fn publish_for(&self, source: &str, op: &str, key: &str, value: Value, target: Option<String>) {
        let mut r = self.inner.lock().unwrap();
        r.seq += 1;
        let patch = Arc::new(Patch {
            seq: r.seq,
            source: source.into(),
            op: op.into(),
            key: key.into(),
            value,
            target,
        });
        let bytes = serde_json::to_vec(patch.as_ref()).map_or(0, |v| v.len());
        r.items.push_back((patch.clone(), bytes));
        r.bytes += bytes;
        while r.items.len() > RING_COUNT || r.bytes > RING_BYTES {
            if let Some((removed, b)) = r.items.pop_front() {
                r.evicted_through = removed.seq;
                r.bytes -= b;
            } else {
                break;
            }
        }
        for q in Self::clients(&mut r) {
            q.offer(&patch);
        }
    }
    /// A queue for `wants`, each replayed from its own `after`. `generation` is the one the client's cursors are from.
    pub fn subscribe(&self, wants: &[Want], generation: &str) -> Arc<Queue> {
        let q = Arc::new(Queue::new(wants));
        let mut r = self.inner.lock().unwrap();
        if generation != self.generation {
            q.fatal("generation");
        } else {
            let mut p = q.pending.lock().unwrap();
            for (i, want) in wants.iter().enumerate() {
                if want.after > r.seq || want.after < r.evicted_through {
                    p.drop_view(i, "evicted");
                } else if r
                    .barriers
                    .iter()
                    .any(|(s, at)| want.view.depends(s) && want.after < *at)
                {
                    p.drop_view(i, "replaced");
                }
            }
            for (patch, _) in &r.items {
                let mask = wants
                    .iter()
                    .enumerate()
                    .filter(|(i, w)| {
                        p.live & (1 << i) != 0 && patch.seq > w.after && w.view.accepts(patch)
                    })
                    .fold(0, |m, (i, _)| m | 1 << i);
                if mask != 0 {
                    p.push(patch.clone(), mask);
                }
            }
            p.seen = r.seq;
        }
        r.clients.push(Arc::downgrade(&q));
        q
    }
    pub fn replaced(&self, source: &str) {
        let mut r = self.inner.lock().unwrap();
        r.seq += 1;
        let at = r.seq;
        r.barriers.insert(source.into(), at);
        let floor = r.evicted_through;
        r.barriers.retain(|_, seq| *seq > floor);
        if r.barriers.len() > RING_COUNT {
            // A replacement-only burst still has to bound retained barriers.
            let floor = *r.barriers.values().min().unwrap();
            r.evicted_through = floor;
            r.barriers.retain(|_, seq| *seq > floor);
            while r.items.front().is_some_and(|(patch, _)| patch.seq <= floor) {
                r.bytes -= r.items.pop_front().unwrap().1;
            }
        }
        for q in Self::clients(&mut r) {
            q.gap_where("replaced", |v| v.depends(source));
        }
    }
    pub fn screen(&self, name: &str, value: Value) {
        let mut r = self.inner.lock().unwrap();
        for q in Self::clients(&mut r) {
            q.screen(name, &value);
        }
    }
    fn live_names(&self, kind: &str) -> Vec<String> {
        let mut r = self.inner.lock().unwrap();
        let mut names: Vec<_> = Self::clients(&mut r)
            .iter()
            .flat_map(|q| q.live())
            .filter(|v| v.kind == kind)
            .filter_map(|v| v.name)
            .collect();
        names.sort();
        names.dedup();
        names
    }
    pub fn agents(&self) -> Vec<String> {
        self.live_names("agent")
    }
    pub fn mailboxes(&self) -> Vec<String> {
        self.live_names("mailbox")
    }
    pub fn screens(&self) -> Vec<String> {
        self.live_names("screen")
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn want(kind: &str, name: Option<&str>, after: u64) -> Want {
        Want {
            view: View::new(kind.into(), name.map(Into::into)).unwrap(),
            after,
        }
    }
    fn feed(h: &Hub, n: usize, pad: usize) {
        for i in 0..n {
            h.publish(
                "feed",
                "append",
                &i.to_string(),
                json!({"text":"g".repeat(pad)}),
            );
        }
    }
    #[tokio::test]
    async fn replay_reports_eviction_restart_and_replacement_per_view() {
        let h = Hub::new();
        feed(&h, 8200, 1);
        let q = h.subscribe(&[want("feed", None, 0)], &h.generation);
        assert!(matches!(q.next().await, Some(Message::Gap(Some(k), "evicted")) if k == "feed"));
        assert!(q.next().await.is_none(), "no live view left");
        let q = h.subscribe(&[want("feed", None, 8200)], "different");
        assert!(matches!(
            q.next().await,
            Some(Message::Gap(None, "generation"))
        ));
        assert!(q.next().await.is_none());
        let both = h.subscribe(
            &[want("feed", None, h.seq()), want("board", None, h.seq())],
            &h.generation,
        );
        h.replaced("feed");
        assert!(
            matches!(both.next().await, Some(Message::Gap(Some(k), "replaced")) if k == "feed")
        );
        h.publish("board", "upsert", "board", json!({"generated":true}));
        match both.next().await {
            Some(Message::Patch(p, to)) => {
                assert_eq!(p.source, "board");
                assert_eq!(to, vec!["board".to_string()]);
            }
            other => panic!("board kept streaming, got {other:?}"),
        }
        // A later subscriber from before the barrier is told, one from after it is not.
        let seq = h.seq();
        let late = h.subscribe(
            &[want("feed", None, seq - 2), want("board", None, seq)],
            &h.generation,
        );
        assert!(
            matches!(late.next().await, Some(Message::Gap(Some(k), "replaced")) if k == "feed")
        );
    }
    #[tokio::test]
    async fn replacement_only_cut_is_replayable_from_the_fresh_snapshot() {
        let hub = Hub::new();
        hub.replaced("record:worker");
        let fresh = hub.subscribe(&[want("agent", Some("worker"), hub.seq())], &hub.generation);
        let neighbor = hub.subscribe(&[want("board", None, 0)], &hub.generation);
        let stale = hub.subscribe(&[want("agent", Some("worker"), 0)], &hub.generation);
        assert!(matches!(stale.next().await,
            Some(Message::Gap(Some(view), "replaced")) if view == "agent:worker"));
        hub.publish("record:worker", "append", "1", json!({}));
        hub.publish("board", "upsert", "board", json!({}));
        assert!(matches!(fresh.next().await, Some(Message::Patch(patch, _))
            if patch.source == "record:worker"));
        assert!(
            matches!(neighbor.next().await, Some(Message::Patch(patch, _))
            if patch.source == "board")
        );
    }

    #[tokio::test]
    async fn replay_starts_each_view_at_its_own_cursor() {
        let h = Hub::new();
        h.publish("feed", "append", "1", json!({"text":"one"}));
        h.publish("board", "upsert", "board", json!({}));
        h.publish("feed", "append", "2", json!({"text":"two"}));
        let q = h.subscribe(
            &[want("feed", None, 1), want("board", None, 0)],
            &h.generation,
        );
        let mut got = Vec::new();
        for _ in 0..2 {
            if let Some(Message::Patch(p, to)) = q.next().await {
                got.push((p.seq, to));
            }
        }
        assert_eq!(
            got,
            vec![
                (2, vec!["board".to_string()]),
                (3, vec!["feed".to_string()])
            ]
        );
        assert_eq!(q.idle_seq(), Some(3));
    }
    #[tokio::test]
    async fn an_overflowing_view_stops_alone_and_never_blocks_the_publisher() {
        let h = Hub::new();
        let q = h.subscribe(
            &[want("feed", None, 0), want("board", None, 0)],
            &h.generation,
        );
        feed(&h, 2000, 600);
        h.publish("board", "upsert", "board", json!({"after":"burst"}));
        assert!(matches!(q.next().await, Some(Message::Gap(Some(k), "overflow")) if k == "feed"));
        match q.next().await {
            Some(Message::Patch(p, to)) => {
                assert_eq!(p.source, "board");
                assert_eq!(to, vec!["board".to_string()]);
            }
            other => panic!("board was held back: {other:?}"),
        }
        let alone = h.subscribe(&[want("feed", None, h.seq())], &h.generation);
        feed(&h, 2000, 600);
        assert!(matches!(
            alone.next().await,
            Some(Message::Gap(Some(_), "overflow"))
        ));
        assert!(alone.next().await.is_none());
    }
    #[tokio::test]
    async fn screen_frames_are_latest_wins_and_go_before_patches() {
        let h = Hub::new();
        let q = h.subscribe(
            &[want("feed", None, 0), want("screen", Some("lead"), 0)],
            &h.generation,
        );
        feed(&h, 3, 1);
        h.screen("lead", json!({"name":"lead","ansi":"old"}));
        h.screen("lead", json!({"name":"lead","ansi":"new"}));
        h.screen("other", json!({"name":"other","ansi":"not subscribed"}));
        match q.next().await {
            Some(Message::Screen(f)) => assert_eq!(f["ansi"], "new"),
            other => panic!("screen frame not first: {other:?}"),
        }
        for _ in 0..3 {
            assert!(matches!(q.next().await, Some(Message::Patch(..))));
        }
        assert_eq!(h.screens(), vec!["lead".to_string()]);
    }
}
