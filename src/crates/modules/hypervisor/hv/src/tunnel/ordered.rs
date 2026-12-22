//! A fixed number of jobs circulate between the caller, workers and one
//! consumer. Completion order may differ from submission order. Only the
//! consumer takes jobs out, in submission order, even across a ring wrap.

use alloc::collections::VecDeque;
use alloc::vec::Vec;

pub(super) struct Ordered<T> {
    free: Vec<T>,
    pending: VecDeque<(usize, T)>,
    done: Vec<Option<T>>,
    head: usize,
    tail: usize,
}

impl<T> Ordered<T> {
    pub fn new(depth: usize, mut make: impl FnMut() -> Option<T>) -> Option<Self> {
        if depth == 0 {
            return None;
        }
        let mut free = Vec::new();
        let mut done = Vec::new();
        let mut pending = VecDeque::new();
        free.try_reserve_exact(depth).ok()?;
        done.try_reserve_exact(depth).ok()?;
        pending.try_reserve_exact(depth).ok()?;
        for _ in 0..depth {
            free.push(make()?);
            done.push(None);
        }
        Some(Self { free, pending, done, head: 0, tail: 0 })
    }

    pub fn available(&self) -> usize {
        self.free.len()
    }

    pub fn take(&mut self) -> Option<T> {
        self.free.pop()
    }

    pub fn submit(&mut self, job: T) {
        self.pending.push_back((self.tail, job));
        self.tail = (self.tail + 1) % self.done.len();
    }

    pub fn has_work(&self) -> bool {
        !self.pending.is_empty()
    }

    pub fn has_result(&self) -> bool {
        self.done[self.head].is_some()
    }

    pub fn claim(&mut self) -> Option<(usize, T)> {
        self.pending.pop_front()
    }

    pub fn complete(&mut self, index: usize, job: T) -> bool {
        debug_assert!(self.done[index].is_none());
        self.done[index] = Some(job);
        index == self.head
    }

    pub fn next(&mut self) -> Option<T> {
        let job = self.done[self.head].take()?;
        self.head = (self.head + 1) % self.done.len();
        Some(job)
    }

    pub fn recycle(&mut self, job: T) {
        self.free.push(job);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn head_blocks_later_completions_including_after_wrap() {
        let mut q = Ordered::new(3, || Some(0)).unwrap();
        for n in 0..100 {
            for j in 0..3 {
                let v = q.take().unwrap();
                q.submit(v + j + n);
            }
            assert_eq!(q.take(), None);
            let (a, x) = q.claim().unwrap();
            let (b, y) = q.claim().unwrap();
            let (c, z) = q.claim().unwrap();
            assert!(!q.complete(c, z));
            assert_eq!(q.next(), None);
            assert!(q.complete(a, x));
            assert_eq!(q.next(), Some(n));
            q.recycle(0);
            let d = q.take().unwrap();
            q.submit(d + n + 3);
            let (i, v) = q.claim().unwrap();
            assert!(!q.complete(i, v));
            assert_eq!(q.next(), None);
            assert!(q.complete(b, y));
            for j in 1..4 {
                assert_eq!(q.next(), Some(n + j));
                q.recycle(0);
            }
            assert_eq!(q.available(), 3);
        }
    }
}
