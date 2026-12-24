//! Open file descriptions: files, directories, pipes, the terminal and `/dev`.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::fs::File;
use std::rc::Rc;

pub const PIPE_CAPACITY: usize = 1 << 16;

#[derive(Default)]
pub struct Pipe {
    pub buf: VecDeque<u8>,
    pub readers: usize,
    pub writers: usize,
}

/// One end of a pipe. Dropping the last reference closes that end.
pub struct PipeEnd {
    pub pipe: Rc<RefCell<Pipe>>,
    pub write: bool,
}

impl PipeEnd {
    pub fn pair() -> (PipeEnd, PipeEnd) {
        let pipe = Rc::new(RefCell::new(Pipe { readers: 1, writers: 1, ..Pipe::default() }));
        (PipeEnd { pipe: pipe.clone(), write: false }, PipeEnd { pipe, write: true })
    }
}

impl Drop for PipeEnd {
    fn drop(&mut self) {
        let mut p = self.pipe.borrow_mut();
        if self.write {
            p.writers -= 1;
        } else {
            p.readers -= 1;
        }
    }
}

#[derive(Clone)]
pub struct DirEntry {
    pub name: String,
    pub kind: u8, // DT_*
    pub ino: u64,
}

pub enum Kind {
    File(File),
    Dir { entries: RefCell<Option<Vec<DirEntry>>>, pos: Cell<usize> },
    Pipe(PipeEnd),
    Tty,
    Socket(super::net::Sock),
    /// One side of an `AF_UNIX` socket pair: read end and write end.
    Duplex(PipeEnd, PipeEnd),
    /// `eventfd`; the flag selects semaphore mode.
    Event(Cell<u64>, bool),
    Null,
    Zero,
    Random,
    /// Generated read-only contents (`/proc`) or captured standard input.
    Buffer { data: Vec<u8>, pos: Cell<usize> },
    /// Collects the output of a non-interactive run.
    Capture(Rc<RefCell<Vec<u8>>>),
}

pub struct OpenFile {
    pub kind: Kind,
    /// Linux `O_*` flags, mutable through `F_SETFL`.
    pub flags: Cell<u32>,
    /// Resolved guest path, empty for anonymous objects.
    pub path: String,
}

impl OpenFile {
    pub fn new(kind: Kind, flags: u32, path: impl Into<String>) -> Rc<Self> {
        Rc::new(Self { kind, flags: Cell::new(flags), path: path.into() })
    }
}

#[derive(Clone)]
pub struct Fd {
    pub file: Rc<OpenFile>,
    pub cloexec: bool,
}
