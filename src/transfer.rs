use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use gtk::gio;
use gtk::glib;
use gtk::prelude::*;

const WORKERS: usize = 2;
const QUEUE_CAPACITY: usize = 32;
const COPY_BUFFER: usize = 256 * 1024;
const PROGRESS_INTERVAL: Duration = Duration::from_millis(100);
const TICK_INTERVAL: Duration = Duration::from_millis(50);

#[derive(Clone, Debug)]
pub enum Source {
    Local(PathBuf),
    Remote(gio::File),
}

impl Source {
    fn label(&self) -> String {
        match self {
            Self::Local(path) => path.display().to_string(),
            Self::Remote(file) => redact_uri(file.uri().as_ref()),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransferAction {
    Copy,
    Move,
}

#[derive(Clone, Debug)]
pub struct TransferItem {
    pub source: Source,
    pub destination: PathBuf,
    pub action: TransferAction,
}

#[derive(Clone, Debug)]
pub struct TransferPlan {
    pub items: Vec<TransferItem>,
    pub has_directory: bool,
}

#[derive(Clone, Debug)]
pub struct TransferOutcome {
    pub completed: usize,
    pub failed: usize,
    pub cancelled: bool,
    pub errors: Vec<String>,
}

#[derive(Clone, Debug)]
pub enum TransferEvent {
    Started {
        batch: u64,
        total_items: usize,
    },
    Measured {
        batch: u64,
        total_bytes: u64,
    },
    Progress {
        batch: u64,
        bytes: u64,
        total_bytes: u64,
        completed_items: usize,
        total_items: usize,
    },
    Finished {
        batch: u64,
        outcome: TransferOutcome,
    },
}

#[derive(Clone)]
struct CancelToken {
    cancelled: Arc<AtomicBool>,
    cancellable: gio::Cancellable,
}

impl CancelToken {
    fn new() -> Self {
        Self {
            cancelled: Arc::new(AtomicBool::new(false)),
            cancellable: gio::Cancellable::new(),
        }
    }

    fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
        self.cancellable.cancel();
    }

    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }
}

struct Job {
    batch: u64,
    plan: TransferPlan,
    cancel: CancelToken,
}

struct JobQueue {
    jobs: Mutex<VecDeque<Job>>,
    ready: Condvar,
    closed: AtomicBool,
}

impl JobQueue {
    fn new() -> Self {
        Self {
            jobs: Mutex::new(VecDeque::new()),
            ready: Condvar::new(),
            closed: AtomicBool::new(false),
        }
    }

    fn push(&self, job: Job) -> Result<(), Job> {
        let mut jobs = self.jobs.lock().unwrap_or_else(|err| err.into_inner());
        if self.closed.load(Ordering::Relaxed) || jobs.len() >= QUEUE_CAPACITY {
            return Err(job);
        }
        jobs.push_back(job);
        self.ready.notify_one();
        Ok(())
    }

    fn pop(&self) -> Option<Job> {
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

struct WorkerEvent {
    batch: u64,
    event: WorkerTransferEvent,
}

enum WorkerTransferEvent {
    Started {
        total_items: usize,
    },
    Measured {
        total_bytes: u64,
    },
    Progress {
        bytes: u64,
        total_bytes: u64,
        completed_items: usize,
        total_items: usize,
    },
    Finished {
        outcome: TransferOutcome,
    },
}

type Observer = Rc<dyn Fn(TransferEvent)>;

pub struct TransferManager {
    inner: Rc<Inner>,
}

struct Inner {
    jobs: Arc<JobQueue>,
    events: RefCell<Option<Receiver<WorkerEvent>>>,
    observers: RefCell<HashMap<u64, Observer>>,
    cancels: RefCell<HashMap<u64, CancelToken>>,
    next_id: Cell<u64>,
    workers: RefCell<Vec<std::thread::JoinHandle<()>>>,
    poll: RefCell<Option<glib::SourceId>>,
}

impl TransferManager {
    pub fn new() -> Rc<Self> {
        let jobs = Arc::new(JobQueue::new());
        let (event_tx, event_rx) = mpsc::channel::<WorkerEvent>();
        let mut workers = Vec::new();
        for index in 0..WORKERS {
            let jobs = Arc::clone(&jobs);
            let event_tx = event_tx.clone();
            let spawned = std::thread::Builder::new()
                .name(format!("hypr-desk-transfer-{index}"))
                .spawn(move || worker_loop(jobs, event_tx));
            match spawned {
                Ok(handle) => workers.push(handle),
                Err(err) => eprintln!("hypr-desk: cannot spawn transfer worker: {err}"),
            }
        }
        drop(event_tx);
        let inner = Rc::new(Inner {
            jobs,
            events: RefCell::new(Some(event_rx)),
            observers: RefCell::new(HashMap::new()),
            cancels: RefCell::new(HashMap::new()),
            next_id: Cell::new(1),
            workers: RefCell::new(workers),
            poll: RefCell::new(None),
        });
        let weak = Rc::downgrade(&inner);
        let id = glib::timeout_add_local(TICK_INTERVAL, move || {
            if let Some(inner) = weak.upgrade() {
                inner.dispatch_events();
                glib::ControlFlow::Continue
            } else {
                glib::ControlFlow::Break
            }
        });
        *inner.poll.borrow_mut() = Some(id);
        Rc::new(Self { inner })
    }

    pub fn start(&self, plan: TransferPlan, observer: Observer) -> Result<u64, String> {
        let batch = self.inner.next_id.get();
        self.inner.next_id.set(batch.wrapping_add(1));
        let cancel = CancelToken::new();
        self.inner.observers.borrow_mut().insert(batch, observer);
        self.inner
            .cancels
            .borrow_mut()
            .insert(batch, cancel.clone());

        let job = Job {
            batch,
            plan,
            cancel,
        };
        if self.inner.jobs.push(job).is_err() {
            self.inner.observers.borrow_mut().remove(&batch);
            self.inner.cancels.borrow_mut().remove(&batch);
            return Err("too many queued transfers".to_string());
        }
        Ok(batch)
    }

    pub fn cancel(&self, batch: u64) {
        if let Some(cancel) = self.inner.cancels.borrow().get(&batch) {
            cancel.cancel();
        }
    }

    pub fn shutdown(&self) {
        self.inner.shutdown();
    }
}

impl Inner {
    fn dispatch_events(&self) {
        let events = self.events.borrow();
        let Some(receiver) = events.as_ref() else {
            return;
        };
        let mut finished = Vec::new();
        while let Ok(event) = receiver.try_recv() {
            let transfer_event = match event.event {
                WorkerTransferEvent::Started { total_items } => TransferEvent::Started {
                    batch: event.batch,
                    total_items,
                },
                WorkerTransferEvent::Measured { total_bytes } => TransferEvent::Measured {
                    batch: event.batch,
                    total_bytes,
                },
                WorkerTransferEvent::Progress {
                    bytes,
                    total_bytes,
                    completed_items,
                    total_items,
                } => TransferEvent::Progress {
                    batch: event.batch,
                    bytes,
                    total_bytes,
                    completed_items,
                    total_items,
                },
                WorkerTransferEvent::Finished { outcome } => TransferEvent::Finished {
                    batch: event.batch,
                    outcome,
                },
            };
            if let Some(observer) = self.observers.borrow().get(&event.batch).cloned() {
                observer(transfer_event.clone());
            }
            if matches!(transfer_event, TransferEvent::Finished { .. }) {
                finished.push(event.batch);
            }
        }
        for batch in finished {
            self.observers.borrow_mut().remove(&batch);
            self.cancels.borrow_mut().remove(&batch);
        }
    }

    fn shutdown(&self) {
        if let Some(id) = self.poll.borrow_mut().take() {
            id.remove();
        }
        for cancel in self.cancels.borrow().values() {
            cancel.cancel();
        }
        self.jobs.close();
        let workers: Vec<_> = self.workers.borrow_mut().drain(..).collect();
        for worker in workers {
            let _ = worker.join();
        }
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        if let Some(id) = self.poll.borrow_mut().take() {
            id.remove();
        }
        for cancel in self.cancels.borrow().values() {
            cancel.cancel();
        }
        self.jobs.close();
        let workers: Vec<_> = self.workers.borrow_mut().drain(..).collect();
        for worker in workers {
            let _ = worker.join();
        }
    }
}

fn worker_loop(jobs: Arc<JobQueue>, events: Sender<WorkerEvent>) {
    while let Some(job) = jobs.pop() {
        run_job(job, &events);
    }
}

fn run_job(job: Job, events: &Sender<WorkerEvent>) {
    let total_items = job.plan.items.len();
    if send_event(events, &job, WorkerTransferEvent::Started { total_items }).is_err() {
        return;
    }

    let total_bytes = measure_plan(&job.plan, &job.cancel);
    if send_event(events, &job, WorkerTransferEvent::Measured { total_bytes }).is_err() {
        return;
    }

    let mut completed = 0usize;
    let mut failed = 0usize;
    let mut errors = Vec::new();
    let mut bytes = 0u64;
    let mut cancelled = false;
    let mut last_progress = Instant::now();

    for item in &job.plan.items {
        if job.cancel.is_cancelled() {
            cancelled = true;
            break;
        }
        let progress = Cell::new(bytes);
        let result = transfer_item(item, &job.cancel, &mut |delta| {
            let current = progress.get().saturating_add(delta);
            progress.set(current);
            if last_progress.elapsed() >= PROGRESS_INTERVAL {
                last_progress = Instant::now();
                let _ = send_event(
                    events,
                    &job,
                    WorkerTransferEvent::Progress {
                        bytes: current,
                        total_bytes,
                        completed_items: completed,
                        total_items,
                    },
                );
            }
        });
        bytes = progress.get();
        match result {
            Ok(()) => completed += 1,
            Err(err) => {
                if job.cancel.is_cancelled() {
                    cancelled = true;
                    break;
                }
                failed += 1;
                errors.push(format!("{}: {err}", item.source.label()));
            }
        }
        let _ = send_event(
            events,
            &job,
            WorkerTransferEvent::Progress {
                bytes,
                total_bytes,
                completed_items: completed,
                total_items,
            },
        );
    }

    let outcome = TransferOutcome {
        completed,
        failed,
        cancelled,
        errors,
    };
    let _ = send_event(events, &job, WorkerTransferEvent::Finished { outcome });
}

fn send_event(
    events: &Sender<WorkerEvent>,
    job: &Job,
    event: WorkerTransferEvent,
) -> Result<(), mpsc::SendError<WorkerEvent>> {
    events.send(WorkerEvent {
        batch: job.batch,
        event,
    })
}

fn measure_plan(plan: &TransferPlan, cancel: &CancelToken) -> u64 {
    let mut total = 0u64;
    for item in &plan.items {
        if cancel.is_cancelled() {
            break;
        }
        if let Source::Local(path) = &item.source {
            let _ = measure_entry(path, &mut total, cancel);
        }
    }
    total
}

fn measure_entry(path: &Path, total: &mut u64, cancel: &CancelToken) -> std::io::Result<()> {
    if cancel.is_cancelled() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Interrupted,
            "cancelled",
        ));
    }
    let metadata = fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() {
        return Ok(());
    }
    if metadata.is_file() {
        *total = total.saturating_add(metadata.len());
        return Ok(());
    }
    if metadata.is_dir() {
        for entry in fs::read_dir(path)? {
            let entry = entry?;
            measure_entry(&entry.path(), total, cancel)?;
        }
    }
    Ok(())
}

fn transfer_item(
    item: &TransferItem,
    cancel: &CancelToken,
    progress: &mut dyn FnMut(u64),
) -> Result<(), String> {
    match &item.source {
        Source::Local(source) => {
            let metadata = fs::symlink_metadata(source)
                .map_err(|err| format!("cannot inspect source: {err}"))?;
            let destination_parent = item
                .destination
                .parent()
                .ok_or_else(|| "destination has no parent".to_string())?;
            let same_device = metadata.dev()
                == fs::metadata(destination_parent)
                    .map(|meta| meta.dev())
                    .unwrap_or(u64::MAX);
            if item.action == TransferAction::Move && same_device && !metadata.is_dir() {
                // Files and symlinks can use the atomic no-replace rename.
                match rename_noreplace(source, &item.destination) {
                    Ok(()) => return Ok(()),
                    Err(err) if err.raw_os_error() == Some(libc::EXDEV) => {}
                    Err(err) => return Err(format!("rename failed: {err}")),
                }
            } else if item.action == TransferAction::Move && same_device && metadata.is_dir() {
                match rename_noreplace(source, &item.destination) {
                    Ok(()) => return Ok(()),
                    Err(err) if err.raw_os_error() == Some(libc::EXDEV) => {}
                    Err(err) => return Err(format!("rename failed: {err}")),
                }
            }

            if let Err(err) = copy_entry(source, &item.destination, cancel, progress) {
                return Err(err.to_string());
            }
            if item.action == TransferAction::Move
                && let Err(err) = remove_source(source)
            {
                return Err(format!("copied but could not remove source: {err}"));
            }
            Ok(())
        }
        Source::Remote(source) => {
            let destination = gio::File::for_path(&item.destination);
            let mut callback = |current: i64, _total: i64| {
                if current > 0 {
                    progress(current as u64);
                }
            };
            let result = if item.action == TransferAction::Move {
                source.move_(
                    &destination,
                    gio::FileCopyFlags::NONE,
                    Some(&cancel.cancellable),
                    Some(&mut callback),
                )
            } else {
                source.copy(
                    &destination,
                    gio::FileCopyFlags::NONE,
                    Some(&cancel.cancellable),
                    Some(&mut callback),
                )
            };
            result.map_err(|err| err.to_string())
        }
    }
}

fn copy_entry(
    source: &Path,
    destination: &Path,
    cancel: &CancelToken,
    progress: &mut dyn FnMut(u64),
) -> std::io::Result<()> {
    if cancel.is_cancelled() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Interrupted,
            "cancelled",
        ));
    }
    let metadata = fs::symlink_metadata(source)?;
    if metadata.file_type().is_symlink() {
        let target = fs::read_link(source)?;
        symlink(target, destination)?;
        return Ok(());
    }
    if metadata.is_dir() {
        fs::create_dir(destination)?;
        let result = (|| {
            for entry in fs::read_dir(source)? {
                let entry = entry?;
                let child = destination.join(entry.file_name());
                copy_entry(&entry.path(), &child, cancel, progress)?;
            }
            fs::set_permissions(destination, metadata.permissions())
        })();
        if result.is_err() {
            let _ = fs::remove_dir_all(destination);
        }
        return result;
    }
    if metadata.is_file() {
        let mut input = File::open(source)?;
        let mut output = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(metadata.permissions().mode() & 0o777)
            .open(destination)?;
        let result = (|| {
            let mut buffer = vec![0u8; COPY_BUFFER];
            loop {
                if cancel.is_cancelled() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::Interrupted,
                        "cancelled",
                    ));
                }
                let read = input.read(&mut buffer)?;
                if read == 0 {
                    break;
                }
                output.write_all(&buffer[..read])?;
                progress(read as u64);
            }
            output.sync_all()?;
            fs::set_permissions(destination, metadata.permissions())
        })();
        drop(output);
        if result.is_err() {
            let _ = fs::remove_file(destination);
        }
        return result;
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        "special files cannot be transferred",
    ))
}

fn remove_source(path: &Path) -> std::io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}

/// Atomic no-replace rename. Falls back only on kernels without renameat2.
pub(crate) fn rename_noreplace(source: &Path, destination: &Path) -> std::io::Result<()> {
    let source_c = CString::new(source.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "NUL in source path"))?;
    let destination_c = CString::new(destination.as_os_str().as_bytes()).map_err(|_| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "NUL in destination path")
    })?;
    let result = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            source_c.as_ptr(),
            libc::AT_FDCWD,
            destination_c.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if result == 0 {
        return Ok(());
    }
    let err = std::io::Error::last_os_error();
    if matches!(err.raw_os_error(), Some(libc::ENOSYS | libc::EINVAL)) {
        if path_exists(destination) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "destination already exists",
            ));
        }
        return fs::rename(source, destination);
    }
    Err(err)
}

pub(crate) fn path_exists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

pub(crate) fn sanitize_drop_name(name: &str) -> Option<String> {
    if name.is_empty() || name == "." || name == ".." || name.contains('/') || name.contains('\0') {
        return None;
    }
    Some(name.to_string())
}

pub(crate) fn unique_copy_name(dir: &Path, filename: &str, used: &mut HashSet<String>) -> String {
    if !path_exists(&dir.join(filename)) && used.insert(filename.to_string()) {
        return filename.to_string();
    }
    let path = Path::new(filename);
    let stem = path
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_else(|| filename.to_string());
    let extension = path
        .extension()
        .map(|extension| extension.to_string_lossy().into_owned());
    for number in 1.. {
        let suffix = if number == 1 {
            " (copy)".to_string()
        } else {
            format!(" (copy {number})")
        };
        let name = match &extension {
            Some(extension) => format!("{stem}{suffix}.{extension}"),
            None => format!("{stem}{suffix}"),
        };
        if !path_exists(&dir.join(&name)) && used.insert(name.clone()) {
            return name;
        }
    }
    unreachable!()
}

pub(crate) fn unique_move_name(dir: &Path, filename: &str, used: &mut HashSet<String>) -> String {
    if !path_exists(&dir.join(filename)) && used.insert(filename.to_string()) {
        return filename.to_string();
    }
    let path = Path::new(filename);
    let stem = path
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_else(|| filename.to_string());
    let extension = path
        .extension()
        .map(|extension| extension.to_string_lossy().into_owned());
    for number in 1.. {
        let name = match &extension {
            Some(extension) => format!("{stem} {number}.{extension}"),
            None => format!("{stem} {number}"),
        };
        if !path_exists(&dir.join(&name)) && used.insert(name.clone()) {
            return name;
        }
    }
    unreachable!()
}

pub(crate) fn redact_uri(uri: &str) -> String {
    let mut redacted = uri.to_string();
    if let Some(scheme_end) = redacted.find("://") {
        if let Some(query) = redacted.find('?') {
            redacted.truncate(query);
        }
        if let Some(fragment) = redacted.find('#') {
            redacted.truncate(fragment);
        }
        let authority_start = scheme_end + 3;
        if let Some(at) = redacted[authority_start..].find('@') {
            let at = authority_start + at;
            redacted.replace_range(authority_start..=at, "");
        }
    }
    redacted
}

pub(crate) fn plan_transfer(
    sources: Vec<Source>,
    destination: &Path,
    move_files: bool,
) -> Result<TransferPlan, String> {
    if !destination.is_dir() {
        return Err("destination is not a directory".to_string());
    }
    if fs::symlink_metadata(destination)
        .map(|meta| meta.file_type().is_symlink())
        .unwrap_or(false)
        && fs::metadata(destination)
            .map(|meta| !meta.is_dir())
            .unwrap_or(true)
    {
        return Err("destination link is not a directory".to_string());
    }

    let mut items = Vec::new();
    let mut used = HashSet::new();
    let mut has_directory = false;
    for source in sources {
        match &source {
            Source::Local(path) => {
                let metadata = match fs::symlink_metadata(path) {
                    Ok(metadata) => metadata,
                    Err(err) => {
                        eprintln!(
                            "hypr-desk: skipping {}: {err}",
                            redact_uri(&format!("file://{}", path.display()))
                        );
                        continue;
                    }
                };
                if path == destination {
                    continue;
                }
                if move_files && path.parent() == Some(destination) {
                    continue;
                }
                let is_dir = metadata.is_dir();
                if is_dir && destination.starts_with(path) {
                    return Err("cannot copy or move a folder into itself".to_string());
                }
                has_directory |= is_dir || metadata.file_type().is_symlink();
                let Some(filename) = path.file_name().and_then(|name| name.to_str()) else {
                    eprintln!("hypr-desk: skipping non-UTF-8 source name");
                    continue;
                };
                let Some(filename) = sanitize_drop_name(filename) else {
                    continue;
                };
                let action = if move_files {
                    TransferAction::Move
                } else {
                    TransferAction::Copy
                };
                let name = if move_files {
                    unique_move_name(destination, &filename, &mut used)
                } else {
                    unique_copy_name(destination, &filename, &mut used)
                };
                items.push(TransferItem {
                    source,
                    destination: destination.join(name),
                    action,
                });
            }
            Source::Remote(file) => {
                let Some(filename) = file
                    .basename()
                    .and_then(|name| name.to_str().map(str::to_owned))
                else {
                    continue;
                };
                let Some(filename) = sanitize_drop_name(&filename) else {
                    continue;
                };
                let name = if move_files {
                    unique_move_name(destination, &filename, &mut used)
                } else {
                    unique_copy_name(destination, &filename, &mut used)
                };
                items.push(TransferItem {
                    source,
                    destination: destination.join(name),
                    action: if move_files {
                        TransferAction::Move
                    } else {
                        TransferAction::Copy
                    },
                });
            }
        }
    }

    if items.is_empty() {
        return Err("nothing to transfer".to_string());
    }
    Ok(TransferPlan {
        items,
        has_directory,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "hypr-desk-transfer-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn recursive_copy_preserves_empty_directories_and_symlinks() {
        let dir = temp_dir("recursive");
        let source = dir.join("source");
        std::fs::create_dir_all(source.join("empty")).unwrap();
        std::fs::create_dir_all(source.join("nested")).unwrap();
        std::fs::write(source.join("nested/file.txt"), b"hello").unwrap();
        std::os::unix::fs::symlink("nested/file.txt", source.join("link")).unwrap();
        let destination = dir.join("destination");
        std::fs::create_dir(&destination).unwrap();
        let plan = plan_transfer(vec![Source::Local(source.clone())], &destination, false).unwrap();
        let job = plan.items[0].clone();
        let cancel = CancelToken::new();
        transfer_item(&job, &cancel, &mut |_| {}).unwrap();
        let copied = destination.join("source");
        assert!(copied.join("empty").is_dir());
        assert_eq!(
            std::fs::read(copied.join("nested/file.txt")).unwrap(),
            b"hello"
        );
        assert_eq!(
            std::fs::read_link(copied.join("link")).unwrap(),
            Path::new("nested/file.txt")
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn cross_device_move_removes_source_after_copy() {
        let dir = temp_dir("move");
        let source = dir.join("source.txt");
        std::fs::write(&source, b"payload").unwrap();
        let destination = dir.join("destination");
        std::fs::create_dir(&destination).unwrap();
        let plan = plan_transfer(vec![Source::Local(source.clone())], &destination, true).unwrap();
        let cancel = CancelToken::new();
        transfer_item(&plan.items[0], &cancel, &mut |_| {}).unwrap();
        assert!(destination.join("source.txt").exists());
        assert!(!source.exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn no_replace_rename_preserves_both_files() {
        let dir = temp_dir("rename");
        let source = dir.join("source");
        let destination = dir.join("destination");
        std::fs::write(&source, b"one").unwrap();
        std::fs::write(&destination, b"two").unwrap();
        assert!(rename_noreplace(&source, &destination).is_err());
        assert_eq!(std::fs::read(&source).unwrap(), b"one");
        assert_eq!(std::fs::read(&destination).unwrap(), b"two");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn existing_destination_is_never_removed_on_failure() {
        let dir = temp_dir("existing");
        let source = dir.join("source.txt");
        std::fs::write(&source, b"new").unwrap();
        let destination = dir.join("destination");
        std::fs::create_dir(&destination).unwrap();
        let plan = plan_transfer(vec![Source::Local(source)], &destination, false).unwrap();
        let target = plan.items[0].destination.clone();
        std::fs::write(&target, b"existing").unwrap();
        assert!(transfer_item(&plan.items[0], &CancelToken::new(), &mut |_| {}).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"existing");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn failed_directory_copy_removes_only_its_partial_tree() {
        let dir = temp_dir("partial");
        let source = dir.join("source");
        std::fs::create_dir(&source).unwrap();
        let destination = dir.join("destination");
        std::fs::create_dir(&destination).unwrap();
        let plan = plan_transfer(vec![Source::Local(source.clone())], &destination, false).unwrap();
        let target = plan.items[0].destination.clone();
        std::fs::write(source.join("file.txt"), b"x").unwrap();
        // A FIFO is a special file and makes the recursive copy fail after
        // creating the destination directory.
        let fifo = source.join("fifo");
        let fifo_c = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo_c.as_ptr(), 0o600) }, 0);
        assert!(transfer_item(&plan.items[0], &CancelToken::new(), &mut |_| {}).is_err());
        assert!(!target.exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn empty_plan_is_rejected() {
        let dir = temp_dir("empty-plan");
        assert!(plan_transfer(Vec::new(), &dir, false).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rejects_folder_into_itself() {
        let dir = temp_dir("self");
        let source = dir.join("source");
        std::fs::create_dir_all(source.join("nested")).unwrap();
        let plan = plan_transfer(
            vec![Source::Local(source.clone())],
            &source.join("nested"),
            false,
        );
        assert!(plan.is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rejects_path_traversal_names() {
        for name in ["", ".", "..", "../x", "a/b", "a\0b"] {
            assert!(sanitize_drop_name(name).is_none(), "{name:?}");
        }
        for name in ["a.txt", "..foo", "a b", ".hidden"] {
            assert_eq!(sanitize_drop_name(name).as_deref(), Some(name));
        }
    }

    #[test]
    fn reserves_names_across_batch_and_counts_dangling_links() {
        let dir = temp_dir("names");
        let mut used = HashSet::new();
        assert_eq!(unique_copy_name(&dir, "a.txt", &mut used), "a.txt");
        assert_eq!(unique_copy_name(&dir, "a.txt", &mut used), "a (copy).txt");
        std::os::unix::fs::symlink(dir.join("missing"), dir.join("a.txt")).unwrap();
        let mut used = HashSet::new();
        assert_eq!(unique_copy_name(&dir, "a.txt", &mut used), "a (copy).txt");
        let mut used = HashSet::new();
        assert_eq!(unique_move_name(&dir, "a.txt", &mut used), "a 1.txt");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn redacts_credentials_and_query() {
        assert_eq!(
            redact_uri("https://user:pass@example.com/a?token=1#frag"),
            "https://example.com/a"
        );
    }
}
