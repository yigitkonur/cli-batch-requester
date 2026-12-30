//! Configuration management for CLI Batch Requester.
//!
//! Supports configuration via CLI arguments, environment variables,
//! and configuration files with sensible defaults.

use crate::error::{CbrError, Result};
use clap::Parser;
use serde::{Deserialize, Serialize};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// CLI arguments for the CLI Batch Requester client.
#[derive(Parser, Debug, Clone)]
#[command(
    name = "cbr",
    author = "Yiğit Konur <yigit@wope.com>",
    version,
    about = "High-performance async API client with load balancing",
    after_help = "EXAMPLES:\n    \
        cbr --input requests.jsonl --output results.jsonl\n    \
        cbr -i data.jsonl -o out.jsonl --rate 5000 --workers 100\n    \
        cbr --config endpoints.json --input batch.jsonl"
)]
#[expect(clippy::struct_excessive_bools, reason = "independent CLI switches")]
pub struct Args {
    /// Path to the JSONL file containing requests
    #[arg(short, long, env = "CBR_INPUT")]
    pub input: PathBuf,

    /// Path to save successful responses (optional)
    #[arg(short, long, env = "CBR_OUTPUT")]
    pub output: Option<PathBuf>,

    /// Path to save error responses
    #[arg(short, long, default_value = "errors.jsonl", env = "CBR_ERRORS")]
    pub errors: PathBuf,

    /// Maximum requests per second
    #[arg(short, long, env = "CBR_RATE")]
    pub rate: Option<u32>,

    /// Maximum attempts per request, including the first
    #[arg(short = 'a', long, env = "CBR_MAX_ATTEMPTS")]
    pub max_attempts: Option<u32>,

    /// Number of concurrent workers
    #[arg(short, long, env = "CBR_WORKERS")]
    pub workers: Option<usize>,

    /// Request timeout in seconds
    #[arg(short, long, env = "CBR_TIMEOUT")]
    pub timeout: Option<u64>,

    /// Path to endpoint configuration file (JSON)
    #[arg(short, long, env = "CBR_CONFIG")]
    pub config: Option<PathBuf>,

    /// Enable verbose logging
    #[arg(short, long, env = "CBR_VERBOSE")]
    pub verbose: bool,

    /// Output logs as JSON
    #[arg(long, env = "CBR_JSON_LOGS")]
    pub json_logs: bool,

    /// Disable progress bar
    #[arg(long, env = "CBR_NO_PROGRESS")]
    pub no_progress: bool,

    /// Exit with status 1 even when only some rows fail
    #[arg(long, env = "CBR_FAIL_ON_ERROR")]
    pub fail_on_error: bool,

    /// Dry run - validate config without sending requests
    #[arg(long, env = "CBR_DRY_RUN")]
    pub dry_run: bool,
}

impl Args {
    /// Parse CLI arguments.
    #[must_use]
    pub fn parse_args() -> Self {
        Self::parse()
    }
}

/// Configuration for a single API endpoint.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EndpointConfig {
    /// The endpoint URL.
    pub url: String,

    /// Weight for load balancing (higher = more traffic).
    #[serde(default = "default_weight")]
    pub weight: u32,

    /// API key for authentication.
    #[serde(default)]
    pub api_key: Option<String>,

    /// Model identifier (for LLM endpoints).
    #[serde(default)]
    pub model: Option<String>,

    /// Maximum concurrent requests to this endpoint.
    #[serde(default = "default_max_concurrent")]
    pub max_concurrent: u32,
}

fn default_weight() -> u32 {
    1
}

fn default_max_concurrent() -> u32 {
    100
}

/// Full application configuration.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct Config {
    /// API endpoints for load balancing.
    pub endpoints: Vec<EndpointConfig>,

    /// Request settings.
    #[serde(default)]
    pub request: RequestConfig,

    /// Retry settings.
    #[serde(default)]
    pub retry: RetryConfig,
}

/// Request-specific configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RequestConfig {
    /// Request timeout.
    #[serde(with = "humantime_serde", default = "default_timeout")]
    pub timeout: Duration,

    /// Maximum requests per second.
    #[serde(default = "default_rate")]
    pub rate_limit: u32,

    /// Number of concurrent workers.
    #[serde(default = "default_workers")]
    pub workers: usize,
}

impl Default for RequestConfig {
    fn default() -> Self {
        Self {
            timeout: default_timeout(),
            rate_limit: default_rate(),
            workers: default_workers(),
        }
    }
}

fn default_timeout() -> Duration {
    Duration::from_secs(30)
}

fn default_rate() -> u32 {
    1000
}

fn default_workers() -> usize {
    50
}

/// Retry configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetryConfig {
    /// Maximum number of retry attempts.
    #[serde(default = "default_max_attempts")]
    pub max_attempts: u32,

    /// Initial backoff duration.
    #[serde(with = "humantime_serde", default = "default_initial_backoff")]
    pub initial_backoff: Duration,

    /// Maximum backoff duration.
    #[serde(with = "humantime_serde", default = "default_max_backoff")]
    pub max_backoff: Duration,

    /// Backoff multiplier.
    #[serde(default = "default_multiplier")]
    pub multiplier: f64,
}

impl Default for RetryConfig {
    fn default() -> Self {
        Self {
            max_attempts: default_max_attempts(),
            initial_backoff: default_initial_backoff(),
            max_backoff: default_max_backoff(),
            multiplier: default_multiplier(),
        }
    }
}

fn default_max_attempts() -> u32 {
    3
}

fn default_initial_backoff() -> Duration {
    Duration::from_millis(100)
}

fn default_max_backoff() -> Duration {
    Duration::from_secs(10)
}

fn default_multiplier() -> f64 {
    2.0
}

impl EndpointConfig {
    pub(crate) fn validate(&self) -> Result<()> {
        let url = reqwest::Url::parse(&self.url)
            .map_err(|_| CbrError::InvalidConfig("invalid endpoint URL".into()))?;
        if !matches!(url.scheme(), "http" | "https")
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return Err(CbrError::InvalidConfig(
                "expected an HTTP(S) URL without user credentials".into(),
            ));
        }
        if self.weight == 0
            || self.max_concurrent == 0
            || self.max_concurrent as usize > tokio::sync::Semaphore::MAX_PERMITS
        {
            return Err(CbrError::InvalidConfig(
                "weight and max_concurrent must be positive and within platform limits".into(),
            ));
        }
        if let Some(key) = &self.api_key
            && (key.trim().is_empty() || reqwest::header::HeaderValue::from_str(key).is_err())
        {
            return Err(CbrError::InvalidConfig("invalid or empty API key".into()));
        }
        Ok(())
    }

    /// URL for summaries and result files, omitting query parameters and fragments.
    #[must_use]
    pub fn display_url(&self) -> &str {
        self.url.split(['?', '#']).next().unwrap_or_default()
    }
}

impl Config {
    /// Load a config and resolve whole-value API key references.
    ///
    /// # Errors
    /// Returns a file, JSON or missing environment variable error.
    pub fn from_file(path: &Path) -> Result<Self> {
        let content = std::fs::read_to_string(path).map_err(|source| CbrError::InputFileRead {
            path: path.to_owned(),
            source,
        })?;
        let mut config: Self =
            serde_json::from_str(&content).map_err(|source| CbrError::JsonParse {
                line: source.line(),
                source,
            })?;
        for endpoint in &mut config.endpoints {
            if let Some(name) = endpoint
                .api_key
                .as_deref()
                .and_then(|v| v.strip_prefix("${"))
                .and_then(|v| v.strip_suffix('}'))
            {
                if name.is_empty() || !name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
                {
                    return Err(CbrError::InvalidConfig("invalid API key reference".into()));
                }
                endpoint.api_key = Some(std::env::var(name).map_err(|_| {
                    CbrError::InvalidConfig(format!("missing API key environment variable {name}"))
                })?);
            }
        }
        Ok(config)
    }

    /// Merge explicit CLI options (including Clap environment values) over file defaults.
    ///
    /// # Errors
    /// Returns a load or validation error.
    pub fn from_args(args: &Args) -> Result<Self> {
        let mut config = if let Some(path) = &args.config {
            Self::from_file(path)?
        } else {
            Self {
                endpoints: vec![EndpointConfig {
                    url: std::env::var("CBR_ENDPOINT_URL")
                        .unwrap_or_else(|_| "http://localhost:8080/v1/completions".into()),
                    weight: default_weight(),
                    api_key: std::env::var("CBR_API_KEY").ok(),
                    model: std::env::var("CBR_MODEL").ok(),
                    max_concurrent: default_max_concurrent(),
                }],
                ..Self::default()
            }
        };
        if let Some(rate) = args.rate {
            config.request.rate_limit = rate;
        }
        if let Some(workers) = args.workers {
            config.request.workers = workers;
        }
        if let Some(seconds) = args.timeout {
            config.request.timeout = Duration::from_secs(seconds);
        }
        if let Some(attempts) = args.max_attempts {
            config.retry.max_attempts = attempts;
        }
        config.validate()?;
        Ok(config)
    }

    /// Validate the configuration.
    ///
    /// # Errors
    /// Returns the first invalid endpoint, concurrency, timing or retry setting.
    pub fn validate(&self) -> Result<()> {
        if self.endpoints.is_empty() {
            return Err(CbrError::NoEndpoints);
        }
        for endpoint in &self.endpoints {
            endpoint.validate()?;
        }
        if self.request.workers == 0 {
            return Err(CbrError::InvalidConfig("workers must be positive".into()));
        }
        // Governor represents the interval between permits in nanoseconds.
        if !(1..=1_000_000_000).contains(&self.request.rate_limit) {
            return Err(CbrError::InvalidConfig(
                "rate_limit must be in 1..=1000000000".into(),
            ));
        }
        if self.request.timeout.is_zero()
            || std::time::Instant::now()
                .checked_add(self.request.timeout)
                .is_none()
        {
            return Err(CbrError::InvalidConfig(
                "timeout must be positive and representable".into(),
            ));
        }
        if self.retry.max_attempts == 0 {
            return Err(CbrError::InvalidConfig(
                "max_attempts must be positive".into(),
            ));
        }
        if !self.retry.multiplier.is_finite()
            || self.retry.multiplier < 1.0
            || self.retry.initial_backoff > self.retry.max_backoff
            || std::time::Instant::now()
                .checked_add(self.retry.max_backoff)
                .is_none()
        {
            return Err(CbrError::InvalidConfig(
                "expected multiplier >= 1 and initial_backoff <= max_backoff within timer limits"
                    .into(),
            ));
        }
        Ok(())
    }

    /// Get the rate limit as a non-zero integer.
    #[must_use]
    pub fn rate_limit_nonzero(&self) -> NonZeroU32 {
        NonZeroU32::new(self.request.rate_limit).unwrap_or(NonZeroU32::MIN)
    }
}

/// Preserve legacy strings containing just seconds alongside human durations.
mod humantime_serde {
    use serde::{Deserialize, Deserializer, Serializer};
    use std::time::Duration;

    pub fn serialize<S: Serializer>(duration: &Duration, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(&humantime::format_duration(*duration))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Duration, D::Error> {
        let value = String::deserialize(deserializer)?;
        if let Ok(seconds) = value.parse() {
            return Ok(Duration::from_secs(seconds));
        }
        humantime::parse_duration(&value).map_err(serde::de::Error::custom)
    }
}
