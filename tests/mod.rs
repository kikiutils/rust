#[cfg(feature = "logger")]
mod logger;
#[cfg(feature = "task")]
mod task;

const _: fn() = || {
    #[cfg(any(
        feature = "atomic-enum-cell",
        feature = "logger",
        feature = "signal",
        feature = "task"
    ))]
    fn shareable<T: std::fmt::Debug + Send + Sync + Unpin>() {}

    #[cfg(feature = "atomic-enum-cell")]
    {
        use kikiutils::atomic::enum_cell::{
            AtomicEnumCell,
            TransitionError,
        };
        fn transition_error<T: std::error::Error + Copy + Eq + Send + Sync + Unpin>() {}

        shareable::<AtomicEnumCell<u8>>();
        transition_error::<TransitionError<u8>>();
    }

    #[cfg(feature = "global-allocator")]
    {
        fn allocator<T: std::alloc::GlobalAlloc + Send + Sync + Unpin>() {}

        allocator::<kikiutils::global_allocator::GlobalAllocator>();
    }

    #[cfg(feature = "logger")]
    {
        use kikiutils::logger::{
            LoggerGuard,
            options::*,
        };
        shareable::<LoggerGuard>();
        shareable::<LoggerInitOptions>();
        shareable::<LoggerConsoleOutputOptions>();
        shareable::<LoggerFileOutputOptions>();
        shareable::<LoggerQueueOptions>();
        shareable::<LoggerTimestampOptions>();
        shareable::<LoggerAnsiMode>();
        shareable::<LoggerConsoleStream>();
        shareable::<LoggerQueueFullPolicy>();
        shareable::<LoggerTimeZone>();
    }

    #[cfg(feature = "signal")]
    shareable::<kikiutils::signal::ShutdownSignal>();
    #[cfg(feature = "task")]
    shareable::<kikiutils::task::manager::TaskManager>();
    #[cfg(all(feature = "signal", feature = "task"))]
    shareable::<kikiutils::task::manager::ShutdownOutcome>();
};
