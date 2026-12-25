//! Worker threads that load covers, the most recently requested first.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread;

use image::RgbImage;

use super::remote::{Cancel, Files, lock};
use crate::covers::{CoverRequest, Covers, Fetch};
use crate::online::CoverLookup;

const WORKERS: usize = 4;
/// Covers that scrolled out of sight are not worth fetching from a server.
const MAX_WAITING: usize = 64;

type OnlineFetch = dyn Fn(&str, &str) -> CoverLookup + Send + Sync;
pub(super) type CoverResult = (Arc<CoverRequest>, Option<RgbImage>);

pub(super) struct CoverPool {
    pub covers: Covers,
    pub files: Files,
    pub online: AtomicBool,
    fetch: Box<OnlineFetch>,
    cancel: Arc<Cancel>,
    queue: Mutex<Queue>,
    work: Condvar,
}

#[derive(Default)]
struct Queue {
    /// The next one is the last.
    waiting: Vec<Arc<CoverRequest>>,
    /// Not in the files. The lookup is slow, so it has its own thread and does not hold up the covers in the files.
    online: Vec<Arc<CoverRequest>>,
    /// These and the ones in `online` are not taken twice.
    loading: Vec<Arc<CoverRequest>>,
}

impl CoverPool {
    pub fn start(
        covers: Covers,
        files: Files,
        online: bool,
        fetch: Box<OnlineFetch>,
        cancel: Arc<Cancel>,
        report: impl Fn(CoverResult) + Clone + Send + 'static,
    ) -> Arc<Self> {
        let pool = Arc::new(Self {
            covers,
            files,
            online: online.into(),
            fetch,
            cancel,
            queue: Mutex::default(),
            work: Condvar::new(),
        });
        for _ in 0..WORKERS {
            let (pool, report) = (pool.clone(), report.clone());
            thread::spawn(move || pool.work(&report));
        }
        let online = pool.clone();
        thread::spawn(move || online.work_online(&report));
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
        self.work.notify_all(); // the online thread waits here too
    }

    pub fn stop(&self) {
        self.cancel.cancel();
        let mut queue = lock(&self.queue);
        queue.waiting.clear();
        queue.online.clear();
        drop(queue);
        self.work.notify_all();
    }

    fn work(&self, report: &dyn Fn(CoverResult)) {
        while let Some(request) = self.next(|queue| &mut queue.waiting) {
            let image = self.load(&request, false);
            if image.is_none() && self.online.load(Ordering::Relaxed) {
                let mut queue = lock(&self.queue);
                queue.online.push(request);
                if queue.online.len() > MAX_WAITING {
                    let dropped = queue.online.remove(0);
                    queue.loading.retain(|other| *other != dropped);
                }
                drop(queue);
                self.work.notify_all();
            } else {
                self.finish(request, image, report);
            }
        }
    }

    fn work_online(&self, report: &dyn Fn(CoverResult)) {
        while let Some(request) = self.next(|queue| &mut queue.online) {
            let image = self.load(&request, self.online.load(Ordering::Relaxed));
            self.finish(request, image, report);
        }
    }

    fn load(&self, request: &CoverRequest, online: bool) -> Option<RgbImage> {
        let fetch = online.then_some(&*self.fetch as &Fetch);
        // A decoder that panics on a broken picture must not end the worker.
        let load = || self.covers.load(request, fetch, &self.files);
        catch_unwind(AssertUnwindSafe(load)).unwrap_or(None)
    }

    fn finish(
        &self,
        request: Arc<CoverRequest>,
        image: Option<RgbImage>,
        report: &dyn Fn(CoverResult),
    ) {
        // First, or a new request made on this report would be dropped.
        lock(&self.queue).loading.retain(|other| *other != request);
        report((request, image));
    }

    fn next(
        &self,
        pick: fn(&mut Queue) -> &mut Vec<Arc<CoverRequest>>,
    ) -> Option<Arc<CoverRequest>> {
        let mut queue = lock(&self.queue);
        loop {
            if self.cancel.is_cancelled() {
                return None;
            }
            if let Some(request) = pick(&mut queue).pop() {
                if !queue.loading.contains(&request) {
                    queue.loading.push(request.clone());
                }
                return Some(request);
            }
            let waited = self.work.wait(queue);
            queue = waited.unwrap_or_else(PoisonError::into_inner);
        }
    }
}
