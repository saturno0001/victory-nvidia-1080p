//! `victory warm`: host pipelines made ahead of a run (`known_pipelines`), in
//! processes of their own: a compiler that crashes or hangs costs one pipeline.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use victory_hle::known_pipelines as known;

/// Pipelines a process makes before another takes its place: the compiler's
/// and the translations' memory goes with it.
const AT_ONCE: usize = 40;
/// A pipeline that takes longer is taken for one the compiler hangs on.
const LONGEST: Duration = Duration::from_secs(180);

/// As the runs count one that takes long.
const SLOW_MS: f64 = 1000.0;

fn folder() -> Result<PathBuf> {
    let cfg = victory_core::Config::load()?;
    Ok(cfg.cache_subdir("shaders")?.with_file_name("pipelines"))
}

#[derive(clap::Args)]
pub struct Warm {
    /// Processes at once (default: two thirds of the logical cores).
    #[arg(long)]
    jobs: Option<usize>,
    /// At most this many pipelines.
    #[arg(long)]
    limit: Option<usize>,
    /// Those made before too.
    #[arg(long)]
    again: bool,
    /// Only the pipelines earlier runs drew with.
    #[arg(long)]
    used: bool,
    /// Write one batch to the application's D3D12 pipeline library.
    #[arg(long, conflicts_with_all = ["jobs", "again"])]
    library: bool,
    /// File of catalog keys in preparation order, one per line.
    #[arg(long, conflicts_with = "used")]
    keys: Option<PathBuf>,
    /// Verify the key list against the catalog without opening a D3D12 device.
    #[arg(long, requires = "keys", conflicts_with = "these")]
    plan: bool,
    /// Prepare the runtime's own shaders and pipelines on the local driver.
    #[arg(long, conflicts_with_all = ["jobs", "limit", "again", "used", "library", "keys", "plan", "these"])]
    auxiliary: bool,
    /// (What the processes it starts are given.)
    #[arg(long, hide = true)]
    these: Option<String>,
}

pub fn run(options: Warm) -> Result<()> {
    let Warm { jobs, limit, again, used, library, keys: keys_path, plan, auxiliary, these } = options;
    if auxiliary {
        let cfg = victory_core::Config::load()?;
        victory_hle::auxiliary::use_cache(cfg.cache_subdir("auxiliary-shaders")?);
        let (compiled, reused) = victory_hle::auxiliary::prepare()?;
        println!("Auxiliary shaders: {compiled} compiled, {reused} loaded from SSD.");
        return Ok(());
    }
    let dir = folder()?;
    if let Some(these) = these {
        return make(&dir, &these, library);
    }
    let began = Instant::now();
    let (keys, offsets) = known::keys_and_offsets(&dir);
    let requested = keys_path.map(|path| {
        let list = std::fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
        select_requested(&keys, &list).with_context(|| format!("check {}", path.display()))
    }).transpose()?;
    if plan {
        let requested = requested.as_deref().unwrap_or_default();
        println!("{} requested pipelines found in the catalog ({} entries)", requested.len(), keys.len());
        return Ok(());
    }
    let bad_file = dir.join("warm-bad.txt");
    let bad = std::fs::read_to_string(&bad_file).unwrap_or_default();
    let bad: HashSet<&str> = bad.lines().filter_map(|l| l.split_whitespace().next()).collect();
    let early = std::fs::read_to_string(dir.join("early-pipelines.txt")).unwrap_or_default();
    let early: HashSet<&str> = early.lines().collect();
    let history = std::fs::read_to_string(dir.join("slow-pipelines.txt")).unwrap_or_default();

    if library {
        let limit = limit.unwrap_or(128);
        anyhow::ensure!(limit <= 4096, "a library batch can contain at most 4096 pipelines");
        let strict = requested.is_some();
        let mut all = requested.unwrap_or_else(|| {
            select(&keys, &early, &HashSet::new(), &bad, used, true, &history)
        });
        anyhow::ensure!(!strict || all.len() <= limit, "{} requested pipelines exceed the library batch limit of {limit}", all.len());
        all.truncate(limit);
        return prepare_library(&keys, &all, strict);
    }

    victory_hle::known_pipelines::use_translations(dir.with_file_name("shaders"));
    let fingerprint = known::fingerprint();
    let done_file = dir.join("warm-done.txt");
    let listed = std::fs::read_to_string(&done_file).unwrap_or_default();
    let done: HashSet<_> = listed.lines().filter_map(|line| {
        let (of, key) = line.split_once(' ')?;
        (of == fingerprint).then_some(key)
    }).collect();
    let strict = requested.is_some();
    let mut all = if let Some(mut requested) = requested {
        requested.retain(|&n| again || !done.contains(keys[n].as_str()));
        requested
    } else {
        select(&keys, &early, &done, &bad, used, again, &history)
    };
    let limit = limit.unwrap_or(usize::MAX);
    anyhow::ensure!(!strict || all.len() <= limit, "{} outstanding requested pipelines exceed the batch limit of {limit}", all.len());
    all.truncate(limit);
    let cores = std::thread::available_parallelism().map_or(4, |n| n.get());
    let jobs = jobs.unwrap_or(cores * 2 / 3).max(1);
    println!(
        "{} pipelines known, {} made before ({fingerprint}), {} bad; {} to make, {jobs} processes",
        keys.len(),
        done.len(),
        bad.len(),
        all.len()
    );
    let chunks: Vec<&[usize]> = all.chunks(AT_ONCE).collect();
    let next = AtomicUsize::new(0);
    let state = Mutex::new((Vec::<f64>::new(), 0usize, 0usize));
    let done_out = Mutex::new(std::fs::OpenOptions::new().create(true).append(true).open(&done_file)?);
    // (Read back by the runs: these are made beside the others, not before.)
    let slow_out = Mutex::new(std::fs::OpenOptions::new().create(true).append(true).open(dir.join("slow-pipelines.txt"))?);
    let bad_out = Mutex::new(std::fs::OpenOptions::new().create(true).append(true).open(&bad_file)?);
    let stopped = AtomicBool::new(false);
    let compile_chunk = |mut rest: &[usize]| -> Result<()> {
        while !rest.is_empty() && !stopped.load(Ordering::Relaxed) {
            let (made, failure) = child(rest, &keys, Some(&offsets), |n, ms, there| {
                if ms >= SLOW_MS {
                    let _ = writeln!(lock(&slow_out), "\n{} {ms:.0}", keys[n]);
                }
                if there {
                    writeln!(lock(&done_out), "{fingerprint} {}", keys[n]).context("recording the warmed pipeline")?;
                } else if strict {
                    println!("pipeline {} did not produce a host pipeline", keys[n]);
                }
                let mut state = lock(&state);
                state.0.push(ms);
                state.1 += usize::from(!there);
                let count = state.0.len();
                if count.is_multiple_of(if strict { 8 } else { 1000 }) {
                    println!("{count} of {}, {:.0} s", all.len(), began.elapsed().as_secs_f64());
                }
                Ok(())
            })?;
            let Some(why) = failure else { break };
            // A failed worker identifies a pipeline only after it has started it.
            let failed = rest[made];
            println!("pipeline {failed} {}: {why}", keys[failed]);
            if !strict {
                writeln!(lock(&bad_out), "{} {why}", keys[failed]).context("recording the failed pipeline")?;
            }
            lock(&state).2 += 1;
            rest = &rest[made + 1..];
        }
        Ok(())
    };
    std::thread::scope(|s| -> Result<()> {
        let mut workers = Vec::new();
        for _ in 0..jobs.min(chunks.len()) {
            workers.push(s.spawn(|| -> Result<()> {
                while !stopped.load(Ordering::Relaxed)
                    && let Some(&chunk) = chunks.get(next.fetch_add(1, Ordering::Relaxed))
                {
                    if let Err(error) = compile_chunk(chunk) {
                        stopped.store(true, Ordering::Relaxed);
                        return Err(error);
                    }
                }
                Ok(())
            }));
        }
        for worker in workers {
            worker.join().expect("warm worker must not panic")?;
        }
        Ok(())
    })?;
    lock(&done_out).sync_data().context("saving the pipeline preparation progress")?;
    let (mut times, refused, crashed) = state.into_inner().unwrap_or_else(|e| e.into_inner());
    times.sort_by(f64::total_cmp);
    let at = |q: f64| times.get((times.len() as f64 * q) as usize).copied().unwrap_or(0.0);
    println!(
        "{} made in {:.0} s ({refused} have no host pipeline, {crashed} ended their process); ms each: median {:.1}, p90 {:.1}, p99 {:.1}, most {:.0}, sum {:.0} s",
        times.len(),
        began.elapsed().as_secs_f64(),
        at(0.5),
        at(0.9),
        at(0.99),
        times.last().copied().unwrap_or(0.0),
        times.iter().sum::<f64>() / 1e3
    );
    if strict {
        anyhow::ensure!(times.len() == all.len() && refused == 0 && crashed == 0, "requested pipeline preparation incomplete");
    }
    Ok(())
}

fn prepare_library(keys: &[String], selected: &[usize], strict: bool) -> Result<()> {
    if selected.is_empty() {
        println!("No selected pipelines in the catalog");
        return Ok(());
    }
    println!("Preparing {} known pipelines in the D3D12 library", selected.len());
    let began = Instant::now();
    let mut accepted = 0;
    let mut completed = 0usize;
    let (made, failure) = child(selected, keys, None, |_, _, there| {
        accepted += usize::from(there);
        completed += 1;
        if completed.is_multiple_of(16) {
            println!("{completed}/{} pipelines checked ({:.0} s)", selected.len(), began.elapsed().as_secs_f64());
        }
        Ok(())
    })?;
    if let Some(failure) = failure {
        let key = selected.get(made).map(|&n| keys[n].as_str()).unwrap_or("after compilation");
        anyhow::bail!("pipeline library preparation stopped at {key}: {failure}");
    }
    anyhow::ensure!(completed == selected.len(), "pipeline library worker checked {completed} of {} entries", selected.len());
    println!("{accepted}/{completed} pipelines accepted by the driver in {:.1} s", began.elapsed().as_secs_f64());
    anyhow::ensure!(!strict || accepted == completed, "requested pipeline preparation incomplete");
    Ok(())
}

fn select_requested(keys: &[String], list: &str) -> Result<Vec<usize>> {
    let mut catalog = HashMap::with_capacity(keys.len());
    for (index, key) in keys.iter().enumerate() {
        catalog.entry(key.as_str()).or_insert(index);
    }
    let mut seen = HashSet::new();
    let mut selected = Vec::new();
    let mut missing = Vec::new();
    for (line, text) in list.lines().enumerate() {
        let text = text.trim_start_matches('\u{feff}').trim();
        if text.is_empty() || text.starts_with('#') {
            continue;
        }
        anyhow::ensure!(text.len() == 32 && text.bytes().all(|b| b.is_ascii_hexdigit()), "invalid pipeline key on line {}", line + 1);
        let key = text.to_ascii_lowercase();
        if let Some(&index) = catalog.get(key.as_str()) {
            if seen.insert(index) {
                selected.push(index);
            }
        } else {
            missing.push(key);
        }
    }
    if let Some(first) = missing.first() {
        anyhow::bail!("{} requested keys missing from the catalog (first: {first})", missing.len());
    }
    anyhow::ensure!(!selected.is_empty(), "no requested pipeline keys");
    Ok(selected)
}

fn select(
    keys: &[String],
    early: &HashSet<&str>,
    done: &HashSet<&str>,
    bad: &HashSet<&str>,
    used: bool,
    again: bool,
    history: &str,
) -> Vec<usize> {
    let mut cost = HashMap::<&str, u64>::new();
    for (key, ms) in history.lines().filter_map(|line| line.split_once(' ')) {
        if let Ok(ms) = ms.trim().parse::<u64>() {
            let largest = cost.entry(key).or_default();
            *largest = (*largest).max(ms);
        }
    }
    let mut selected: Vec<usize> = (0..keys.len())
        .filter(|&n| {
            let key = keys[n].as_str();
            (again || !done.contains(key)) && !bad.contains(key) && (!used || early.contains(key))
        })
        .collect();
    selected.sort_by_key(|&n| {
        let key = keys[n].as_str();
        (!early.contains(key), Reverse(cost.get(key).copied().unwrap_or(0)), key)
    });
    selected
}

#[cfg(test)]
mod tests {
    use super::{WorkerProgress, select, select_requested};

    #[test]
    fn only_an_attempted_pipeline_gets_recorded_as_a_worker_failure() {
        let mut progress = WorkerProgress::new(&[17, 29]);
        assert!(progress.finish(Some("catalog could not be opened".into())).is_err());
        progress.observe("at 17", &mut |_, _, _| unreachable!()).unwrap();
        progress.observe("made 17 0.25 1", &mut |index, _, accepted| {
            assert_eq!((index, accepted), (17, true));
            Ok(())
        }).unwrap();
        assert!(progress.finish(Some("catalog changed".into())).is_err());
        progress.observe("at 29", &mut |_, _, _| unreachable!()).unwrap();
        assert_eq!(progress.finish(Some("compiler crashed".into())).unwrap(), (1, Some("compiler crashed".into())));
    }

    #[test]
    fn requested_pipelines_keep_trace_order_without_duplicates() {
        let keys = [
            "0b000000000000000000000000000000",
            "0a000000000000000000000000000000",
            "0c000000000000000000000000000000",
        ].map(String::from);
        let trace = "  # trace\r\n0A000000000000000000000000000000\r\n\r\n\
                     0a000000000000000000000000000000\n0b000000000000000000000000000000\n";
        assert_eq!(select_requested(&keys, trace).unwrap(), [1, 0]);
    }

    #[test]
    fn requested_pipelines_reject_unusable_manifests() {
        let keys = ["0b000000000000000000000000000000".to_owned()];
        assert!(select_requested(&keys, "# empty\n").is_err());
        assert!(select_requested(&keys, "invalid").is_err());
        let missing = "0d000000000000000000000000000000";
        let trace = format!("{}\n{missing}\n", keys[0]);
        assert!(select_requested(&keys, &trace).unwrap_err().to_string().contains(missing));
    }

    #[test]
    fn expensive_used_pipelines_go_first() {
        let keys = ["already", "bad", "cheap", "first", "second", "unused"].map(String::from);
        let early = ["already", "bad", "cheap", "first", "second"].into();
        let done = ["already"].into();
        let bad = ["bad"].into();
        let history = "first 4200\nsecond 9200\nsecond 1000\ncheap bad\nunused 9900\nbad 8000\n";
        assert_eq!(select(&keys, &early, &done, &bad, true, false, history), [4, 3, 2]);
        assert_eq!(select(&keys, &early, &done, &bad, false, false, history), [4, 3, 2, 5]);
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// One worker reports each requested index before and after attempting it.
struct WorkerProgress<'a> {
    requested: &'a [usize],
    completed: usize,
    started: bool,
}

impl<'a> WorkerProgress<'a> {
    fn new(requested: &'a [usize]) -> Self {
        Self { requested, completed: 0, started: false }
    }

    fn observe(&mut self, line: &str, each: &mut impl FnMut(usize, f64, bool) -> Result<()>) -> Result<()> {
        let mut words = line.split_ascii_whitespace();
        let message = words.next();
        if !matches!(message, Some("at" | "made")) {
            return Ok(());
        }
        let index: usize = words.next().context("pipeline index missing from worker output")?.parse()?;
        ensure!(self.requested.get(self.completed) == Some(&index), "unexpected pipeline index {index} from worker");
        if message == Some("at") {
            ensure!(!self.started && words.next().is_none(), "unexpected start of pipeline {index}");
            self.started = true;
            return Ok(());
        }
        ensure!(self.started, "worker reported pipeline {index} before starting it");
        let elapsed: f64 = words.next().context("elapsed time missing from worker output")?.parse()?;
        let compiled = match words.next() {
            Some("0") => false,
            Some("1") => true,
            _ => anyhow::bail!("invalid compilation result for pipeline {index}"),
        };
        ensure!(elapsed.is_finite() && elapsed >= 0.0 && words.next().is_none(), "invalid timing for pipeline {index}");
        each(index, elapsed, compiled)?;
        self.completed += 1;
        self.started = false;
        Ok(())
    }

    fn finish(&self, failure: Option<String>) -> Result<(usize, Option<String>)> {
        if let Some(reason) = &failure {
            ensure!(self.started, "warm worker failed outside a pipeline: {reason}");
        } else {
            ensure!(self.completed == self.requested.len(), "warm worker completed {} of {} requested pipelines",
                self.completed, self.requested.len());
        }
        Ok((self.completed, failure))
    }
}

/// Has a process make `these`. Recoverable driver failures identify an active pipeline.
fn child(
    these: &[usize],
    keys: &[String],
    offsets: Option<&[u64]>,
    mut each: impl FnMut(usize, f64, bool) -> Result<()>,
) -> Result<(usize, Option<String>)> {
    let library = offsets.is_none();
    let list: Vec<String> = match offsets {
        Some(offsets) => these.iter().map(|&n| format!("{n}:{}:{}", offsets[n], keys[n])).collect(),
        None => these.iter().map(usize::to_string).collect(),
    };
    use std::os::windows::process::CommandExt;
    const IDLE_PRIORITY_CLASS: u32 = 0x40;
    let mut command = Command::new(std::env::current_exe()?);
    command.args(["warm", "--these", &list.join(",")]);
    let stderr = if library { command.arg("--library"); Stdio::inherit() } else { Stdio::null() };
    let mut process = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(stderr)
        .creation_flags(IDLE_PRIORITY_CLASS)
        .spawn()
        .context("starting a warm worker")?;
    let out = process.stdout.take().expect("the worker standard output is piped");
    let process = Mutex::new(process);
    let (heard, over) = (Mutex::new(Instant::now()), AtomicBool::new(false));
    let hung = AtomicBool::new(false);
    let mut progress = WorkerProgress::new(these);
    let observation = std::thread::scope(|s| {
        let watchdog = s.spawn(|| {
            while !over.load(Ordering::Relaxed) {
                std::thread::park_timeout(Duration::from_millis(500));
                if !over.load(Ordering::Relaxed) && lock(&heard).elapsed() > LONGEST {
                    hung.store(true, Ordering::Relaxed);
                    let _ = lock(&process).kill();
                    return;
                }
            }
        });
        let observed = BufReader::new(out).lines().try_for_each(|line| -> Result<()> {
            let line = line.context("reading warm worker output")?;
            *lock(&heard) = Instant::now();
            progress.observe(&line, &mut each)
        });
        if observed.is_err() {
            let _ = lock(&process).kill();
        }
        over.store(true, Ordering::Relaxed);
        watchdog.thread().unpark();
        observed
    });
    let status = lock(&process).wait().context("waiting for a warm worker");
    observation?;
    let status = status?;
    let failure = if hung.load(Ordering::Relaxed) {
        Some(format!("hung for {} s", LONGEST.as_secs()))
    } else {
        (!status.success()).then(|| status.to_string())
    };
    progress.finish(failure)
}

/// What such a process does.
fn make(dir: &Path, these: &str, library: bool) -> Result<()> {
    let cfg = victory_core::Config::load()?;
    victory_hle::known_pipelines::use_translations(cfg.cache_subdir("shaders")?);
    if library {
        known::use_library(dir.to_owned());
    }
    let mut out = std::io::stdout();
    let mut completed = 0;
    let mut note = |n, came| {
        let told = match came {
            None => writeln!(out, "at {n}"),
            Some((ms, there)) => {
                completed += 1;
                writeln!(out, "made {n} {ms:.2} {}", u8::from(there))
            }
        };
        if told.and_then(|()| out.flush()).is_err() {
            // Whoever asked is gone.
            std::process::exit(1);
        }
    };
    let requested = if these.contains(':') {
        let pipelines = these.split(',').map(indexed_pipeline).collect::<Result<Vec<_>>>()?;
        known::make_at(dir, &pipelines, &mut note)?;
        pipelines.len()
    } else {
        let indices = these.split(',').map(|n| n.parse().context("--these")).collect::<Result<Vec<usize>>>()?;
        known::make(dir, &indices, note);
        indices.len()
    };
    ensure!(completed == requested, "warm worker completed {completed} of {requested} requested pipelines");
    if library {
        let (loaded, created, bytes) = known::save_library()?;
        eprintln!("D3D12 library: {loaded} loads, {created} creates, {bytes} bytes saved");
    }
    // End without waiting for the host's threads.
    let _ = out.flush();
    std::process::exit(0)
}

fn indexed_pipeline(entry: &str) -> Result<known::IndexedPipeline<'_>> {
    let (index, location) = entry.split_once(':').context("expected an indexed pipeline")?;
    let (offset, key) = location.split_once(':').context("expected a pipeline offset and key")?;
    ensure!(key.len() == 32 && key.bytes().all(|c| c.is_ascii_hexdigit()), "invalid indexed pipeline key");
    Ok(known::IndexedPipeline { index: index.parse()?, offset: offset.parse()?, key })
}
