//! Ids for Rust objects that Java holds on to.
//!
//! Java gets a plain `long` id instead of a raw pointer, so a stale or repeated call from Java
//! finds nothing instead of touching freed memory. Id 0 is never handed out, so a zeroed Java
//! field means "no handler".

use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

pub struct Registry<T: ?Sized> {
    next: AtomicI64,
    map: Mutex<Option<HashMap<i64, Arc<T>>>>,
}

impl<T: ?Sized> Registry<T> {
    pub const fn new() -> Self {
        Self { next: AtomicI64::new(1), map: Mutex::new(None) }
    }

    /// Stores `value` and returns its id (never 0).
    pub fn insert(&self, value: Arc<T>) -> i64 {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        self.lock().get_or_insert_with(HashMap::new).insert(id, value);
        id
    }

    /// A clone of the entry, so the lock isn't held while it runs.
    pub fn get(&self, id: i64) -> Option<Arc<T>> {
        self.lock().as_ref()?.get(&id).cloned()
    }

    pub fn remove(&self, id: i64) -> Option<Arc<T>> {
        self.lock().as_mut()?.remove(&id)
    }

    pub fn len(&self) -> usize {
        self.lock().as_ref().map_or(0, HashMap::len)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn lock(&self) -> MutexGuard<'_, Option<HashMap<i64, Arc<T>>>> {
        self.map.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl<T: ?Sized> Default for Registry<T> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn insert_get_remove() {
        let r: Registry<dyn Fn() -> i32 + Send + Sync> = Registry::new();
        let a = r.insert(Arc::new(|| 1));
        let b = r.insert(Arc::new(|| 2));
        assert_ne!(a, 0);
        assert_ne!(a, b);
        assert_eq!(r.get(a).unwrap()(), 1);
        assert_eq!(r.get(b).unwrap()(), 2);
        assert_eq!(r.len(), 2);
        assert!(r.remove(a).is_some());
        assert!(r.get(a).is_none());
        assert!(r.remove(a).is_none());
        assert!(r.get(0).is_none());
        assert_eq!(r.len(), 1);
    }

    #[test]
    fn entry_outlives_removal_while_running() {
        let r: Registry<String> = Registry::new();
        let id = r.insert(Arc::new("hi".into()));
        let held = r.get(id).unwrap();
        r.remove(id);
        assert_eq!(*held, "hi");
        assert!(r.is_empty());
    }
}
