/// Driver errors. Server messages are kept verbatim.
#[derive(Debug, thiserror::Error)]
pub enum DbError {
    #[error("cannot connect: {0}")]
    Connect(String),
    #[error("authentication failed: {0}")]
    Auth(String),
    #[error("TLS error: {0}")]
    Tls(String),
    #[error("timed out: {0}")]
    Timeout(String),
    #[error("{message}")]
    Syntax { message: String, line: Option<u32>, column: Option<u32> },
    #[error("permission denied: {0}")]
    Permission(String),
    #[error("cancelled")]
    Cancelled,
    /// The SSH server's key has not been accepted before; ask the user, then call `trust_host_key`.
    #[error("unknown SSH host key {fingerprint} for {host}:{port}")]
    UnknownHostKey { host: String, port: u16, fingerprint: String, key: String },
    #[error("the database client (Oracle Instant Client) is missing or cannot be loaded; download it from {url}")]
    ClientMissing { url: String },
    #[error("prerequisite missing: {0}")]
    PrerequisiteMissing(String),
    #[error("not supported: {0}")]
    Unsupported(String),
    #[error("{0}")]
    Other(String),
}

pub type Result<T, E = DbError> = std::result::Result<T, E>;
