use anyhow::{Result, ensure};
use dashmap::{DashMap, mapref::entry::Entry};
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::watch;

/// One ledger per lane session. Cache both success and failure to prevent
/// ambiguous socket write errors from becoming duplicate input on replay.
/// Exhaustion rejects *new* IDs. Eviction would permit old retries to execute.
pub struct IdempotencyLedger<T> {
    entries: DashMap<String, watch::Receiver<Option<T>>>,
    used: AtomicUsize,
    capacity: usize,
}

impl<T: Clone + Send + Sync + 'static> IdempotencyLedger<T> {
    pub fn new(capacity: usize) -> Self {
        Self {
            entries: DashMap::new(),
            used: AtomicUsize::new(0),
            capacity,
        }
    }

    pub fn len(&self) -> usize {
        self.used.load(Ordering::Relaxed)
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Race for ownership synchronously. No shard is held across await.
    /// An independent producer completes even if its first subscriber disconnects.
    pub async fn execute<F, Fut>(&self, id: &str, operation: F) -> Result<T>
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = T> + Send + 'static,
    {
        ensure!(!id.is_empty() && id.len() <= 1024, "invalid command ID");
        // Replays take only a shared shard guard and do not allocate a key.
        let hit = self.entries.get(id).map(|slot| slot.value().clone());
        let mut receiver = if let Some(existing) = hit {
            existing
        } else {
            match self.entries.entry(id.to_owned()) {
                Entry::Occupied(hit) => hit.get().clone(),
                Entry::Vacant(miss) => {
                    let mut used = self.used.load(Ordering::Relaxed);
                    loop {
                        ensure!(used < self.capacity, "lane command capacity exhausted");
                        match self.used.compare_exchange_weak(
                            used,
                            used + 1,
                            Ordering::Relaxed,
                            Ordering::Relaxed,
                        ) {
                            Ok(_) => break,
                            Err(current) => used = current,
                        }
                    }
                    let (sender, receiver) = watch::channel(None);
                    miss.insert(receiver.clone());
                    tokio::spawn(async move {
                        sender.send_replace(Some(operation().await));
                    });
                    receiver
                }
            }
        };
        let result = receiver.wait_for(Option::is_some).await?;
        Ok(result.as_ref().expect("completion was signaled").clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tokio::sync::{Barrier, oneshot};
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn subscribers_share_execution_and_replay_after_saturation() {
        let ledger = Arc::new(IdempotencyLedger::new(1));
        let starts = Arc::new(Barrier::new(256));
        let mut tasks = tokio::task::JoinSet::new();
        for i in 0..256 {
            let ledger = ledger.clone();
            let starts = starts.clone();
            tasks.spawn(async move {
                starts.wait().await;
                ledger
                    .execute("once", move || async move {
                        tokio::task::yield_now().await;
                        i
                    })
                    .await
                    .unwrap()
            });
        }
        let value = tasks.join_next().await.unwrap().unwrap();
        while let Some(result) = tasks.join_next().await {
            assert_eq!(result.unwrap(), value)
        }
        assert!(ledger.execute("another", || async { 1 }).await.is_err());
        assert_eq!(ledger.len(), 1);
        assert_eq!(
            ledger.execute("once", || async { panic!() }).await.unwrap(),
            value
        );
    }
    #[tokio::test]
    async fn cancellation_does_not_orphan_or_replay() {
        let ledger = Arc::new(IdempotencyLedger::new(4));
        let (start, started) = oneshot::channel();
        let (release, wait) = oneshot::channel();
        let l = ledger.clone();
        let task = tokio::spawn(async move {
            l.execute("x", || async move {
                start.send(()).unwrap();
                wait.await.unwrap();
                42
            })
            .await
        });
        started.await.unwrap();
        task.abort();
        release.send(()).unwrap();
        assert_eq!(ledger.execute("x", || async { 1 }).await.unwrap(), 42);
    }
}
