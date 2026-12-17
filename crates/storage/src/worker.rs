//! Dedicated ordered I/O worker thread so vCPU doorbell handlers never block
//! on host filesystem operations (`PLAN.md` §2).

use std::sync::mpsc::{self, Sender};
use std::thread::JoinHandle;

type Job = Box<dyn FnOnce() + Send + 'static>;

/// An ordered, dedicated background I/O worker thread.
///
/// Dropping `IoWorker` closes the job channel and waits for all previously
/// submitted jobs to complete so buffered guest writes/flushes are never lost
/// on VM shutdown.
pub struct IoWorker {
    tx: Option<Sender<Job>>,
    join: Option<JoinHandle<()>>,
}

impl IoWorker {
    /// Spawn a dedicated I/O worker thread with the given thread name.
    pub fn new(name: impl Into<String>) -> Self {
        let (tx, rx) = mpsc::channel::<Job>();
        let join = std::thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                while let Ok(job) = rx.recv() {
                    job();
                }
            })
            .expect("spawn storage IoWorker thread");
        Self {
            tx: Some(tx),
            join: Some(join),
        }
    }

    /// Enqueue an I/O job to execute asynchronously on the worker thread.
    /// Returns immediately without waiting for the job to run.
    pub fn submit(&self, job: impl FnOnce() + Send + 'static) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(Box::new(job));
        }
    }

    /// Block the caller until all previously submitted jobs have completed.
    pub fn barrier(&self) {
        let (done_tx, done_rx) = mpsc::sync_channel::<()>(1);
        self.submit(move || {
            let _ = done_tx.send(());
        });
        let _ = done_rx.recv();
    }
}

impl Drop for IoWorker {
    fn drop(&mut self) {
        self.tx.take();
        if let Some(j) = self.join.take() {
            // The owner can be dropped from inside one of its own jobs (a job may hold the
            // last reference). Joining our own thread would deadlock; the thread exits by
            // itself once the job returns and the closed channel yields no more work.
            if j.thread().id() != std::thread::current().id() {
                let _ = j.join();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    #[test]
    fn worker_dropped_by_its_own_job_does_not_join_itself() {
        let worker = Arc::new(IoWorker::new("test-self-drop"));
        let inner = Arc::clone(&worker);
        let finished = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&finished);
        worker.submit(move || {
            // Last reference: IoWorker::drop runs on the worker's own thread.
            drop(inner);
            flag.store(true, Ordering::SeqCst);
        });
        drop(worker);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !finished.load(Ordering::SeqCst) {
            assert!(Instant::now() < deadline, "worker deadlocked joining its own thread");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn worker_executes_jobs_in_fifo_order_and_drains_on_drop() {
        let log = Arc::new(Mutex::new(Vec::new()));
        {
            let worker = IoWorker::new("test-io");
            for i in 0..8 {
                let log = Arc::clone(&log);
                worker.submit(move || log.lock().unwrap().push(i));
            }
        }
        assert_eq!(*log.lock().unwrap(), vec![0, 1, 2, 3, 4, 5, 6, 7]);
    }
}
