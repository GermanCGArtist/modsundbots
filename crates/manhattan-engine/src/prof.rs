//! Process-wide time spent in the Engine's hot spots, printed once a minute as a `prof` event: where the
//! CPU of a 64-bot run goes.
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

pub static PICK: Slot = Slot::new();
pub static PATH: Slot = Slot::new();
/// The lease clear's reach search (its find_path counts in PATH too).
pub static REACH: Slot = Slot::new();
pub static WALK: Slot = Slot::new();
pub static EXACT: Slot = Slot::new();
pub static CHUNK: Slot = Slot::new();
pub static TICK: Slot = Slot::new();
pub static PACKET: Slot = Slot::new();

pub struct Slot {
    ns: AtomicU64,
    n: AtomicU64,
}

impl Slot {
    const fn new() -> Self {
        Self {
            ns: AtomicU64::new(0),
            n: AtomicU64::new(0),
        }
    }

    /// Time until the returned guard drops.
    pub fn time(&'static self) -> Guard {
        Guard {
            slot: self,
            start: Instant::now(),
        }
    }

    fn take(&self) -> (u64, u64) {
        (
            self.ns.swap(0, Ordering::Relaxed),
            self.n.swap(0, Ordering::Relaxed),
        )
    }
}

pub struct Guard {
    slot: &'static Slot,
    start: Instant,
}

impl Drop for Guard {
    fn drop(&mut self) {
        self.slot
            .ns
            .fetch_add(self.start.elapsed().as_nanos() as u64, Ordering::Relaxed);
        self.slot.n.fetch_add(1, Ordering::Relaxed);
    }
}

/// Packets from the server by id: how many, and how many bytes unpacked.
static IN: [Slot; 256] = [const { Slot::new() }; 256];
/// The same for the packets to the server.
static OUT: [Slot; 256] = [const { Slot::new() }; 256];

pub fn packet_out(id: usize, bytes: usize) {
    if let Some(slot) = OUT.get(id) {
        slot.ns.fetch_add(bytes as u64, Ordering::Relaxed);
        slot.n.fetch_add(1, Ordering::Relaxed);
    }
}

pub fn packet_in(id: usize, bytes: usize) {
    if let Some(slot) = IN.get(id) {
        slot.ns.fetch_add(bytes as u64, Ordering::Relaxed);
        slot.n.fetch_add(1, Ordering::Relaxed);
    }
}

/// Prints which packets went each way since the last time, the most bytes first.
pub fn report_packets() {
    report_way("packets_in", &IN);
    report_way("packets_out", &OUT);
}

fn report_way(event: &str, way: &[Slot]) {
    let mut all: Vec<(usize, u64, u64)> = way
        .iter()
        .enumerate()
        .map(|(id, s)| (id, s.take()))
        .map(|(id, (b, n))| (id, n, b))
        .collect();
    all.retain(|p| p.1 > 0);
    all.sort_by_key(|p| std::cmp::Reverse(p.2));
    let parts: Vec<String> = all
        .iter()
        .take(12)
        .map(|(id, n, b)| format!("[{id},{n},{b}]"))
        .collect();
    println!(
        "{{\"event\":\"{event}\",\"id_count_bytes\":[{}]}}",
        parts.join(",")
    );
}

/// Prints the last minute's totals (ms of CPU and calls) and starts over.
pub fn report() {
    let mut parts = Vec::new();
    for (name, slot) in [
        ("tick", &TICK),
        ("packet", &PACKET),
        ("pick", &PICK),
        ("path", &PATH),
        ("reach", &REACH),
        ("walk", &WALK),
        ("exact", &EXACT),
        ("chunk", &CHUNK),
    ] {
        let (ns, n) = slot.take();
        parts.push(format!("\"{name}_ms\":{},\"{name}_n\":{n}", ns / 1_000_000));
    }
    println!("{{\"event\":\"prof\",{}}}", parts.join(","));
}
