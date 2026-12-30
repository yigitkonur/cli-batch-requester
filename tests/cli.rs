//! Exercise the real executable with a fresh HOME and loopback-only servers.
use serde_json::{Value, json};
use std::fs;
use std::process::{Output, Stdio};
use std::time::{Duration, Instant};
use tempfile::TempDir;
use tokio::process::Command;
use tokio::time::timeout;
use wiremock::matchers::{header, method};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

struct Batch(TempDir);

impl Batch {
    fn new(input: impl AsRef<[u8]>, config: Value) -> Self {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("in"), input).unwrap();
        fs::write(dir.path().join("config"), config.to_string()).unwrap();
        Self(dir)
    }

    fn command(&self) -> Command {
        self.configure(Command::new(env!("CARGO_BIN_EXE_cbr")))
    }

    fn configure(&self, mut command: Command) -> Command {
        command
            .env_clear()
            .env("HOME", self.0.path())
            .env("TEST_KEY", "synthetic")
            .current_dir(self.0.path())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .args([
                "-c",
                "config",
                "-i",
                "in",
                "-o",
                "ok",
                "-e",
                "bad",
                "--json-logs",
            ]);
        command
    }

    fn rows(&self, path: &str) -> Vec<Value> {
        let mut rows: Vec<Value> = fs::read_to_string(self.0.path().join(path))
            .unwrap()
            .lines()
            .map(|s| serde_json::from_str(s).unwrap())
            .collect();
        rows.sort_by_key(|row| row["line_number"].as_u64().unwrap());
        rows
    }

    fn assert_count(&self, summary: &Value, ok: usize, bad: usize) {
        assert_eq!(summary["total_processed"], ok + bad);
        assert_eq!(summary["success_count"], ok);
        assert_eq!(summary["failure_count"], bad);
        assert_eq!(self.rows("ok").len(), ok);
        assert_eq!(self.rows("bad").len(), bad);
    }
}

async fn run(command: &mut Command, code: i32) -> Output {
    let out = timeout(Duration::from_secs(15), command.output())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(out.status.code(), Some(code), "{out:?}");
    out
}

fn summary(out: &Output) -> Value {
    serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|_| panic!("expected a single summary: {out:?}"))
}

#[tokio::test]
async fn config_precedence_and_example_round_trip() {
    let mut config: Value = serde_json::from_str(include_str!("../examples/config.json")).unwrap();
    config["request"] = json!({"timeout":"9s","rate_limit":12,"workers":7});
    config["retry"]["max_attempts"] = json!(2);
    let batch = Batch::new("", config);
    let mut cmd = batch.command();
    cmd.arg("--dry-run");
    let missing = run(&mut cmd, 1).await;
    assert!(String::from_utf8_lossy(&missing.stderr).contains("LOCAL_API_KEY"));
    cmd.env("LOCAL_API_KEY", "test");
    let file = summary(&run(&mut cmd, 0).await);
    assert_eq!(
        file["request"],
        json!({"timeout":"9s","rate_limit":12,"workers":7})
    );
    assert_eq!(file["retry"]["initial_backoff"], "100ms");
    assert_eq!(file["retry"]["max_attempts"], 2);
    cmd.env("CBR_RATE", "30")
        .env("CBR_WORKERS", "5")
        .env("CBR_MAX_ATTEMPTS", "1")
        .env("CBR_TIMEOUT", "8");
    let env = summary(&run(&mut cmd, 0).await);
    assert_eq!(
        env["request"],
        json!({"timeout":"8s","rate_limit":30,"workers":5})
    );
    assert_eq!(env["retry"]["max_attempts"], 1);
    cmd.args(["-r", "1000", "-w", "50", "-t", "30", "-a", "3"]);
    let flags = summary(&run(&mut cmd, 0).await);
    assert_eq!(
        flags["request"],
        json!({"timeout":"30s","rate_limit":1000,"workers":50})
    );
    assert_eq!(flags["retry"]["max_attempts"], 3);
    assert!(!batch.0.path().join("ok").exists());
}

#[tokio::test]
async fn saturation_preserves_every_line_and_passes_headers() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(header("X-Test", "hello"))
        .and(header("Authorization", "Bearer synthetic"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_millis(5))
                .set_body_json(json!({"ok":true})),
        )
        .expect(400)
        .mount(&server)
        .await;
    let input: String = (1..=400)
        .map(|id| {
            format!(
                "{}\n",
                json!({"body":{"id":id},"headers":{"X-Test":"hello"},"id":id})
            )
        })
        .collect();
    let batch = Batch::new(
        input,
        json!({"endpoints":[{"url":server.uri(),"max_concurrent":8,"api_key":"${TEST_KEY}"}]}),
    );
    let out = run(batch.command().args(["--workers", "200"]), 0).await;
    batch.assert_count(&summary(&out), 400, 0);
    for (i, row) in batch.rows("ok").iter().enumerate() {
        assert_eq!(row["line_number"], i + 1);
        assert_eq!(row["request_metadata"]["id"], i + 1);
        assert_eq!(row["metadata"]["attempts"], 1);
        assert_eq!(row["response"]["ok"], true);
    }
}

#[tokio::test]
async fn unicode_client_errors_do_not_disable_an_endpoint() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(400).set_body_string("€".repeat(250)))
        .expect(50)
        .mount(&server)
        .await;
    let batch = Batch::new(
        "{\"input\":\"bad\",\"id\":7}\n".repeat(50),
        json!({"endpoints":[{"url":server.uri(),"max_concurrent":1}]}),
    );
    let out = run(&mut batch.command(), 1).await;
    batch.assert_count(&summary(&out), 0, 50);
    for (i, row) in batch.rows("bad").iter().enumerate() {
        assert_eq!(row["line_number"], i + 1);
        assert_eq!(row["status_code"], 400);
        assert_eq!(row["attempts"], 1);
        assert_eq!(row["request_metadata"]["id"], 7);
        assert_eq!(row["error"], format!("HTTP 400: {}...", "€".repeat(166)));
    }
}

#[tokio::test]
async fn error_preview_keeps_text_after_invalid_bytes_and_drops_a_split_character() {
    let server = MockServer::start().await;
    let mut body = b"ab\xff".to_vec();
    body.extend_from_slice("€".repeat(200).as_bytes());
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(400).set_body_bytes(body))
        .mount(&server)
        .await;
    let batch = Batch::new(
        r#"{"input":"bad"}"#,
        json!({"endpoints":[{"url":server.uri()}]}),
    );
    let out = run(&mut batch.command(), 1).await;
    batch.assert_count(&summary(&out), 0, 1);
    // 3 prefix bytes + 165 complete euro signs + 2 bytes of the next sign.
    assert_eq!(
        batch.rows("bad")[0]["error"],
        format!("HTTP 400: ab�{}...", "€".repeat(165))
    );
}

#[tokio::test]
async fn invalid_lines_stay_local_and_mixed_exit_is_configurable() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!(true)))
        .expect(4)
        .mount(&server)
        .await;
    let batch = Batch::new(b"\n{\"input\":\"ok\"}\n{\n\xff\n \t\r\n{}\n{\"input\":\"bad\",\"headers\":{\"Host\":\"bad\"}}\n{\"body\":{}}",
        json!({"endpoints":[{"url":server.uri()}]}));
    for (options, code) in [(vec![], 0), (vec!["--fail-on-error"], 1)] {
        let out = run(batch.command().args(options), code).await;
        batch.assert_count(&summary(&out), 2, 4);
        let numbers = |file| {
            batch
                .rows(file)
                .iter()
                .map(|r| r["line_number"].as_u64().unwrap())
                .collect::<Vec<_>>()
        };
        assert_eq!(numbers("ok"), [2, 8]);
        assert_eq!(numbers("bad"), [3, 4, 6, 7]);
        assert!(batch.rows("bad").iter().all(|r| r["attempts"] == 0));
    }
}

#[tokio::test]
async fn rate_and_retry_after_independently_gate_retries() {
    for (rate, status) in [(1, 503), (1000, 429)] {
        let server = MockServer::start().await;
        let mut first = ResponseTemplate::new(status);
        if status == 429 {
            first = first.insert_header("Retry-After", "1");
        }
        Mock::given(method("POST"))
            .respond_with(first)
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!(true)))
            .expect(1)
            .mount(&server)
            .await;
        let batch = Batch::new(
            r#"{"input":"one"}"#,
            json!({"endpoints":[{"url":server.uri()}],"request":{"rate_limit":rate}}),
        );
        let start = Instant::now();
        let out = run(&mut batch.command(), 0).await;
        assert!(start.elapsed() >= Duration::from_millis(950));
        batch.assert_count(&summary(&out), 1, 0);
        assert_eq!(batch.rows("ok")[0]["metadata"]["attempts"], 2);
    }
}

#[tokio::test]
async fn retry_switches_endpoint_and_rebuilds_model() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(503))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .respond_with(|request: &Request| {
            ResponseTemplate::new(200).set_body_json(request.body_json::<Value>().unwrap())
        })
        .mount(&server)
        .await;
    let endpoint = |model| json!({"url": format!("{}/{model}",server.uri()),"model":model});
    let batch = Batch::new(
        r#"{"input":"one"}"#,
        json!({"endpoints":[endpoint("a"),endpoint("b")]}),
    );
    batch.assert_count(&summary(&run(&mut batch.command(), 0).await), 1, 0);
    let sent = server.received_requests().await.unwrap();
    assert_eq!(sent.len(), 2);
    assert_ne!(sent[0].url, sent[1].url);
    let row = &batch.rows("ok")[0];
    assert_eq!(
        row["response"]["model"],
        sent[1].url.path().trim_start_matches('/')
    );
    assert_eq!(row["metadata"]["attempts"], 2);
}

#[tokio::test]
async fn aliases_are_caught_before_truncation() {
    let batch = Batch::new("keep", json!({"endpoints":[{"url":"http://127.0.0.1:1"}]}));
    let path = batch.0.path();
    fs::hard_link(path.join("in"), path.join("ok")).unwrap();
    run(&mut batch.command(), 1).await;
    assert_eq!(fs::read_to_string(path.join("in")).unwrap(), "keep");
    fs::remove_file(path.join("ok")).unwrap();
    fs::write(path.join("bad"), "keep too").unwrap();
    fs::hard_link(path.join("bad"), path.join("ok")).unwrap();
    run(&mut batch.command(), 1).await;
    assert_eq!(fs::read_to_string(path.join("bad")).unwrap(), "keep too");
}

#[cfg(unix)]
#[tokio::test]
async fn deferred_write_failure_is_fatal() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!(true)))
        .mount(&server)
        .await;
    for (input, file) in [(r#"{"input":"one"}"#, "ok"), ("{", "bad")] {
        let batch = Batch::new(input, json!({"endpoints":[{"url":server.uri()}]}));
        let mut shell = Command::new("/bin/sh");
        shell.args([
            "-c",
            r#"trap '' XFSZ; ulimit -f 0; exec "$@""#,
            "test",
            env!("CARGO_BIN_EXE_cbr"),
        ]);
        let output = run(&mut batch.configure(shell), 1).await;
        assert!(output.stdout.is_empty());
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(&format!("output file '{file}'")),
            "{output:?}"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn sigint_preserves_written_results_and_accounts_for_the_rest() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!(true)))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(10)))
        .mount(&server)
        .await;
    let batch = Batch::new(
        "{\"input\":\"x\"}\n".repeat(100),
        json!({"endpoints":[{"url":server.uri()}]}),
    );
    let child = batch.command().args(["--workers", "1"]).spawn().unwrap();
    timeout(Duration::from_secs(5), async {
        while server.received_requests().await.unwrap().len() < 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(batch.rows("ok").len(), 1);
    let status = Command::new("/bin/kill")
        .arg("-INT")
        .arg(child.id().unwrap().to_string())
        .stdin(Stdio::null())
        .status()
        .await
        .unwrap();
    assert!(status.success());
    let output = timeout(Duration::from_secs(5), child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(output.status.code(), Some(130));
    let summary = summary(&output);
    assert_eq!(summary["status"], "interrupted");
    batch.assert_count(&summary, 1, 99);
    for (i, row) in batch.rows("bad").iter().enumerate() {
        assert_eq!(row["line_number"], i + 2);
        assert_eq!(row["attempts"], usize::from(i == 0));
        assert_eq!(row["error"], "interrupted");
    }
}

#[tokio::test]
async fn invalid_settings_fail_before_opening_outputs() {
    for config in [
        json!({"endpoints":[{"url":"ftp://127.0.0.1"}]}),
        json!({"endpoints":[{"url":"http://127.0.0.1","max_concurrent":0}]}),
        json!({"endpoints":[{"url":"http://127.0.0.1"}],"request":{"rate_limit":0}}),
        json!({"endpoints":[{"url":"http://127.0.0.1"}],"request":{"timeout":"0s"}}),
        json!({"endpoints":[{"url":"http://127.0.0.1"}],"retry":{"max_attempts":0}}),
    ] {
        let batch = Batch::new("", config);
        let output = run(batch.command().env("RUST_LOG", "off"), 1).await;
        assert!(String::from_utf8_lossy(&output.stderr).contains("invalid configuration"));
        assert!(!batch.0.path().join("ok").exists());
    }
}

#[tokio::test]
async fn reused_processor_has_per_file_totals_and_releases_cancelled_slots() {
    use cli_batch_requester::{Config, Processor};
    use tokio_util::sync::CancellationToken;
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(10)))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!(true)))
        .mount(&server)
        .await;
    let config: Config =
        serde_json::from_value(json!({"endpoints":[{"url":server.uri(),"max_concurrent":1}]}))
            .unwrap();
    let processor = Processor::new(config).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in");
    let errors = dir.path().join("errors");
    fs::write(&input, "{\"input\":\"one\"}\n".repeat(5)).unwrap();
    let cancel = CancellationToken::new();
    let interrupted = processor.process_file_with_cancellation(
        input.clone(),
        None,
        errors.clone(),
        false,
        cancel.clone(),
    );
    let observe = async {
        while server.received_requests().await.unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(processor.load_balancer().total_in_flight(), 1);
        cancel.cancel();
    };
    let (result, ()) = timeout(Duration::from_secs(5), async {
        tokio::join!(interrupted, observe)
    })
    .await
    .unwrap();
    assert_eq!(result.unwrap().failure_count, 5);
    assert_eq!(processor.load_balancer().total_in_flight(), 0);
    fs::write(&input, "{\"input\":\"two\"}").unwrap();
    let result = timeout(
        Duration::from_secs(5),
        processor.process_file(input, None, errors, false),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!((result.success_count, result.failure_count), (1, 0));
    let snapshot = processor.stats();
    assert_eq!(
        (
            snapshot.total_lines,
            snapshot.total_processed,
            snapshot.failure_count
        ),
        (1, 1, 0)
    );
}
