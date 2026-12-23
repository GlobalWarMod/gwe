//! Typed event channels built on `std::sync::mpsc`.

use std::sync::mpsc;

/// Sending half of a typed event channel. Cloneable for multiple producers.
#[derive(Debug)]
pub struct Sender<T> {
    inner: mpsc::Sender<T>,
}

impl<T> Clone for Sender<T> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

impl<T> Sender<T> {
    /// Sends an event. Returns `Err` when the receiver has been dropped.
    pub fn send(&self, event: T) -> Result<(), mpsc::SendError<T>> {
        self.inner.send(event)
    }
}

/// Receiving half of a typed event channel.
#[derive(Debug)]
pub struct Receiver<T> {
    inner: mpsc::Receiver<T>,
}

impl<T> Receiver<T> {
    /// Returns the next queued event without blocking, or `None` when the queue is empty or all
    /// senders have been dropped.
    pub fn try_recv(&mut self) -> Option<T> {
        self.inner.try_recv().ok()
    }

    /// Drains all currently queued events as an iterator.
    pub fn try_iter(&mut self) -> TryIter<'_, T> {
        TryIter {
            inner: self.inner.try_iter(),
        }
    }

    /// Collects all currently queued events into a `Vec`.
    pub fn drain(&mut self) -> Vec<T> {
        self.try_iter().collect()
    }

    /// Returns `true` when no events are currently queued.
    pub fn is_empty(&mut self) -> bool {
        self.inner.try_recv().is_err()
    }
}

/// Iterator over events queued in a [`Receiver`] at the time of iteration.
#[derive(Debug)]
pub struct TryIter<'a, T> {
    inner: mpsc::TryIter<'a, T>,
}

impl<T> Iterator for TryIter<'_, T> {
    type Item = T;

    fn next(&mut self) -> Option<T> {
        self.inner.next()
    }
}

/// A typed channel: sending half and receiving half.
pub type Channel<T> = (Sender<T>, Receiver<T>);

/// Creates a new typed event channel.
pub fn channel<T>() -> Channel<T> {
    let (tx, rx) = mpsc::channel();
    (Sender { inner: tx }, Receiver { inner: rx })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::thread;

    #[test]
    fn send_and_receive_in_order() {
        let (tx, mut rx) = channel::<u32>();
        for i in 0..5 {
            tx.send(i).unwrap();
        }
        let drained = rx.drain();
        assert_eq!(drained, vec![0, 1, 2, 3, 4]);
        assert_eq!(rx.try_recv(), None);
        assert!(rx.is_empty());
    }

    #[test]
    fn try_iter_drains_current_queue() {
        let (tx, mut rx) = channel::<String>();
        assert_eq!(rx.try_iter().count(), 0);
        tx.send("a".to_string()).unwrap();
        tx.send("b".to_string()).unwrap();
        let items: Vec<String> = rx.try_iter().collect();
        assert_eq!(items, vec!["a".to_string(), "b".to_string()]);
        assert_eq!(rx.try_iter().count(), 0);
        tx.send("c".to_string()).unwrap();
        assert_eq!(rx.try_recv(), Some("c".to_string()));
    }

    #[test]
    fn cloned_senders_share_one_queue() {
        let (tx, mut rx) = channel::<i32>();
        let tx2 = tx.clone();
        tx.send(1).unwrap();
        tx2.send(2).unwrap();
        drop(tx2);
        tx.send(3).unwrap();
        assert_eq!(rx.drain(), vec![1, 2, 3]);
        drop(tx);
        // Disconnected: try_recv yields None instead of blocking.
        assert_eq!(rx.try_recv(), None);
    }

    #[test]
    fn send_fails_after_receiver_dropped() {
        let (tx, rx) = channel::<u8>();
        drop(rx);
        assert!(tx.send(7).is_err());
    }

    #[test]
    fn multi_producer_events_arrive_across_threads() {
        const PRODUCERS: usize = 4;
        const PER_PRODUCER: usize = 500;
        let (tx, mut rx) = channel::<usize>();
        let received = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();
        for p in 0..PRODUCERS {
            let tx = tx.clone();
            handles.push(thread::spawn(move || {
                for i in 0..PER_PRODUCER {
                    tx.send(p * PER_PRODUCER + i).unwrap();
                }
            }));
        }
        drop(tx);

        let collector = thread::spawn(move || {
            let mut total = 0usize;
            loop {
                match rx.try_recv() {
                    Some(_) => total += 1,
                    None => {
                        if total == PRODUCERS * PER_PRODUCER {
                            break;
                        }
                        thread::yield_now();
                    }
                }
            }
            total
        });
        for h in handles {
            h.join().unwrap();
        }
        let total = collector.join().unwrap();
        received.store(total, Ordering::SeqCst);
        assert_eq!(received.load(Ordering::SeqCst), PRODUCERS * PER_PRODUCER);
    }
}
