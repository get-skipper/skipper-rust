//! Runs `conformance/cases.json`, shared by every Skipper port (master copy: get-skipper/skipper).

use serde_json::{json, Value};

use crate::client::tests::{config, FakeApi};
use crate::client::{fetch_all, TestEntry};
use crate::resolver::SkipperResolver;
use crate::testid::normalize_test_id;
use crate::writer::SheetsWriter;
use crate::{Error, ENV_LOCK};

fn cases(section: &str) -> Vec<Value> {
    let data = include_str!("../../../conformance/cases.json");
    let all: Value = serde_json::from_str(data).unwrap();
    all[section].as_array().unwrap().clone()
}

fn with_header(data: &Value) -> Value {
    let mut rows = vec![json!(["testId", "disabledUntil"])];
    rows.extend(data.as_array().unwrap().iter().cloned());
    Value::Array(rows)
}

fn api(tabs: &[(String, Value)]) -> FakeApi {
    FakeApi {
        sheets: tabs
            .iter()
            .enumerate()
            .map(|(id, (title, data))| (title.clone(), id as i64, with_header(data)))
            .collect(),
        ..Default::default()
    }
}

fn iso(entry: &TestEntry) -> Value {
    entry.disabled_until.map_or(Value::Null, |d| {
        json!(d.format("%Y-%m-%dT%H:%M:%SZ").to_string())
    })
}

fn text(v: &Value) -> &str {
    v.as_str().unwrap()
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array()
        .unwrap()
        .iter()
        .map(|s| text(s).to_string())
        .collect()
}

#[test]
fn normalize() {
    for c in cases("normalize") {
        assert_eq!(normalize_test_id(text(&c["input"])), text(&c["expected"]));
    }
}

#[test]
fn dates() {
    for c in cases("dates") {
        let api = api(&[("primary".into(), json!([["a > t", c["cell"]]]))]);
        let entries = fetch_all(&api, &config()).unwrap().entries;
        assert_eq!(iso(&entries[0]), c["expected"], "{}", c["cell"]);
    }
}

#[test]
fn merge() {
    for c in cases("merge") {
        let mut tabs = vec![("primary".to_string(), c["primary"].clone())];
        let references = c["references"].as_array().unwrap();
        for (i, rows) in references.iter().enumerate() {
            tabs.push((format!("ref{i}"), rows.clone()));
        }
        let cfg = config().with_reference_sheets((0..references.len()).map(|i| format!("ref{i}")));
        let got: serde_json::Map<String, Value> = fetch_all(&api(&tabs), &cfg)
            .unwrap()
            .entries
            .iter()
            .map(|e| (normalize_test_id(&e.test_id), iso(e)))
            .collect();
        assert_eq!(Value::Object(got), c["expected"], "{}", c["name"]);
    }
}

#[test]
fn fallback() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("cache.json");
    let ok = || {
        let api = api(&[("primary".into(), json!([["a > t", "2999-01-01"]]))]);
        Ok(fetch_all(&api, &config())?.entries)
    };
    let down = || Err(Error::new("API down"));
    std::env::set_var("SKIPPER_CACHE_FILE", &file);
    std::env::set_var("SKIPPER_CACHE_TTL", "300");

    for c in cases("fallback") {
        let name = text(&c["name"]);
        std::env::set_var("SKIPPER_FAIL_OPEN", c["failOpen"].to_string());
        let _ = std::fs::remove_file(&file);
        let cache = text(&c["cache"]);
        if cache != "none" {
            let key = if cache == "other-config" {
                "other"
            } else {
                "primary"
            };
            SkipperResolver::initialize_keyed(key, ok).unwrap();
            if cache == "expired" {
                let mut data: Value =
                    serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
                data["ts"] = json!(0.0);
                std::fs::write(&file, data.to_string()).unwrap();
            }
        }
        let resolver = if text(&c["fetch"]) == "ok" {
            SkipperResolver::initialize_keyed("primary", ok)
        } else {
            SkipperResolver::initialize_keyed("primary", down)
        };
        if text(&c["source"]) == "error" {
            assert!(resolver.is_err(), "{name}");
            continue;
        }
        let resolver = resolver.unwrap();
        let source = resolver.report(&[], &[]).source.unwrap();
        assert_eq!(source, text(&c["source"]), "{name}");
        assert_eq!(
            resolver.is_test_enabled("a > t"),
            c["enabled"] == true,
            "{name}"
        );
    }
    for var in [
        "SKIPPER_CACHE_FILE",
        "SKIPPER_CACHE_TTL",
        "SKIPPER_FAIL_OPEN",
    ] {
        std::env::remove_var(var);
    }
}

#[test]
fn sync() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    for c in cases("sync") {
        let name = text(&c["name"]);
        let blank = |ids: &Value| json!(strings(ids).iter().map(|id| [id, ""]).collect::<Vec<_>>());
        let api = api(&[
            ("primary".into(), blank(&c["primary"])),
            ("reference".into(), blank(&c["reference"])),
        ]);
        std::env::set_var("SKIPPER_SYNC_ALLOW_DELETE", c["allowDelete"].to_string());
        let result = SheetsWriter::new(config().with_reference_sheets(["reference"]))
            .sync_with(&api, &strings(&c["discovered"]));
        std::env::remove_var("SKIPPER_SYNC_ALLOW_DELETE");
        result.unwrap();

        let deleted: Vec<Value> = api
            .batches
            .borrow()
            .iter()
            .map(|r| r["deleteDimension"]["range"]["startIndex"].clone())
            .collect();
        let appended: Vec<String> = api
            .appended
            .borrow()
            .iter()
            .map(|row| row[0].clone())
            .collect();
        assert_eq!(Value::Array(deleted), c["deletedRows"], "{name}");
        assert_eq!(appended, strings(&c["appended"]), "{name}");
    }
}
