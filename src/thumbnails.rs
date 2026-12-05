use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use gtk::gdk;
use gtk::gdk_pixbuf::{InterpType, Pixbuf};
use gtk::glib;
use gtk::prelude::*;

const WORKERS: usize = 2;
const QUEUE_CAPACITY: usize = 512;
const RESULT_BATCH: usize = 32;
const CACHE_BYTES: usize = 64 * 1024 * 1024;
const CACHE_ENTRIES: usize = 512;
const MAX_ENCODED_BYTES: u64 = 32 * 1024 * 1024;
const POLL_INTERVAL: Duration = Duration::from_millis(40);

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct ThumbKey {
    pub filename: String,
    pub size: i32,
    pub decode_max: i32,
    pub modified: i64,
    pub modified_usec: i64,
    pub file_size: i64,
}

pub struct ThumbJob {
    pub key: ThumbKey,
    pub source: PathBuf,
    pub thumbnail: Option<PathBuf>,
    pub thumbnail_valid: bool,
    pub decode_max: i32,
    pub cache: bool,
}

pub struct ThumbData {
    pub width: i32,
    pub height: i32,
    pub stride: i32,
    pub channels: i32,
    pub pixels: glib::Bytes,
}

pub struct ThumbResult {
    pub key: ThumbKey,
    pub data: Option<ThumbData>,
    pub cache: bool,
}

pub type ThumbCallback = Rc<dyn Fn(&ThumbKey, &gdk::Texture)>;
type Callback = ThumbCallback;

struct ThumbQueue {
    jobs: Mutex<VecDeque<ThumbJob>>,
    ready: Condvar,
    closed: AtomicBool,
}

impl ThumbQueue {
    fn new() -> Self {
        Self {
            jobs: Mutex::new(VecDeque::new()),
            ready: Condvar::new(),
            closed: AtomicBool::new(false),
        }
    }

    fn push(&self, job: ThumbJob) -> bool {
        let mut jobs = self.jobs.lock().unwrap_or_else(|err| err.into_inner());
        if self.closed.load(Ordering::Relaxed) || jobs.len() >= QUEUE_CAPACITY {
            return false;
        }
        jobs.push_back(job);
        self.ready.notify_one();
        true
    }

    fn pop(&self) -> Option<ThumbJob> {
        let mut jobs = self.jobs.lock().unwrap_or_else(|err| err.into_inner());
        loop {
            if let Some(job) = jobs.pop_front() {
                return Some(job);
            }
            if self.closed.load(Ordering::Relaxed) {
                return None;
            }
            jobs = self.ready.wait(jobs).unwrap_or_else(|err| err.into_inner());
        }
    }

    fn close(&self) {
        self.closed.store(true, Ordering::Relaxed);
        self.ready.notify_all();
    }
}

struct CacheEntry {
    texture: Option<gdk::Texture>,
    bytes: usize,
}

pub struct ThumbnailService {
    inner: Rc<Inner>,
}

struct Inner {
    jobs: Arc<ThumbQueue>,
    results: RefCell<Option<Receiver<ThumbResult>>>,
    callbacks: RefCell<HashMap<ThumbKey, Vec<Callback>>>,
    cache: RefCell<HashMap<ThumbKey, CacheEntry>>,
    lru: RefCell<VecDeque<ThumbKey>>,
    loading: RefCell<HashSet<ThumbKey>>,
    cache_bytes: Cell<usize>,
    poll: RefCell<Option<glib::SourceId>>,
    workers: RefCell<Vec<std::thread::JoinHandle<()>>>,
}

impl ThumbnailService {
    pub fn new() -> Rc<Self> {
        let jobs = Arc::new(ThumbQueue::new());
        let (result_tx, result_rx) = mpsc::channel::<ThumbResult>();
        let mut workers = Vec::new();
        for index in 0..WORKERS {
            let queue = Arc::clone(&jobs);
            let tx = result_tx.clone();
            let spawned = std::thread::Builder::new()
                .name(format!("hypr-desk-thumbnails-{index}"))
                .spawn(move || worker_loop(queue, tx));
            match spawned {
                Ok(handle) => workers.push(handle),
                Err(err) => eprintln!("hypr-desk: cannot spawn thumbnail worker: {err}"),
            }
        }
        let inner = Rc::new(Inner {
            jobs,
            results: RefCell::new(Some(result_rx)),
            callbacks: RefCell::new(HashMap::new()),
            cache: RefCell::new(HashMap::new()),
            lru: RefCell::new(VecDeque::new()),
            loading: RefCell::new(HashSet::new()),
            cache_bytes: Cell::new(0),
            poll: RefCell::new(None),
            workers: RefCell::new(workers),
        });
        Rc::new(Self { inner })
    }

    pub fn request(&self, job: ThumbJob, callback: Callback) {
        self.inner.request(job, callback);
    }
}

impl Drop for ThumbnailService {
    fn drop(&mut self) {
        self.inner.shutdown();
    }
}

impl Inner {
    fn request(self: &Rc<Self>, job: ThumbJob, callback: Callback) {
        let key = job.key.clone();
        if let Some(entry) = self.cache.borrow().get(&key) {
            self.touch(&key);
            if let Some(texture) = &entry.texture {
                callback(&key, texture);
            }
            return;
        }
        if self.loading.borrow().contains(&key) {
            self.add_callback(&key, &callback);
            return;
        }
        if !self.jobs.push(job) {
            return;
        }
        self.loading.borrow_mut().insert(key.clone());
        self.add_callback(&key, &callback);
        self.ensure_poll();
    }

    fn add_callback(&self, key: &ThumbKey, callback: &Callback) {
        // Keep the callback alive until the result arrives. The callback itself
        // only holds a Weak reference to the view, so this is not a cycle.
        self.callbacks
            .borrow_mut()
            .entry(key.clone())
            .or_default()
            .push(Rc::clone(callback));
    }

    fn ensure_poll(self: &Rc<Self>) {
        if self.poll.borrow().is_some() {
            return;
        }
        let weak = Rc::downgrade(self);
        let id = glib::timeout_add_local_once(POLL_INTERVAL, move || {
            let Some(inner) = weak.upgrade() else {
                return;
            };
            *inner.poll.borrow_mut() = None;
            inner.poll();
            if inner.has_work() {
                inner.ensure_poll();
            }
        });
        *self.poll.borrow_mut() = Some(id);
    }

    fn has_work(&self) -> bool {
        !self.loading.borrow().is_empty() || !self.callbacks.borrow().is_empty()
    }

    fn poll(&self) {
        let mut results = Vec::new();
        {
            let results_ref = self.results.borrow();
            if let Some(receiver) = results_ref.as_ref() {
                while results.len() < RESULT_BATCH {
                    match receiver.try_recv() {
                        Ok(result) => results.push(result),
                        Err(_) => break,
                    }
                }
            }
        }

        for result in results {
            self.loading.borrow_mut().remove(&result.key);
            let (texture, bytes) = match result.data {
                Some(data) => {
                    let bytes = (data.width.max(0) as usize)
                        .saturating_mul(data.height.max(0) as usize)
                        .saturating_mul(data.channels.max(0) as usize);
                    (Some(to_texture(data)), bytes)
                }
                None => (None, 0),
            };
            let callbacks = self.callbacks.borrow_mut().remove(&result.key);
            if let Some(texture) = texture {
                if result.cache {
                    self.cache.borrow_mut().insert(
                        result.key.clone(),
                        CacheEntry {
                            texture: Some(texture.clone()),
                            bytes,
                        },
                    );
                    self.cache_bytes
                        .set(self.cache_bytes.get().saturating_add(bytes));
                    self.touch(&result.key);
                    self.trim_cache();
                }
                if let Some(callbacks) = callbacks {
                    for callback in callbacks {
                        callback(&result.key, &texture);
                    }
                }
            }
        }
    }

    fn touch(&self, key: &ThumbKey) {
        let mut lru = self.lru.borrow_mut();
        if let Some(index) = lru.iter().position(|entry| entry == key) {
            lru.remove(index);
        }
        lru.push_back(key.clone());
    }

    fn trim_cache(&self) {
        let mut lru = self.lru.borrow_mut();
        let mut cache = self.cache.borrow_mut();
        while (cache.len() > CACHE_ENTRIES || self.cache_bytes.get() > CACHE_BYTES)
            && let Some(old) = lru.pop_front()
            && let Some(entry) = cache.remove(&old)
        {
            self.cache_bytes
                .set(self.cache_bytes.get().saturating_sub(entry.bytes));
        }
    }

    fn shutdown(&self) {
        if let Some(id) = self.poll.borrow_mut().take() {
            id.remove();
        }
        self.jobs.close();
        let workers: Vec<_> = self.workers.borrow_mut().drain(..).collect();
        for worker in workers {
            let _ = worker.join();
        }
    }
}

fn worker_loop(jobs: Arc<ThumbQueue>, results: Sender<ThumbResult>) {
    while let Some(job) = jobs.pop() {
        let data = load(&job);
        if results
            .send(ThumbResult {
                key: job.key,
                data,
                cache: job.cache,
            })
            .is_err()
        {
            return;
        }
    }
}

fn load(job: &ThumbJob) -> Option<ThumbData> {
    if job.thumbnail_valid
        && let Some(thumbnail) = job.thumbnail.as_ref()
        && let Some(data) = decode(thumbnail, job.key.size, job.decode_max)
    {
        return Some(data);
    }
    decode(&job.source, job.key.size, job.decode_max)
}

fn decode(source: &std::path::Path, size: i32, decode_max: i32) -> Option<ThumbData> {
    let metadata = match std::fs::symlink_metadata(source) {
        Ok(metadata) => metadata,
        Err(err) => {
            eprintln!(
                "hypr-desk: thumbnail metadata failed {}: {err}",
                source.display()
            );
            return None;
        }
    };
    if !metadata.file_type().is_file() || metadata.len() > MAX_ENCODED_BYTES {
        eprintln!(
            "hypr-desk: thumbnail source rejected {} type={:?} len={}",
            source.display(),
            metadata.file_type(),
            metadata.len()
        );
        return None;
    }
    let pixbuf = match Pixbuf::from_file_at_scale(source, decode_max, decode_max, true) {
        Ok(pixbuf) => pixbuf,
        Err(err) => {
            eprintln!(
                "hypr-desk: thumbnail decode failed {}: {err}",
                source.display()
            );
            return None;
        }
    };
    let (width, height) = (pixbuf.width(), pixbuf.height());
    if width <= 0 || height <= 0 {
        return None;
    }

    let scale = (size as f64 / width.max(height) as f64).min(1.0);
    let target_width = ((width as f64) * scale).round().max(1.0) as i32;
    let target_height = ((height as f64) * scale).round().max(1.0) as i32;
    let pixbuf = if target_width != width || target_height != height {
        pixbuf.scale_simple(target_width, target_height, InterpType::Bilinear)?
    } else {
        pixbuf
    };

    let channels = pixbuf.n_channels();
    if channels != 3 && channels != 4 {
        return None;
    }
    let pixels = pixbuf.pixel_bytes()?;
    Some(ThumbData {
        width: pixbuf.width(),
        height: pixbuf.height(),
        stride: pixbuf.rowstride(),
        channels,
        pixels,
    })
}

pub fn to_texture(data: ThumbData) -> gdk::Texture {
    let bytes = data.pixels;
    let format = if data.channels == 4 {
        gdk::MemoryFormat::R8g8b8a8
    } else {
        gdk::MemoryFormat::R8g8b8
    };
    gdk::MemoryTexture::new(
        data.width,
        data.height,
        format,
        &bytes,
        data.stride as usize,
    )
    .upcast()
}
