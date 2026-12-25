//! Worker threads that load covers, the most recently requested first.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread;

use image::RgbImage;

use super::remote::{Cancel, Files, lock};
use crate::covers::{CoverRequest, Covers};

const WORKERS: usize = 4;
/// Covers that scrolled out of sight are not worth fetching from a server.
const MAX_WAITING: usize = 64;

pub(super) type CoverResult = (Arc<CoverRequest>, Option<RgbImage>);

pub(super) struct CoverPool {
    pub covers: Covers,
    pub files: Files,
    pub online: AtomicBool,
    cancel: Arc<Cancel>,
    queue: Mutex<Queue>,
    work: Condvar,
}

#[derive(Default)]
struct Queue {
    /// The next one is the last.
    waiting: Vec<Arc<CoverRequest>>,
    loading: Vec<Arc<CoverRequest>>,
}

impl CoverPool {
    pub fn start(
        covers: Covers,
        files: Files,
        online: bool,
        cancel: Arc<Cancel>,
        report: impl Fn(CoverResult) + Clone + Send + 'static,
    ) -> Arc<Self> {
        let pool = Arc::new(Self {
            covers,
            files,
            online: online.into(),
            cancel,
            queue: Mutex::default(),
            work: Condvar::new(),
        });
        for _ in 0..WORKERS {
            let (pool, report) = (pool.clone(), report.clone());
            thread::spawn(move || pool.work(&report));
        }
        pool
    }

    pub fn request(&self, request: &Arc<CoverRequest>) {
        let mut queue = lock(&self.queue);
        if queue.loading.contains(request) {
            return;
        }
        queue.waiting.retain(|waiting| waiting != request);
        queue.waiting.push(request.clone());
        if queue.waiting.len() > MAX_WAITING {
            queue.waiting.remove(0);
        }
        self.work.notify_one();
    }

    pub fn stop(&self) {
        self.cancel.cancel();
        lock(&self.queue).waiting.clear();
        self.work.notify_all();
    }

    fn work(&self, report: &dyn Fn(CoverResult)) {
        while let Some(request) = self.next() {
            let online = self.online.load(Ordering::Relaxed);
            // A decoder that panics on a broken picture must not end the worker.
            let load = || self.covers.load(&request, online, &self.files);
            let image = catch_unwind(AssertUnwindSafe(load)).unwrap_or(None);
            // First, or a new request made on this report would be dropped.
            lock(&self.queue).loading.retain(|other| *other != request);
            report((request, image));
        }
    }

    fn next(&self) -> Option<Arc<CoverRequest>> {
        let mut queue = lock(&self.queue);
        loop {
            if self.cancel.is_cancelled() {
                return None;
            }
            if let Some(request) = queue.waiting.pop() {
                queue.loading.push(request.clone());
                return Some(request);
            }
            let waited = self.work.wait(queue);
            queue = waited.unwrap_or_else(PoisonError::into_inner);
        }
    }
}
