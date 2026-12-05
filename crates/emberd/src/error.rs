use thiserror::Error;

#[derive(Debug, Error)]
pub enum Error {
    #[error("[config] {0}")]
    Config(String),
    #[error("[evidence] {0}")]
    Evidence(String),
    #[error("[power] {0}")]
    Power(String),
    #[error("[helper] {0}")]
    Helper(String),
    #[error("[io] {0}")]
    Io(#[from] std::io::Error),
    #[error("[serde] {0}")]
    Serialization(#[from] serde_json::Error),
}

pub type Result<T> = std::result::Result<T, Error>;