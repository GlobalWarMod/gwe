//! Plan 62 MT5.2 / MT6.2. One input stream for one world generation.
//! Admission reserves a completion until the sender consumes it. Shutdown
//! has its own flag and wakeup, so it needs neither a command nor an ack slot.
//! Commands have inline, fixed-size payloads. Keep large data out of this lane.

use super::{Epoch, WorldId};
use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Stamp {
    pub world: WorldId,
    pub epoch: Epoch,
    pub seq: u64,
    pub target_tick: u64,
    pub received_at: Instant,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Refused {
    WrongGeneration,
    Closed,
    OutOfOrder,
    Full,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Outcome {
    Applied(u64),
    Failed(u64),
    Expired(u64),
    Cancelled,
    OwnerLost,
}

struct State<T> {
    commands: VecDeque<(Stamp, T)>,
    done: VecDeque<(Stamp, Outcome)>,
    running: Option<Stamp>,
    last: Option<(u64, u64)>,
    closed: bool,
}

impl<T> State<T> {
    fn cancel_queued(&mut self) {
        // Preserve FIFO even if stop races with a command already in flight.
        if self.running.is_none() {
            while let Some((stamp, _)) = self.commands.pop_front() {
                self.done.push_back((stamp, Outcome::Cancelled));
            }
        }
    }
}

struct Shared<T> {
    state: Mutex<State<T>>,
    wake: Condvar,
    generation: (WorldId, Epoch),
    capacity: usize,
    max_age: Duration,
}

pub(super) struct Sender<T>(Arc<Shared<T>>);
pub(super) struct Owner<T>(Arc<Shared<T>>);

pub(super) fn channel<T: Copy + Send>(
    world: WorldId,
    epoch: Epoch,
    capacity: usize,
    max_age: Duration,
) -> (Sender<T>, Owner<T>) {
    assert!(capacity > 0);
    let shared = Arc::new(Shared {
        state: Mutex::new(State {
            commands: VecDeque::with_capacity(capacity),
            done: VecDeque::with_capacity(capacity),
            running: None,
            last: None,
            closed: false,
        }),
        wake: Condvar::new(),
        generation: (world, epoch),
        capacity,
        max_age,
    });
    (Sender(shared.clone()), Owner(shared))
}

impl<T> Sender<T> {
    pub(super) fn send(&self, stamp: Stamp, command: T) -> Result<(), Refused> {
        let mut s = self.0.state.lock().unwrap();
        if s.closed {
            return Err(Refused::Closed);
        }
        if (stamp.world, stamp.epoch) != self.0.generation {
            return Err(Refused::WrongGeneration);
        }
        if s.last
            .is_some_and(|(seq, tick)| stamp.seq <= seq || stamp.target_tick < tick)
        {
            return Err(Refused::OutOfOrder);
        }
        if s.done.len() + s.commands.len() + usize::from(s.running.is_some()) >= self.0.capacity {
            return Err(Refused::Full);
        }
        s.last = Some((stamp.seq, stamp.target_tick));
        s.commands.push_back((stamp, command));
        drop(s);
        self.0.wake.notify_one();
        Ok(())
    }

    pub(super) fn poll(&self) -> Option<(Stamp, Outcome)> {
        self.0.state.lock().unwrap().done.pop_front()
    }

    pub(super) fn stop(&self) {
        let mut s = self.0.state.lock().unwrap();
        s.closed = true;
        s.cancel_queued();
        drop(s);
        self.0.wake.notify_one();
    }
}

impl<T> Drop for Sender<T> {
    fn drop(&mut self) {
        self.stop();
    }
}

impl<T> Owner<T> {
    /// Wait only until the next deadline. Stop interrupts this wait even
    /// with an empty inbox. A future target cannot trigger an early tick.
    pub(super) fn wait_for_tick(&self, tick: u64, timeout: Duration) -> bool {
        let s = self.0.state.lock().unwrap();
        let (s, _) = self
            .0
            .wake
            .wait_timeout_while(s, timeout, |s| {
                !s.closed
                    && s.commands
                        .front()
                        .is_none_or(|(stamp, _)| stamp.target_tick > tick)
            })
            .unwrap();
        !s.closed
    }

    /// The caller passes the authoritative tick. Late input gets an explicit
    /// actual tick. The owner's callback never runs under the queue lock.
    pub(super) fn apply_one(
        &mut self,
        tick: u64,
        now: Instant,
        apply: impl FnOnce(Stamp, T) -> Result<(), ()>,
    ) -> bool {
        let mut s = self.0.state.lock().unwrap();
        if s.closed
            || s.running.is_some()
            || s.commands
                .front()
                .is_none_or(|(stamp, _)| stamp.target_tick > tick)
        {
            return false;
        }
        let (stamp, command) = s.commands.pop_front().unwrap();
        if now.saturating_duration_since(stamp.received_at) > self.0.max_age {
            s.done.push_back((stamp, Outcome::Expired(tick)));
            return true;
        }
        s.running = Some(stamp);
        drop(s);
        // An unwinding handler may already have mutated the world. Seal
        // the lane and report an indeterminate outcome instead of retrying.
        let mut guard = InFlight(&self.0, Outcome::OwnerLost);
        guard.1 = match apply(stamp, command) {
            Ok(()) => Outcome::Applied(tick),
            Err(()) => Outcome::Failed(tick),
        };
        true
    }
}

struct InFlight<'a, T>(&'a Shared<T>, Outcome);

impl<T> Drop for InFlight<'_, T> {
    fn drop(&mut self) {
        let mut s = self.0.state.lock().unwrap();
        let stamp = s.running.take().unwrap();
        s.done.push_back((stamp, self.1));
        s.closed |= self.1 == Outcome::OwnerLost;
        if s.closed {
            s.cancel_queued();
        }
    }
}

impl<T> Drop for Owner<T> {
    fn drop(&mut self) {
        let mut s = self.0.state.lock().unwrap();
        s.closed = true;
        s.cancel_queued();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::mpsc, thread};

    const TIMEOUT: Duration = Duration::from_secs(5);

    fn stamp(seq: u64) -> Stamp {
        Stamp {
            world: WorldId(9),
            epoch: 3,
            seq,
            target_tick: 10,
            received_at: Instant::now(),
        }
    }

    fn inbox(capacity: usize) -> (Sender<u32>, Owner<u32>) {
        channel(WorldId(9), 3, capacity, TIMEOUT)
    }

    #[test]
    fn full_input_and_unread_results_cannot_block_stop() {
        let (tx, mut rx) = inbox(3);
        for n in 1..=3 {
            tx.send(stamp(n), n as u32).unwrap();
        }
        assert_eq!(tx.send(stamp(4), 4), Err(Refused::Full));
        assert!(rx.apply_one(11, Instant::now(), |_, _| Ok(())));
        assert_eq!(tx.send(stamp(4), 4), Err(Refused::Full));
        tx.stop();
        tx.stop();
        assert_eq!(tx.send(stamp(4), 4), Err(Refused::Closed));
        assert!(!rx.apply_one(11, Instant::now(), |_, _| panic!()));
        assert!(!rx.wait_for_tick(11, TIMEOUT));
        for (i, outcome) in [Outcome::Applied(11), Outcome::Cancelled, Outcome::Cancelled]
            .into_iter()
            .enumerate()
        {
            let (id, actual) = tx.poll().unwrap();
            assert_eq!((id.seq, actual), (i as u64 + 1, outcome));
        }
        assert_eq!(tx.poll(), None);
    }

    #[test]
    fn stop_during_apply_finishes_only_the_started_command() {
        let (tx, mut rx) = inbox(2);
        let first = stamp(1);
        let second = stamp(2);
        tx.send(first, 1).unwrap();
        tx.send(second, 2).unwrap();
        let (started, ready) = mpsc::channel();
        let (resume, blocked) = mpsc::channel();
        let owner = thread::spawn(move || {
            assert!(rx.apply_one(10, first.received_at, |id, value| {
                assert_eq!((id, value), (first, 1));
                started.send(()).unwrap();
                blocked.recv_timeout(TIMEOUT).unwrap();
                Err(())
            }));
            assert!(!rx.apply_one(10, first.received_at, |_, _| panic!()));
        });
        ready.recv_timeout(TIMEOUT).unwrap();
        assert_eq!(tx.send(stamp(3), 3), Err(Refused::Full));
        tx.stop();
        assert_eq!(tx.poll(), None);
        resume.send(()).unwrap();
        owner.join().unwrap();
        assert_eq!(tx.poll(), Some((first, Outcome::Failed(10))));
        assert_eq!(tx.poll(), Some((second, Outcome::Cancelled)));
        assert_eq!(tx.poll(), None);
    }

    #[test]
    fn shutdown_wakes_a_parked_owner_even_when_the_sender_disappears() {
        for drop_sender in [false, true] {
            let (tx, rx) = inbox(1);
            let (signal, result) = mpsc::channel();
            let owner = thread::spawn(move || {
                signal.send(true).unwrap();
                signal
                    .send(rx.wait_for_tick(1, Duration::from_secs(60)))
                    .unwrap();
            });
            assert!(result.recv_timeout(TIMEOUT).unwrap());
            if drop_sender {
                drop(tx);
            } else {
                tx.stop();
            }
            assert!(!result.recv_timeout(TIMEOUT).unwrap());
            owner.join().unwrap();
        }
    }

    #[test]
    fn only_accepted_inputs_consume_sequence_and_space() {
        let (tx, mut rx) = inbox(1);
        let id = stamp(7);
        for wrong in [
            Stamp { epoch: 2, ..id },
            Stamp {
                world: WorldId(10),
                ..id
            },
        ] {
            assert_eq!(tx.send(wrong, 1), Err(Refused::WrongGeneration));
        }
        tx.send(id, 1).unwrap();
        assert!(!rx.apply_one(9, id.received_at, |_, _| panic!()));
        assert!(rx.apply_one(
            10,
            id.received_at + TIMEOUT + Duration::from_nanos(1),
            |_, _| panic!()
        ));
        let later = stamp(8);
        assert_eq!(tx.send(later, 2), Err(Refused::Full));
        assert_eq!(tx.poll(), Some((id, Outcome::Expired(10))));
        assert_eq!(tx.send(id, 1), Err(Refused::OutOfOrder));
        assert_eq!(
            tx.send(
                Stamp {
                    target_tick: 9,
                    ..later
                },
                1
            ),
            Err(Refused::OutOfOrder)
        );
        tx.send(later, 2).unwrap();
        drop(rx);
        assert_eq!(tx.poll(), Some((later, Outcome::Cancelled)));
        assert_eq!(tx.send(stamp(9), 3), Err(Refused::Closed));
    }

    #[test]
    fn an_interrupted_side_effect_is_never_replayed() {
        let (tx, mut rx) = inbox(2);
        let first = stamp(1);
        let second = stamp(2);
        tx.send(first, 1).unwrap();
        tx.send(second, 2).unwrap();
        let mut applied = 0;
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            rx.apply_one(10, first.received_at, |_, _| {
                applied += 1;
                panic!("owner interrupted")
            });
        }));
        assert!(result.is_err());
        assert_eq!(tx.poll(), Some((first, Outcome::OwnerLost)));
        assert_eq!(tx.poll(), Some((second, Outcome::Cancelled)));
        assert_eq!(tx.send(first, 1), Err(Refused::Closed));
        assert!(!rx.apply_one(10, first.received_at, |_, _| panic!()));
        assert_eq!(applied, 1);
    }
}
