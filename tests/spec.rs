//! Runs every scenario in spec/scenarios against the fake GitHub.
#![cfg(feature = "tinysandbox")]

mod support;

use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use serde_json::Value;
use support::{API, FakeGithub, FakeOptions, GRAPHQL, RAW, spec_dir};
use tinysandbox::vfs::{OpenMode, Vfs, VfsError};
use tinysandbox_github::{GithubVfs, Oid, PrefetchOptions};

#[test]
fn spec_scenarios() {
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    let mut files: Vec<_> = std::fs::read_dir(spec_dir().join("scenarios"))
        .expect("scenarios dir")
        .map(|entry| entry.expect("entry").path())
        .collect();
    files.sort();
    let mut passed = 0;
    let mut failures = Vec::new();
    for file in files {
        let scenarios: Vec<Value> =
            serde_json::from_str(&std::fs::read_to_string(&file).expect("read")).expect("parse");
        let group = file.file_stem().unwrap().to_string_lossy().into_owned();
        for scenario in scenarios {
            let name = format!("{group}: {}", scenario["name"].as_str().unwrap_or("?"));
            match run(&runtime, &scenario) {
                Ok(()) => passed += 1,
                Err(message) => failures.push(format!("{name}\n    {message}")),
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {} scenarios failed:\n{}",
        failures.len(),
        failures.len() + passed,
        failures.join("\n")
    );
    eprintln!("{passed} scenarios passed");
}

fn run(runtime: &tokio::runtime::Runtime, scenario: &Value) -> Result<(), String> {
    let fixture = scenario["fixture"].as_str().expect("fixture");
    let fake = FakeGithub::new(fixture, FakeOptions::from_json(&scenario["fake"]));
    let mount = &scenario["mount"];
    let mut builder = GithubVfs::builder(
        mount["owner"].as_str().unwrap_or("fixture"),
        mount["repo"].as_str().unwrap_or(fixture),
    )
    .transport(Arc::clone(&fake) as _)
    .api_base_url(mount["apiBaseUrl"].as_str().unwrap_or(API))
    .graphql_url(mount["graphqlUrl"].as_str().unwrap_or(GRAPHQL))
    .retry_base_delay(Duration::from_millis(mount["retryBaseDelayMs"].as_u64().unwrap_or(0)));
    builder = match mount.get("rawBaseUrl") {
        Some(Value::Null) => builder.raw_base_url(None),
        Some(url) => builder.raw_base_url(Some(url.as_str().expect("rawBaseUrl").to_owned())),
        None => builder.raw_base_url(Some(RAW.to_owned())),
    };
    if let Some(value) = mount["ref"].as_str() {
        builder = builder.git_ref(value);
    }
    if let Some(value) = mount["subdir"].as_str() {
        builder = builder.subdir(value);
    }
    if let Some(value) = mount["token"].as_str() {
        builder = builder.token(value);
    }
    if let Some(value) = mount["graphql"].as_bool() {
        builder = builder.graphql(value);
    }
    let number = |key: &str| mount[key].as_u64();
    if let Some(n) = number("readaheadFiles") {
        builder = builder.readahead_files(n as usize);
    }
    if let Some(n) = number("readaheadBytes") {
        builder = builder.readahead_bytes(n);
    }
    if let Some(n) = number("batchMaxFileBytes") {
        builder = builder.batch_max_file_bytes(n);
    }
    if let Some(n) = number("graphqlBatchFiles") {
        builder = builder.graphql_batch_files(n as usize);
    }
    if let Some(n) = number("graphqlBatchBytes") {
        builder = builder.graphql_batch_bytes(n);
    }
    if let Some(n) = number("largeFileBytes") {
        builder = builder.large_file_bytes(n);
    }
    if let Some(n) = number("rangeChunkBytes") {
        builder = builder.range_chunk_bytes(n);
    }
    if let Some(n) = number("cacheBytes") {
        builder = builder.cache_bytes(n);
    }
    if let Some(n) = number("maxRetries") {
        builder = builder.max_retries(n as u32);
    }
    if let Some(n) = number("maxRetryDelayMs") {
        builder = builder.max_retry_delay(Duration::from_millis(n));
    }
    if let Some(n) = number("concurrency") {
        builder = builder.concurrency(n as usize);
    }

    let opened = runtime.block_on(builder.connect());
    if let Some(counts) = scenario["open"]["requests"].as_object() {
        for (kind, expected) in counts {
            if Some(fake.count(kind)) != expected.as_u64() {
                return Err(format!("open: expected {expected} {kind} requests, got {}", fake.count(kind)));
            }
        }
    }
    let vfs = match (opened, scenario["open"]["error"].as_str()) {
        (Ok(_), Some(expected)) => return Err(format!("open: expected {expected}, mounted")),
        (Err(error), Some(expected)) if error.errno_name() == expected => return Ok(()),
        (Err(error), _) => return Err(format!("open: {error}")),
        (Ok(vfs), None) => vfs,
    };

    for (index, step) in scenario["steps"].as_array().into_iter().flatten().enumerate() {
        let op = step["op"].as_str().expect("op");
        let context = |message: String| format!("step {index} ({op}): {message}");
        let outcome: Result<Value, VfsError> = match op {
            "stat" => vfs.stat(path(step)).map(|m| metadata_json(m.is_dir(), m.len)),
            "readdir" => vfs.readdir(path(step)).map(|entries| {
                Value::Array(
                    entries
                        .into_iter()
                        .map(|entry| {
                            let mut value = metadata_json(entry.metadata.is_dir(), entry.metadata.len);
                            value["name"] = Value::String(entry.name);
                            value
                        })
                        .collect(),
                )
            }),
            "read" => {
                let chunk = step["chunk"].as_u64().unwrap_or(65_536) as usize;
                read(&vfs, path(step), 0, u64::MAX, chunk)
            }
            "readAt" => read(
                &vfs,
                path(step),
                step["offset"].as_u64().expect("offset"),
                step["length"].as_u64().expect("length"),
                65_536,
            ),
            "open" => vfs
                .open(path(step), open_mode(&step["mode"]))
                .and_then(|handle| vfs.close(handle))
                .map(|()| Value::Null),
            "mkdir" => vfs.mkdir(path(step)).map(|()| Value::Null),
            "rmdir" => vfs.rmdir(path(step)).map(|()| Value::Null),
            "unlink" => vfs.unlink(path(step)).map(|()| Value::Null),
            "rename" => vfs
                .rename(step["from"].as_str().unwrap(), step["to"].as_str().unwrap())
                .map(|()| Value::Null),
            "prefetch" => {
                let options = &step["options"];
                let mut prefetch = PrefetchOptions::default();
                if let Some(path) = options["path"].as_str() {
                    prefetch.path = path.to_owned();
                }
                prefetch.max_file_bytes = options["maxFileBytes"].as_u64();
                runtime
                    .block_on(vfs.repo().prefetch(prefetch))
                    .map_err(VfsError::from)
                    .map(|report| {
                        serde_json::json!({
                            "files": report.files, "bytes": report.bytes,
                            "failed": report.failed, "remaining": report.remaining,
                        })
                    })
            }
            "requests" => {
                for (kind, expected) in step["expect"].as_object().expect("expect") {
                    let actual = fake.count(kind);
                    if Some(actual) != expected.as_u64() {
                        return Err(context(format!("{kind}: expected {expected}, got {actual}")));
                    }
                }
                continue;
            }
            other => return Err(context(format!("unknown op {other}"))),
        };
        match (outcome, step.get("error").and_then(Value::as_str)) {
            (Ok(value), None) => check(op, &step["expect"], &value).map_err(context)?,
            (Ok(value), Some(expected)) => {
                return Err(context(format!("expected {expected}, got {value}")));
            }
            (Err(error), Some(expected)) if error.errno().name() == expected => {}
            (Err(error), _) => return Err(context(format!("failed with {}", error.errno().name()))),
        }
    }
    Ok(())
}

fn path(step: &Value) -> &str {
    step["path"].as_str().expect("path")
}

fn metadata_json(is_dir: bool, len: u64) -> Value {
    serde_json::json!({ "fileType": if is_dir { "directory" } else { "file" }, "len": len })
}

fn open_mode(mode: &Value) -> OpenMode {
    let flag = |key: &str| mode[key].as_bool().unwrap_or(false);
    OpenMode {
        read: flag("read"),
        write: flag("write"),
        create: flag("create") || flag("createNew"),
        create_new: flag("createNew"),
        truncate: flag("truncate"),
        append: flag("append"),
    }
}

fn read(vfs: &GithubVfs, path: &str, offset: u64, length: u64, chunk: usize) -> Result<Value, VfsError> {
    let handle = vfs.open(path, OpenMode::read_only())?;
    let mut out = Vec::new();
    let mut buf = vec![0u8; chunk];
    let result = loop {
        let want = (length - out.len() as u64).min(chunk as u64) as usize;
        if want == 0 {
            break Ok(());
        }
        match vfs.read_at(handle, offset + out.len() as u64, &mut buf[..want]) {
            Ok(0) => break Ok(()),
            Ok(count) => out.extend_from_slice(&buf[..count]),
            Err(error) => break Err(error),
        }
    };
    vfs.close(handle)?;
    result?;
    Ok(serde_json::json!({ "bytes": base64::engine::general_purpose::STANDARD.encode(&out) }))
}

fn check(op: &str, expect: &Value, actual: &Value) -> Result<(), String> {
    if matches!(op, "read" | "readAt") {
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(actual["bytes"].as_str().unwrap())
            .unwrap();
        if let Some(text) = expect["utf8"].as_str()
            && bytes != text.as_bytes() {
                return Err(format!("expected {text:?}, got {:?}", String::from_utf8_lossy(&bytes)));
            }
        if let Some(encoded) = expect["base64"].as_str() {
            let expected = base64::engine::general_purpose::STANDARD.decode(encoded).unwrap();
            if bytes != expected {
                return Err(format!("expected base64 {encoded}, got {bytes:?}"));
            }
        }
        if let Some(sha) = expect["gitBlob"].as_str() {
            let actual = Oid::for_blob(&bytes).to_hex();
            if actual != sha {
                return Err(format!("expected blob {sha}, got {actual} ({} bytes)", bytes.len()));
            }
        }
        if let Some(len) = expect["len"].as_u64()
            && bytes.len() as u64 != len {
                return Err(format!("expected {len} bytes, got {}", bytes.len()));
            }
        return Ok(());
    }
    if expect.is_null() || expect == actual {
        Ok(())
    } else {
        Err(format!("expected {expect}, got {actual}"))
    }
}
