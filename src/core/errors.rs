use thiserror::Error;

#[derive(Debug, Clone, Error)]
pub enum StoreError {
    #[error("store internal error: {0}")]
    Internal(String),
    #[error("invalid input: {0}")]
    InvalidInput(String),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("database error: {0}")]
    Database(String),
    /// PostgreSQL explicitly rejected this insertion transaction. Its exact
    /// input can be retried; this is not an unknown commit outcome.
    #[error("database transaction aborted ({sqlstate}): {message}")]
    RetryableTransaction { sqlstate: String, message: String },
    #[error("runtime activation must be retried: {0}")]
    RetryActivation(String),
    /// The assignment needs a fresh worker process, for example one that has
    /// not loaded another GammaLoop state. Not a failure of the assignment.
    #[error("worker process must restart: {0}")]
    RestartProcess(String),
    #[error("serialization error: {0}")]
    Serialization(String),
    #[error("batch {batch_id} is no longer owned by node uuid '{node_uuid}'")]
    BatchOwnershipLost { batch_id: i64, node_uuid: String },
    /// The result itself cannot be stored. Retrying the same payload fails the
    /// same way, so the batch is failed and counts toward `max_batch_retries`.
    #[error("invalid batch result: {0}")]
    InvalidResult(String),
}

impl StoreError {
    pub fn store(message: impl Into<String>) -> Self {
        Self::Internal(message.into())
    }

    pub fn invalid_input(message: impl Into<String>) -> Self {
        Self::InvalidInput(message.into())
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::NotFound(message.into())
    }

    pub fn batch_ownership_lost(batch_id: i64, node_uuid: impl Into<String>) -> Self {
        Self::BatchOwnershipLost {
            batch_id,
            node_uuid: node_uuid.into(),
        }
    }

    pub fn retry_activation(message: impl Into<String>) -> Self {
        Self::RetryActivation(message.into())
    }

    pub fn is_retry_activation(&self) -> bool {
        matches!(self, Self::RetryActivation(_))
    }

    pub fn restart_process(message: impl Into<String>) -> Self {
        Self::RestartProcess(message.into())
    }

    pub fn is_restart_process(&self) -> bool {
        matches!(self, Self::RestartProcess(_))
    }

    pub fn is_batch_ownership_lost(&self) -> bool {
        matches!(self, Self::BatchOwnershipLost { .. })
    }

    pub fn invalid_result(message: impl Into<String>) -> Self {
        Self::InvalidResult(message.into())
    }

    pub fn is_invalid_result(&self) -> bool {
        matches!(self, Self::InvalidResult(_))
    }

    pub fn is_database_error(&self) -> bool {
        matches!(self, Self::Database(_) | Self::RetryableTransaction { .. })
    }

    pub fn is_retryable_transaction(&self) -> bool {
        matches!(self, Self::RetryableTransaction { .. })
    }
}

impl From<sqlx::Error> for StoreError {
    fn from(value: sqlx::Error) -> Self {
        Self::Database(value.to_string())
    }
}

impl From<serde_json::Error> for StoreError {
    fn from(value: serde_json::Error) -> Self {
        Self::Serialization(value.to_string())
    }
}

#[derive(Debug, Clone, Error)]
pub enum EngineError {
    #[error("evaluation error: {0}")]
    Eval(String),
    #[error("build error: {0}")]
    Build(String),
    #[error("engine error: {0}")]
    Engine(String),
    #[error("invalid input: {0}")]
    InvalidInput(String),
    #[error("incompatible configuration: {0}")]
    Incompatible(String),
    #[error("io error: {0}")]
    Io(String),
    #[error("serialization error: {0}")]
    Serialization(String),
}

impl EngineError {
    pub fn eval(message: impl Into<String>) -> Self {
        Self::Eval(message.into())
    }

    pub fn build(message: impl Into<String>) -> Self {
        Self::Build(message.into())
    }

    pub fn engine(message: impl Into<String>) -> Self {
        Self::Engine(message.into())
    }

    pub fn invalid_input(message: impl Into<String>) -> Self {
        Self::InvalidInput(message.into())
    }

    pub fn incompatible(message: impl Into<String>) -> Self {
        Self::Incompatible(message.into())
    }

    pub fn io(message: impl Into<String>) -> Self {
        Self::Io(message.into())
    }
}

impl From<std::io::Error> for EngineError {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value.to_string())
    }
}

impl From<serde_json::Error> for EngineError {
    fn from(value: serde_json::Error) -> Self {
        Self::Serialization(value.to_string())
    }
}

/// Map any `Display` error into a `EngineError` variant by its
/// stringified message, replacing `.map_err(|err| X::ctor(err.to_string()))`.
impl From<gammaboard_gammaloop::Error> for EngineError {
    fn from(error: gammaboard_gammaloop::Error) -> Self {
        use gammaboard_gammaloop::ErrorKind;
        match error.kind {
            ErrorKind::Build => Self::build(error.message),
            ErrorKind::Eval => Self::eval(error.message),
            ErrorKind::InvalidInput => Self::invalid_input(error.message),
        }
    }
}

pub trait EngineResultExt<T> {
    fn engine_err(self) -> Result<T, EngineError>;
    fn build_err(self) -> Result<T, EngineError>;
    fn eval_err(self) -> Result<T, EngineError>;
}

impl<T, E: std::fmt::Display> EngineResultExt<T> for Result<T, E> {
    fn engine_err(self) -> Result<T, EngineError> {
        self.map_err(|err| EngineError::engine(err.to_string()))
    }
    fn build_err(self) -> Result<T, EngineError> {
        self.map_err(|err| EngineError::build(err.to_string()))
    }
    fn eval_err(self) -> Result<T, EngineError> {
        self.map_err(|err| EngineError::eval(err.to_string()))
    }
}

/// Map any `Display` error into `StoreError::Internal`, replacing
/// `.map_err(|err| StoreError::store(err.to_string()))`.
pub trait StoreResultExt<T> {
    fn store_err(self) -> Result<T, StoreError>;
}

impl<T, E: std::fmt::Display> StoreResultExt<T> for Result<T, E> {
    fn store_err(self) -> Result<T, StoreError> {
        self.map_err(|err| StoreError::store(err.to_string()))
    }
}
