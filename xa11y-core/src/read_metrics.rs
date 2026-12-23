//! Opt-in diagnostics for a single isolated benchmark process. No object
//! names, paths or values leave the process. Do not enable during timing.
use std::collections::{BTreeMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Instant;

#[derive(Default)]
struct Sample {
    session: std::sync::Arc<()>,
    calls: BTreeMap<String, usize>,
    nodes: HashSet<u64>,
    hits: usize,
    active: usize,
    peak: usize,
    wait: BTreeMap<String, std::time::Duration>,
}

static ENABLED: AtomicBool = AtomicBool::new(false);
static SAMPLE: Mutex<Option<Sample>> = Mutex::new(None);

pub fn begin() {
    *SAMPLE.lock().unwrap_or_else(|e| e.into_inner()) = Some(Sample::default());
    ENABLED.store(true, Ordering::Release);
}

pub fn finish() -> serde_json::Value {
    ENABLED.store(false, Ordering::Release);
    let s = SAMPLE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
        .unwrap_or_default();
    let ms = |d: &std::time::Duration| d.as_secs_f64() * 1000.0;
    let by_method: BTreeMap<_, _> = s.wait.iter().map(|(m, d)| (m, ms(d))).collect();
    serde_json::json!({
        "calls": s.calls, "unique_nodes": s.nodes.len(), "cache_hits": s.hits,
        "peak_in_flight": s.peak, "summed_call_ms": by_method.values().sum::<f64>(),
        "call_ms": by_method
    })
}

pub fn hit() {
    if ENABLED.load(Ordering::Acquire) {
        if let Some(s) = SAMPLE.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            s.hits += 1;
        }
    }
}

#[must_use]
pub fn call(method: &str, identity: impl FnOnce() -> u64) -> Option<impl Drop> {
    if !ENABLED.load(Ordering::Acquire) {
        return None;
    }
    let node = identity();
    let mut guard = SAMPLE.lock().unwrap_or_else(|e| e.into_inner());
    let s = guard.as_mut()?;
    *s.calls.entry(method.to_owned()).or_default() += 1;
    s.nodes.insert(node);
    s.active += 1;
    s.peak = s.peak.max(s.active);
    Some(InFlight(
        Instant::now(),
        s.session.clone(),
        method.to_owned(),
    ))
}

pub fn key(value: impl Hash) -> u64 {
    let mut h = DefaultHasher::new();
    value.hash(&mut h);
    h.finish()
}

struct InFlight(Instant, std::sync::Arc<()>, String);

impl Drop for InFlight {
    fn drop(&mut self) {
        let elapsed = self.0.elapsed();
        if let Some(s) = SAMPLE.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            if !std::sync::Arc::ptr_eq(&self.1, &s.session) {
                return;
            }
            s.active = s.active.saturating_sub(1);
            *s.wait.entry(std::mem::take(&mut self.2)).or_default() += elapsed;
        }
    }
}

#[test]
fn metrics_separate_observations_and_count_overlaps() {
    begin();
    let previous = call("old", || 1);
    begin();
    let a = call("first", || 2);
    drop(previous);
    let b = call("second", || 2);
    hit();
    drop((a, b));
    let data = finish();
    assert_eq!(data["peak_in_flight"], 2);
    assert_eq!(data["unique_nodes"], 1);
    assert_eq!(data["cache_hits"], 1);
    assert_eq!(data["calls"], serde_json::json!({"first":1,"second":1}));
    let methods = data["call_ms"].as_object().expect("per method").keys();
    assert_eq!(methods.collect::<Vec<_>>(), ["first", "second"]);
    assert!(call("off", || panic!("disabled")).is_none());
}
