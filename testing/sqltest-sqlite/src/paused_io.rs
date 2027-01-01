//! An in-memory disk on which no request finishes at once: each one waits for
//! a call of `IO::step`. Code that loses or repeats work when it waits for a
//! page in the middle of a step gives wrong results on it, while the usual
//! in-memory disk never makes it wait.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use turso::core::io::{
    Buffer, Clock, Completion, File, FileId, FileSyncType, IO, MemoryIO, OpenFlags,
};
use turso::core::{MonotonicInstant, Result, WallClockInstant};

type Request = Box<dyn FnOnce() -> Result<()> + Send>;
type Queue = Arc<Mutex<VecDeque<Request>>>;

pub(crate) struct PausedIo {
    inner: MemoryIO,
    queue: Queue,
}

impl PausedIo {
    pub(crate) fn new() -> Self {
        Self {
            inner: MemoryIO::new(),
            queue: Queue::default(),
        }
    }
}

impl Clock for PausedIo {
    fn current_time_monotonic(&self) -> MonotonicInstant {
        self.inner.current_time_monotonic()
    }

    fn current_time_wall_clock(&self) -> WallClockInstant {
        self.inner.current_time_wall_clock()
    }
}

impl IO for PausedIo {
    fn open_file(&self, path: &str, flags: OpenFlags, direct: bool) -> Result<Arc<dyn File>> {
        Ok(Arc::new(PausedFile {
            inner: self.inner.open_file(path, flags, direct)?,
            queue: self.queue.clone(),
        }))
    }

    fn remove_file(&self, path: &str) -> Result<()> {
        self.inner.remove_file(path)
    }

    fn is_memory(&self) -> bool {
        true
    }

    fn step(&self) -> Result<()> {
        // Like the io_uring backend, go on until no request is left: who waits for a
        // group of requests is woken once, after the last one.
        loop {
            let Some(run) = self.queue.lock().unwrap().pop_front() else {
                return Ok(());
            };
            run()?;
        }
    }

    fn file_id(&self, path: &str) -> Result<FileId> {
        self.inner.file_id(path)
    }
}

struct PausedFile {
    inner: Arc<dyn File>,
    queue: Queue,
}

impl PausedFile {
    fn later(
        &self,
        c: Completion,
        run: impl FnOnce(&dyn File, Completion) -> Result<Completion> + Send + 'static,
    ) -> Result<Completion> {
        let (inner, waiting) = (self.inner.clone(), c.clone());
        self.queue
            .lock()
            .unwrap()
            .push_back(Box::new(move || run(inner.as_ref(), waiting).map(drop)));
        Ok(c)
    }
}

impl File for PausedFile {
    fn lock_file(&self, exclusive: bool) -> Result<()> {
        self.inner.lock_file(exclusive)
    }

    fn unlock_file(&self) -> Result<()> {
        self.inner.unlock_file()
    }

    fn pread(&self, pos: u64, c: Completion) -> Result<Completion> {
        self.later(c, move |file, c| file.pread(pos, c))
    }

    fn pwrite(&self, pos: u64, buffer: Arc<Buffer>, c: Completion) -> Result<Completion> {
        self.later(c, move |file, c| file.pwrite(pos, buffer, c))
    }

    fn pwritev(&self, pos: u64, buffers: Vec<Arc<Buffer>>, c: Completion) -> Result<Completion> {
        self.later(c, move |file, c| file.pwritev(pos, buffers, c))
    }

    fn sync(&self, c: Completion, sync_type: FileSyncType) -> Result<Completion> {
        self.later(c, move |file, c| file.sync(c, sync_type))
    }

    fn truncate(&self, len: u64, c: Completion) -> Result<Completion> {
        self.later(c, move |file, c| file.truncate(len, c))
    }

    fn size(&self) -> Result<u64> {
        self.inner.size()
    }
}
