//! Environment loading for Rume applications.
//!
//! Rume does not use a runtime schema DSL for environment variables. Instead,
//! a project declares its environment as an ordinary Rust struct deriving
//! `serde::Deserialize`, and [`load`] validates it at boot using `figment`.
//!
//! ```no_run
//! #[derive(Debug, serde::Deserialize)]
//! #[serde(rename_all = "SCREAMING_SNAKE_CASE")]
//! struct Env {
//!     pub host: std::net::IpAddr,
//!     pub port: u16,
//!     pub app_key: secrecy::SecretBox<String>,
//! }
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let env: Env = rume_foundation::env::load()?;
//! # Ok(())
//! # }
//! ```

pub mod error;
pub mod interpolation;
pub mod loading;
pub mod secret_provider;
pub mod secrets;

// Re-export the public env surface at the module root for convenience.
pub use error::EnvError;
pub use interpolation::interpolate_value;
pub use loading::{
    ResolvedEnv, load, load_for_env, load_for_env_in, load_for_env_with_vars, load_in,
    load_merged_map, resolve_env_name,
};
pub use secret_provider::{
    CachedSecretProvider, EnvSecretProvider, ExternalSecretBackend, KmsSecretProvider,
    SecretProvider, SecretProviderError, VaultSecretProvider,
};
pub use secrets::{is_secret_key, redact_value, value_looks_sensitive};

/// Result alias for environment loading and interpolation.
pub type Result<T> = std::result::Result<T, EnvError>;
