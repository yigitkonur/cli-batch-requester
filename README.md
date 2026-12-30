# CLI Batch Requester

`cbr` reads JSONL, sends concurrent HTTP POST requests to one or more compatible endpoints and records responses as they complete. Use a service you control or have permission to call.

## Build and try it

Build from a checkout with Rust 1.88 or later and a C toolchain for the TLS dependency.

```sh
cargo install --locked --path .
LOCAL_API_KEY=synthetic cbr -i examples/requests.jsonl -c examples/config.json --dry-run
```

The dry run checks the input path and effective configuration without sending requests or opening outputs. The [example configuration](examples/config.json) uses local servers. For a real batch, point the client at a running JSON API that accepts the request format below.

```sh
export CBR_ENDPOINT_URL=http://127.0.0.1:8080/v1/chat/completions
export CBR_MODEL=example-model
cbr -i examples/requests.jsonl -o results.jsonl -e errors.jsonl
```

Use `--config endpoints.json` to distribute traffic across an endpoint list. All targets must accept the same input data and custom headers, including on retries.

## Input and results

Use one JSON object per line. An `input` string becomes a single user message in `messages`, with the endpoint's optional `model`. A non-null `body` takes precedence and is sent unchanged.

```jsonl
{"id":"a","input":"What is the capital of France?","headers":{"X-Trace":"example"}}
{"id":"b","body":{"query":"second request"}}
```

For a completed run with `-o`, every nonblank line appears once in either the success or error file. Results can arrive out of order. Match them by the one-based physical `line_number`, which counts blank lines too. Extra input fields such as `id` go under `request_metadata`. This field is omitted when empty. Headers are sent separately and never copied into this metadata.

Example success in `results.jsonl`

```jsonl
{"input":"What is the capital of France?","response":{"answer":"Paris"},"line_number":1,"request_metadata":{"id":"a"},"metadata":{"endpoint":"http://127.0.0.1:8080/v1/chat/completions","latency_ms":23,"attempts":1}}
```

Example failure in `errors.jsonl`

```jsonl
{"body":{"query":"second request"},"request_metadata":{"id":"b"},"error":"HTTP 400: invalid query","status_code":400,"line_number":2,"attempts":1}
```

- Missing input and body, malformed JSON, invalid UTF-8 and invalid request headers produce error rows with zero attempts. A malformed row may have only a line number for correlation.
- Supply up to 256 custom headers. Host, authorization, proxy authorization, connection and HTTP framing headers are reserved. Header names must be unique ignoring case. Configure bearer credentials on the endpoint.
- Successful responses must contain JSON. A non-JSON success status is recorded as an error. The client includes up to 500 bytes of an HTTP error body, truncated at a UTF-8 boundary. Treat both files as sensitive because they can contain request and server data.
- Outputs are **replaced** at the start of a run. Keep input, success and error files distinct. Aliased paths, including hard links, are rejected before truncation. Without `-o`, successes are counted and discarded.
- Reading pauses when the worker pool is full. A single writer flushes each row, so a slow disk applies backpressure. Memory scales with active rows and individual payload sizes. Each input line and successful response must fit in memory. A flush does not guarantee persistence after a power loss.

## Configuration

For rate, workers, timeout and attempts, explicit flags override environment variables, which override file settings, which override defaults. File durations accept strings such as `"100ms"`, `"30s"` and `"30"` (seconds).

| Flag | Environment | JSON field | Default |
| --- | --- | --- | --- |
| `-i, --input` | `CBR_INPUT` | — | required |
| `-o, --output` | `CBR_OUTPUT` | — | count only |
| `-e, --errors` | `CBR_ERRORS` | — | errors.jsonl |
| `-c, --config` | `CBR_CONFIG` | — | one endpoint |
| `-r, --rate` | `CBR_RATE` | `request.rate_limit` | 1000 attempts/s |
| `-w, --workers` | `CBR_WORKERS` | `request.workers` | 50 |
| `-t, --timeout` | `CBR_TIMEOUT` | `request.timeout` | 30 seconds per attempt |
| `-a, --max-attempts` | `CBR_MAX_ATTEMPTS` | `retry.max_attempts` | 3 including the first |
| `-v, --verbose` | `CBR_VERBOSE` | — | off |
| `--json-logs` | `CBR_JSON_LOGS` | — | off |
| `--no-progress` | `CBR_NO_PROGRESS` | — | off |
| `--dry-run` | `CBR_DRY_RUN` | — | off |
| `--fail-on-error` | `CBR_FAIL_ON_ERROR` | — | off |

Without a config file, `CBR_ENDPOINT_URL` defaults to `http://localhost:8080/v1/completions`. `CBR_API_KEY` and `CBR_MODEL` are optional. With a config file the `endpoints` array supplies URLs, keys and models. Only whole-value API key references such as `"api_key": "${LOCAL_API_KEY}"` are expanded. Missing or empty referenced keys stop the run before processing.

### Scheduling and retries

- Each endpoint has a positive `weight` (default 1) and `max_concurrent` (default 100). Selection is weighted among available endpoints. Busy workers wait for capacity. HTTP connections are pooled with HTTP/2 support when negotiated. Redirects are disabled.
- A shared rate limiter applies to **every attempt** and allows an initial burst of one second's quota. Network failures, HTTP 429 and 5xx are retried. Other statuses are terminal. Three consecutive transient failures trigger a 30-second cooldown. When all endpoints are cooling down, work waits.
- If another response puts the selected endpoint on hold while a worker waits for a rate token, the worker discards that token and waits for a fresh one. This can reduce throughput briefly. Only sent attempts count toward the retry limit.
- Retry delays start at `retry.initial_backoff` (100ms), grow by `retry.multiplier` (2), include ±25% jitter and are capped at `retry.max_backoff` (10s). A valid `Retry-After` in seconds or HTTP-date sets a minimum wait for that endpoint and the retry. Another available endpoint is preferred on retry.
- A timeout or interruption may occur after the server received the POST. For operations with side effects, use the service's idempotency mechanism or set `--max-attempts 1`.

## Exit status and automation

With `--json-logs`, diagnostics go to stderr and a completed run prints one summary object to stdout. Check `total_processed`, `success_count` and `failure_count`.

| Code | Meaning |
| --- | --- |
| 0 | Completed with at least one success, empty input or valid dry run |
| 1 | All rows failed, any row failed with `--fail-on-error`, or a fatal configuration or I/O error occurred |
| 2 | Invalid CLI usage |
| 130 | Ctrl+C interrupted processing |

Ctrl+C cancels requests and continues scanning the file to record unfinished and unsent rows as errors. A completed drain has summary status `interrupted`. A fatal I/O failure stops the run immediately and leaves potentially partial files without a completion summary.

## Rust library

```rust
use cli_batch_requester::{Config, Processor};
use std::path::Path;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let config = Config::from_file(Path::new("endpoints.json"))?;
    let processor = Processor::new(config)?;
    let result = processor.process_file(
        "requests.jsonl".into(),
        Some("results.jsonl".into()),
        "errors.jsonl".into(),
        false,
    ).await?;
    result.print_summary();
    Ok(())
}
```

The library leaves signal handling to the caller. Pass a Tokio `CancellationToken` as the last argument to `process_file_with_cancellation` to enable the same drain. Each file has its own counts. Processor reuse shares endpoint health, the HTTP pool and rate limit.

## Development

```sh
cargo fmt --check
cargo check --locked --all-targets
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
```

The CLI tests use temporary directories, isolated environments and loopback servers. The SIGINT and file-size limit tests run on Unix. The Criterion benchmarks cover parsing and endpoint selection only.

MIT licensed.
