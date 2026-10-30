//! Bounded chunk workers. The calling thread exclusively owns the reader;
//! workers receive owned pixel buffers and never change reader state.
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Mutex};

type Work = Box<dyn FnOnce() + Send>;

pub(super) struct ChunkExecutor {
    sender: mpsc::SyncSender<Work>,
}

impl ChunkExecutor {
    pub(super) fn submit(&self, work: impl FnOnce() + Send + 'static) -> anyhow::Result<()> {
        self.sender
            .send(Box::new(work))
            .map_err(|_| anyhow::anyhow!("chunk workers disconnected"))
    }
}

/// The worker budget includes the caller performing stateful source reads.
/// Keeping this pool separate from the batch scheduling pool avoids a nested
/// Rayon deadlock when several producers are blocked by bounded queues.
pub(super) fn with_chunk_workers<T>(
    workers: usize,
    run: impl FnOnce(Option<&ChunkExecutor>) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    if workers <= 1 {
        return run(None);
    }
    let (sender, receiver) = mpsc::sync_channel::<Work>(workers.saturating_mul(2));
    let receiver = Mutex::new(receiver);
    let worker_panicked = AtomicBool::new(false);
    let result = std::thread::scope(|scope| {
        for _ in 1..workers {
            let receiver = &receiver;
            let worker_panicked = &worker_panicked;
            scope.spawn(move || loop {
                // Release the receive lock before performing any chunk work.
                let work = receiver.lock().unwrap_or_else(|e| e.into_inner()).recv();
                match work {
                    Ok(work) => {
                        // Never strand a bounded-queue producer if a task
                        // panics before sending its normal completion result.
                        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)).is_err() {
                            worker_panicked.store(true, Ordering::SeqCst);
                        }
                    }
                    Err(_) => break,
                }
            });
        }
        let executor = ChunkExecutor { sender };
        let result = run(Some(&executor));
        // Also close the queue on producer errors. Scoped workers drain the
        // bounded backlog and finish before source/output state can be dropped.
        drop(executor);
        result
    });
    if result.is_ok() && worker_panicked.load(Ordering::SeqCst) {
        anyhow::bail!("chunk worker panicked");
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier};

    #[test]
    fn one_dataset_can_process_detached_chunks_concurrently() {
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let rendezvous = Arc::new(Barrier::new(3));
        with_chunk_workers(4, |executor| {
            for _ in 0..3 {
                let (active, peak, rendezvous) = (active.clone(), peak.clone(), rendezvous.clone());
                executor.unwrap().submit(move || {
                    let n = active.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(n, Ordering::SeqCst);
                    rendezvous.wait();
                    active.fetch_sub(1, Ordering::SeqCst);
                })?;
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(peak.load(Ordering::SeqCst), 3);
        assert_eq!(active.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn worker_panic_does_not_strand_a_bounded_queue_producer() {
        let done = Arc::new(AtomicUsize::new(0));
        let result = with_chunk_workers(2, |executor| {
            executor
                .unwrap()
                .submit(|| panic!("injected chunk panic"))?;
            for _ in 0..8 {
                let done = done.clone();
                executor.unwrap().submit(move || {
                    done.fetch_add(1, Ordering::SeqCst);
                })?;
            }
            Ok(())
        });
        assert!(result.unwrap_err().to_string().contains("worker panicked"));
        assert_eq!(done.load(Ordering::SeqCst), 8);
    }

    #[test]
    fn producer_failure_closes_queue_and_joins_workers() {
        let done = Arc::new(AtomicUsize::new(0));
        let result = with_chunk_workers::<()>(3, |executor| {
            for _ in 0..8 {
                let done = done.clone();
                executor.unwrap().submit(move || {
                    done.fetch_add(1, Ordering::SeqCst);
                })?;
            }
            anyhow::bail!("injected reader failure")
        });
        assert!(result.unwrap_err().to_string().contains("reader failure"));
        assert_eq!(done.load(Ordering::SeqCst), 8);
    }
}
