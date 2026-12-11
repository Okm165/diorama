//! The binaries' shared boot conventions: the logging init (the workspace's
//! one env read besides the loader's), the measured worker stack budget, and
//! the fatal-error report.
//!
//! One home so the binaries (`diorama-mainnet-engine`, `diorama-venue-engine`,
//! `diorama-venue-service`, `diorama-pool-keeper`, `diorama-cctp-bridge`) cannot drift: the measured facts below are the
//! engine's, and the others inherit them deliberately — one budget for every
//! binary is one thing to know.
use std::error::Error as StdError;

/// Worker stack budget for every binary's tokio runtime.
///
/// Debug builds give every by-value temporary its own stack slot: the removed
/// blob/KZG pipeline (M's replay) needed ~2.1 MiB there (measured:
/// `repair_proofs` 1.28 MiB + `validate_sidecars` 0.64 MiB, `encode_blob_tx`
/// 1.29 MiB) — exactly tokio's 2 MiB worker default, so the first blob block
/// overflowed it. The pipeline is gone (the BAL carries every effect), but
/// the budget stays: it costs address space, not resident memory, and one
/// by-value block type in a future path would overflow the default again in
/// debug builds.
pub(crate) const WORKER_STACK_SIZE: usize = 16 * 1024 * 1024;

/// The budget must keep headroom over the measured ~2.1 MiB debug-build chain
/// (a compile-time fact, not a runtime test).
const _: () = assert!(WORKER_STACK_SIZE >= 8 * 1024 * 1024);

/// The filter when `RUST_LOG` is unset (or does not parse): every Diorama
/// crate at debug, their dependencies at info. `EnvFilter` matches a target
/// by prefix, so `diorama` is every `diorama_*` crate.
pub const DEFAULT_LOG_FILTER: &str = "info,diorama=debug";

/// `RUST_LOG`'s filter, or [`DEFAULT_LOG_FILTER`].
fn log_filter() -> tracing_subscriber::EnvFilter {
    tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(DEFAULT_LOG_FILTER))
}

/// Install the tracing subscriber. `DIORAMA_LOG_JSON` selects the JSON form
/// (any value but `0`); `RUST_LOG` filters (default [`DEFAULT_LOG_FILTER`]).
///
/// This is the one env read outside the config loader — a *logging* concern,
/// not configuration — and it lives here because every binary must read it
/// the same way (the loader's rule, applied to the boot step).
pub fn init_logging() {
    use tracing_subscriber::fmt;
    let json = std::env::var("DIORAMA_LOG_JSON")
        .map(|v| v != "0")
        .unwrap_or(false);
    if json {
        fmt().with_env_filter(log_filter()).json().init();
    } else {
        fmt().with_env_filter(log_filter()).init();
    }
}

/// What the code under a test logged, line for line as a process prints it
/// (the plain form, without the time), for the laws a log line states. The
/// capture holds for the current thread (a `#[tokio::test]` runtime's) until
/// it is dropped.
pub struct Captured {
    text: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
    _guard: tracing::subscriber::DefaultGuard,
}

/// One write into a [`Captured`] buffer.
struct CapturedWriter(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for CapturedWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if let Ok(mut text) = self.0.lock() {
            text.extend_from_slice(bytes);
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Captured {
    /// Capture what `filter` (an `EnvFilter` directive, `"debug"`) lets through.
    #[must_use]
    pub fn start(filter: &str) -> Self {
        let text = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let writer = text.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .without_time()
            .with_env_filter(tracing_subscriber::EnvFilter::new(filter))
            .with_writer(move || CapturedWriter(writer.clone()))
            .finish();
        Self {
            text,
            _guard: tracing::subscriber::set_default(subscriber),
        }
    }

    /// Everything captured so far.
    #[must_use]
    pub fn text(&self) -> String {
        self.text
            .lock()
            .map(|text| String::from_utf8_lossy(&text).into_owned())
            .unwrap_or_default()
    }

    /// The captured lines that contain `needle`.
    #[must_use]
    pub fn lines(&self, needle: &str) -> Vec<String> {
        self.text().lines().filter(|line| line.contains(needle)).map(str::to_string).collect()
    }
}

/// Print a fatal error and its full cause chain: the typed sources are the
/// point (the operator sees the boundary that failed, not a flattened
/// string).
pub(crate) fn report_error(error: &dyn StdError) {
    eprintln!("Error: {error}");
    let mut source = error.source();
    while let Some(s) = source {
        eprintln!("  caused by: {s}");
        source = s.source();
    }
}

/// The default unit path every service boots from when `--config` is not
/// given.
pub const DEFAULT_UNIT_PATH: &str = "/etc/mirror/unit.toml";

/// Write a chain unit's anvil start values (`EVM_CHAIN_ID`, `FORK_OFFSET`,
/// `FORK_PIN` when the host sets one) to `out`, one `KEY=VALUE` line each:
/// the anvil pod sources the file instead of parsing TOML in a shell.
pub fn write_anvil_env(config: &std::path::Path, out: &std::path::Path) -> Result<(), crate::ConfigError> {
    let (unit, _) = crate::Unit::inspect(config)?;
    let lines = unit.anvil_env()?;
    std::fs::write(out, lines.join("\n") + "\n").map_err(|source| crate::ConfigError::Read {
        path: out.to_path_buf(),
        source,
    })
}

/// The shared service CLI: `run [--config <path>]`. Every service binary has
/// exactly one mode today and the unit file is its one flag, so the shape
/// is parsed here — one definition, and the four bins cannot drift apart in
/// usage. (The two engines' richer CLIs — `run` / `selftest`, plus the
/// mainnet's `rewind` — keep their own clap subcommands on top of the same
/// `run --config` shape, parsed through [`parse_cli`].)
pub(crate) fn service_config(args: &[String]) -> Result<std::path::PathBuf, String> {
    let mut rest = args.iter().map(String::as_str);
    match rest.next() {
        Some("run") => {}
        other => return Err(format!("usage: run [--config <path>] (got {other:?})")),
    }
    let mut config = std::path::PathBuf::from(DEFAULT_UNIT_PATH);
    while let Some(arg) = rest.next() {
        match arg {
            "--config" => match rest.next() {
                Some(path) => config = std::path::PathBuf::from(path),
                None => return Err("usage: run [--config <path>] (--config needs a path)".into()),
            },
            other => {
                return Err(format!(
                    "usage: run [--config <path>] (unexpected {other:?})"
                ))
            }
        }
    }
    Ok(config)
}

/// The plain services' entry: [`service_config`], with a malformed invocation
/// printing the usage on stderr and exiting 2 — the one place the exit code
/// and the stream are decided, so the bins cannot drift apart on it.
pub fn service_config_or_exit(args: &[String]) -> std::path::PathBuf {
    match service_config(args) {
        Ok(config) => config,
        Err(usage) => {
            eprintln!("{usage}");
            std::process::exit(2);
        }
    }
}

/// Parse a subcommand CLI from the raw args (the engines' shell): the binary
/// name is restored so `--help` and clap's errors name the service, never the
/// argv[0] path. The subcommands themselves are the owning crate's (the
/// engines' `run`/`selftest`, the mainnet's `rewind`); this is only the parse
/// shell every subcommand CLI shares.
pub fn parse_cli<T: clap::Parser>(name: &str, args: Vec<String>) -> T {
    T::parse_from(std::iter::once(name.to_string()).chain(args))
}

/// The selftest verdict is the process's exit code (the k8s Jobs read it):
/// one place, so the engines' selftest commands cannot drift on it.
pub fn exit_verdict(ok: bool) -> ! {
    std::process::exit(if ok { 0 } else { 1 })
}

/// How long the process waits, once its service future has returned (its final
/// saves done), for the tasks still on the runtime to stop before it exits.
///
/// Decided: a bounded wait. Rejected: dropping the runtime, which waits
/// without limit for any task inside a blocking call (a save's fsync, a
/// `spawn_blocking`); on 2026-12-10 22:40Z the Hyperliquid sim served nothing
/// from 2 s after its SIGTERM yet lived until its kill timed out at 22:43:24Z,
/// 3 min 55 s of outage for a restart. Five seconds is well inside the
/// pods' 30 s grace. Wrong if a task's own last write needs longer: that write
/// belongs in the service's final save, before this wait.
pub const SHUTDOWN_WITHIN: std::time::Duration = std::time::Duration::from_secs(5);

/// The shared `main()` shell: build the runtime with the measured worker-stack
/// budget, run the service future, report a fatal error with its cause chain,
/// then shut the runtime down within [`SHUTDOWN_WITHIN`].
/// The service future is the owning crate's entry (`main_entry`, or the
/// second service's `<service>_entry`) — the planes, boot orders and final
/// saves are the crates'; this is only the runtime shell every bin shares.
pub fn run_main<F, E>(service: F) -> std::process::ExitCode
where
    F: std::future::Future<Output = Result<(), E>>,
    E: StdError,
{
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_stack_size(WORKER_STACK_SIZE)
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => {
            report_error(&e);
            return std::process::ExitCode::FAILURE;
        }
    };
    let code = runtime.block_on(async move {
        match service.await {
            Ok(()) => std::process::ExitCode::SUCCESS,
            Err(e) => {
                report_error(&e);
                std::process::ExitCode::FAILURE
            }
        }
    });
    runtime.shutdown_timeout(SHUTDOWN_WITHIN);
    code
}

/// Run a call that may wait on the disk (or on a lock another thread holds
/// while it waits on the disk) without taking the runtime's I/O with it.
///
/// A worker of the multi-thread runtime that returns from the I/O driver with
/// one ready task runs it without waking another worker, so while that task
/// blocks in a syscall nothing polls the driver: no connection is accepted, no
/// response is read and no timer fires, on any task, until the syscall
/// returns. Measured 2026-11-26 on the mirror node under build load: in 363
/// saves over 7 minutes an `fsync` of a 2 KiB file took up to 3.3 s and the
/// directory `fsync` after it up to 3.9 s (medians 34 ms and 11 ms), and each
/// engine's `/livez` — a handler that returns a constant — answered in up to
/// 12.3 s, with one thread in uninterruptible disk wait for the whole of every
/// stall. With no thread in disk wait every answer came within 65 ms. The
/// kubelet read the stalls as a dead process and restarted the chain-1 block
/// producer.
///
/// `block_in_place` hands the worker's run queue and its turn at the driver to
/// another thread before the call and takes a worker back after it, so the
/// caller still waits for the disk and every other task keeps running. On the
/// service's own thread (the `block_on` in [`run_main`]), inside another
/// `off_worker`, or outside a runtime it is the plain call. A current-thread
/// runtime (the unit tests) has no second thread to hand to, so the call runs
/// where it is.
pub fn off_worker<T>(blocking: impl FnOnce() -> T) -> T {
    let multi_thread = tokio::runtime::Handle::try_current().is_ok_and(|runtime| {
        runtime.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread
    });
    if multi_thread {
        tokio::task::block_in_place(blocking)
    } else {
        blocking()
    }
}

/// Wait for a shutdown signal: SIGINT (Ctrl-C) **or SIGTERM**.
///
/// Kubernetes sends SIGTERM on pod termination (then SIGKILL after the grace
/// period), so a `tokio::signal::ctrl_c`-only wait — which listens for SIGINT
/// — would never fire under a rollout and the graceful path would be dead
/// code in production. Measured 2026-10-23: no service log had ever shown its
/// "shutdown signal received" line, because every `kill` is SIGTERM.
pub async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c().await.ok();
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sig) => {
                sig.recv().await;
            }
            Err(e) => {
                tracing::warn!(error = %e, "SIGTERM handler unavailable; SIGINT still shuts down");
                std::future::pending::<()>().await;
            }
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
}

/// The shared wall clock, defined once in the lowest crate every process
/// links (`diorama_anvil::now_ms`).
pub use diorama_anvil::now_ms;

#[cfg(test)]
mod tests {
    use super::*;

    /// Law: a service exits within [`SHUTDOWN_WITHIN`] of its future
    /// returning, whatever a task it left on the runtime is doing: here a
    /// blocking call of a minute (2026-12-10 22:40Z: a sim that stopped
    /// serving at its SIGTERM lived 3 min 55 s until its kill timed out).
    #[test]
    fn a_service_exits_within_its_bound_whatever_a_task_is_doing() {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let code = run_main(async {
                tokio::task::spawn_blocking(|| std::thread::sleep(std::time::Duration::from_secs(60)));
                tokio::task::yield_now().await;
                Ok::<(), std::io::Error>(())
            });
            let _ = tx.send(code);
        });
        let bound = SHUTDOWN_WITHIN + std::time::Duration::from_secs(5);
        assert!(rx.recv_timeout(bound).is_ok(), "the process still waited on its task after {bound:?}");
    }

    /// Law: with `RUST_LOG` unset every Diorama crate logs at debug (its
    /// payload lines) while a dependency stays at info.
    #[test]
    fn the_default_filter_is_debug_for_every_diorama_crate_only() {
        let logs = Captured::start(DEFAULT_LOG_FILTER);
        tracing::debug!(target: "diorama_lighter::gateway", "a diorama payload");
        tracing::debug!(target: "diorama_cctp", "a bridge payload");
        tracing::debug!(target: "hyper::proto", "a dependency's chatter");
        tracing::info!(target: "hyper::proto", "a dependency's info");
        let text = logs.text();
        assert!(text.contains("a diorama payload") && text.contains("a bridge payload"), "{text}");
        assert!(!text.contains("chatter") && text.contains("a dependency's info"), "{text}");
    }

    #[test]
    fn report_error_walks_the_whole_chain() {
        #[derive(Debug)]
        struct Layer(Option<Box<dyn StdError + Send + Sync>>);
        impl std::fmt::Display for Layer {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, "layer")
            }
        }
        impl StdError for Layer {
            fn source(&self) -> Option<&(dyn StdError + 'static)> {
                self.0
                    .as_ref()
                    .map(|b| b.as_ref() as &(dyn StdError + 'static))
            }
        }
        // The chain walks without panicking; the print goes to stderr.
        let root = Layer(None);
        let outer = Layer(Some(Box::new(root)));
        report_error(&outer);
    }

    /// When the timer of the short sleep fired, measured from the start, and
    /// when the blocking call returned: one task sleeps `BLOCK_AFTER` and then
    /// blocks its thread for `BLOCK_FOR` through `block`, another sleeps
    /// `TIMER_DUE`, which falls inside the first one's blocking call.
    fn timer_during_a_blocking_call(
        block: fn(Box<dyn FnOnce() + Send>),
    ) -> (std::time::Duration, std::time::Duration) {
        const BLOCK_AFTER: std::time::Duration = std::time::Duration::from_millis(50);
        const TIMER_DUE: std::time::Duration = std::time::Duration::from_millis(150);
        const BLOCK_FOR: std::time::Duration = std::time::Duration::from_millis(600);
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async move {
            let start = std::time::Instant::now();
            let blocker = tokio::spawn(async move {
                // The wake comes from the driver and is the only ready task,
                // which is how the engine's apply loop is woken by its RPC.
                tokio::time::sleep(BLOCK_AFTER).await;
                block(Box::new(move || std::thread::sleep(BLOCK_FOR)));
                start.elapsed()
            });
            let timer = tokio::spawn(async move {
                tokio::time::sleep(TIMER_DUE).await;
                start.elapsed()
            });
            (timer.await.unwrap(), blocker.await.unwrap())
        })
    }

    /// The defect this module's `off_worker` exists for, and its fix, on the
    /// runtime the services run on. A blocking call made directly on a worker
    /// holds every timer (and every socket) of the runtime until it returns;
    /// the same call through `off_worker` holds only its caller.
    #[test]
    fn a_blocking_call_through_off_worker_does_not_hold_the_runtime() {
        let (fired, returned) = timer_during_a_blocking_call(off_worker);
        assert!(
            fired < returned,
            "the 150 ms timer fired at {fired:?}, after the blocking call returned at {returned:?}: \
             the runtime's driver was not polled while the call blocked"
        );
    }

    #[test]
    fn off_worker_is_the_plain_call_where_there_is_no_worker_to_hand_to() {
        // Outside a runtime.
        assert_eq!(off_worker(|| 7), 7);
        // On a current-thread runtime, where `block_in_place` would panic.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        assert_eq!(runtime.block_on(async { off_worker(|| 7) }), 7);
        // On the multi-thread runtime's own `block_on` thread, and nested.
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .build()
            .unwrap();
        assert_eq!(
            runtime.block_on(async { off_worker(|| off_worker(|| 7)) }),
            7
        );
        let nested = runtime.block_on(async {
            tokio::spawn(async { off_worker(|| off_worker(|| 7)) })
                .await
                .unwrap()
        });
        assert_eq!(nested, 7);
    }
}
