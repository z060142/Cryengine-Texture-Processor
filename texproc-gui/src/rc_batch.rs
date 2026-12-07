//! Built-in batched Resource Compiler scheduling (ported from rc-broker v1.0.0,
//! https://github.com/z060142/rc-broker). There is no `rc_broker.exe` and no
//! client DLL any more: this module owns the queue, the workers and the
//! `rc.exe` children directly.
//!
//! What it keeps from the broker:
//! - a few long-lived `rc.exe` children, each converting one batch through RC's
//!   native manifest mode (`/rcbatchmanifest=<json> /resultfile=<jsonl>`), which
//!   loads RC's plugins once instead of once per file;
//! - batches of compatible requests (same input extension and options), capped
//!   at 256 items / 512 MiB of estimated input;
//! - the resource policy: worker count, the total child memory budget and the
//!   adaptive per-spawn thread/memory budget (`select_*` below, same numbers);
//! - one Job Object per child (kill-on-close plus a per-process memory cap), so
//!   a cancel or a crash of this process never leaves an `rc.exe` behind;
//! - per-item results tailed from the result journal as they complete.
//!
//! What it drops: the named pipe, session token, client DLL and the separate
//! broker process; the queue lives in this process.
//!
//! Two batch modes, picked by `detect_mode`:
//! - `Manifest`: an `rc.exe` built with the rc-broker patch. Per-item results
//!   come from the result journal (`cry-rc-result/1`).
//! - `FileList`: a stock `rc.exe`, only when `TEXPROC_RC_BATCH=list` asks for
//!   it. RC converts a file list in one process with its own thread pool
//!   (`/sourceroot=<dir> /listfile=<txt> /threads=N`), but a stock 5.7.1 RC
//!   slows down on every texture after the first in one process, so by
//!   default a stock RC uses the direct pool instead. Existing outputs are set
//!   aside first; an item counts as done once its output appears, its size
//!   stops changing and RC has closed it; when the child exits, every output
//!   is checked once more.
//!
//! Items a batch leaves without a result (crash, OOM kill, an RC that rejects
//! the batch options) are returned as `unfinished` for the caller's direct
//! one-process-per-file path, so a batch can only ever save time.

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    fs::{self, File},
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc, Mutex, OnceLock,
    },
    thread,
    time::Duration,
};

use serde_json::{json, Value};

const MIB: u64 = 1024 * 1024;
const GIB: u64 = 1024 * MIB;
/// WP6's 4K texture corpus peaked at ~1.1 GiB per active image thread; the
/// 1.5 GiB calibration leaves scheduling headroom.
const CALIBRATED_BYTES_PER_THREAD: u64 = 1536 * MIB;
/// Beyond this an rc.exe child stops scaling on the measured corpora.
const MAX_THREADS_PER_CHILD: u32 = 16;
const MAX_BATCH_ITEMS: usize = 256;
const MAX_BATCH_ESTIMATED_BYTES: u64 = 512 * MIB;
const MIN_CHILD_MEMORY: u64 = 64 * MIB;

// ---------------------------------------------------------------------------
// Resource policy (BrokerPolicy.cpp)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResourcePolicy {
    pub total_child_memory_bytes: u64,
    pub threads_per_child: u32,
}

/// Static policy: memory budget ~1/3 of RAM clamped to 4–32 GiB (unless
/// requested), threads per child = min(CPU share, memory share).
pub fn select_default_policy(
    logical_processors: u32,
    physical_memory: u64,
    workers: usize,
    requested_memory: u64,
    requested_threads: u32,
) -> ResourcePolicy {
    let processors = logical_processors.max(1);
    let workers = workers.max(1) as u64;
    let total = if requested_memory > 0 {
        requested_memory
    } else {
        (physical_memory / 3).clamp(4 * GIB, 32 * GIB)
    };
    if requested_threads > 0 {
        return ResourcePolicy { total_child_memory_bytes: total, threads_per_child: requested_threads };
    }
    let cpu_limit = (processors / workers as u32).max(1);
    let memory_limit = ((total / workers) / CALIBRATED_BYTES_PER_THREAD).max(1) as u32;
    ResourcePolicy { total_child_memory_bytes: total, threads_per_child: cpu_limit.min(memory_limit) }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SpawnBudget {
    pub threads: u32,
    pub child_memory_bytes: u64,
}

/// Spawn-time budget for one child: the shared CPU and memory budget divided by
/// the workers actually inside a child run (`busy` counts the caller), so one
/// in-flight batch may use the whole machine while a fully loaded scheduler
/// degrades to the static per-worker share.
pub fn select_spawn_budget(
    logical_processors: u32,
    total_child_memory: u64,
    configured_workers: usize,
    busy_workers: usize,
    item_count: usize,
) -> SpawnBudget {
    let processors = logical_processors.max(1);
    let workers = configured_workers.max(1);
    let busy = busy_workers.clamp(1, workers);
    let child_memory_bytes = total_child_memory / busy as u64;

    // The static per-worker share is the floor; the memory bound wins conflicts.
    let lower = (processors / workers as u32).max(1);
    let memory_bound = (child_memory_bytes / CALIBRATED_BYTES_PER_THREAD).max(1) as u32;
    let upper = MAX_THREADS_PER_CHILD.min(memory_bound);
    let mut threads = (processors / busy as u32).max(1).max(lower).min(upper);
    // Small batches cannot keep a large thread pool fed.
    let item_bound = (item_count as u64 * 2).max(4);
    threads = (threads as u64).min(item_bound) as u32;
    SpawnBudget { threads: threads.max(1), child_memory_bytes }
}

/// Scheduler configuration resolved from the machine and the environment:
/// `TEXPROC_RC_WORKERS` (1–16), `TEXPROC_RC_MEMORY_MB` (total child budget,
/// 64–65536) and `TEXPROC_RC_ADAPTIVE=0` (static per-worker split).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SchedulerConfig {
    pub workers: usize,
    pub logical_processors: u32,
    pub policy: ResourcePolicy,
    pub adaptive: bool,
}

impl SchedulerConfig {
    pub fn from_environment() -> Self {
        let processors = thread::available_parallelism().map_or(1, |value| value.get()) as u32;
        let env = |key: &str| std::env::var(key).ok();
        Self::resolve(
            processors,
            total_physical_memory(),
            env("TEXPROC_RC_WORKERS").as_deref(),
            env("TEXPROC_RC_MEMORY_MB").as_deref(),
            env("TEXPROC_RC_ADAPTIVE").as_deref(),
        )
    }

    fn resolve(
        processors: u32,
        physical_memory: u64,
        workers: Option<&str>,
        memory_mb: Option<&str>,
        adaptive: Option<&str>,
    ) -> Self {
        let processors = processors.max(1);
        let parse = |raw: Option<&str>| raw.map(str::trim).and_then(|value| value.parse::<u64>().ok());
        // Default min(4, max(2, cores / 5)): leaves headroom for the rest of the
        // machine; more workers are not faster on the measured corpora.
        let default_workers = (processors as usize / 5).clamp(2, 4);
        let workers = parse(workers)
            .filter(|value| (1..=16).contains(value))
            .map_or(default_workers, |value| value as usize)
            .min(processors as usize)
            .max(1);
        let requested_memory = parse(memory_mb)
            .filter(|value| (64..=65_536).contains(value))
            .map_or(0, |value| value * MIB);
        let adaptive = !matches!(adaptive.map(str::trim), Some("0") | Some("false"));
        let policy = select_default_policy(processors, physical_memory, workers, requested_memory, 0);
        Self { workers, logical_processors: processors, policy, adaptive }
    }

    fn budget(&self, busy: usize, items: usize) -> SpawnBudget {
        if self.adaptive {
            select_spawn_budget(self.logical_processors, self.policy.total_child_memory_bytes, self.workers, busy, items)
        } else {
            SpawnBudget {
                threads: self.policy.threads_per_child,
                child_memory_bytes: (self.policy.total_child_memory_bytes / self.workers as u64).max(MIN_CHILD_MEMORY),
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Requests, batching (Batcher.cpp / BrokerQueue.cpp)
// ---------------------------------------------------------------------------

/// One RC conversion: `input` → `target_root/output_name`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RcRequest {
    pub input: PathBuf,
    pub target_root: PathBuf,
    pub output_name: String,
    /// Lower-case RC option keys (without `/`) and values, e.g. `refresh=1`.
    pub options: BTreeMap<String, String>,
    pub estimated_bytes: u64,
}

impl RcRequest {
    /// TIFF/HDR → `<stem>.dds` next to the input, equivalent to the direct
    /// `rc.exe <input> /refresh /userdialog=0` call.
    pub fn dds(input: &Path) -> Option<Self> {
        let target_root = input.parent()?.to_path_buf();
        let output_name = input.with_extension("dds").file_name()?.to_str()?.to_owned();
        let estimated_bytes = fs::metadata(input).map_or(1, |meta| meta.len()).max(1);
        Some(Self {
            input: input.to_path_buf(),
            target_root,
            output_name,
            options: BTreeMap::from([("refresh".to_owned(), "1".to_owned())]),
            estimated_bytes,
        })
    }

    pub fn output_path(&self) -> PathBuf {
        self.target_root.join(&self.output_name)
    }

    /// Requests share a child only when RC would treat them identically. The
    /// target root is part of the key because file-list mode passes one
    /// `/sourceroot` per child and RC writes outputs next to the inputs.
    fn compatibility_key(&self) -> (String, PathBuf, BTreeMap<String, String>) {
        let extension = self
            .input
            .extension()
            .and_then(|value| value.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        (extension, self.target_root.clone(), self.options.clone())
    }
}

/// Drain the next batch: seeded by the oldest request, it takes every
/// compatible request that fits the item and estimated-size limits. An
/// oversized seed is admitted alone.
fn drain_compatible(queue: &mut VecDeque<(usize, RcRequest)>) -> Vec<(usize, RcRequest)> {
    let Some((_, seed)) = queue.front() else {
        return Vec::new();
    };
    let key = seed.compatibility_key();
    let mut batch = Vec::new();
    let mut bytes = 0u64;
    let mut index = 0;
    while index < queue.len() && batch.len() < MAX_BATCH_ITEMS {
        let candidate = &queue[index].1;
        if candidate.compatibility_key() != key {
            index += 1;
            continue;
        }
        let first = batch.is_empty();
        let fits = bytes <= MAX_BATCH_ESTIMATED_BYTES
            && candidate.estimated_bytes <= MAX_BATCH_ESTIMATED_BYTES - bytes;
        if !first && !fits {
            index += 1;
            continue;
        }
        bytes = if first && candidate.estimated_bytes > MAX_BATCH_ESTIMATED_BYTES {
            MAX_BATCH_ESTIMATED_BYTES
        } else {
            bytes + candidate.estimated_bytes
        };
        batch.push(queue.remove(index).expect("index is in bounds"));
    }
    batch
}

// ---------------------------------------------------------------------------
// Running the scheduler
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ItemStatus {
    /// RC reported success and the expected output exists.
    Succeeded,
    /// RC reported a final failure (`failed`, `missing-output`, `out-of-memory`, …).
    Failed(String),
}

#[derive(Debug, Default)]
pub struct BatchRunReport {
    /// Final per-request results, by request index.
    pub results: BTreeMap<usize, ItemStatus>,
    /// Requests no child reported on (crash, kill, unsupported RC): run them
    /// through the direct one-process-per-file path.
    pub unfinished: Vec<usize>,
    pub workers: usize,
}

enum Event {
    Finished { index: usize, status: ItemStatus },
}

/// How a child converts its batch; see the module docs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BatchMode {
    Manifest,
    FileList,
}

impl BatchMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Manifest => "manifest",
            Self::FileList => "file list",
        }
    }
}

/// Convert `requests` with up to `config.workers` concurrent `rc.exe` children.
/// `on_item(index, status)` runs on the calling thread as each item finishes.
/// On `cancel` every child is killed; the remaining requests are unfinished.
pub fn run(
    rc_exe: &Path,
    mode: BatchMode,
    requests: &[RcRequest],
    config: &SchedulerConfig,
    cancel: &AtomicBool,
    mut on_item: impl FnMut(usize, &ItemStatus),
) -> BatchRunReport {
    let mut report = BatchRunReport { workers: config.workers, ..Default::default() };
    if requests.is_empty() {
        return report;
    }
    let (queued, skipped): (Vec<_>, Vec<_>) = requests
        .iter()
        .cloned()
        .enumerate()
        .partition(|(_, request)| mode == BatchMode::Manifest || list_eligible(request));
    let queue = Mutex::new(queued.into_iter().collect::<VecDeque<_>>());
    let unfinished = Mutex::new(skipped.into_iter().map(|(index, _)| index).collect::<Vec<_>>());
    let busy = AtomicUsize::new(0);
    let (sender, receiver) = mpsc::channel::<Event>();

    thread::scope(|scope| {
        for _ in 0..config.workers.min(requests.len()) {
            let sender = sender.clone();
            let (queue, unfinished, busy) = (&queue, &unfinished, &busy);
            scope.spawn(move || loop {
                if cancel.load(Ordering::Relaxed) {
                    return;
                }
                let batch = drain_compatible(&mut queue.lock().expect("queue lock"));
                if batch.is_empty() {
                    return;
                }
                let busy_now = busy.fetch_add(1, Ordering::SeqCst) + 1;
                let budget = config.budget(busy_now, batch.len());
                let report_item = |index, status| {
                    let _ = sender.send(Event::Finished { index, status });
                };
                let outcome = match mode {
                    BatchMode::Manifest => run_manifest_child(rc_exe, &batch, budget, cancel, report_item),
                    BatchMode::FileList => run_list_child(rc_exe, &batch, budget, cancel, report_item),
                };
                busy.fetch_sub(1, Ordering::SeqCst);
                let missing = batch
                    .iter()
                    .map(|(index, _)| *index)
                    .filter(|index| !outcome.completed.contains(index));
                unfinished.lock().expect("unfinished lock").extend(missing);
            });
        }
        drop(sender);
        for Event::Finished { index, status } in receiver {
            on_item(index, &status);
            report.results.insert(index, status);
        }
    });

    let mut left = unfinished.into_inner().expect("unfinished lock");
    left.extend(queue.into_inner().expect("queue lock").into_iter().map(|(index, _)| index));
    left.sort_unstable();
    left.dedup();
    report.unfinished = left;
    report
}

struct ChildOutcome {
    completed: Vec<usize>,
}

/// One `rc.exe` child converting one batch in manifest mode (RcProcess.cpp).
fn run_manifest_child(
    rc_exe: &Path,
    batch: &[(usize, RcRequest)],
    budget: SpawnBudget,
    cancel: &AtomicBool,
    mut on_item: impl FnMut(usize, ItemStatus),
) -> ChildOutcome {
    let mut outcome = ChildOutcome { completed: Vec::new() };
    let Some(directory) = BatchDirectory::create() else {
        return outcome;
    };
    let manifest = directory.path.join("manifest.json");
    let journal = directory.path.join("results.jsonl");
    let log = directory.path.join("rc.log");
    let ids: HashMap<String, usize> = batch
        .iter()
        .enumerate()
        .map(|(position, (index, _))| (format!("item-{position:04}"), *index))
        .collect();
    if fs::write(&manifest, manifest_json(batch, budget.threads)).is_err() {
        return outcome;
    }
    let Ok(log_file) = File::create(&log) else {
        return outcome;
    };
    let Ok(log_err) = log_file.try_clone() else {
        return outcome;
    };

    let mut command = Command::new(rc_exe);
    command.stdin(Stdio::null()).stdout(log_file).stderr(log_err);
    if let Some(dir) = rc_exe.parent() {
        command.current_dir(dir);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command
            .raw_arg(format!("/rcbatchmanifest={}", quote(&manifest.to_string_lossy())))
            .raw_arg(format!("/resultfile={}", quote(&journal.to_string_lossy())))
            .raw_arg("/userdialog=0")
            .creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    #[cfg(not(windows))]
    {
        command
            .arg(format!("/rcbatchmanifest={}", manifest.display()))
            .arg(format!("/resultfile={}", journal.display()))
            .arg("/userdialog=0");
    }
    let Ok(mut child) = command.spawn() else {
        return outcome;
    };
    let job = job::ChildJob::attach(&child, budget.child_memory_bytes.max(MIN_CHILD_MEMORY));

    let mut tail = JournalTail::default();
    let mut consume = |tail: &mut JournalTail, outcome: &mut ChildOutcome| {
        for line in tail.read_lines(&journal) {
            let Some((index, status)) = parse_result_line(&line, &ids, batch) else {
                continue;
            };
            if outcome.completed.contains(&index) {
                continue;
            }
            outcome.completed.push(index);
            on_item(index, status);
        }
    };
    loop {
        consume(&mut tail, &mut outcome);
        if cancel.load(Ordering::Relaxed) {
            match &job {
                Some(job) => job.terminate(),
                None => {
                    let _ = child.kill();
                }
            }
            let _ = child.wait();
            break;
        }
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => break,
            Ok(None) => thread::sleep(Duration::from_millis(25)),
        }
    }
    consume(&mut tail, &mut outcome);
    drop(job);
    outcome
}

/// One stock `rc.exe` child converting one batch from a file list:
/// `rc.exe * /sourceroot=<dir> /listfile=<txt> /threads=N /<options> /userdialog=0`.
///
/// Verified against the 5.7.1 RC source (`ResourceCompiler.cpp`, `ListFile.cpp`):
/// - the positional filespec is required (without it RC prints its usage) and
///   doubles as the list filter, so `*` admits every listed file;
/// - a bare list line is a file name relative to `/sourceroot`; RC reads the
///   list with `fopen("rt")`, i.e. in the ANSI code page, so only ASCII paths
///   are listed (see `list_eligible`);
/// - without `/targetroot` the output lands next to the input;
/// - RC writes its own log files into the working directory, so each child
///   runs in its private batch directory.
fn run_list_child(
    rc_exe: &Path,
    batch: &[(usize, RcRequest)],
    budget: SpawnBudget,
    cancel: &AtomicBool,
    mut on_item: impl FnMut(usize, ItemStatus),
) -> ChildOutcome {
    let mut outcome = ChildOutcome { completed: Vec::new() };
    let Some((_, first)) = batch.first() else {
        return outcome;
    };
    let source_root = first.target_root.clone();
    let Some(directory) = BatchDirectory::create() else {
        return outcome;
    };
    let list = directory.path.join("files.txt");
    let log = directory.path.join("rc.log");
    let Some(listing) = file_list(batch, &source_root) else {
        return outcome;
    };
    if fs::write(&list, listing).is_err() {
        return outcome;
    }
    let Ok(log_file) = File::create(&log) else {
        return outcome;
    };
    let Ok(log_err) = log_file.try_clone() else {
        return outcome;
    };

    let mut command = Command::new(rc_exe);
    command.stdin(Stdio::null()).stdout(log_file).stderr(log_err).current_dir(&directory.path);
    let mut arguments = vec![
        "*".to_owned(),
        format!("/sourceroot={}", quote(&source_root.to_string_lossy())),
        format!("/listfile={}", quote(&list.to_string_lossy())),
        format!("/threads={}", budget.threads.max(1)),
    ];
    arguments.extend(first.options.iter().map(|(key, value)| {
        if value == "1" { format!("/{key}") } else { format!("/{key}={}", quote(value)) }
    }));
    arguments.push("/userdialog=0".to_owned());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        for argument in &arguments {
            command.raw_arg(argument);
        }
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    #[cfg(not(windows))]
    command.args(&arguments);

    // RC stamps each output with its source's file time, so freshness cannot
    // come from timestamps. Existing outputs are set aside instead: an output
    // that appears is this run's, and items left unfinished get theirs back.
    let mut watch = OutputWatch::new(batch, &directory.path.join("previous"));
    let Ok(mut child) = command.spawn() else {
        watch.restore_unfinished();
        return outcome;
    };
    let job = job::ChildJob::attach(&child, budget.child_memory_bytes.max(MIN_CHILD_MEMORY));
    loop {
        for index in watch.poll(false) {
            outcome.completed.push(index);
            on_item(index, ItemStatus::Succeeded);
        }
        if cancel.load(Ordering::Relaxed) {
            match &job {
                Some(job) => job.terminate(),
                None => {
                    let _ = child.kill();
                }
            }
            let _ = child.wait();
            watch.restore_unfinished();
            return outcome;
        }
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => break,
            Ok(None) => thread::sleep(Duration::from_millis(250)),
        }
    }
    // The child has exited: every output present now is final. Items without
    // one stay unfinished (their previous output restored), so the direct path
    // retries them and reports RC's own error.
    for index in watch.poll(true) {
        outcome.completed.push(index);
        on_item(index, ItemStatus::Succeeded);
    }
    watch.restore_unfinished();
    drop(job);
    outcome
}

/// File-list mode can only name inputs RC reads back intact: ASCII paths (the
/// list is read in the ANSI code page) without list-syntax characters, inside
/// their source root.
pub fn list_eligible(request: &RcRequest) -> bool {
    let text = request.input.to_string_lossy();
    text.is_ascii() && !text.contains(['"', '@']) && request.input.starts_with(&request.target_root)
}

/// The `/listfile` body: one input per line, relative to the source root.
fn file_list(batch: &[(usize, RcRequest)], source_root: &Path) -> Option<String> {
    let mut listing = String::new();
    for (_, request) in batch {
        let relative = request.input.strip_prefix(source_root).ok()?;
        listing.push_str(&relative.to_string_lossy());
        listing.push_str("\r\n");
    }
    Some(listing)
}

/// Completion detection without a journal. Before the child starts, every
/// existing output is moved into the batch directory; an output that then
/// appears with the same size on two consecutive polls (or at all, once the
/// child has exited) is this run's result.
struct OutputWatch {
    /// (request index, output path, last seen size, set-aside previous output)
    pending: Vec<(usize, PathBuf, Option<u64>, Option<PathBuf>)>,
}

impl OutputWatch {
    fn new(batch: &[(usize, RcRequest)], aside_dir: &Path) -> Self {
        let pending = batch
            .iter()
            .map(|(index, request)| {
                let output = request.output_path();
                let aside = output.is_file().then(|| aside_dir.join(format!("{index}.out")));
                let aside = aside.filter(|aside| {
                    fs::create_dir_all(aside_dir).is_ok() && move_file(&output, aside).is_ok()
                });
                (*index, output, None, aside)
            })
            .collect();
        Self { pending }
    }

    fn poll(&mut self, final_check: bool) -> Vec<usize> {
        let mut done = Vec::new();
        self.pending.retain_mut(|(index, path, last_size, _)| {
            let size = fs::metadata(&*path).ok().map(|meta| meta.len()).filter(|&len| len > 0);
            let finished = match size {
                Some(size) if final_check || (*last_size == Some(size) && writer_closed(path)) => true,
                other => {
                    *last_size = other;
                    false
                }
            };
            if finished {
                done.push(*index);
            }
            !finished
        });
        done
    }

    /// Put the previous output back for every item this run did not finish.
    fn restore_unfinished(&mut self) {
        for (_, output, _, aside) in self.pending.drain(..) {
            if let Some(aside) = aside {
                if !output.exists() {
                    let _ = move_file(&aside, &output);
                }
            }
        }
    }
}

/// True once no other handle has the file open: RC has finished writing it.
fn writer_closed(path: &Path) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        fs::OpenOptions::new().read(true).share_mode(0).open(path).is_ok()
    }
    #[cfg(not(windows))]
    {
        path.is_file()
    }
}

/// Rename, or copy + delete across volumes (the batch directory is in %TEMP%).
fn move_file(from: &Path, to: &Path) -> std::io::Result<()> {
    fs::rename(from, to).or_else(|_| {
        fs::copy(from, to)?;
        fs::remove_file(from)
    })
}

/// `cry-rc-manifest/1`: batch-wide options (the shared request options plus
/// the spawn thread budget) and one item per request.
fn manifest_json(batch: &[(usize, RcRequest)], threads: u32) -> String {
    let mut options = serde_json::Map::new();
    if let Some((_, first)) = batch.first() {
        for (key, value) in &first.options {
            options.insert(key.clone(), Value::String(value.clone()));
        }
    }
    options.insert("threads".to_owned(), Value::String(threads.max(1).to_string()));
    let items = batch
        .iter()
        .enumerate()
        .map(|(position, (_, request))| {
            json!({
                "id": format!("item-{position:04}"),
                "input": request.input.to_string_lossy(),
                "targetroot": request.target_root.to_string_lossy(),
                "overwritefilename": request.output_name,
                "options": {},
            })
        })
        .collect::<Vec<_>>();
    json!({ "schema": "cry-rc-manifest/1", "global": { "options": options }, "items": items }).to_string()
}

/// One `cry-rc-result/1` journal line → (request index, final status).
fn parse_result_line(
    line: &str,
    ids: &HashMap<String, usize>,
    batch: &[(usize, RcRequest)],
) -> Option<(usize, ItemStatus)> {
    let value: Value = serde_json::from_str(line).ok()?;
    if value.get("schema")?.as_str()? != "cry-rc-result/1" {
        return None;
    }
    let index = *ids.get(value.get("id")?.as_str()?)?;
    let status = value.get("status").and_then(Value::as_str).unwrap_or("failed");
    let exit_code = value.get("exitCode").and_then(Value::as_i64).unwrap_or(1);
    let request = &batch.iter().find(|(candidate, _)| *candidate == index)?.1;
    let output = request.output_path();
    let status = if status == "success" && output.is_file() {
        ItemStatus::Succeeded
    } else if status == "success" {
        ItemStatus::Failed(format!("RC reported success but {} is missing", request.output_name))
    } else {
        ItemStatus::Failed(format!("RC {status} (exit {exit_code}), {} was not produced", request.output_name))
    };
    Some((index, status))
}

/// Incremental reader of the journal RC appends to while it runs.
#[derive(Default)]
struct JournalTail {
    offset: u64,
    partial: String,
}

impl JournalTail {
    fn read_lines(&mut self, path: &Path) -> Vec<String> {
        let Ok(mut file) = File::open(path) else {
            return Vec::new();
        };
        if file.seek(SeekFrom::Start(self.offset)).is_err() {
            return Vec::new();
        }
        let mut bytes = Vec::new();
        if file.read_to_end(&mut bytes).is_err() {
            return Vec::new();
        }
        self.offset += bytes.len() as u64;
        self.partial.push_str(&String::from_utf8_lossy(&bytes));
        let mut lines = Vec::new();
        while let Some(end) = self.partial.find('\n') {
            let line = self.partial[..end].trim_end_matches('\r').to_owned();
            self.partial.drain(..=end);
            if !line.is_empty() {
                lines.push(line);
            }
        }
        lines
    }
}

/// Temporary per-batch directory, removed on drop unless
/// `TEXPROC_RC_KEEP_TEMP=1` (keeps manifest, journal and RC log for debugging).
struct BatchDirectory {
    path: PathBuf,
}

impl BatchDirectory {
    fn create() -> Option<Self> {
        use std::collections::hash_map::RandomState;
        use std::hash::{BuildHasher, Hasher};
        for _ in 0..8 {
            let nonce = RandomState::new().build_hasher().finish();
            let path = std::env::temp_dir().join(format!("texproc-rc-{}-{nonce:016x}", std::process::id()));
            if fs::create_dir(&path).is_ok() {
                return Some(Self { path });
            }
        }
        None
    }
}

impl Drop for BatchDirectory {
    fn drop(&mut self) {
        let keep = std::env::var("TEXPROC_RC_KEEP_TEMP")
            .is_ok_and(|value| value == "1" || value.eq_ignore_ascii_case("true"));
        if !keep {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

/// Windows command-line quoting (CommandLineToArgvW rules), as RcProcess.cpp.
#[cfg_attr(not(windows), allow(dead_code))]
fn quote(value: &str) -> String {
    let mut result = String::from("\"");
    let mut slashes = 0;
    for ch in value.chars() {
        match ch {
            '\\' => slashes += 1,
            '"' => {
                result.push_str(&"\\".repeat(slashes * 2 + 1));
                result.push('"');
                slashes = 0;
            }
            other => {
                result.push_str(&"\\".repeat(slashes));
                slashes = 0;
                result.push(other);
            }
        }
    }
    result.push_str(&"\\".repeat(slashes * 2));
    result.push('"');
    result
}

/// Batch mode for `rc_exe`: `Manifest` when it was built with the rc-broker
/// patch, otherwise `None` (the direct one-process-per-file pool).
///
/// A stock 5.7.1 RC gets slower with every texture after the first in one
/// process (measured: ~2 s for the first 2048² Albedo, ~11 s for each one
/// after it, at any `/threads`), so its file-list batches lose to fresh
/// processes; `TEXPROC_RC_BATCH=list` still forces them. `TEXPROC_RC_BATCH=0`
/// disables batching even for a patched RC.
pub fn detect_mode(rc_exe: &Path) -> Option<BatchMode> {
    match std::env::var("TEXPROC_RC_BATCH").ok().as_deref().map(str::trim) {
        Some("0") | Some("false") => None,
        Some("list") => Some(BatchMode::FileList),
        _ if supports_manifest(rc_exe) => Some(BatchMode::Manifest),
        _ => None,
    }
}

/// Detected once per path from the option name in the binary.
fn supports_manifest(rc_exe: &Path) -> bool {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, bool>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(known) = cache.lock().expect("cache lock").get(rc_exe) {
        return *known;
    }
    let supported = fs::read(rc_exe).is_ok_and(|bytes| binary_mentions_batch_option(&bytes));
    cache.lock().expect("cache lock").insert(rc_exe.to_path_buf(), supported);
    supported
}

fn binary_mentions_batch_option(bytes: &[u8]) -> bool {
    const ASCII: &[u8] = b"rcbatchmanifest";
    let wide: Vec<u8> = ASCII.iter().flat_map(|&byte| [byte, 0]).collect();
    bytes.windows(ASCII.len()).any(|window| window.eq_ignore_ascii_case(ASCII))
        || bytes.windows(wide.len()).any(|window| window.eq_ignore_ascii_case(&wide))
}

fn total_physical_memory() -> u64 {
    #[cfg(windows)]
    {
        #[repr(C)]
        struct MemoryStatusEx {
            length: u32,
            memory_load: u32,
            total_phys: u64,
            avail_phys: u64,
            total_page_file: u64,
            avail_page_file: u64,
            total_virtual: u64,
            avail_virtual: u64,
            avail_extended_virtual: u64,
        }
        extern "system" {
            fn GlobalMemoryStatusEx(buffer: *mut MemoryStatusEx) -> i32;
        }
        // SAFETY: a zeroed MEMORYSTATUSEX with its length field set.
        let mut status: MemoryStatusEx = unsafe { std::mem::zeroed() };
        status.length = std::mem::size_of::<MemoryStatusEx>() as u32;
        if unsafe { GlobalMemoryStatusEx(&mut status) } != 0 && status.total_phys > 0 {
            return status.total_phys;
        }
    }
    16 * GIB
}

#[cfg(windows)]
mod job {
    use std::{ffi::c_void, os::windows::io::AsRawHandle, process::Child, ptr};

    const JOB_OBJECT_LIMIT_PROCESS_MEMORY: u32 = 0x0000_0100;
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;
    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: i32 = 9;

    #[repr(C)]
    #[derive(Default)]
    struct BasicLimitInformation {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct IoCounters {
        read_operation_count: u64,
        write_operation_count: u64,
        other_operation_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }

    #[repr(C)]
    #[derive(Default)]
    struct ExtendedLimitInformation {
        basic: BasicLimitInformation,
        io_info: IoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateJobObjectW(attributes: *mut c_void, name: *const u16) -> *mut c_void;
        fn SetInformationJobObject(job: *mut c_void, class: i32, info: *const c_void, length: u32) -> i32;
        fn AssignProcessToJobObject(job: *mut c_void, process: *mut c_void) -> i32;
        fn TerminateJobObject(job: *mut c_void, exit_code: u32) -> i32;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }

    /// Job Object owning one rc.exe child: closing it kills the child and
    /// anything it spawned; the per-process memory cap is the spawn budget.
    pub struct ChildJob(*mut c_void);

    // SAFETY: a job handle is a process-wide kernel handle usable from any thread.
    unsafe impl Send for ChildJob {}

    impl ChildJob {
        pub fn attach(child: &Child, memory_limit: u64) -> Option<Self> {
            // SAFETY: plain Win32 calls on handles we own; `info` outlives the call.
            unsafe {
                let handle = CreateJobObjectW(ptr::null_mut(), ptr::null());
                if handle.is_null() {
                    return None;
                }
                let job = Self(handle);
                let mut info = ExtendedLimitInformation::default();
                info.basic.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_PROCESS_MEMORY;
                info.process_memory_limit = usize::try_from(memory_limit).unwrap_or(usize::MAX);
                let configured = SetInformationJobObject(
                    job.0,
                    JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
                    (&info as *const ExtendedLimitInformation).cast(),
                    std::mem::size_of::<ExtendedLimitInformation>() as u32,
                ) != 0;
                if !configured || AssignProcessToJobObject(job.0, child.as_raw_handle().cast()) == 0 {
                    return None;
                }
                Some(job)
            }
        }

        pub fn terminate(&self) {
            // SAFETY: valid job handle owned by self.
            unsafe {
                TerminateJobObject(self.0, 1223); // ERROR_CANCELLED
            }
        }
    }

    impl Drop for ChildJob {
        fn drop(&mut self) {
            // SAFETY: valid job handle owned by self; closing kills remaining members.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

#[cfg(not(windows))]
mod job {
    use std::process::Child;

    pub struct ChildJob;

    impl ChildJob {
        pub fn attach(_child: &Child, _memory_limit: u64) -> Option<Self> {
            None
        }

        pub fn terminate(&self) {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// BrokerCoreTests.cpp: static policy vectors.
    #[test]
    fn default_policy_matches_broker_vectors() {
        let wp6 = select_default_policy(20, 96 * GIB, 2, 0, 0);
        assert_eq!(wp6, ResourcePolicy { total_child_memory_bytes: 32 * GIB, threads_per_child: 10 });
        let bounded = select_default_policy(8, 16 * GIB, 2, 0, 0);
        assert_eq!(bounded, ResourcePolicy { total_child_memory_bytes: 16 * GIB / 3, threads_per_child: 1 });
        let explicit = select_default_policy(20, 96 * GIB, 2, 8 * GIB, 3);
        assert_eq!(explicit, ResourcePolicy { total_child_memory_bytes: 8 * GIB, threads_per_child: 3 });
    }

    /// BrokerCoreTests.cpp: adaptive spawn budget vectors (20 CPUs, 32 GiB, 4 workers).
    #[test]
    fn spawn_budget_matches_broker_vectors() {
        let budget = |busy, items| select_spawn_budget(20, 32 * GIB, 4, busy, items);
        assert_eq!(budget(1, 64), SpawnBudget { threads: 16, child_memory_bytes: 32 * GIB });
        assert_eq!(budget(2, 64), SpawnBudget { threads: 10, child_memory_bytes: 16 * GIB });
        assert_eq!(budget(3, 64), SpawnBudget { threads: 6, child_memory_bytes: 32 * GIB / 3 });
        assert_eq!(budget(4, 64), SpawnBudget { threads: 5, child_memory_bytes: 8 * GIB });
        assert_eq!(budget(1, 2).threads, 4, "small batch keeps a feedable pool");
        assert_eq!(budget(0, 64), budget(1, 64), "zero busy workers counts as one");
        assert_eq!(select_spawn_budget(20, 32 * GIB, 0, 1, 64), budget(1, 64));
    }

    #[test]
    fn config_defaults_and_environment_overrides() {
        let config = SchedulerConfig::resolve(20, 96 * GIB, None, None, None);
        assert_eq!(config.workers, 4);
        assert!(config.adaptive);
        assert_eq!(config.policy.total_child_memory_bytes, 32 * GIB);
        assert_eq!(SchedulerConfig::resolve(4, 8 * GIB, None, None, None).workers, 2);
        let tuned = SchedulerConfig::resolve(20, 96 * GIB, Some("3"), Some("8192"), Some("0"));
        assert_eq!((tuned.workers, tuned.adaptive), (3, false));
        assert_eq!(tuned.policy.total_child_memory_bytes, 8 * GIB);
        // Out-of-range values fall back to the defaults.
        let invalid = SchedulerConfig::resolve(20, 96 * GIB, Some("99"), Some("1"), None);
        assert_eq!((invalid.workers, invalid.policy.total_child_memory_bytes), (4, 32 * GIB));
    }

    fn request(input: &str, bytes: u64, refresh: &str) -> RcRequest {
        RcRequest {
            input: PathBuf::from(input),
            target_root: PathBuf::from(r"C:\out"),
            output_name: Path::new(input).with_extension("dds").file_name().unwrap().to_string_lossy().into_owned(),
            options: BTreeMap::from([("refresh".to_owned(), refresh.to_owned())]),
            estimated_bytes: bytes,
        }
    }

    /// BrokerCoreTests.cpp: compatible requests batch together, incompatible
    /// ones stay queued, an oversized seed goes alone, duplicates are kept.
    #[test]
    fn drain_groups_compatible_requests_within_limits() {
        let mut queue = VecDeque::from(vec![
            (0, request(r"C:\in\a.tif", 10, "1")),
            (1, request(r"C:\in\b.hdr", 10, "1")),
            (2, request(r"C:\in\a.tif", 10, "1")),
            (3, request(r"C:\in\c.TIF", 10, "2")),
        ]);
        let batch = drain_compatible(&mut queue);
        assert_eq!(batch.iter().map(|(index, _)| *index).collect::<Vec<_>>(), [0, 2]);
        assert_eq!(queue.len(), 2);

        let big = MAX_BATCH_ESTIMATED_BYTES * 2;
        let mut weighted = VecDeque::from(vec![(0, request(r"C:\in\a.tif", big, "1")), (1, request(r"C:\in\b.tif", 10, "1"))]);
        assert_eq!(drain_compatible(&mut weighted).len(), 1, "oversized seed admitted alone");
        assert_eq!(weighted.len(), 1);

        let mut many = (0..MAX_BATCH_ITEMS + 5).map(|index| (index, request(r"C:\in\x.tif", 1, "1"))).collect::<VecDeque<_>>();
        assert_eq!(drain_compatible(&mut many).len(), MAX_BATCH_ITEMS);
        assert_eq!(many.len(), 5);
    }

    #[test]
    fn manifest_carries_shared_options_threads_and_items() {
        let batch = vec![(7, request(r"C:\in\a.tif", 1, "1")), (9, request(r"C:\in\b.tif", 1, "1"))];
        let manifest: Value = serde_json::from_str(&manifest_json(&batch, 6)).unwrap();
        assert_eq!(manifest["schema"], "cry-rc-manifest/1");
        assert_eq!(manifest["global"]["options"]["threads"], "6");
        assert_eq!(manifest["global"]["options"]["refresh"], "1");
        assert_eq!(manifest["items"][1]["id"], "item-0001");
        assert_eq!(manifest["items"][1]["input"], r"C:\in\b.tif");
        assert_eq!(manifest["items"][1]["targetroot"], r"C:\out");
        assert_eq!(manifest["items"][1]["overwritefilename"], "b.dds");
    }

    #[test]
    fn journal_lines_map_to_requests_and_check_outputs() {
        let dir = std::env::temp_dir().join(format!("texproc-rcbatch-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let mut ok = request(&dir.join("ok.tif").to_string_lossy(), 1, "1");
        ok.target_root = dir.clone();
        let mut missing = request(&dir.join("gone.tif").to_string_lossy(), 1, "1");
        missing.target_root = dir.clone();
        fs::write(dir.join("ok.dds"), b"dds").unwrap();
        let batch = vec![(3, ok), (5, missing)];
        let ids = HashMap::from([("item-0000".to_owned(), 3), ("item-0001".to_owned(), 5)]);
        let line = |id: &str, status: &str| format!(
            "{{\"schema\":\"cry-rc-result/1\",\"id\":\"{id}\",\"status\":\"{status}\",\"exitCode\":0,\"outputs\":[],\"durationMs\":1}}"
        );
        assert_eq!(parse_result_line(&line("item-0000", "success"), &ids, &batch), Some((3, ItemStatus::Succeeded)));
        assert!(matches!(parse_result_line(&line("item-0001", "success"), &ids, &batch), Some((5, ItemStatus::Failed(_)))));
        assert!(matches!(parse_result_line(&line("item-0001", "out-of-memory"), &ids, &batch), Some((5, ItemStatus::Failed(_)))));
        assert_eq!(parse_result_line(&line("item-0009", "success"), &ids, &batch), None, "unknown id");
        assert_eq!(parse_result_line("not json", &ids, &batch), None);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn journal_tail_returns_only_complete_new_lines() {
        let dir = std::env::temp_dir().join(format!("texproc-rctail-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("results.jsonl");
        let mut tail = JournalTail::default();
        assert!(tail.read_lines(&path).is_empty(), "missing journal is not an error");
        fs::write(&path, "one\ntw").unwrap();
        assert_eq!(tail.read_lines(&path), ["one"]);
        fs::write(&path, "one\ntwo\nthree\n").unwrap();
        assert_eq!(tail.read_lines(&path), ["two", "three"]);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn quoting_follows_command_line_to_argv_rules() {
        assert_eq!(quote(r"C:\a b\m.json"), r#""C:\a b\m.json""#);
        assert_eq!(quote(r"C:\dir\"), r#""C:\dir\\""#);
        assert_eq!(quote(r#"a"b"#), r#""a\"b""#);
    }

    #[test]
    fn batch_mode_detection_reads_the_option_name() {
        assert!(binary_mentions_batch_option(b"..../RCBATCHMANIFEST=..."));
        let wide: Vec<u8> = "rcbatchmanifest".bytes().flat_map(|byte| [byte, 0]).collect();
        assert!(binary_mentions_batch_option(&wide));
        assert!(!binary_mentions_batch_option(b"stock rc.exe /refresh /userdialog"));
    }

    /// End-to-end with a fake `rc.exe` that cannot run manifests: every
    /// request comes back unfinished for the direct fallback.
    #[cfg(windows)]
    #[test]
    fn a_child_without_journal_leaves_every_request_unfinished() {
        let fake = PathBuf::from(std::env::var("ComSpec").unwrap_or_else(|_| r"C:\Windows\System32\cmd.exe".into()));
        let requests = vec![request(r"C:\in\a.tif", 1, "1"), request(r"C:\in\b.tif", 1, "1")];
        let config = SchedulerConfig::resolve(8, 16 * GIB, Some("2"), None, None);
        for mode in [BatchMode::Manifest, BatchMode::FileList] {
            let report = run(&fake, mode, &requests, &config, &AtomicBool::new(false), |_, _| {});
            assert!(report.results.is_empty(), "{mode:?}");
            assert_eq!(report.unfinished, [0, 1], "{mode:?}");
        }
    }

    /// Real RC, file-list mode: every listed TIFF becomes a DDS, reported as it
    /// lands; a non-ASCII name is left for the direct path. Ignored by default:
    ///   set CE_RC_EXE=...\Tools\rc\rc.exe
    ///   cargo test -p texproc-gui --release -- --ignored --nocapture real_rc_file_list
    #[test]
    #[ignore = "requires a real rc.exe in CE_RC_EXE"]
    fn real_rc_file_list_batch_converts_every_file() {
        let rc = PathBuf::from(std::env::var("CE_RC_EXE").expect("CE_RC_EXE"));
        let count: usize = std::env::var("TEXPROC_RC_TEST_COUNT").ok().and_then(|v| v.parse().ok()).unwrap_or(24);
        let size: u32 = std::env::var("TEXPROC_RC_TEST_SIZE").ok().and_then(|v| v.parse().ok()).unwrap_or(1024);
        let dir = std::env::temp_dir().join(format!("texproc-realrc-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mut names = (0..count).map(|index| format!("Tex{index:03}_diff.tif")).collect::<Vec<_>>();
        names.push("石頭_diff.tif".to_owned());
        let pixels = (size * size) as usize;
        for (index, name) in names.iter().enumerate() {
            let planes = (0..3)
                .map(|channel| (0..pixels).map(|p| ((p + index * 31 + channel * 97) % 251) as f32 / 250.0).collect())
                .collect();
            texproc::write_tiff_lzw(dir.join(name), &texproc::PlanarImage::new(size, size, planes).unwrap()).unwrap();
        }
        let requests = names.iter().map(|name| RcRequest::dds(&dir.join(name)).unwrap()).collect::<Vec<_>>();
        let config = SchedulerConfig::from_environment();
        let started = std::time::Instant::now();
        let mut first_report = None;
        let report = run(&rc, BatchMode::FileList, &requests, &config, &AtomicBool::new(false), |index, status| {
            first_report.get_or_insert(started.elapsed());
            eprintln!("{:>6.1}s {} {status:?}", started.elapsed().as_secs_f64(), names[index]);
        });
        eprintln!(
            "file-list batch: {} ok, unfinished {:?}, {} workers, {:.1}s total, first result after {:.1}s",
            report.results.len(),
            report.unfinished,
            report.workers,
            started.elapsed().as_secs_f64(),
            first_report.unwrap_or_default().as_secs_f64()
        );
        assert_eq!(report.unfinished, [count], "only the non-ASCII file is left for the direct path");
        assert_eq!(report.results.len(), count);
        assert!(report.results.values().all(|status| *status == ItemStatus::Succeeded));
        for name in &names[..count] {
            assert!(dir.join(name).with_extension("dds").is_file(), "{name} has no DDS");
        }
        if std::env::var_os("TEXPROC_KEEP_OUTPUT").is_none() {
            fs::remove_dir_all(&dir).ok();
        }
    }

    #[test]
    fn file_list_is_relative_to_the_source_root() {
        let batch = vec![(0, request(r"C:\out\a.tif", 1, "1")), (1, request(r"C:\out\sub\b.tif", 1, "1"))];
        assert_eq!(file_list(&batch, Path::new(r"C:\out")).unwrap(), "a.tif\r\nsub\\b.tif\r\n");
        assert!(file_list(&batch, Path::new(r"D:\elsewhere")).is_none());
    }

    #[test]
    fn only_ascii_inputs_inside_their_root_are_listed() {
        let mut inside = request(r"C:\in\a.tif", 1, "1");
        inside.target_root = PathBuf::from(r"C:\in");
        assert!(list_eligible(&inside));
        let mut unicode = request(r"C:\in\石頭.tif", 1, "1");
        unicode.target_root = PathBuf::from(r"C:\in");
        assert!(!list_eligible(&unicode), "non-ASCII names go to the direct path");
        assert!(!list_eligible(&request(r"C:\in\a.tif", 1, "1")), "input outside its root");
    }

    #[test]
    fn requests_in_different_folders_never_share_a_batch() {
        let mut other = request(r"C:\in\b.tif", 1, "1");
        other.target_root = PathBuf::from(r"C:\other");
        let mut queue = VecDeque::from(vec![(0, request(r"C:\in\a.tif", 1, "1")), (1, other)]);
        assert_eq!(drain_compatible(&mut queue).len(), 1);
    }

    #[test]
    fn output_watch_sets_old_outputs_aside_and_waits_for_a_stable_new_one() {
        let dir = std::env::temp_dir().join(format!("texproc-rcwatch-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mut old = request(&dir.join("old.tif").to_string_lossy(), 1, "1");
        old.target_root = dir.clone();
        let mut new = request(&dir.join("new.tif").to_string_lossy(), 1, "1");
        new.target_root = dir.clone();
        fs::write(dir.join("old.dds"), b"previous").unwrap();

        let mut watch = OutputWatch::new(&[(0, old), (1, new)], &dir.join("aside"));
        assert!(!dir.join("old.dds").exists(), "the previous output is set aside");
        assert!(watch.poll(true).is_empty(), "nothing was produced yet");
        fs::write(dir.join("new.dds"), b"dds").unwrap();
        assert!(watch.poll(false).is_empty(), "first sighting only records the size");
        assert_eq!(watch.poll(false), [1], "a stable size completes the item");
        watch.restore_unfinished();
        assert_eq!(fs::read(dir.join("old.dds")).unwrap(), b"previous", "unfinished item gets its output back");
        fs::remove_dir_all(dir).unwrap();
    }

}
