//! CLI Batch Requester - High-performance batch API client.
//!
//! Run `cbr --help` for usage information.

use anyhow::Result;
use cli_batch_requester::{Args, Config, Processor};
use console::style;
use std::process::ExitCode;
use tokio_util::sync::CancellationToken;
use tracing::{Level, info};
use tracing_subscriber::{EnvFilter, fmt, prelude::*};

#[tokio::main]
async fn main() -> ExitCode {
    let args = Args::parse_args();
    setup_logging(&args);
    match run(&args).await {
        Ok(code) => code,
        Err(error) => {
            // Fatal diagnostics must stay visible even with RUST_LOG=off.
            if args.json_logs {
                eprintln!(
                    "{}",
                    serde_json::json!({"level":"ERROR","message":error.to_string()})
                );
            } else {
                eprintln!("Error: {error}");
            }
            ExitCode::FAILURE
        }
    }
}

async fn run(args: &Args) -> Result<ExitCode> {
    if !args.json_logs {
        print_banner();
    }
    let config = Config::from_args(args)?;
    anyhow::ensure!(
        args.input.is_file(),
        "Expected an input file: {}",
        args.input.display()
    );

    if args.dry_run {
        if args.json_logs {
            println!(
                "{}",
                serde_json::json!({
                    "status": "validated",
                    "endpoints": config.endpoints.len(),
                    "request": config.request,
                    "retry": config.retry,
                })
            );
        } else {
            println!("DRY RUN MODE");
            print_config_summary(args, &config);
        }
        return Ok(ExitCode::SUCCESS);
    }
    if args.verbose && !args.json_logs {
        print_config_summary(args, &config);
    }
    let processor = Processor::new(config)?;
    info!(input = %args.input.display(), output = ?args.output, "Starting processing");

    let cancel = CancellationToken::new();
    let processing = processor.process_file_with_cancellation(
        args.input.clone(),
        args.output.clone(),
        args.errors.clone(),
        !args.no_progress && !args.json_logs,
        cancel.clone(),
    );
    tokio::pin!(processing);
    let result = tokio::select! {
        signal = tokio::signal::ctrl_c() => {
            signal?;
            cancel.cancel();
            tracing::warn!("Interrupted. Recording unfinished rows as errors.");
            processing.await?
        }
        result = &mut processing => result?,
    };

    // Print results
    if !args.json_logs {
        result.print_summary();

        if let Some(output) = &args.output {
            println!(
                "\n{} Results saved to: {}",
                style("✓").green().bold(),
                output.display()
            );
        }

        if result.failure_count > 0 {
            println!(
                "{} Errors saved to: {}",
                style("⚠").yellow().bold(),
                args.errors.display()
            );
        }
    } else {
        // JSON output for programmatic consumption
        let json_result = serde_json::json!({
            "status": if cancel.is_cancelled() { "interrupted" } else { "complete" },
            "total_processed": result.total_processed,
            "success_count": result.success_count,
            "failure_count": result.failure_count,
            "success_rate": result.success_rate(),
            "elapsed_seconds": result.elapsed.as_secs_f64(),
            "avg_latency_ms": result.avg_latency_ms,
            "throughput_rps": result.overall_rps,
        });
        println!("{}", serde_json::to_string(&json_result)?);
    }

    if cancel.is_cancelled() {
        return Ok(ExitCode::from(130));
    }
    if result.failure_count > 0 && (result.success_count == 0 || args.fail_on_error) {
        return Ok(ExitCode::FAILURE);
    }
    Ok(ExitCode::SUCCESS)
}

fn setup_logging(args: &Args) {
    let level = if args.verbose {
        Level::DEBUG
    } else {
        Level::INFO
    };

    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new(format!("cli_batch_requester={},cbr={}", level, level)));

    if args.json_logs {
        tracing_subscriber::registry()
            .with(filter)
            .with(fmt::layer().json().with_writer(std::io::stderr))
            .init();
    } else {
        tracing_subscriber::registry()
            .with(filter)
            .with(
                fmt::layer()
                    .with_writer(std::io::stderr)
                    .with_target(false)
                    .with_thread_ids(false)
                    .compact(),
            )
            .init();
    }
}

fn print_banner() {
    let banner = r#"
  ____ _     ___      ____        _       _
 / ___| |   |_ _|    | __ )  __ _| |_ ___| |__
| |   | |    | |     |  _ \ / _` | __/ __| '_ \
| |___| |___ | |     | |_) | (_| | || (__| | | |
 \____|_____|___|    |____/ \__,_|\__\___|_| |_|
 |  _ \ ___ __ _ _   _  ___ ___| |_ ___ _ __
 | |_) / _ / _` | | | |/ _ / __| __/ _ \ '__|
 |  _ <  __/ (_| | |_| |  __\__ \ ||  __/ |
 |_| \_\___|\__, |\__,_|\___|___/\__\___|_|
               |_|
    "#;

    println!("{}", style(banner).cyan().bold());
    println!(
        "    {}",
        style("High-Performance Batch API Client").white().dim()
    );
    println!(
        "    {}",
        style(format!("v{}", cli_batch_requester::VERSION))
            .white()
            .dim()
    );
    println!();
}

fn print_config_summary(args: &Args, config: &Config) {
    println!("{}", style("Configuration:").bold());
    println!("  Input:      {}", args.input.display());
    if let Some(output) = &args.output {
        println!("  Output:     {}", output.display());
    }
    println!("  Errors:     {}", args.errors.display());
    println!("  Rate Limit: {} req/sec", config.request.rate_limit);
    println!("  Workers:    {}", config.request.workers);
    println!("  Timeout:    {:?}", config.request.timeout);
    println!("  Attempts:   {}", config.retry.max_attempts);
    println!("  Endpoints:  {}", config.endpoints.len());
    for (i, ep) in config.endpoints.iter().enumerate() {
        println!(
            "    {}. {} (weight: {}, max: {})",
            i + 1,
            ep.display_url(),
            ep.weight,
            ep.max_concurrent
        );
    }
    println!();
}
