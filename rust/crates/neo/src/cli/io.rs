//! The process's standard streams, injectable for tests.

use std::io::{Read, Write};
use std::os::fd::AsFd;
use std::os::unix::fs::FileTypeExt;
use std::sync::{Arc, Mutex, PoisonError};

/// A cloneable handle to an output stream. Write failures are ignored, as
/// they are for a process whose stdout has gone away.
#[derive(Clone)]
pub struct Output(Arc<Mutex<Box<dyn Write + Send>>>);

impl Output {
    pub fn new(writer: impl Write + Send + 'static) -> Self {
        Output(Arc::new(Mutex::new(Box::new(writer))))
    }

    pub fn stdout() -> Self {
        Output::new(std::io::stdout())
    }

    pub fn stderr() -> Self {
        Output::new(std::io::stderr())
    }

    /// Write `text` as is.
    pub fn write(&self, text: &str) {
        let mut writer = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let _ = writer.write_all(text.as_bytes());
        let _ = writer.flush();
    }

    /// Write `text` followed by a newline.
    pub fn line(&self, text: impl AsRef<str>) {
        let mut line = String::with_capacity(text.as_ref().len() + 1);
        line.push_str(text.as_ref());
        line.push('\n');
        self.write(&line);
    }
}

/// Where `neo run` may read a prompt from.
pub enum Stdin {
    /// A terminal (or other character device, such as `/dev/null`), or no
    /// stdin at all: never read.
    Unavailable,
    /// A pipe or file: read when the arguments ask for it.
    Piped(Box<dyn Read + Send>),
}

impl Stdin {
    /// The process's stdin, classified the way Go's `isCharacterDevice` does.
    pub fn from_process() -> Self {
        let stdin = std::io::stdin();
        let is_char_device = stdin
            .as_fd()
            .try_clone_to_owned()
            .map(std::fs::File::from)
            .and_then(|file| file.metadata())
            .is_ok_and(|meta| meta.file_type().is_char_device());
        if is_char_device {
            Stdin::Unavailable
        } else {
            Stdin::Piped(Box::new(stdin))
        }
    }
}

/// The three streams a command talks to.
pub struct Streams {
    pub stdin: Stdin,
    pub out: Output,
    pub err: Output,
}

impl Streams {
    pub fn from_process() -> Self {
        Streams {
            stdin: Stdin::from_process(),
            out: Output::stdout(),
            err: Output::stderr(),
        }
    }
}

#[cfg(test)]
pub(crate) mod testing {
    use super::*;

    /// An in-memory output stream.
    #[derive(Clone, Default)]
    pub(crate) struct Buffer(Arc<Mutex<Vec<u8>>>);

    impl Buffer {
        pub(crate) fn text(&self) -> String {
            String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
        }

        pub(crate) fn output(&self) -> Output {
            Output::new(self.clone())
        }
    }

    impl Write for Buffer {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Streams with no stdin and captured stdout/stderr.
    pub(crate) fn buffered() -> (Streams, Buffer, Buffer) {
        let (out, err) = (Buffer::default(), Buffer::default());
        (
            Streams {
                stdin: Stdin::Unavailable,
                out: out.output(),
                err: err.output(),
            },
            out,
            err,
        )
    }

    pub(crate) fn piped(text: &str) -> Stdin {
        Stdin::Piped(Box::new(std::io::Cursor::new(text.as_bytes().to_vec())))
    }
}
