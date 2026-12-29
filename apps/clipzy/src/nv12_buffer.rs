//! Bounded reuse pool for tightly-packed NV12 CPU readback frames.
//!
//! A buffer returns to the pool only when its final `Arc` owner is dropped.
//! Capture, the static-frame repeat cache, and the encoder queue can therefore
//! share a frame without allowing the pool to overwrite memory still in use.

use parking_lot::Mutex;
use std::{collections::HashMap, ops::Deref, sync::OnceLock};

const MAX_CACHED_BUFFERS: usize = 8;
const MAX_CACHED_BYTES: usize = 48 * 1024 * 1024;

#[derive(Default)]
struct PoolState {
    buffers_by_size: HashMap<usize, Vec<Vec<u8>>>,
    cached_buffers: usize,
    cached_bytes: usize,
}

static POOL: OnceLock<Mutex<PoolState>> = OnceLock::new();

fn pool() -> &'static Mutex<PoolState> {
    POOL.get_or_init(|| Mutex::new(PoolState::default()))
}

#[derive(Debug)]
pub struct PooledNv12Buffer {
    bytes: Option<Vec<u8>>,
}

impl PooledNv12Buffer {
    pub fn acquire(length: usize) -> Self {
        let cached = {
            let mut state = pool().lock();
            let buffer = state.buffers_by_size.get_mut(&length).and_then(Vec::pop);
            if buffer.is_some() {
                state.cached_buffers = state.cached_buffers.saturating_sub(1);
                state.cached_bytes = state.cached_bytes.saturating_sub(length);
            }
            buffer
        };

        let mut bytes = cached.unwrap_or_else(|| Vec::with_capacity(length));
        bytes.resize(length, 0);
        Self { bytes: Some(bytes) }
    }

    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        self.bytes
            .as_deref_mut()
            .expect("pooled NV12 buffer is present")
    }
}

impl AsRef<[u8]> for PooledNv12Buffer {
    fn as_ref(&self) -> &[u8] {
        self.deref()
    }
}

impl Deref for PooledNv12Buffer {
    type Target = [u8];

    fn deref(&self) -> &Self::Target {
        self.bytes
            .as_deref()
            .expect("pooled NV12 buffer is present")
    }
}

impl Drop for PooledNv12Buffer {
    fn drop(&mut self) {
        let Some(bytes) = self.bytes.take() else {
            return;
        };
        let length = bytes.len();
        let mut state = pool().lock();
        let within_count_limit = state.cached_buffers < MAX_CACHED_BUFFERS;
        let within_memory_limit = state.cached_bytes.saturating_add(length) <= MAX_CACHED_BYTES;
        if within_count_limit && within_memory_limit {
            state.buffers_by_size.entry(length).or_default().push(bytes);
            state.cached_buffers += 1;
            state.cached_bytes += length;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, OnceLock};

    static TEST_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

    #[test]
    fn shared_buffer_is_not_returned_until_last_owner_is_dropped() {
        let _guard = TEST_LOCK.get_or_init(|| Mutex::new(())).lock();
        let first = Arc::new(PooledNv12Buffer::acquire(64));
        let address = first.as_ptr();
        let shared = Arc::clone(&first);
        drop(first);

        let while_shared = PooledNv12Buffer::acquire(64);
        assert_ne!(while_shared.as_ptr(), address);
        drop(while_shared);

        drop(shared);
        let reused = PooledNv12Buffer::acquire(64);
        assert_eq!(reused.len(), 64);
        assert_eq!(reused.as_ptr(), address);
    }

    #[test]
    fn buffers_of_different_sizes_are_not_mixed() {
        let _guard = TEST_LOCK.get_or_init(|| Mutex::new(())).lock();
        let small = PooledNv12Buffer::acquire(32);
        let large = PooledNv12Buffer::acquire(64);
        assert_eq!(small.len(), 32);
        assert_eq!(large.len(), 64);
    }
}
