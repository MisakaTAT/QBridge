//! 按键共享在途任务，取消单个等待者不会取消生产者

use crate::error::ActionError;
use futures_util::future::{self, BoxFuture, FutureExt, Shared};
use std::{
    borrow::Borrow,
    collections::HashMap,
    future::Future,
    hash::Hash,
    ops::Deref,
    sync::{Arc, Mutex, Weak},
};
use tokio::sync::oneshot;
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use tracing::Instrument;

#[derive(Clone, Default)]
pub(super) struct ImageTasks {
    cancel: CancellationToken,
    tracker: TaskTracker,
}

impl ImageTasks {
    pub(super) fn cancel(&self) {
        self.cancel.cancel();
        self.tracker.close();
    }

    pub(super) async fn stop(&self) {
        self.cancel();
        self.tracker.wait().await;
    }

    pub(super) fn spawn(&self, work: impl Future<Output = ()> + Send + 'static) {
        let cancel = self.cancel.clone();
        self.tracker.spawn(
            async move {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {},
                    () = work => {},
                }
            }
            .in_current_span(),
        );
    }
}

type Wait<K, V> = Shared<BoxFuture<'static, Result<Arc<FlightValue<K, V>>, ActionError>>>;
type Entries<K, V> = Mutex<HashMap<K, Entry<K, V>>>;

pub(super) struct Flights<K: Eq + Hash, V>(Arc<Entries<K, V>>);

impl<K: Eq + Hash, V> Clone for Flights<K, V> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<K: Eq + Hash, V> Default for Flights<K, V> {
    fn default() -> Self {
        Self(Arc::new(Mutex::new(HashMap::new())))
    }
}

enum Entry<K: Eq + Hash, V> {
    Running {
        id: Arc<()>,
        wait: Wait<K, V>,
    },
    Ready {
        id: Arc<()>,
        value: Weak<FlightValue<K, V>>,
    },
}

impl<K: Eq + Hash, V> Entry<K, V> {
    fn id(&self) -> &Arc<()> {
        match self {
            Self::Running { id, .. } | Self::Ready { id, .. } => id,
        }
    }
}

pub(super) struct FlightValue<K: Eq + Hash, V> {
    value: V,
    _cleanup: Option<RemoveEntry<K, V>>,
}

impl<K: Eq + Hash, V> Deref for FlightValue<K, V> {
    type Target = V;

    fn deref(&self) -> &V {
        &self.value
    }
}

struct RemoveEntry<K: Eq + Hash, V> {
    entries: Weak<Entries<K, V>>,
    key: K,
    id: Arc<()>,
}

fn lock_entries<K: Eq + Hash, V>(
    entries: &Entries<K, V>,
) -> std::sync::MutexGuard<'_, HashMap<K, Entry<K, V>>> {
    entries
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl<K: Eq + Hash, V> Drop for RemoveEntry<K, V> {
    fn drop(&mut self) {
        if let Some(entries) = self.entries.upgrade() {
            let mut entries = lock_entries(&entries);
            if entries
                .get(&self.key)
                .is_some_and(|entry| Arc::ptr_eq(entry.id(), &self.id))
            {
                entries.remove(&self.key);
            }
        }
    }
}

impl<K, V> Flights<K, V>
where
    K: Clone + Eq + Hash + Send + Sync + 'static,
    V: Send + Sync + 'static,
{
    pub(super) fn existing<Q>(&self, key: &Q) -> Option<Wait<K, V>>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        lock_entries(&self.0).get(key).and_then(Self::wait_for)
    }

    fn wait_for(entry: &Entry<K, V>) -> Option<Wait<K, V>> {
        match entry {
            Entry::Running { wait, .. } => Some(wait.clone()),
            Entry::Ready { value, .. } => {
                Some(future::ready(Ok(value.upgrade()?)).boxed().shared())
            }
        }
    }

    pub(super) async fn run<F, Fut>(
        &self,
        tasks: &ImageTasks,
        operation: &'static str,
        key: K,
        keep_while_used: bool,
        work: F,
    ) -> Result<Arc<FlightValue<K, V>>, ActionError>
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = Result<V, ActionError>> + Send + 'static,
    {
        if tasks.cancel.is_cancelled() {
            return Err(ActionError::ShuttingDown);
        }
        let (wait, producer) = {
            let mut entries = lock_entries(&self.0);
            if let Some(wait) = entries.get(&key).and_then(Self::wait_for) {
                (wait, None)
            } else {
                let id = Arc::new(());
                let (tx, rx) = oneshot::channel();
                let wait = rx
                    .map(|value| value.unwrap_or(Err(ActionError::ShuttingDown)))
                    .boxed()
                    .shared();
                entries.insert(
                    key.clone(),
                    Entry::Running {
                        id: id.clone(),
                        wait: wait.clone(),
                    },
                );
                let guard = RemoveEntry {
                    entries: Arc::downgrade(&self.0),
                    key,
                    id,
                };
                (wait, Some((tx, guard)))
            }
        };
        tracing::debug!(operation, joined = producer.is_none(), "image task");
        if let Some((tx, guard)) = producer {
            tasks.spawn(async move {
                let mut guard = Some(guard);
                let result = work().await.map(|value| {
                    let completed = Arc::new(FlightValue {
                        value,
                        _cleanup: if keep_while_used { guard.take() } else { None },
                    });
                    if let Some(retain) = &completed._cleanup
                        && let Some(entries) = retain.entries.upgrade()
                    {
                        lock_entries(&entries).insert(
                            retain.key.clone(),
                            Entry::Ready {
                                id: retain.id.clone(),
                                value: Arc::downgrade(&completed),
                            },
                        );
                    }
                    completed
                });
                // 先移除未保留的 Running 条目再唤醒等待者，避免立即重试的调用方重新命中旧结果。
                drop(guard);
                let _ = tx.send(result);
            });
        } else {
            // 探测回退可能携带仍打开的响应，加入下载时先把它释放
            drop(work);
        }
        wait.await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cancelling_a_waiter_keeps_the_producer_running_and_releases_the_result() {
        let tasks = ImageTasks::default();
        let flights = Flights::<&str, u8>::default();
        let (started_tx, started_rx) = oneshot::channel();
        let (commit_tx, commit_rx) = oneshot::channel();
        let first = tokio::spawn({
            let flights = flights.clone();
            let tasks = tasks.clone();
            async move {
                flights
                    .run(&tasks, "test", "a", true, || async {
                        started_tx.send(()).unwrap();
                        commit_rx.await.unwrap();
                        Ok(42)
                    })
                    .await
            }
        });
        started_rx.await.unwrap();
        let mut waiter = flights.existing(&"a").unwrap();
        first.abort();
        assert!(first.await.is_err());
        let other = flights
            .run(&tasks, "test", "b", false, || async { Ok(1) })
            .await
            .unwrap();
        assert_eq!(**other, 1);
        assert!(futures_util::poll!(&mut waiter).is_pending());
        commit_tx.send(()).unwrap();
        let result = waiter.await.unwrap();
        assert_eq!(**result, 42);
        assert!(Arc::ptr_eq(
            &result,
            &flights.existing(&"a").unwrap().await.unwrap()
        ));
        drop(result);
        assert!(flights.existing(&"a").is_none());
        tasks.stop().await;
    }
}
