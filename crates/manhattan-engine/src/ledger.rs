//! What each bot spends its ticks on, and the time and place of every event (docs/EXPERIMENTS.md).
//!
//! Every tick of a worker counts for exactly one state, so a line's ticks add up to the time it covers. `span_ms`
//! is the wall time since the line before: more than 50 ms a tick means the bot missed ticks.
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::sync::{LazyLock, Mutex};
use std::time::Instant;

/// A line at least this often (ticks), and whenever the bot's job or section changes.
const FLUSH_TICKS: u64 = 100;

/// The job and section each worker of this process is on.
static PLACE: LazyLock<Mutex<HashMap<String, (String, String)>>> = LazyLock::new(Mutex::default);

fn ts_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// Adds the wall clock, and for a worker's event the job and section it is on, where the event has none itself.
fn stamped(mut event: Value, place: Option<&(String, String)>) -> Value {
    if let Some(o) = event.as_object_mut() {
        o.entry("ts_ms").or_insert_with(|| json!(ts_ms()));
        if let Some((job, section)) = place.filter(|p| !p.0.is_empty()) {
            o.entry("job").or_insert_with(|| json!(job));
            o.entry("section").or_insert_with(|| json!(section));
        }
    }
    event
}

/// Logs an event as one JSON line. Not to stdout as in the standalone Engine: `mub mcp` speaks JSON-RPC there.
pub fn emit(event: Value) {
    let place = event
        .get("worker")
        .and_then(Value::as_str)
        .and_then(|w| PLACE.lock().ok().and_then(|m| m.get(w).cloned()));
    tracing::debug!(target: "manhattan_engine::events", "{}", stamped(event, place.as_ref()));
}

pub struct Ledger {
    worker: String,
    job: String,
    section: String,
    ticks: BTreeMap<&'static str, u64>,
    count: u64,
    since: Instant,
}

impl Ledger {
    pub fn new(worker: &str) -> Self {
        Self {
            worker: worker.to_owned(),
            job: String::new(),
            section: String::new(),
            ticks: BTreeMap::new(),
            count: 0,
            since: Instant::now(),
        }
    }

    /// Counts one tick for `state` on this job and section (empty: none).
    pub fn tick(&mut self, state: &'static str, job: &str, section: &str) {
        if job != self.job || section != self.section {
            self.flush();
            job.clone_into(&mut self.job);
            section.clone_into(&mut self.section);
            if let Ok(mut m) = PLACE.lock() {
                m.insert(
                    self.worker.clone(),
                    (self.job.clone(), self.section.clone()),
                );
            }
        }
        *self.ticks.entry(state).or_default() += 1;
        self.count += 1;
        if self.count >= FLUSH_TICKS {
            self.flush();
        }
    }

    fn line(&mut self) -> Option<Value> {
        if self.count == 0 {
            return None;
        }
        let span = self.since.elapsed().as_millis() as u64;
        self.since = Instant::now();
        self.count = 0;
        let ticks = std::mem::take(&mut self.ticks);
        Some(
            json!({"v":1,"event":"ledger","worker":self.worker,"job":self.job,"section":self.section,"span_ms":span,"ticks":ticks}),
        )
    }

    fn flush(&mut self) {
        if let Some(l) = self.line() {
            emit(l);
        }
    }
}

/// A bot that is done or lost its connection hands in what it has.
impl Drop for Ledger {
    fn drop(&mut self) {
        self.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_tick_is_in_one_state() {
        let mut l = Ledger::new("LedgerTest1");
        for i in 0..80 {
            l.tick(if i % 4 == 0 { "dig" } else { "walk" }, "j", "s");
        }
        let line = l.line().unwrap();
        assert_eq!(line["ticks"]["dig"], 20);
        assert_eq!(line["ticks"]["walk"], 60);
        assert!(l.line().is_none(), "a second line counts nothing twice");
    }

    #[test]
    fn a_new_section_starts_a_new_line() {
        let mut l = Ledger::new("LedgerTest2");
        l.tick("dig", "j", "a");
        l.tick("walk", "j", "b");
        let line = l.line().unwrap();
        assert_eq!(line["section"], "b");
        assert_eq!(line["ticks"], json!({"walk": 1}));
    }

    #[test]
    fn an_event_keeps_its_own_fields() {
        let at = ("job-1".to_owned(), "t/0,0".to_owned());
        let e = stamped(json!({"event":"x","ts_ms":5,"section":"own"}), Some(&at));
        assert_eq!(
            (
                e["ts_ms"].as_u64(),
                e["section"].as_str(),
                e["job"].as_str()
            ),
            (Some(5), Some("own"), Some("job-1"))
        );
        assert!(stamped(json!({"event":"x"}), None).get("job").is_none());
    }
}
