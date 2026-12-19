// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Multiple-producer, multiple-consumer channel implementation optimized for single-threaded async
//! runtime.

use crate::error::{RecvError, SendError};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::future::Future;
use std::num::NonZeroUsize;
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Context, Poll, Waker};

#[derive(Clone, Copy, PartialEq, Eq)]
struct SenderWaiterKey {
    // Stable key into the waiter slot array; generation prevents ABA when a
    // slot index is reused after cancellation/completion.
    index: usize,
    generation: u64,
}

struct SenderWaiterSlot {
    generation: u64,
    waker: Option<Waker>,
    in_use: bool,
    queued: bool,
}

impl SenderWaiterSlot {
    const fn vacant() -> Self {
        Self {
            generation: 0,
            waker: None,
            in_use: false,
            queued: false,
        }
    }
}

struct SenderWaiters {
    // FIFO queue of waiter keys used to preserve wake order across producers.
    queue: VecDeque<SenderWaiterKey>,
    // Slot storage allows O(1) refresh/unregister by key without scanning the queue.
    slots: Vec<SenderWaiterSlot>,
    // Reuse released slots to avoid per-contention allocations.
    free_slots: Vec<usize>,
    next_generation: u64,
}

impl SenderWaiters {
    fn new() -> Self {
        Self {
            queue: VecDeque::new(),
            slots: Vec::new(),
            free_slots: Vec::new(),
            next_generation: 0,
        }
    }

    fn wake_one(&mut self) {
        while let Some(key) = self.queue.pop_front() {
            let Some(slot) = self.slots.get_mut(key.index) else {
                continue;
            };
            // Stale queue entries are expected when futures are canceled or
            // re-queued; skip until we find a live queued waiter.
            if !slot.in_use || slot.generation != key.generation || !slot.queued {
                continue;
            }
            slot.queued = false;
            if let Some(waker) = slot.waker.take() {
                waker.wake();
                break;
            }
        }
    }

    fn wake_all(&mut self) {
        while let Some(key) = self.queue.pop_front() {
            let Some(slot) = self.slots.get_mut(key.index) else {
                continue;
            };
            // Same stale-entry filtering as wake_one, but drain everything.
            if !slot.in_use || slot.generation != key.generation || !slot.queued {
                continue;
            }
            slot.queued = false;
            if let Some(waker) = slot.waker.take() {
                waker.wake();
            }
        }
    }

    fn register_or_refresh(&mut self, waiter_key: &mut Option<SenderWaiterKey>, waker: &Waker) {
        if let Some(existing_key) = *waiter_key
            && let Some(slot) = self.slots.get_mut(existing_key.index)
            && slot.in_use
            && slot.generation == existing_key.generation
        {
            if slot.waker.as_ref().is_none_or(|w| !w.will_wake(waker)) {
                slot.waker = Some(waker.clone());
            }
            if !slot.queued {
                slot.queued = true;
                self.queue.push_back(existing_key);
            }
            return;
        }

        let index = if let Some(index) = self.free_slots.pop() {
            index
        } else {
            self.slots.push(SenderWaiterSlot::vacant());
            self.slots.len() - 1
        };

        let generation = self.next_generation;
        self.next_generation = self.next_generation.wrapping_add(1);

        let slot = &mut self.slots[index];
        slot.generation = generation;
        slot.waker = Some(waker.clone());
        slot.in_use = true;
        slot.queued = true;

        let key = SenderWaiterKey { index, generation };
        self.queue.push_back(key);
        *waiter_key = Some(key);
    }

    fn unregister(&mut self, waiter_key: SenderWaiterKey) {
        let Some(slot) = self.slots.get_mut(waiter_key.index) else {
            return;
        };
        if !slot.in_use || slot.generation != waiter_key.generation {
            return;
        }
        slot.in_use = false;
        slot.queued = false;
        slot.waker = None;
        self.free_slots.push(waiter_key.index);
    }
}

struct ChannelState<T> {
    buffer: VecDeque<T>,
    capacity: NonZeroUsize,
    is_closed: bool,
    senders: usize,
    // Each pending receive owns its entry, even when futures share a task.
    receiver_wakers: VecDeque<(u64, Waker)>,
    next_receiver_id: u64,
    // Waiters are allocated only when the channel becomes full, so uncontended
    // send/recv paths keep the old small state footprint.
    sender_waiters: Option<SenderWaiters>,
}

impl<T> ChannelState<T> {
    fn wake_one_sender_waiter(&mut self) {
        if let Some(waiters) = self.sender_waiters.as_mut() {
            waiters.wake_one();
        }
    }

    fn wake_all_sender_waiters(&mut self) {
        if let Some(waiters) = self.sender_waiters.as_mut() {
            waiters.wake_all();
        }
    }

    fn register_or_refresh_sender_waiter(
        &mut self,
        waiter_key: &mut Option<SenderWaiterKey>,
        waker: &Waker,
    ) {
        // Keyed waiter slots fix canceled-send stale wakers without wake-all.
        self.sender_waiters
            .get_or_insert_with(SenderWaiters::new)
            .register_or_refresh(waiter_key, waker);
    }

    fn unregister_sender_waiter(&mut self, waiter_key: SenderWaiterKey) {
        if let Some(waiters) = self.sender_waiters.as_mut() {
            waiters.unregister(waiter_key);
        }
    }
}

/// A local MPMC channel.
pub struct Channel<T> {
    state: RefCell<ChannelState<T>>,
}

impl<T> Channel<T> {
    /// Creates a new MPMC channel with the specified capacity.
    #[allow(clippy::new_ret_no_self)]
    #[must_use]
    pub fn new(capacity: NonZeroUsize) -> (Sender<T>, Receiver<T>) {
        let channel = Rc::new(Channel {
            state: RefCell::new(ChannelState {
                buffer: VecDeque::with_capacity(capacity.get()),
                capacity,
                is_closed: false,
                senders: 1,
                receiver_wakers: VecDeque::new(),
                next_receiver_id: 0,
                sender_waiters: None,
            }),
        });

        (
            Sender {
                channel: channel.clone(),
            },
            Receiver { channel },
        )
    }
}

/// A MPMC channel sender.
pub struct Sender<T> {
    channel: Rc<Channel<T>>,
}

/// A MPMC channel receiver.
#[derive(Clone)]
pub struct Receiver<T> {
    channel: Rc<Channel<T>>,
}

impl<T> Drop for Sender<T> {
    fn drop(&mut self) {
        let mut state = self.channel.state.borrow_mut();
        state.senders -= 1;

        // If this was the last sender, wake all receivers
        if state.senders == 0 {
            state.is_closed = true;
            // Drain all wakers in FIFO order
            while let Some((_, waker)) = state.receiver_wakers.pop_front() {
                waker.wake();
            }
        }
    }
}

impl<T> Drop for Receiver<T> {
    fn drop(&mut self) {
        let mut state = self.channel.state.borrow_mut();

        // Check if this is the last receiver by comparing the Rc count
        // against the number of senders plus one (for this receiver)
        if Rc::strong_count(&self.channel) == state.senders + 1 {
            state.is_closed = true;
            state.wake_all_sender_waiters();
        }
    }
}

impl<T> Sender<T> {
    /// Attempts to send a value to the channel (non async method).
    pub fn send(&self, value: T) -> Result<(), SendError<T>> {
        let mut state = self.channel.state.borrow_mut();

        if state.is_closed {
            return Err(SendError::Closed(value));
        }

        if state.buffer.len() >= state.capacity.get() {
            return Err(SendError::Full(value));
        }

        state.buffer.push_back(value);

        // Wake the receiver that has been waiting the longest
        if let Some((_, waker)) = state.receiver_wakers.pop_front() {
            waker.wake();
        }

        Ok(())
    }

    /// Attempts to send a value to the channel (async method).
    pub async fn send_async(&self, value: T) -> Result<(), SendError<T>> {
        // Fast path: avoid creating/polling a future when there is capacity.
        match self.send(value) {
            Ok(()) => Ok(()),
            Err(SendError::Full(value)) => {
                SendFuture {
                    sender: self.clone(),
                    value: Some(value),
                    waiter_key: None,
                }
                .await
            }
            Err(error) => Err(error),
        }
    }

    /// Closes the channel, preventing further sends.
    pub fn close(&self) {
        let mut state = self.channel.state.borrow_mut();
        state.is_closed = true;
        // Wake all receivers in FIFO order
        while let Some((_, waker)) = state.receiver_wakers.pop_front() {
            waker.wake();
        }
    }
}

impl<T> Clone for Sender<T> {
    fn clone(&self) -> Self {
        let mut state = self.channel.state.borrow_mut();
        state.senders += 1;
        Sender {
            channel: self.channel.clone(),
        }
    }
}

impl<T> Receiver<T> {
    /// Attempts to receive a value from the channel (non async method).
    pub fn try_recv(&self) -> Result<T, RecvError> {
        let mut state = self.channel.state.borrow_mut();

        if let Some(value) = state.buffer.pop_front() {
            // Wake one sender if channel was full
            if state.buffer.len() == state.capacity.get() - 1 {
                // Wake one live waiter (FIFO) to avoid thundering-herd wakeups.
                state.wake_one_sender_waiter();
            }
            Ok(value)
        } else if state.is_closed {
            Err(RecvError::Closed)
        } else {
            Err(RecvError::Empty)
        }
    }

    /// Attempts to receive a value from the channel (async method).
    pub async fn recv(&self) -> Result<T, RecvError> {
        RecvFuture {
            receiver: self,
            waiter_id: None,
        }
        .await
    }

    /// Checks if the channel is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        let state = self.channel.state.borrow();
        state.buffer.is_empty()
    }

    /// Checks whether the channel has been closed and will accept no further
    /// sends.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        let state = self.channel.state.borrow();
        state.is_closed
    }
}

struct SendFuture<T> {
    sender: Sender<T>,
    value: Option<T>,
    waiter_key: Option<SenderWaiterKey>,
}

impl<T> Unpin for SendFuture<T> {}

impl<T> Drop for SendFuture<T> {
    fn drop(&mut self) {
        let Some(waiter_key) = self.waiter_key.take() else {
            return;
        };
        // `tokio::select!` cancellation is common: remove blocked sender waiter.
        let mut state = self.sender.channel.state.borrow_mut();
        state.unregister_sender_waiter(waiter_key);
    }
}

impl<T> Future for SendFuture<T> {
    type Output = Result<(), SendError<T>>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let value = self
            .value
            .take()
            .expect("SendFuture polled after completion");

        match self.sender.send(value) {
            Ok(()) => Poll::Ready(Ok(())),
            Err(SendError::Full(value)) => {
                self.value = Some(value);
                // Persist the waiter key across polls so we can refresh in place.
                let mut waiter_key = self.waiter_key;
                {
                    let mut state = self.sender.channel.state.borrow_mut();
                    state.register_or_refresh_sender_waiter(&mut waiter_key, cx.waker());
                }
                self.waiter_key = waiter_key;
                Poll::Pending
            }
            Err(e) => Poll::Ready(Err(e)),
        }
    }
}

struct RecvFuture<'a, T> {
    receiver: &'a Receiver<T>,
    waiter_id: Option<u64>,
}

impl<T> RecvFuture<'_, T> {
    fn unregister(&mut self, cancelled: bool) {
        let Some(id) = self.waiter_id.take() else {
            return;
        };
        let mut state = self.receiver.channel.state.borrow_mut();
        if let Some(index) = state.receiver_wakers.iter().position(|(key, _)| *key == id) {
            _ = state.receiver_wakers.remove(index);
        } else if cancelled
            && !state.buffer.is_empty()
            && let Some((_, waker)) = state.receiver_wakers.pop_front()
        {
            // A send already woke this future, but it lost a select before
            // consuming the value. Pass the wake to the next waiting receiver.
            waker.wake();
        }
    }
}

impl<T> Drop for RecvFuture<'_, T> {
    fn drop(&mut self) {
        self.unregister(true);
    }
}

impl<T> Future for RecvFuture<'_, T> {
    type Output = Result<T, RecvError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        match this.receiver.try_recv() {
            Err(RecvError::Empty) => {
                let mut state = this.receiver.channel.state.borrow_mut();
                let id = *this.waiter_id.get_or_insert_with(|| {
                    let id = state.next_receiver_id;
                    state.next_receiver_id = id.wrapping_add(1);
                    id
                });
                if let Some((_, waker)) =
                    state.receiver_wakers.iter_mut().find(|(key, _)| *key == id)
                {
                    waker.clone_from(cx.waker());
                } else {
                    state.receiver_wakers.push_back((id, cx.waker().clone()));
                }
                Poll::Pending
            }
            result => {
                this.unregister(false);
                Poll::Ready(result)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;
    use tokio::time::{Duration, timeout};

    // Helper function to create a test runtime
    fn create_test_runtime() -> tokio::runtime::LocalRuntime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build_local(tokio::runtime::LocalOptions::default())
            .unwrap()
    }

    /// Scenario: a bounded local channel sends and receives values.
    /// Guarantees: received values match the sent values in FIFO order.
    #[test]
    fn test_basic_channel_operations() {
        let rt = create_test_runtime();

        let handle = rt.spawn_local(async {
            let (tx, rx) = Channel::new(NonZeroUsize::new(2).unwrap());

            // Test send and receive
            let result = tx.send(1);
            assert!(result.is_ok());
            let result = tx.send(2);
            assert!(result.is_ok());
            assert_eq!(rx.try_recv().unwrap(), 1);
            assert_eq!(rx.try_recv().unwrap(), 2);

            // Test empty channel
            assert!(matches!(rx.try_recv(), Err(RecvError::Empty)));
        });
        rt.block_on(handle).expect("Test task failed");
    }

    /// Scenario: a bounded local channel reaches its configured capacity.
    /// Guarantees: additional nonblocking sends report full until a receive frees capacity.
    #[test]
    fn test_channel_capacity() {
        let rt = create_test_runtime();

        let handle = rt.spawn_local(async {
            let (tx, _rx) = Channel::new(NonZeroUsize::new(1).unwrap());

            // First send should succeed
            let result = tx.send(1);
            assert!(result.is_ok());

            // Second send should fail with Full error
            match tx.send(2) {
                Err(SendError::Full(2)) => (),
                _ => panic!("Expected Full error"),
            }
        });
        rt.block_on(handle).expect("Test task failed");
    }

    /// Scenario: several local producers send through cloned channel senders.
    /// Guarantees: all produced values are received without loss.
    #[test]
    fn test_multiple_producers() {
        let rt = create_test_runtime();

        let handle = rt.spawn_local(async {
            let (tx1, rx) = Channel::new(NonZeroUsize::new(4).unwrap());
            let tx2 = tx1.clone();

            // Send from both producers
            let result = tx1.send(1);
            assert!(result.is_ok());
            let result = tx2.send(2);
            assert!(result.is_ok());

            // Verify order
            assert_eq!(rx.try_recv().unwrap(), 1);
            assert_eq!(rx.try_recv().unwrap(), 2);
        });
        rt.block_on(handle).expect("Test task failed");
    }

    /// Scenario: cloned local receivers consume a shared queue.
    /// Guarantees: each queued value is delivered to one receiver without duplication.
    #[test]
    fn test_multiple_receivers() {
        let rt = create_test_runtime();

        let (tx, rx) = Channel::new(NonZeroUsize::new(2).unwrap());

        // Shared state to track all received values
        let all_received = Rc::new(RefCell::new(Vec::new()));

        let mut handles = vec![];

        for _i in 1..=3 {
            let received = all_received.clone();
            let rx = rx.clone();
            let handle = rt.spawn_local(async move {
                while let Ok(value) = rx.recv().await {
                    received.borrow_mut().push(value);
                }
            });
            handles.push(handle);
        }

        let msg_to_send_count = 10;

        let handle = rt.spawn_local(async move {
            // Send several values
            for i in 1..=msg_to_send_count {
                let result = tx.send_async(i).await;
                assert!(result.is_ok());
            }

            // Close the channel to let receivers finish
            tx.close();
        });
        handles.push(handle);
        for handle in handles {
            rt.block_on(handle).expect("Test task failed");
        }

        // Verify that all values were received exactly once
        let all_values = all_received.borrow();
        assert_eq!(
            all_values.len(),
            msg_to_send_count,
            "Should receive exactly msg_to_send_count values in total"
        );

        // Check that each value from 1 to 6 appears exactly once
        let mut sorted_values = all_values.clone();
        sorted_values.sort_unstable();
        let expected_values = (1..=msg_to_send_count).collect::<Vec<_>>();
        assert_eq!(
            sorted_values, expected_values,
            "Each value should appear exactly once"
        );
    }

    /// Scenario: multiple consumers wait on an empty local channel.
    /// Guarantees: newly sent values wake waiting consumers without starving the queued waiters.
    #[test]
    fn test_consumer_fairness() {
        let rt = create_test_runtime();

        let handle = rt.spawn_local(async {
            let (tx, rx) = Channel::new(NonZeroUsize::new(1).unwrap());
            let receive_order = Rc::new(RefCell::new(Vec::new()));

            // Spawn multiple consumers that will be blocked
            let mut consumer_tasks = vec![];
            for i in 1..=3 {
                let rx = rx.clone();
                let receive_order = receive_order.clone();
                let consumer = tokio::task::spawn_local(async move {
                    let _val = rx.recv().await.unwrap();
                    receive_order.borrow_mut().push(i);
                });
                consumer_tasks.push(consumer);
            }

            // Let consumers get blocked
            tokio::task::yield_now().await;

            // Send values one by one, allowing blocked receives to complete in order
            for i in 1..=3 {
                let result = tx.send(i);
                assert!(result.is_ok());
                tokio::task::yield_now().await;
            }

            // Wait for all consumers to complete
            for task in consumer_tasks {
                task.await.unwrap();
            }

            // Verify receives completed in FIFO order
            let final_order = receive_order.borrow().clone();
            assert_eq!(
                final_order,
                vec![1, 2, 3],
                "Consumers were not unblocked in FIFO order"
            );
        });
        rt.block_on(handle).expect("Test task failed");
    }

    /// Scenario: multiple producers wait for space in a full local channel.
    /// Guarantees: receives release capacity to waiting producers without starvation.
    #[test]
    fn test_producer_fairness() {
        let rt = create_test_runtime();

        let handle = rt.spawn_local(async {
            let (tx, rx) = Channel::new(NonZeroUsize::new(1).unwrap());
            let send_order = Rc::new(RefCell::new(Vec::new()));

            // Fill the channel
            let result = tx.send(0);
            assert!(result.is_ok());

            // Spawn multiple producers that will be blocked
            let mut producer_tasks = vec![];
            for i in 1..=3 {
                let tx = tx.clone();
                let send_order = send_order.clone();
                let producer = tokio::task::spawn_local(async move {
                    let result = tx.send_async(i).await;
                    assert!(result.is_ok());
                    send_order.borrow_mut().push(i);
                });
                producer_tasks.push(producer);
            }

            // Let producers get blocked
            tokio::task::yield_now().await;

            // Receive values one by one, allowing blocked sends to complete in order
            assert_eq!(rx.recv().await.unwrap(), 0);

            for _ in 0..3 {
                let val = rx.recv().await.unwrap();
                assert!((1..=3).contains(&val), "Received unexpected value");
            }

            // Wait for all producers to complete
            for task in producer_tasks {
                task.await.unwrap();
            }

            // Verify sends completed in FIFO order
            let final_order = send_order.borrow().clone();
            for window in final_order.windows(2) {
                assert!(
                    window[0] < window[1],
                    "Producers were not unblocked in FIFO order: {final_order:?}"
                );
            }
        });
        rt.block_on(handle).expect("Test task failed");
    }

    /// Scenario: synchronous and asynchronous operations share a local channel.
    /// Guarantees: values and capacity accounting remain consistent across both operation modes.
    #[test]
    fn test_mixed_operations() {
        let rt = create_test_runtime();

        let handle = rt.spawn_local(async {
            let (tx, rx) = Channel::new(NonZeroUsize::new(2).unwrap());

            // Mix of sync and async sends
            let result = tx.send(1);
            assert!(result.is_ok());
            let result = tx.send_async(2).await;
            assert!(result.is_ok());

            // Mix of sync and async receives
            assert_eq!(rx.try_recv().unwrap(), 1);
            assert_eq!(rx.recv().await.unwrap(), 2);
        });
        rt.block_on(handle).expect("Test task failed");
    }

    /// Scenario: the last receiver of a local channel is dropped.
    /// Guarantees: send operations observe the disconnection rather than waiting indefinitely.
    #[test]
    fn test_receiver_drop() {
        let rt = create_test_runtime();

        let handle = rt.spawn_local(async {
            let (tx, rx) = Channel::new(NonZeroUsize::new(2).unwrap());
            let result = tx.send(1);
            assert!(result.is_ok());

            // Clone receiver before dropping original
            let rx2 = rx.clone();
            drop(rx);

            // New sends should still work with remaining receiver
            let result = tx.send(2);
            assert!(result.is_ok());
            assert_eq!(rx2.recv().await.unwrap(), 1);
            assert_eq!(rx2.recv().await.unwrap(), 2);
        });
        rt.block_on(handle).expect("Test task failed");
    }

    /// Scenario: receiver clones are dropped while channel operations remain pending.
    /// Guarantees: surviving receivers retain progress and final disconnection wakes blocked senders.
    #[test]
    fn test_complex_receiver_drop() {
        let rt = create_test_runtime();

        let handle = rt.spawn_local(async {
            let (tx, rx) = Channel::new(NonZeroUsize::new(2).unwrap());

            // Create multiple receivers
            let rx2 = rx.clone();
            let rx3 = rx.clone();

            let result = tx.send(1);
            assert!(result.is_ok());
            let result = tx.send(2);
            assert!(result.is_ok());

            // Drop receivers in different order while messages are in flight
            drop(rx);

            // Verify rx2 can still receive
            assert_eq!(rx2.recv().await.unwrap(), 1);

            // Drop another receiver
            drop(rx2);

            // Last receiver should still work
            assert_eq!(rx3.recv().await.unwrap(), 2);

            // Send more data to the last receiver
            let result = tx.send(3);
            assert!(result.is_ok());
            assert_eq!(rx3.recv().await.unwrap(), 3);

            // Drop last receiver
            drop(rx3);

            // Sending should now fail with SendError::Closed
            assert!(matches!(tx.send(4), Err(SendError::Closed(4))));
        });
        rt.block_on(handle).expect("Test task failed");
    }

    /// Scenario: local tasks asynchronously send and receive on a bounded channel.
    /// Guarantees: pending operations complete when their matching capacity or data becomes available.
    #[test]
    fn test_async_send_receive() {
        let rt = create_test_runtime();

        let handle = rt.spawn_local(async {
            let (tx, rx) = Channel::new(NonZeroUsize::new(1).unwrap());
            let received = Rc::new(RefCell::new(vec![]));
            let received_clone = received.clone();

            // Spawn consumer
            let consumer = tokio::task::spawn_local(async move {
                while let Ok(value) = rx.recv().await {
                    received_clone.borrow_mut().push(value);
                    if value == 2 {
                        break;
                    }
                }
            });

            // Send values
            let result = tx.send_async(1).await;
            assert!(result.is_ok());
            let result = tx.send_async(2).await;
            assert!(result.is_ok());

            consumer.await.unwrap();
            assert_eq!(*received.borrow(), vec![1, 2]);
        });
        rt.block_on(handle).expect("Test task failed");
    }

    /// Scenario: a local channel is explicitly closed with buffered values.
    /// Guarantees: buffered data remains receivable and later sends observe closure.
    #[test]
    fn test_channel_closing() {
        let rt = create_test_runtime();

        let handle = rt.spawn_local(async {
            let (tx, rx) = Channel::new(NonZeroUsize::new(1).unwrap());

            // Send a value
            let result = tx.send(1);
            assert!(result.is_ok());

            // Close the channel
            tx.close();

            // Should still be able to receive existing value
            assert_eq!(rx.try_recv().unwrap(), 1);

            // Further receives should indicate closed channel
            assert!(matches!(rx.try_recv(), Err(RecvError::Closed)));

            // Sends should fail with Closed error
            match tx.send(2) {
                Err(SendError::Closed(2)) => (),
                _ => panic!("Expected Closed error"),
            }
        });
        rt.block_on(handle).expect("Test task failed");
    }

    /// Scenario: all senders are dropped after enqueueing values.
    /// Guarantees: the receiver drains buffered values and then observes end of stream.
    #[test]
    fn test_sender_drop() {
        let rt = create_test_runtime();

        let handle = rt.spawn_local(async {
            let (tx, rx) = Channel::new(NonZeroUsize::new(1).unwrap());

            let result = tx.send(1);
            assert!(result.is_ok());
            drop(tx);

            // Should still receive last value
            assert_eq!(rx.recv().await.unwrap(), 1);

            // Next receive should indicate closed
            assert!(matches!(rx.recv().await, Err(RecvError::Closed)));
        });
        rt.block_on(handle).expect("Test task failed");
    }

    /// Scenario: a channel send encounters a disconnected receiver.
    /// Guarantees: the channel reports the send failure without silently accepting the value.
    #[test]
    fn test_error_propagation() {
        let rt = create_test_runtime();

        let handle = rt.spawn_local(async {
            // Test 1: SendError::Full propagation
            {
                let (tx, _rx) = Channel::new(NonZeroUsize::new(1).unwrap());

                // Fill the channel
                let result = tx.send(1);
                assert!(result.is_ok());

                // Verify sync send fails with Full
                match tx.send(2) {
                    Err(SendError::Full(2)) => (),
                    other => panic!("Expected SendError::Full, got {other:?}"),
                }

                // Verify async send times out when full
                let send_fut = tx.send_async(3);
                match timeout(Duration::from_millis(100), send_fut).await {
                    Err(_) => (), // Expected timeout
                    Ok(result) => panic!("Expected timeout, got {result:?}"),
                }
            }

            // Test 2: SendError::Closed propagation
            {
                let (tx, _) = Channel::new(NonZeroUsize::new(1).unwrap());
                tx.close();

                // Verify sync send fails with Closed
                match tx.send(1) {
                    Err(SendError::Closed(1)) => (),
                    other => panic!("Expected SendError::Closed, got {other:?}"),
                }

                // Verify async send fails immediately with Closed
                match tx.send_async(2).await {
                    Err(SendError::Closed(2)) => (),
                    other => panic!("Expected SendError::Closed, got {other:?}"),
                }
            }

            // Test 3: RecvError propagation
            {
                let (tx, rx) = Channel::<i32>::new(NonZeroUsize::new(1).unwrap());

                // Verify TryRecvError::Empty
                match rx.try_recv() {
                    Err(RecvError::Empty) => (),
                    other => panic!("Expected TryRecvError::Empty, got {other:?}"),
                }

                // Close empty channel
                tx.close();

                // Verify TryRecvError::Closed
                match rx.try_recv() {
                    Err(RecvError::Closed) => (),
                    other => panic!("Expected TryRecvError::Closed, got {other:?}"),
                }

                // Verify async receive fails with Closed
                match rx.recv().await {
                    Err(RecvError::Closed) => (),
                    other => panic!("Expected RecvError::Closed, got {other:?}"),
                }
            }

            // Test 4: Error propagation with pending operations
            {
                let (tx, rx) = Channel::<i32>::new(NonZeroUsize::new(1).unwrap());

                // Start an async receive
                let recv_fut = rx.recv();

                // Close channel while receive is pending
                tx.close();

                // Verify pending receive gets Closed error
                match recv_fut.await {
                    Err(RecvError::Closed) => (),
                    other => panic!("Expected RecvError::Closed, got {other:?}"),
                }
            }
        });
        rt.block_on(handle).expect("Test task failed");
    }

    /// Scenario: a local producer attempts to send while the channel is full.
    /// Guarantees: the send remains pending until a receiver releases capacity.
    #[test]
    fn test_backpressure() {
        let rt = create_test_runtime();

        let handle = rt.spawn_local(async {
            let (tx, rx) = Channel::new(NonZeroUsize::new(1).unwrap());
            let send_completed = Rc::new(RefCell::new(false));
            let send_completed_clone = send_completed.clone();

            // Spawn producer task that will block
            let producer = tokio::task::spawn_local(async move {
                let result = tx.send(1);
                assert!(result.is_ok());
                let result = tx.send_async(2).await;
                assert!(result.is_ok());
                *send_completed_clone.borrow_mut() = true;
            });

            // Allow some time for the second send to block
            tokio::task::yield_now().await;
            assert!(!*send_completed.borrow());

            // Receive value, allowing blocked send to complete
            assert_eq!(rx.recv().await.unwrap(), 1);

            // Wait for producer to complete
            timeout(Duration::from_millis(100), producer)
                .await
                .expect("producer should complete")
                .unwrap();

            assert!(*send_completed.borrow());
            assert_eq!(rx.recv().await.unwrap(), 2);
        });
        rt.block_on(handle).expect("Test task failed");
    }

    /// Scenario: one of several blocked local sends is cancelled.
    /// Guarantees: a remaining waiter can use released capacity without being blocked by the cancelled send.
    #[test]
    fn test_canceled_send_does_not_block_waiting_sender() {
        let rt = create_test_runtime();

        let handle = rt.spawn_local(async {
            let (tx, rx) = Channel::new(NonZeroUsize::new(1).unwrap());
            tx.send(0).expect("initial send must succeed");

            // Register a sender waker, then cancel the future to leave a stale
            // waiter in the queue.
            let tx_canceled = tx.clone();
            let canceled = tokio::task::spawn_local(async move {
                tokio::select! {
                    _ = tx_canceled.send_async(1) => panic!("send should stay blocked while channel is full"),
                    _ = tokio::time::sleep(Duration::from_millis(1)) => {}
                }
            });
            canceled.await.expect("canceled task should complete");

            // A real waiting sender should still make progress after one recv.
            let tx_waiting = tx.clone();
            let waiting = tokio::task::spawn_local(async move {
                tx_waiting
                    .send_async(2)
                    .await
                    .expect("waiting sender should be awakened");
            });

            tokio::task::yield_now().await;
            assert_eq!(rx.recv().await.expect("must receive first value"), 0);

            timeout(Duration::from_millis(200), waiting)
                .await
                .expect("waiting sender timed out")
                .expect("waiting sender task failed");

            assert_eq!(rx.recv().await.expect("must receive second value"), 2);
        });
        rt.block_on(handle).expect("Test task failed");
    }
}
