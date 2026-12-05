//! The lock-free building blocks every server thread uses to hand work to another thread.
//!
//! - [`Stack`]: many pushers, "take everything" consumers. Pushers never dereference a node they do not
//!   own and consumers detach the whole chain with one swap, so there is no ABA case and no node is freed
//!   while another thread can still reach it.
//! - [`Inbox`]: a `Stack` plus the consumer's thread handle; `push` unparks the consumer.
//! - [`OnceBox`]: a value set at most once and read with one atomic load.
//!
//! The only blocking primitive is `std::thread::park`, which holds no lock of ours.

use std::collections::VecDeque;
use std::ptr;
use std::sync::atomic::{AtomicPtr, Ordering::SeqCst};
use std::thread::{self, Thread};
use std::time::Duration;

struct Node<T> {
    value: T,
    next: *mut Node<T>,
}

pub struct Stack<T> {
    head: AtomicPtr<Node<T>>,
}

// SAFETY: values are moved in by `push` and moved out by exactly one `take_all`; nodes are never shared.
unsafe impl<T: Send> Send for Stack<T> {}
unsafe impl<T: Send> Sync for Stack<T> {}

impl<T> Default for Stack<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> Stack<T> {
    pub const fn new() -> Self {
        Stack { head: AtomicPtr::new(ptr::null_mut()) }
    }

    pub fn push(&self, value: T) {
        let node = Box::into_raw(Box::new(Node { value, next: ptr::null_mut() }));
        let mut head = self.head.load(SeqCst);
        loop {
            // SAFETY: `node` is not yet reachable by any other thread.
            unsafe { (*node).next = head };
            match self.head.compare_exchange_weak(head, node, SeqCst, SeqCst) {
                Ok(_) => return,
                Err(h) => head = h,
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        self.head.load(SeqCst).is_null()
    }

    /// Detaches everything pushed so far and appends it to `out`, oldest first. Returns the count.
    pub fn take_all(&self, out: &mut VecDeque<T>) -> usize {
        let mut p = self.head.swap(ptr::null_mut(), SeqCst);
        let start = out.len();
        while !p.is_null() {
            // SAFETY: the swap made this thread the sole owner of the detached chain.
            let node = unsafe { Box::from_raw(p) };
            p = node.next;
            out.push_back(node.value);
        }
        // The chain is newest first.
        let n = out.len() - start;
        out.make_contiguous()[start..].reverse();
        n
    }
}

impl<T> Drop for Stack<T> {
    fn drop(&mut self) {
        let mut p = *self.head.get_mut();
        while !p.is_null() {
            // SAFETY: `&mut self` means no other thread can reach the chain.
            let node = unsafe { Box::from_raw(p) };
            p = node.next;
        }
    }
}

/// A value that is set at most once. `get` is one atomic load.
pub struct OnceBox<T> {
    ptr: AtomicPtr<T>,
}

// SAFETY: the value is written once before it becomes visible and only shared references are handed out.
unsafe impl<T: Send> Send for OnceBox<T> {}
unsafe impl<T: Send + Sync> Sync for OnceBox<T> {}

impl<T> Default for OnceBox<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> OnceBox<T> {
    pub const fn new() -> Self {
        OnceBox { ptr: AtomicPtr::new(ptr::null_mut()) }
    }

    /// Stores `value` if nothing was stored before; otherwise gives it back.
    pub fn set(&self, value: T) -> Result<(), T> {
        let p = Box::into_raw(Box::new(value));
        match self.ptr.compare_exchange(ptr::null_mut(), p, SeqCst, SeqCst) {
            Ok(_) => Ok(()),
            // SAFETY: `p` was never published.
            Err(_) => Err(*unsafe { Box::from_raw(p) }),
        }
    }

    pub fn get(&self) -> Option<&T> {
        let p = self.ptr.load(SeqCst);
        // SAFETY: once set, the pointer stays valid and unchanged until `self` is dropped.
        unsafe { p.as_ref() }
    }

    pub fn is_set(&self) -> bool {
        !self.ptr.load(SeqCst).is_null()
    }
}

impl<T> Drop for OnceBox<T> {
    fn drop(&mut self) {
        let p = *self.ptr.get_mut();
        if !p.is_null() {
            // SAFETY: set once from `Box::into_raw`; `&mut self` means no reference is left.
            drop(unsafe { Box::from_raw(p) });
        }
    }
}

/// Many producers, one consumer thread. The consumer drains, then parks; producers push, then unpark.
pub struct Inbox<T> {
    stack: Stack<T>,
    consumer: OnceBox<Thread>,
}

impl<T> Default for Inbox<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> Inbox<T> {
    pub const fn new() -> Self {
        Inbox { stack: Stack::new(), consumer: OnceBox::new() }
    }

    pub fn push(&self, value: T) {
        self.stack.push(value);
        // Push-then-load here against store-then-check in `park` (all SeqCst): either we see the consumer
        // and unpark it, or the consumer registered after our push and sees the queue non-empty.
        if let Some(t) = self.consumer.get() {
            t.unpark();
        }
    }

    pub fn drain(&self, out: &mut VecDeque<T>) -> usize {
        self.stack.take_all(out)
    }

    /// Blocks the consumer until something is pushed or `timeout` passes; may return early. Must always
    /// be called from the same thread.
    pub fn park(&self, timeout: Option<Duration>) {
        if !self.consumer.is_set() {
            let _ = self.consumer.set(thread::current());
        }
        debug_assert_eq!(self.consumer.get().map(|t| t.id()), Some(thread::current().id()));
        if !self.stack.is_empty() {
            return;
        }
        match timeout {
            Some(d) => thread::park_timeout(d),
            None => thread::park(),
        }
    }
}

/// A one-shot reply slot: one thread waits, another fills it and wakes the waiter.
pub struct Reply<T> {
    value: OnceBox<T>,
    waiter: Thread,
}

impl<T> Reply<T> {
    /// Creates a slot whose waiter is the calling thread.
    pub fn new() -> Self {
        Reply { value: OnceBox::new(), waiter: thread::current() }
    }

    /// Fills the slot (first call wins) and wakes the waiter.
    pub fn fill(&self, value: T) {
        let _ = self.value.set(value);
        self.waiter.unpark();
    }

    pub fn get(&self) -> Option<&T> {
        self.value.get()
    }

    /// Waits on the creating thread until filled or `timeout` passes.
    pub fn wait(&self, timeout: Option<Duration>) -> Option<&T> {
        let deadline = timeout.map(|d| std::time::Instant::now() + d);
        loop {
            if let Some(v) = self.value.get() {
                return Some(v);
            }
            match deadline {
                None => thread::park(),
                Some(dl) => {
                    let now = std::time::Instant::now();
                    if now >= dl {
                        return None;
                    }
                    thread::park_timeout(dl - now);
                }
            }
        }
    }
}

impl<T> Default for Reply<T> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn stack_is_fifo_per_producer() {
        let s = Arc::new(Stack::new());
        let hs: Vec<_> = (0..4u64)
            .map(|t| {
                let s = s.clone();
                thread::spawn(move || {
                    for i in 0..10_000u64 {
                        s.push((t, i));
                    }
                })
            })
            .collect();
        let mut seen = [0u64; 4];
        let mut total = 0;
        let mut buf = VecDeque::new();
        let mut done = false;
        loop {
            s.take_all(&mut buf);
            for (t, i) in buf.drain(..) {
                assert_eq!(seen[t as usize], i);
                seen[t as usize] += 1;
                total += 1;
            }
            if done {
                break;
            }
            if hs.iter().all(|h| h.is_finished()) {
                done = true;
            }
        }
        assert_eq!(total, 40_000);
    }

    #[test]
    fn inbox_wakes_consumer() {
        let inbox = Arc::new(Inbox::new());
        let tx = inbox.clone();
        let h = thread::spawn(move || {
            for i in 0..1000 {
                tx.push(i);
                if i % 100 == 0 {
                    thread::sleep(Duration::from_millis(1));
                }
            }
        });
        let mut got = Vec::new();
        let mut buf = VecDeque::new();
        while got.len() < 1000 {
            inbox.drain(&mut buf);
            got.extend(buf.drain(..));
            if got.len() < 1000 {
                inbox.park(None);
            }
        }
        h.join().unwrap();
        assert_eq!(got, (0..1000).collect::<Vec<_>>());
    }

    #[test]
    fn once_box_and_reply() {
        let b = OnceBox::new();
        assert!(b.get().is_none());
        assert!(b.set(1).is_ok());
        assert_eq!(b.set(2), Err(2));
        assert_eq!(b.get(), Some(&1));

        let r = Arc::new(Reply::new());
        let r2 = r.clone();
        thread::spawn(move || r2.fill(7));
        assert_eq!(r.wait(None), Some(&7));
        let r: Reply<u8> = Reply::new();
        assert!(r.wait(Some(Duration::from_millis(5))).is_none());
    }
}
