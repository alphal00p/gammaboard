use std::fmt;

/// Where a failure happened; GammaBoard reports the three differently.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    /// Loading or describing a state.
    Build,
    /// Evaluating a point.
    Eval,
    /// A request the evaluator cannot serve.
    InvalidInput,
}

#[derive(Debug, Clone)]
pub struct Error {
    pub kind: ErrorKind,
    pub message: String,
}

impl Error {
    pub fn build(message: impl Into<String>) -> Self {
        Self {
            kind: ErrorKind::Build,
            message: message.into(),
        }
    }

    pub fn eval(message: impl Into<String>) -> Self {
        Self {
            kind: ErrorKind::Eval,
            message: message.into(),
        }
    }

    pub fn invalid_input(message: impl Into<String>) -> Self {
        Self {
            kind: ErrorKind::InvalidInput,
            message: message.into(),
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Error {}

pub trait ResultExt<T> {
    fn build_err(self) -> Result<T, Error>;
}

impl<T, E: fmt::Display> ResultExt<T> for Result<T, E> {
    fn build_err(self) -> Result<T, Error> {
        self.map_err(|error| Error::build(error.to_string()))
    }
}
