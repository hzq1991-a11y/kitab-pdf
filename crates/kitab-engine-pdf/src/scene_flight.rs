//! Shared in-flight work. Derived from spike/prototypes/scene_flight.
use std::collections::HashMap;
use std::hash::Hash;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::time::Duration;
pub(super) type Wanted = Arc<dyn Fn() -> bool + Send + Sync>;
const RECHECK: Duration = Duration::from_millis(10);
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum FlightError {
    Cancelled,
    Failed(String),
}
pub(super) type Outcome<T> = Result<Arc<T>, FlightError>;
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}
struct Interest {
    active: AtomicBool,
    wanted: Wanted,
}
impl Interest {
    fn wanted(&self) -> bool {
        self.active.load(Ordering::Acquire) && (self.wanted)()
    }
}
struct Registration(Arc<Interest>);
impl Registration {
    fn new(wanted: Wanted) -> Self {
        Self(Arc::new(Interest {
            active: AtomicBool::new(true),
            wanted,
        }))
    }
}
impl Drop for Registration {
    fn drop(&mut self) {
        self.0.active.store(false, Ordering::Release);
    }
}
struct FlightState<T> {
    interests: Arc<Vec<Weak<Interest>>>,
    result: Option<Arc<Outcome<T>>>,
}
struct Flight<T> {
    state: Mutex<FlightState<T>>,
    changed: Condvar,
}
impl<T> Flight<T> {
    fn wanted(&self) -> bool {
        let interests = Arc::clone(&lock(&self.state).interests);
        // Never execute user predicates under bookkeeping locks.
        interests
            .iter()
            .filter_map(Weak::upgrade)
            .any(|interest| interest.wanted())
    }
}
type Entries<K, T> = Arc<Mutex<HashMap<K, Arc<Flight<T>>>>>;
pub(super) struct FlightTable<K, T> {
    entries: Entries<K, T>,
}
impl<K, T> Default for FlightTable<K, T> {
    fn default() -> Self {
        Self {
            entries: Arc::new(Mutex::new(HashMap::new())),
        }
    }
}
pub(super) enum Joined<K: Eq + Hash, T> {
    Leader(Leader<K, T>),
    Waiter(Waiter<T>),
}
impl<K: Clone + Eq + Hash, T> FlightTable<K, T> {
    #[cfg(test)]
    pub(super) fn subscribers(&self, key: &K) -> usize {
        lock(&self.entries).get(key).map_or(0, |f| {
            lock(&f.state)
                .interests
                .iter()
                .filter(|i| i.strong_count() > 0)
                .count()
        })
    }
    pub(super) fn join(&self, key: K, wanted: Wanted) -> Joined<K, T> {
        let registration = Registration::new(wanted);
        let mut entries = lock(&self.entries);
        if let Some(flight) = entries.get(&key) {
            {
                let mut state = lock(&flight.state);
                let interests = Arc::make_mut(&mut state.interests);
                interests.retain(|interest| interest.strong_count() != 0);
                interests.push(Arc::downgrade(&registration.0));
            }
            return Joined::Waiter(Waiter {
                flight: Arc::clone(flight),
                registration,
            });
        }
        let flight = Arc::new(Flight {
            state: Mutex::new(FlightState {
                interests: Arc::new(vec![Arc::downgrade(&registration.0)]),
                result: None,
            }),
            changed: Condvar::new(),
        });
        entries.insert(key.clone(), Arc::clone(&flight));
        Joined::Leader(Leader {
            key,
            entries: Arc::clone(&self.entries),
            flight,
            registration,
            finished: false,
        })
    }
}
pub(super) struct Leader<K: Eq + Hash, T> {
    key: K,
    entries: Entries<K, T>,
    flight: Arc<Flight<T>>,
    registration: Registration,
    finished: bool,
}
impl<K: Eq + Hash, T> Leader<K, T> {
    pub(super) fn wanted(&self) -> bool {
        self.flight.wanted()
    }
    pub(super) fn caller_wanted(&self) -> bool {
        self.registration.0.wanted()
    }
    /// Publish and release the cache lock before completing.
    pub(super) fn complete(mut self, result: Outcome<T>) {
        self.finish(result);
    }
    fn finish(&mut self, result: Outcome<T>) {
        lock(&self.flight.state).result = Some(Arc::new(result));
        {
            let mut entries = lock(&self.entries);
            if entries
                .get(&self.key)
                .is_some_and(|flight| Arc::ptr_eq(flight, &self.flight))
            {
                entries.remove(&self.key);
            }
        }
        self.finished = true;
        self.flight.changed.notify_all();
    }
}
impl<K: Eq + Hash, T> Drop for Leader<K, T> {
    fn drop(&mut self) {
        if !self.finished {
            self.finish(Err(FlightError::Failed(
                "scene flight leader exited without completing".into(),
            )));
        }
    }
}
pub(super) struct Waiter<T> {
    flight: Arc<Flight<T>>,
    registration: Registration,
}
impl<T> Waiter<T> {
    pub(super) fn wait(self) -> Arc<Outcome<T>> {
        loop {
            if !self.registration.0.wanted() {
                return Arc::new(Err(FlightError::Cancelled));
            }
            let state = lock(&self.flight.state);
            if let Some(result) = &state.result {
                let result = Arc::clone(result);
                drop(state);
                return if self.registration.0.wanted() {
                    result
                } else {
                    Arc::new(Err(FlightError::Cancelled))
                };
            }
            let _waited = self
                .flight
                .changed
                .wait_timeout(state, RECHECK)
                .unwrap_or_else(|error| error.into_inner());
        }
    }
}
/// Count admission only; cache budgets do not bound all in-flight bytes.
pub(super) struct HeavyAdmission {
    limit: usize,
    active: Mutex<usize>,
    changed: Condvar,
}
impl Default for HeavyAdmission {
    fn default() -> Self {
        Self::new(2)
    }
}
impl HeavyAdmission {
    pub(super) fn new(limit: usize) -> Self {
        assert!(limit > 0);
        Self {
            limit,
            active: Mutex::new(0),
            changed: Condvar::new(),
        }
    }
    pub(super) fn acquire(&self, wanted: impl Fn() -> bool) -> Option<Permit<'_>> {
        loop {
            if !wanted() {
                return None;
            }
            let mut active = lock(&self.active);
            if *active < self.limit {
                *active += 1;
                drop(active);
                let permit = Permit(self);
                return wanted().then_some(permit);
            }
            let _waited = self
                .changed
                .wait_timeout(active, RECHECK)
                .unwrap_or_else(|error| error.into_inner());
        }
    }
}
pub(super) struct Permit<'a>(&'a HeavyAdmission);
impl Drop for Permit<'_> {
    fn drop(&mut self) {
        let mut active = lock(&self.0.active);
        *active -= 1;
        drop(active);
        self.0.changed.notify_one();
    }
}
