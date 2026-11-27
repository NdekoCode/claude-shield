//! One error type for the hook and the command line. The hook logs any error and still exits 0. The
//! command line prints it after "Result: stopped." and tells an error from the operating system (a
//! refused file operation) apart from the others.

use std::any::Any;
use std::fmt;

#[derive(Debug)]
pub struct Error {
    pub text: String,
    pub from_os: bool,
}

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    pub fn new(text: impl Into<String>) -> Self {
        Error { text: text.into(), from_os: false }
    }
}

impl<E: std::error::Error + 'static> From<E> for Error {
    fn from(error: E) -> Self {
        let any: &dyn Any = &error;
        let from_os = any.is::<std::io::Error>();
        Error { text: error.to_string(), from_os }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.text)
    }
}

#[macro_export]
macro_rules! fail {
    ($($arg:tt)*) => {
        return Err($crate::error::Error::new(format!($($arg)*)))
    };
}
