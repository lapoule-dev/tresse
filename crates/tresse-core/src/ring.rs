//! Fixed-capacity FIFO ring, without allocation.

/// FIFO of at most `N` items. Pushing into a full ring evicts the oldest.
#[derive(Debug, Clone)]
pub struct Ring<T: Copy + Default, const N: usize> {
    buf: [T; N],
    head: usize,
    len: usize,
}

impl<T: Copy + Default, const N: usize> Default for Ring<T, N> {
    fn default() -> Self {
        Self {
            buf: [T::default(); N],
            head: 0,
            len: 0,
        }
    }
}

impl<T: Copy + Default, const N: usize> Ring<T, N> {
    /// Number of items.
    pub fn len(&self) -> usize {
        self.len
    }

    /// No item.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    fn slot(&self, i: usize) -> usize {
        (self.head + i) % N.max(1)
    }

    /// Append; return the evicted oldest item if the ring was full.
    pub fn push(&mut self, item: T) -> Option<T> {
        if N == 0 {
            return Some(item);
        }
        let evicted = if self.len == N { self.pop() } else { None };
        let at = self.slot(self.len);
        if let Some(slot) = self.buf.get_mut(at) {
            *slot = item;
            self.len += 1;
        }
        evicted
    }

    /// Oldest item.
    pub fn front(&self) -> Option<&T> {
        if self.len == 0 {
            None
        } else {
            self.buf.get(self.head)
        }
    }

    /// Remove and return the oldest item.
    pub fn pop(&mut self) -> Option<T> {
        if self.len == 0 {
            return None;
        }
        let item = self.buf.get(self.head).copied();
        self.head = self.slot(1);
        self.len -= 1;
        item
    }

    /// Items from oldest to newest.
    pub fn iter(&self) -> impl Iterator<Item = &T> {
        (0..self.len).filter_map(move |i| self.buf.get(self.slot(i)))
    }

    /// Mutable items from oldest to newest.
    pub fn iter_mut(&mut self) -> impl Iterator<Item = &mut T> {
        let (head, len) = (self.head, self.len);
        let (wrapped, straight) = self.buf.split_at_mut(head);
        let first = straight.len().min(len);
        straight
            .iter_mut()
            .take(first)
            .chain(wrapped.iter_mut().take(len - first))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec::Vec;

    #[test]
    fn evicts_oldest_and_keeps_order() {
        let mut r: Ring<u32, 3> = Ring::default();
        assert_eq!(r.push(1), None);
        r.push(2);
        r.push(3);
        assert_eq!(r.push(4), Some(1));
        assert_eq!(r.iter().copied().collect::<Vec<_>>(), [2, 3, 4]);
        for x in r.iter_mut() {
            *x *= 10;
        }
        assert_eq!(r.pop(), Some(20));
        r.push(5);
        assert_eq!(r.iter().copied().collect::<Vec<_>>(), [30, 40, 5]);
    }
}
