use std::{
    env,
    fmt,
    io::{
        self,
        IsTerminal,
    },
    panic,
    process,
    sync::OnceLock,
};

use anyhow::{
    Context,
    bail,
};
use tracing::{
    Event,
    Metadata,
    Subscriber,
    dispatcher,
    level_filters::LevelFilter,
    subscriber::NoSubscriber,
};
use tracing_log::{
    AsLog,
    LogTracer,
    NormalizeEvent,
};
use tracing_subscriber::{
    EnvFilter,
    Layer,
    Registry,
    field::RecordFields,
    filter::FilterExt,
    fmt::{
        FormatEvent,
        FormatFields,
        format::{
            self,
            DefaultFields,
            Writer,
        },
    },
    layer::{
        self,
        Filter,
        SubscriberExt,
    },
    registry,
    registry::LookupSpan,
};

pub mod options;
mod queue;
mod sink;
mod timer;
mod worker;

use self::{
    options::{
        LoggerAnsiMode,
        LoggerConsoleStream,
        LoggerInitOptions,
        LoggerQueueOptions,
    },
    queue::LoggerCommand,
    sink::{
        FileSink,
        TARGET_SEPARATOR,
        console_sink,
    },
    timer::LoggerTimer,
    worker::{
        LoggerWorkerGuard,
        flush_worker,
        spawn_worker,
    },
};

type BoxedLayer<S> = Box<dyn Layer<S> + Send + Sync + 'static>;

/// Lets code without the guard flush the workers [`init_logger`] started.
static GLOBAL_WORKERS: OnceLock<Box<[std::sync::mpsc::SyncSender<LoggerCommand>]>> = OnceLock::new();

/// Tracing caches span fields by formatter type. Distinct types isolate each output's ANSI setting
/// from the other output and from any caller-supplied `fmt` layer.
#[derive(Debug, Default)]
struct OutputFields<const FILE: bool>(DefaultFields);

impl<'writer, const FILE: bool> FormatFields<'writer> for OutputFields<FILE> {
    fn format_fields<R: RecordFields>(&self, writer: Writer<'writer>, fields: R) -> fmt::Result {
        self.0.format_fields(writer, fields)
    }
}

/// The default `sometimes` interest forces a fresh per-layer check after a standalone
/// `tracing::enabled!` or `log::log_enabled!` probe (tokio-rs/tracing#2519).
#[derive(Debug)]
struct AskEachTimeFilter;

impl<S> Filter<S> for AskEachTimeFilter {
    fn enabled(&self, _: &Metadata<'_>, _: &layer::Context<'_, S>) -> bool {
        true
    }

    fn max_level_hint(&self) -> Option<LevelFilter> {
        Some(LevelFilter::TRACE)
    }
}

/// The file worker routes on the prefix. Bridged events need normalization to recover the original
/// target from the shared `log` callsite.
#[derive(Debug)]
struct TargetPrefixedFormat<F>(F);

impl<S, N, F> FormatEvent<S, N> for TargetPrefixedFormat<F>
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'writer> FormatFields<'writer> + 'static,
    F: FormatEvent<S, N>,
{
    fn format_event(
        &self,
        ctx: &tracing_subscriber::fmt::FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &Event<'_>,
    ) -> fmt::Result {
        let normalized_metadata = event.normalized_metadata();
        let metadata = normalized_metadata.as_ref().unwrap_or_else(|| event.metadata());
        writer.write_str(metadata.target())?;
        writer.write_char(char::from(TARGET_SEPARATOR))?;
        self.0.format_event(ctx, writer, event)
    }
}

/// Drop flushes and joins the workers. Use [`LoggerGuard::shutdown`] to observe worker panics.
/// [`process::exit`] skips Drop; flush first, or use [`exit`] when the logger came from [`init_logger`].
/// Release any lock on the configured console stream before flushing, shutting down, or dropping
/// the guard. The caller waits for the worker to acquire that lock.
#[derive(Debug)]
#[must_use = "dropping the guard shuts down the logger workers"]
pub struct LoggerGuard {
    workers: Vec<LoggerWorkerGuard>,
}

impl Drop for LoggerGuard {
    fn drop(&mut self) {
        for worker in &mut self.workers {
            let _ = worker.shutdown();
        }
    }
}

impl LoggerGuard {
    /// Returns the total of events discarded by each output because its queue was full or its worker had
    /// stopped; an event dropped by both outputs counts twice.
    pub fn dropped_count(&self) -> u64 {
        self.workers.iter().map(LoggerWorkerGuard::dropped_count).sum()
    }

    /// Waits for the background workers to process earlier messages and flush their sinks.
    /// Sink I/O errors are discarded.
    ///
    /// # Errors
    ///
    /// Fails if a worker thread has panicked.
    pub fn flush(&self) -> anyhow::Result<()> {
        self.workers.iter().try_for_each(LoggerWorkerGuard::flush)
    }

    /// # Errors
    ///
    /// Fails at the first worker thread that panicked; the remaining workers are still shut down when the
    /// guard drops.
    pub fn shutdown(mut self) -> anyhow::Result<()> {
        self.workers.iter_mut().try_for_each(LoggerWorkerGuard::shutdown)
    }
}

/// Spawns the workers. Per-layer filters require a subscriber built on [`Registry`].
/// To also install the `log` bridge, install the subscriber with
/// [`SubscriberInitExt::try_init`](tracing_subscriber::util::SubscriberInitExt::try_init).
/// [`LoggerInitOptions::panic_hook`] is ignored; call [`install_panic_hook`] if needed.
///
/// # Errors
///
/// Fails before spawning any worker when the queue capacity is above
/// [`LoggerQueueOptions::MAX_CAPACITY`] or a filter is invalid. Startup also fails if a worker
/// cannot start or the file output cannot open its fallback log.
pub fn build_logger<S>(options: LoggerInitOptions) -> anyhow::Result<(BoxedLayer<S>, LoggerGuard)>
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    if options.queue.capacity.get() > LoggerQueueOptions::MAX_CAPACITY {
        bail!(
            "logger queue capacity {} exceeds the maximum of {}",
            options.queue.capacity,
            LoggerQueueOptions::MAX_CAPACITY
        );
    }

    let console = options
        .console_output
        .map(|console| parse_filter(&console.filter, "console").map(|filter| (console, filter)))
        .transpose()?;

    let file = options
        .file_output
        .map(|file| parse_filter(&file.filter, "file").map(|filter| (file, filter)))
        .transpose()?;

    let mut logger_guard = LoggerGuard {
        workers: Vec::with_capacity(usize::from(console.is_some()) + usize::from(file.is_some())),
    };

    // An empty Vec layer would also silence the caller's other layers.
    if console.is_none() && file.is_none() {
        return Ok((layer::Identity::new().boxed(), logger_guard));
    }

    let timer = LoggerTimer::new(options.timestamp);
    let mut layers = Vec::<BoxedLayer<S>>::new();
    if let Some((console_options, filter)) = console {
        let (writer, worker) = spawn_worker(
            "kikiutils-logger-console",
            console_sink(console_options.stream),
            options.queue,
            timer.clone(),
        )?;

        logger_guard.workers.push(worker);
        layers.push(
            tracing_subscriber::fmt::layer()
                .fmt_fields(OutputFields::<false>::default())
                .with_timer(timer.clone())
                .with_writer(writer)
                .with_ansi(resolve_ansi(console_options.ansi, console_options.stream))
                .with_target(console_options.include_target)
                .with_filter(filter.and(AskEachTimeFilter))
                .boxed(),
        );
    }

    if let Some((file_options, filter)) = file {
        let sink = FileSink::new(file_options.base_dir, file_options.max_targets)
            .context("failed to initialize file log writer")?;

        let (writer, worker) = spawn_worker("kikiutils-logger-file", sink, options.queue, timer.clone())?;
        logger_guard.workers.push(worker);
        layers.push(
            tracing_subscriber::fmt::layer()
                .fmt_fields(OutputFields::<true>::default())
                .event_format(TargetPrefixedFormat(format::Format::default().with_timer(timer)))
                .with_writer(writer)
                .with_ansi(false)
                .with_filter(filter.and(AskEachTimeFilter))
                .boxed(),
        );
    }

    Ok((layers.boxed(), logger_guard))
}

/// Installs a global subscriber with [`build_logger`]'s layer, the `log` bridge, and, unless disabled,
/// [`install_panic_hook`].
///
/// # Errors
///
/// An active subscriber other than [`NoSubscriber`] on the calling thread causes failure before
/// startup. An existing `log` logger can cause registration to fail after files are created.
/// If setting the global subscriber fails, the newly installed `log` bridge remains active.
pub fn init_logger(options: LoggerInitOptions) -> anyhow::Result<LoggerGuard> {
    // `tracing::dispatcher::has_been_set` also turns true after any scoped default has ended.
    if dispatcher::get_default(|dispatch| !dispatch.is::<NoSubscriber>()) {
        bail!("failed to initialize tracing subscriber: a default subscriber is already set");
    }

    let panic_hook = options.panic_hook;
    let (layer, logger_guard) = build_logger::<Registry>(options)?;
    let subscriber = registry().with(layer);
    // Install the `log` bridge first: `try_init` would set the global subscriber before failing on an
    // existing `log` logger, leaving a subscriber whose workers stop with the dropped guard.
    LogTracer::builder()
        .with_max_level(subscriber.max_level_hint().unwrap_or(LevelFilter::TRACE).as_log())
        .init()
        .context("failed to initialize log bridge: a log logger is already set")?;

    tracing::subscriber::set_global_default(subscriber).context("failed to initialize tracing subscriber")?;
    // Setting the global subscriber succeeds at most once per process, so this is the first set.
    let _ = GLOBAL_WORKERS.set(
        logger_guard
            .workers
            .iter()
            .map(|worker| worker.sender().clone())
            .collect(),
    );

    if panic_hook {
        install_panic_hook();
    }

    Ok(logger_guard)
}

/// Waits for the workers started by [`init_logger`] to process earlier messages and flush their sinks,
/// like [`LoggerGuard::flush`], including its console lock caveat. Does nothing before [`init_logger`]
/// succeeds; [`build_logger`] users flush through their guard.
///
/// # Errors
///
/// Returns the first error after trying every worker; a worker fails if it panicked or its guard has
/// shut it down.
pub fn flush() -> anyhow::Result<()> {
    // A stopped console worker must not keep the file worker from flushing.
    GLOBAL_WORKERS.get().map_or(Ok(()), |senders| {
        senders.iter().map(flush_worker).fold(Ok(()), anyhow::Result::and)
    })
}

/// Calls [`flush`], ignoring its error, then [`process::exit`].
pub fn exit(code: i32) -> ! {
    let _ = flush();
    process::exit(code)
}

/// Chains a panic hook that emits each panic as an error event with target `panic`, then runs the
/// previous hook. Panics on the logger's own worker threads are not emitted. Use it when stderr is not
/// captured, such as under a service manager.
pub fn install_panic_hook() {
    let previous_hook = panic::take_hook();
    panic::set_hook(Box::new(move |info| {
        tracing::error!(target: "panic", panic = %info, "panicked");
        previous_hook(info);
    }));
}

fn parse_filter(directives: &str, output: &str) -> anyhow::Result<EnvFilter> {
    EnvFilter::builder()
        .parse(directives)
        .with_context(|| format!("invalid {output} log filter: {directives}"))
}

fn resolve_ansi(mode: LoggerAnsiMode, stream: LoggerConsoleStream) -> bool {
    match mode {
        LoggerAnsiMode::Always => true,
        LoggerAnsiMode::Auto => {
            let is_terminal = match stream {
                LoggerConsoleStream::Stdout => io::stdout().is_terminal(),
                LoggerConsoleStream::Stderr => io::stderr().is_terminal(),
            };

            is_terminal && env::var_os("NO_COLOR").is_none_or(|value| value.is_empty()) && enable_virtual_terminal()
        },
        LoggerAnsiMode::Never => false,
    }
}

/// Consoles other than Windows Terminal keep escape sequences as text until a program turns this on.
#[cfg(windows)]
fn enable_virtual_terminal() -> bool {
    nu_ansi_term::enable_ansi_support().is_ok()
}

#[cfg(not(windows))]
const fn enable_virtual_terminal() -> bool {
    true
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{
            AtomicUsize,
            Ordering,
        },
    };

    use tracing::Subscriber;
    use tracing_subscriber::layer::Context;

    use super::*;

    struct CountingLayer(Arc<AtomicUsize>);

    impl<S: Subscriber> Layer<S> for CountingLayer {
        fn on_event(&self, _: &tracing::Event<'_>, _: Context<'_, S>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn logger_without_outputs_leaves_other_layers_working() {
        let options = LoggerInitOptions::default()
            .without_console_output()
            .without_file_output();

        let (logger_layer, logger_guard) = build_logger(options).unwrap();
        let events = Arc::new(AtomicUsize::new(0));
        let subscriber = registry().with(logger_layer).with(CountingLayer(Arc::clone(&events)));

        tracing::subscriber::with_default(subscriber, || tracing::info!("reaches the other layer"));

        assert_eq!(events.load(Ordering::SeqCst), 1);
        logger_guard.shutdown().unwrap();
    }
}
