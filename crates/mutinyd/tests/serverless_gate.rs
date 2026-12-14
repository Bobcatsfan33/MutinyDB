#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]
//! **The serverless gate** (docs/SERVERLESS.md, phase S1): scale-to-zero on the M7 sleep path.
//!
//! 1. An idle tenant is slept by the reaper with a checkpoint, and its next request wakes it
//!    bounded and answers exactly what a never-slept read answered.
//! 2. Traffic that races the reaper is never dropped and never double-applied: every write is
//!    acknowledged exactly once and the final rollup counts every row exactly once.
//! 3. With no tenant resident for `exit_after_idle_secs`, the process exits 0 by itself, and a
//!    fresh process wakes every tenant through its checkpoint (not crash replay) with the same
//!    answers.
//! 4. SIGTERM is a graceful fleet-wide sleep: the registry says asleep and the restart wakes
//!    through the checkpoint.
//!
//! The real binary is exercised, not the library, so the signal wiring is covered too.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const OPERATOR: &str = "serverless-operator";

const ROLLUP_SQL: &str = "SELECT telemetry.branch AS branch, SUM(telemetry.cost_micros) AS \
                          total, COUNT(*) AS n FROM telemetry GROUP BY telemetry.branch";

fn request(
    address: SocketAddr,
    method: &str,
    path: &str,
    body: &[u8],
    bearer: Option<&str>,
) -> Result<(u16, String), String> {
    let mut stream =
        TcpStream::connect_timeout(&address, Duration::from_secs(10)).map_err(|e| e.to_string())?;
    stream
        .set_read_timeout(Some(Duration::from_secs(120)))
        .map_err(|e| e.to_string())?;
    let auth = bearer
        .map(|token| format!("Authorization: Bearer {token}\r\n"))
        .unwrap_or_default();
    let head = format!(
        "{method} {path} HTTP/1.1\r\nHost: mutinyd\r\n{auth}Content-Length: {}\r\n\r\n",
        body.len()
    );
    stream
        .write_all(head.as_bytes())
        .map_err(|e| e.to_string())?;
    stream.write_all(body).map_err(|e| e.to_string())?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).map_err(|e| e.to_string())?;
    let text = String::from_utf8_lossy(&raw).into_owned();
    let status: u16 = text
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .ok_or("no status")?;
    Ok((
        status,
        text.split_once("\r\n\r\n")
            .map(|(_, body)| body.to_owned())
            .unwrap_or_default(),
    ))
}

fn ok(address: SocketAddr, method: &str, path: &str, body: &[u8], bearer: Option<&str>) -> String {
    let (status, text) = request(address, method, path, body, bearer).expect("request");
    assert_eq!(status, 200, "{method} {path}: {text}");
    text
}

fn tenant(name: &str) -> String {
    format!(
        r#"{{
      "name": "{name}",
      "quota": {{"requests_per_sec": 100000, "bytes_per_sec": 268435456, "queue_depth": 256}},
      "tables": [
        {{"name": "telemetry",
         "columns": [["event_id","utf8"],["branch","utf8"],["body","utf8"],["cost_micros","int64"],["error","bool"],["event_time","int64"]],
         "key_column": "event_id", "branch_column": "branch", "plane": "events"}}
      ]
    }}"#
    )
}

fn write_config(dir: &Path, idle_sleep_secs: u64, exit_after_idle_secs: u64) -> std::path::PathBuf {
    let path = dir.join("config.json");
    std::fs::write(
        &path,
        format!(
            r#"{{
  "listen": "127.0.0.1:0",
  "operator_token": "{OPERATOR}",
  "data_dir": {data_dir},
  "embedding": {{"dim": 16, "version": "m4-v1"}},
  "serverless": {{"idle_sleep_secs": {idle_sleep_secs}, "exit_after_idle_secs": {exit_after_idle_secs}}},
  "tenants": [{a}, {b}]
}}"#,
            data_dir = serde_json::json!(dir.join("data")),
            a = tenant("alpha"),
            b = tenant("beta"),
        ),
    )
    .expect("config");
    path
}

fn spawn(config: &Path) -> (Child, SocketAddr) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_mutinyd"))
        .arg(config)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("mutinyd spawns");
    let stdout = child.stdout.take().expect("stdout");
    let mut lines = BufReader::new(stdout).lines();
    let address: SocketAddr = loop {
        let line = lines.next().expect("address").expect("readable");
        if let Some(rest) = line.strip_prefix("listening ") {
            break rest.parse().expect("address");
        }
    };
    std::thread::spawn(move || for _ in lines {});
    (child, address)
}

fn write(address: SocketAddr, name: &str, id: &str, cost: i64) {
    let body = serde_json::json!({
        "actor": "gate", "session": "s", "branch": "s",
        "intent": "load", "sources": [{"system": "gate", "record": id}],
        "table": "telemetry",
        "rows": [[id, "s", "body", cost, false, 1000]],
    });
    ok(
        address,
        "POST",
        &format!("/v1/{name}/write"),
        body.to_string().as_bytes(),
        None,
    );
}

fn register(address: SocketAddr, name: &str) -> u64 {
    ok(
        address,
        "POST",
        &format!("/v1/{name}/sql/register"),
        ROLLUP_SQL.as_bytes(),
        None,
    )
    .trim()
    .parse()
    .expect("handle")
}

fn read(address: SocketAddr, name: &str, handle: u64) -> String {
    ok(
        address,
        "GET",
        &format!("/v1/{name}/sql/read?handle={handle}"),
        b"",
        None,
    )
}

fn resident(address: SocketAddr) -> usize {
    ok(address, "GET", "/fleet/status", b"", Some(OPERATOR))
        .lines()
        .find_map(|line| line.strip_prefix("resident ")?.trim().parse().ok())
        .expect("resident")
}

fn metric(address: SocketAddr, name: &str) -> u64 {
    ok(address, "GET", "/metrics", b"", None)
        .lines()
        .filter(|line| line.starts_with(name))
        .filter_map(|line| line.rsplit(' ').next()?.parse::<f64>().ok())
        .map(|value| value as u64)
        .sum()
}

fn registry_states(dir: &Path) -> serde_json::Value {
    let text =
        std::fs::read_to_string(dir.join("data").join("fleet-registry.json")).expect("registry");
    serde_json::from_str(&text).expect("registry json")
}

fn wait_until(budget: Duration, mut check: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + budget;
    while Instant::now() < deadline {
        if check() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

#[test]
fn an_idle_tenant_sleeps_and_wakes_bounded_with_identical_answers() {
    let dir = tempfile::tempdir().expect("dir");
    let config = write_config(dir.path(), 1, 0);
    let (mut child, address) = spawn(&config);

    for i in 0..20 {
        write(address, "alpha", &format!("a-{i}"), 1_000);
    }
    let handle = register(address, "alpha");
    let before = read(address, "alpha", handle);
    assert!(before.contains("20000"), "{before}");
    assert_eq!(resident(address), 1);

    assert!(
        wait_until(Duration::from_secs(20), || resident(address) == 0),
        "the idle reaper slept alpha"
    );
    assert!(metric(address, "mutiny_fleet_idle_sleeps_total") >= 1);

    let after = read(address, "alpha", handle);
    assert_eq!(
        before, after,
        "the bounded wake answers what the live plane answered"
    );
    assert!(
        metric(address, "mutiny_fleet_wakes_total{path=\"checkpoint\"}") >= 1,
        "the wake went through the checkpoint, not crash replay"
    );

    ok(address, "POST", "/shutdown", b"", Some(OPERATOR));
    let _ = child.wait();
}

#[test]
fn traffic_racing_the_reaper_is_neither_dropped_nor_double_applied() {
    let dir = tempfile::tempdir().expect("dir");
    let config = write_config(dir.path(), 1, 0);
    let (mut child, address) = spawn(&config);
    let handle = register(address, "beta");

    // Bursts separated by pauses longer than the idle budget, so the reaper sleeps beta between
    // (and sometimes during) bursts. Several writers per burst race the sleep.
    let mut written = 0_u64;
    for burst in 0..4 {
        let threads: Vec<_> = (0..4)
            .map(|writer| {
                std::thread::spawn(move || {
                    for i in 0..15 {
                        write(address, "beta", &format!("b-{burst}-{writer}-{i}"), 1);
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().expect("writer");
        }
        written += 60;
        std::thread::sleep(Duration::from_millis(1_300));
    }

    let answer = read(address, "beta", handle);
    assert!(
        answer.contains(&format!("{written}")),
        "every acknowledged write counted exactly once: expected {written} rows in {answer}"
    );
    assert!(
        metric(address, "mutiny_fleet_idle_sleeps_total") >= 2,
        "the reaper actually slept beta between bursts"
    );
    println!(
        "serverless race: writes {written}, idle sleeps {}, redispatched {}",
        metric(address, "mutiny_fleet_idle_sleeps_total"),
        metric(address, "mutiny_redispatched_total")
    );

    ok(address, "POST", "/shutdown", b"", Some(OPERATOR));
    let _ = child.wait();
}

#[test]
fn an_idle_process_exits_by_itself_and_a_fresh_one_wakes_from_checkpoints() {
    let dir = tempfile::tempdir().expect("dir");
    let config = write_config(dir.path(), 1, 2);
    let (mut child, address) = spawn(&config);
    for i in 0..10 {
        write(address, "alpha", &format!("x-{i}"), 7);
    }
    let handle = register(address, "alpha");
    let before = read(address, "alpha", handle);

    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().expect("wait") {
            break status;
        }
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "the idle process did not exit"
        );
        std::thread::sleep(Duration::from_millis(100));
    };
    assert!(
        status.success(),
        "scale-to-zero is a clean exit: {status:?}"
    );
    // beta was never touched, so it was never resident; alpha was, and must exit asleep.
    assert_eq!(
        registry_states(dir.path())["rows"]["alpha"]["state"],
        "asleep",
        "the touched tenant is asleep with a checkpoint at exit"
    );

    let (mut fresh, address) = spawn(&config);
    let after = read(address, "alpha", handle);
    assert_eq!(
        before, after,
        "the cold start answers what the old process answered"
    );
    assert_eq!(
        metric(address, "mutiny_fleet_wakes_total{path=\"replay\"}"),
        0,
        "no crash replay after a scale-to-zero exit"
    );
    ok(address, "POST", "/shutdown", b"", Some(OPERATOR));
    let _ = fresh.wait();
}

#[test]
fn sigterm_is_a_graceful_fleet_wide_sleep() {
    let dir = tempfile::tempdir().expect("dir");
    let config = write_config(dir.path(), 0, 0);
    let (mut child, address) = spawn(&config);
    for name in ["alpha", "beta"] {
        write(address, name, "t-1", 5);
    }
    let handle = register(address, "alpha");
    let before = read(address, "alpha", handle);
    assert_eq!(resident(address), 2);

    let killed = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .expect("kill");
    assert!(killed.success());
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().expect("wait") {
            break status;
        }
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "SIGTERM did not stop mutinyd"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(status.success(), "SIGTERM exits cleanly: {status:?}");
    for row in registry_states(dir.path())["rows"]
        .as_object()
        .expect("rows")
        .values()
    {
        assert_eq!(row["state"], "asleep", "SIGTERM slept every tenant: {row}");
    }

    let (mut fresh, address) = spawn(&config);
    assert_eq!(read(address, "alpha", handle), before);
    assert_eq!(
        metric(address, "mutiny_fleet_wakes_total{path=\"replay\"}"),
        0,
        "the restart after SIGTERM is bounded, not a crash replay"
    );
    ok(address, "POST", "/shutdown", b"", Some(OPERATOR));
    let _ = fresh.wait();
}

#[test]
fn exit_after_idle_without_idle_sleep_is_refused_at_startup() {
    let dir = tempfile::tempdir().expect("dir");
    let config = write_config(dir.path(), 0, 5);
    let output = Command::new(env!("CARGO_BIN_EXE_mutinyd"))
        .arg(&config)
        .output()
        .expect("runs");
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("exit_after_idle_secs needs"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn writes_under_continuous_forced_sleeps_are_exactly_once() {
    // The adversarial form of the race: an operator thread sleeps the tenant back-to-back while
    // writers hammer it, so jobs land behind sleeps and on closed workers constantly.
    let dir = tempfile::tempdir().expect("dir");
    let config = write_config(dir.path(), 0, 0);
    let (mut child, address) = spawn(&config);
    let handle = register(address, "beta");

    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let sleeper = {
        let stop = std::sync::Arc::clone(&stop);
        std::thread::spawn(move || {
            let mut sleeps = 0_u64;
            while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                ok(
                    address,
                    "POST",
                    "/fleet/sleep",
                    br#"{"tenant": "beta"}"#,
                    Some(OPERATOR),
                );
                sleeps += 1;
            }
            sleeps
        })
    };
    let writers: Vec<_> = (0..6)
        .map(|writer| {
            std::thread::spawn(move || {
                for i in 0..40 {
                    write(address, "beta", &format!("f-{writer}-{i}"), 1);
                }
            })
        })
        .collect();
    for writer in writers {
        writer.join().expect("writer");
    }
    stop.store(true, std::sync::atomic::Ordering::SeqCst);
    let sleeps = sleeper.join().expect("sleeper");

    let answer = read(address, "beta", handle);
    assert!(
        answer.contains("240"),
        "240 acknowledged writes, each counted once: {answer}"
    );
    let redispatched = metric(address, "mutiny_redispatched_total");
    println!("forced race: writes 240, forced sleeps {sleeps}, redispatched {redispatched}");
    assert!(
        sleeps >= 5,
        "the sleeper actually interleaved ({sleeps} sleeps)"
    );

    ok(address, "POST", "/shutdown", b"", Some(OPERATOR));
    let _ = child.wait();
}

/// A restart is a handover, not an overlap.
///
/// `/shutdown` replies before the listener stops (docs/SERVERLESS.md), so an operator that
/// waits for the reply and immediately starts a successor -- systemd `Restart=`, a Knative
/// revision handover, `docker stop` then `docker run` -- can arrive while the predecessor is
/// still dropping its data-directory lock. With a zero-patience `try_lock` that correct
/// sequence is a coin flip: it took the M7 restart-and-enumerate gate red on `main` on
/// 2026-12-13 while the same commit had passed on the 11th and 12th.
///
/// This drives the real sequence, without the `wait()` that would paper over the window, ten
/// times. It is a scenario guard rather than a deterministic reproduction: the window is
/// scheduling-dependent and does not open on an idle developer machine. The deterministic
/// proof of the fix is in the PR -- holding the lock from another process, the pre-fix binary
/// refuses immediately and the fixed binary waits and then serves.
#[test]
fn restarting_into_the_same_data_directory_is_not_a_race() {
    let dir = tempfile::tempdir().expect("dir");
    let config = write_config(dir.path(), 0, 0);

    let (mut first, address) = spawn(&config);
    write(address, "alpha", "evt-1", 1_000);
    ok(address, "POST", "/shutdown", b"", Some(OPERATOR));

    for round in 0..10 {
        // Deliberately no `first.wait()`: the predecessor is on its way out and the successor
        // starts now, which is exactly what a restart does and exactly what used to race.
        let (next, next_address) = spawn(&config);
        ok(next_address, "POST", "/shutdown", b"", Some(OPERATOR));
        let status = first.wait().expect("waits");
        assert!(
            status.success(),
            "predecessor of round {round} exits 0, got {status}"
        );
        first = next;
    }
    assert!(first.wait().expect("waits").success());
}

#[test]
fn a_second_mutinyd_on_the_same_data_directory_is_refused() {
    // An overlapping rollout must not become a second writer.
    let dir = tempfile::tempdir().expect("dir");
    let config = write_config(dir.path(), 0, 0);
    let (mut first, address) = spawn(&config);
    let output = Command::new(env!("CARGO_BIN_EXE_mutinyd"))
        .arg(&config)
        .output()
        .expect("runs");
    assert!(
        !output.status.success(),
        "the second process must not start"
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("another mutinyd already serves"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    ok(address, "POST", "/shutdown", b"", Some(OPERATOR));
    let _ = first.wait();
    // Released with the process: a successor starts.
    let (mut successor, address) = spawn(&config);
    ok(address, "POST", "/shutdown", b"", Some(OPERATOR));
    let _ = successor.wait();
}
