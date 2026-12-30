//! Bounded JSONL processing with one owner for both output streams.

use crate::client::ApiClient;
use crate::config::Config;
use crate::endpoint::LoadBalancer;
use crate::error::{CbrError, Result};
use crate::request::{ApiRequest, ErrorResponse, RequestResult};
use crate::tracker::{StatsSnapshot, StatsTracker};
use futures::{StreamExt, TryStreamExt};
use indicatif::ProgressBar;
use same_file::Handle;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::fs::File;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio_stream::wrappers::SplitStream;
use tokio_util::sync::CancellationToken;

/// Processor for batch API requests. Reuse shares connection, rate and endpoint limits.
pub struct Processor {
    workers: usize,
    client: ApiClient,
    load_balancer: LoadBalancer,
    latest_stats: Mutex<Arc<StatsTracker>>,
}

impl Processor {
    /// Create a new processor.
    ///
    /// # Errors
    /// Returns configuration or HTTP client setup failures.
    pub fn new(config: Config) -> Result<Self> {
        let workers = config.request.workers;
        let load_balancer = LoadBalancer::new(config.endpoints.clone())?;
        let client = ApiClient::new(Arc::new(config))?;
        Ok(Self {
            workers,
            client,
            load_balancer,
            latest_stats: Mutex::default(),
        })
    }

    /// Process requests from a file, writing one result per nonblank line.
    ///
    /// # Errors
    /// Returns an error on file access, read, serialization, write or flush failure.
    pub async fn process_file(
        &self,
        input_path: PathBuf,
        output_path: Option<PathBuf>,
        error_path: PathBuf,
        show_progress: bool,
    ) -> Result<ProcessingResult> {
        self.process_file_with_cancellation(
            input_path,
            output_path,
            error_path,
            show_progress,
            CancellationToken::new(),
        )
        .await
    }

    /// Process a file, turning unfinished and unsent requests into error rows on cancellation.
    ///
    /// # Errors
    /// Returns an error on file access, read, serialization, write or flush failure.
    pub async fn process_file_with_cancellation(
        &self,
        input_path: PathBuf,
        output_path: Option<PathBuf>,
        error_path: PathBuf,
        show_progress: bool,
        cancel: CancellationToken,
    ) -> Result<ProcessingResult> {
        let input_error = |source| CbrError::InputFileRead {
            path: input_path.clone(),
            source,
        };
        let input = File::open(&input_path).await.map_err(input_error)?;
        let mut files = Outputs::open(&input, output_path, error_path).await?;
        let stats = Arc::new(StatsTracker::new());
        *self
            .latest_stats
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = stats.clone();
        let progress = show_progress.then(|| {
            let bar = ProgressBar::new_spinner();
            bar.enable_steady_tick(Duration::from_millis(100));
            bar
        });

        // Splitting on bytes keeps invalid UTF-8 local to a single record.
        let lines = SplitStream::new(BufReader::new(input).split(b'\n'));
        let cancel = &cancel;
        let rows = lines
            .enumerate()
            .map(|(index, line)| line.map(|bytes| (index + 1, bytes)).map_err(input_error))
            .try_filter(|(_, bytes)| {
                futures::future::ready(
                    !std::str::from_utf8(bytes).is_ok_and(|s| s.trim().is_empty()),
                )
            })
            .map_ok(
                |(number, bytes)| async move { Ok(self.process_line(number, bytes, cancel).await) },
            )
            .try_buffer_unordered(self.workers);
        futures::pin_mut!(rows);
        while let Some(row) = rows.try_next().await? {
            match row {
                RequestResult::Success(response) => {
                    if let Some(output) = &mut files.success {
                        output.write(&response).await?;
                    }
                    let latency = response
                        .metadata
                        .map_or(Duration::ZERO, |m| Duration::from_millis(m.latency_ms));
                    stats.record_success(latency);
                }
                RequestResult::Failure(error) => {
                    files.errors.write(&error).await?;
                    stats.record_failure();
                }
            }
            if let Some(bar) = &progress {
                let snapshot = stats.snapshot();
                bar.set_message(format!(
                    "{} succeeded, {} failed",
                    snapshot.success_count, snapshot.failure_count
                ));
            }
        }
        if let Some(bar) = progress {
            bar.finish_and_clear();
        }
        let snapshot = stats.snapshot();
        let total = usize::try_from(snapshot.total_processed).unwrap_or(usize::MAX);
        stats.set_total_lines(total);
        Ok(ProcessingResult {
            total_processed: total,
            success_count: usize::try_from(snapshot.success_count).unwrap_or(usize::MAX),
            failure_count: usize::try_from(snapshot.failure_count).unwrap_or(usize::MAX),
            elapsed: snapshot.elapsed,
            avg_latency_ms: snapshot.avg_latency_ms,
            overall_rps: snapshot.overall_rps,
        })
    }

    async fn process_line(
        &self,
        number: usize,
        bytes: Vec<u8>,
        cancel: &CancellationToken,
    ) -> RequestResult {
        let mut request: ApiRequest = match serde_json::from_slice(&bytes) {
            Ok(request) => request,
            Err(error) => {
                let row = ErrorResponse::new(
                    &ApiRequest {
                        line_number: number,
                        ..ApiRequest::default()
                    },
                    format!("Invalid JSON request: {error}"),
                    0,
                );
                return RequestResult::Failure(row);
            }
        };
        drop(bytes);
        request.line_number = number;
        if request.input.is_none() && request.body.is_none() {
            return RequestResult::Failure(ErrorResponse::new(
                &request,
                "missing input or body",
                0,
            ));
        }
        self.client
            .send_balanced(&request, &self.load_balancer, cancel)
            .await
    }

    /// Snapshot for the latest started file. Total lines are unknown until EOF.
    #[must_use]
    pub fn stats(&self) -> StatsSnapshot {
        self.latest_stats
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .snapshot()
    }

    /// Get the load balancer.
    #[must_use]
    pub fn load_balancer(&self) -> &LoadBalancer {
        &self.load_balancer
    }
}

struct Outputs {
    success: Option<JsonlFile>,
    errors: JsonlFile,
}

impl Outputs {
    async fn open(input: &File, output: Option<PathBuf>, errors: PathBuf) -> Result<Self> {
        // Open without truncation, then compare the actual file handles. This also
        // catches hard links, symlinks and two names for the same new output.
        let mut files = Self {
            success: match output {
                Some(path) => Some(JsonlFile::open(path).await?),
                None => None,
            },
            errors: JsonlFile::open(errors).await?,
        };
        let input = identity(input).await?;
        let errors = identity(&files.errors.file).await?;
        if input == errors {
            return Err(CbrError::InvalidConfig(
                "input and errors refer to the same file".into(),
            ));
        }
        if let Some(output) = &mut files.success {
            let success = identity(&output.file).await?;
            if success == input || success == errors {
                return Err(CbrError::InvalidConfig(
                    "output must differ from input and errors".into(),
                ));
            }
            output.truncate().await?;
        }
        files.errors.truncate().await?;
        Ok(files)
    }
}

async fn identity(file: &File) -> Result<Handle> {
    let clone = file.try_clone().await.map_err(CbrError::FileIdentity)?;
    Handle::from_file(clone.into_std().await).map_err(CbrError::FileIdentity)
}

struct JsonlFile {
    path: PathBuf,
    file: File,
}

fn write_error(path: &Path, source: std::io::Error) -> CbrError {
    CbrError::OutputFileWrite {
        path: path.to_owned(),
        source,
    }
}

impl JsonlFile {
    async fn open(path: PathBuf) -> Result<Self> {
        let file = File::options()
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .await
            .map_err(|source| write_error(&path, source))?;
        Ok(Self { path, file })
    }

    async fn truncate(&self) -> Result<()> {
        let error = |source| write_error(&self.path, source);
        if self.file.metadata().await.map_err(error)?.is_file() {
            self.file.set_len(0).await.map_err(error)?;
        }
        Ok(())
    }

    async fn write(&mut self, row: &impl serde::Serialize) -> Result<()> {
        let mut bytes = serde_json::to_vec(row)?;
        bytes.push(b'\n');
        let error = |source| write_error(&self.path, source);
        self.file.write_all(&bytes).await.map_err(error)?;
        // Tokio files may report a deferred write failure only on flush.
        self.file.flush().await.map_err(error)
    }
}

/// Result of processing a batch of requests.
#[derive(Debug)]
pub struct ProcessingResult {
    /// Total requests processed.
    pub total_processed: usize,
    /// Successful requests.
    pub success_count: usize,
    /// Failed requests.
    pub failure_count: usize,
    /// Total elapsed time.
    pub elapsed: Duration,
    /// Average latency in milliseconds.
    pub avg_latency_ms: f64,
    /// Overall requests per second.
    pub overall_rps: f64,
}

impl ProcessingResult {
    /// Get the success rate as a percentage.
    #[must_use]
    #[expect(
        clippy::cast_precision_loss,
        reason = "approximate percentage of integral counters"
    )]
    pub fn success_rate(&self) -> f64 {
        if self.total_processed > 0 {
            (self.success_count as f64 / self.total_processed as f64) * 100.0
        } else {
            100.0
        }
    }

    /// Print a summary of the results.
    pub fn print_summary(&self) {
        println!("\n{}", "═".repeat(60));
        println!("                    PROCESSING SUMMARY");
        println!("{}", "═".repeat(60));
        println!("  Total Processed:  {}", self.total_processed);
        println!(
            "  Successful:       {} ({:.1}%)",
            self.success_count,
            self.success_rate()
        );
        println!("  Failed:           {}", self.failure_count);
        println!("  Elapsed Time:     {:.2}s", self.elapsed.as_secs_f64());
        println!("  Avg Latency:      {:.1}ms", self.avg_latency_ms);
        println!("  Throughput:       {:.0} req/sec", self.overall_rps);
        println!("{}", "═".repeat(60));
    }
}
