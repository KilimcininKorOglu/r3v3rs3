//! A bounded queue in front of one background writer. The sender never waits, so a slow store holds
//! up neither the server loop nor a request, and the writer keeps the order of the items.

use std::time::Duration;
use tokio::sync::{mpsc, oneshot};

/// The most items that the writer takes from the queue at once.
const MAX_BATCH: usize = 256;

/// How long a stop waits for the writer. It is longer than the 5 seconds that SQLite waits for a
/// locked database.
pub const FLUSH_TIMEOUT: Duration = Duration::from_secs(10);

enum Message<T> {
    Item(T),
    /// Asks the writer to answer after it wrote every item before this message.
    Flush(oneshot::Sender<()>),
}

/// The sender of a queue. The writer ends when the last clone drops.
pub struct WriteQueue<T>(mpsc::Sender<Message<T>>);

impl<T> Clone for WriteQueue<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<T: Send + 'static> WriteQueue<T> {
    /// Starts the writer on the current runtime. `write` gets the items in their order, and the
    /// next batch waits for its end. It reports its own errors.
    pub fn start<W, F>(capacity: usize, mut write: W) -> Self
    where
        W: FnMut(Vec<T>) -> F + Send + 'static,
        F: Future<Output = ()> + Send,
    {
        let (sender, mut receiver) = mpsc::channel(capacity);
        tokio::spawn(async move {
            let mut messages = Vec::with_capacity(MAX_BATCH);
            while receiver.recv_many(&mut messages, MAX_BATCH).await > 0 {
                let mut items = Vec::new();
                let mut waiting = Vec::new();
                for message in messages.drain(..) {
                    match message {
                        Message::Item(item) => items.push(item),
                        Message::Flush(done) => waiting.push(done),
                    }
                }
                if !items.is_empty() {
                    write(items).await;
                }
                for done in waiting {
                    // The caller stopped waiting.
                    let _ = done.send(());
                }
            }
        });
        Self(sender)
    }

    /// Queues an item. Returns `false` when the queue is full or its writer ended; the item is then
    /// lost and the caller reports it.
    #[must_use = "a refused item is lost"]
    pub fn push(&self, item: T) -> bool {
        self.0.try_send(Message::Item(item)).is_ok()
    }

    /// Waits until every item queued before this call is written, for at most `limit`. Returns
    /// `false` when the writer did not get that far.
    pub async fn flush(&self, limit: Duration) -> bool {
        let (done, written) = oneshot::channel();
        let flushed =
            async { self.0.send(Message::Flush(done)).await.is_ok() && written.await.is_ok() };
        tokio::time::timeout(limit, flushed).await.unwrap_or(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tokio::sync::Semaphore;

    /// A queue whose writer waits for one permit of the semaphore before each batch.
    fn gated(capacity: usize) -> (WriteQueue<u32>, Arc<Semaphore>, Arc<Mutex<Vec<u32>>>) {
        let gate = Arc::new(Semaphore::new(0));
        let written = Arc::new(Mutex::new(Vec::new()));
        let (open, store) = (gate.clone(), written.clone());
        let queue = WriteQueue::start(capacity, move |items| {
            let (open, store) = (open.clone(), store.clone());
            async move {
                open.acquire().await.unwrap().forget();
                store.lock().unwrap().extend(items);
            }
        });
        (queue, gate, written)
    }

    /// A slow store must not let the queue grow without an end, and must not hold up the sender.
    /// The items that the queue took are all written, in their order.
    #[tokio::test]
    async fn a_full_queue_refuses_items_and_keeps_the_others_in_order() {
        let (queue, gate, written) = gated(4);
        assert!(queue.push(0));
        // The writer takes the first item and waits at the gate.
        while queue.0.capacity() < 4 {
            tokio::task::yield_now().await;
        }
        let taken: Vec<bool> = (1..=6).map(|item| queue.push(item)).collect();
        assert_eq!(taken, [true, true, true, true, false, false]);

        gate.add_permits(2);
        assert!(queue.flush(Duration::from_secs(5)).await);
        assert_eq!(*written.lock().unwrap(), [0, 1, 2, 3, 4]);
    }

    /// A stop must not wait without an end for a store that never answers.
    #[tokio::test]
    async fn a_flush_ends_at_its_limit() {
        let (queue, _gate, written) = gated(4);
        assert!(queue.push(1));
        assert!(!queue.flush(Duration::from_millis(50)).await);
        assert!(written.lock().unwrap().is_empty());
    }
}
