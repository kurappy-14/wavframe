mod encoder;
pub mod job;
mod media;
mod output;
mod process;
mod wav;

use std::fmt;
use std::io;

#[derive(Debug)]
pub struct Error {
    pub message: String,
    pub diagnostic: String,
}

impl Error {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            diagnostic: String::new(),
        }
    }

    fn io(message: impl Into<String>, error: io::Error) -> Self {
        Self {
            message: message.into(),
            diagnostic: error.to_string(),
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Error {}

type Result<T> = std::result::Result<T, Error>;
