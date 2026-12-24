use std::{borrow::Cow, fs, path::Path};

use ccusage_adapter_common::unit_cache::{Reading, UnitCache};
use ccusage_core::{Diagnostics, cli::SharedArgs};
use ccusage_test_support::{Environment, Fixture};
use serde_json::json;

use super::{MEMBERS, WHOLE_MEMBERS, keep};
use crate::{parser::visit_codex_session_file_unless_fork, test_support::service_tier_line};

const ROLLOUT: &str = "2026/01/02/rollout.jsonl";

fn usage_line(second: u32, input: u64) -> String {
    json!({
        "timestamp": format!("2026-01-02T00:00:{second:02}Z"),
        "type": "event_msg",
        "payload": {
            "type": "token_count",
            "rate_limits": {"primary": {"used_percent": 1.5, "note": "x".repeat(300)}},
            "info": {
                "model": "gpt-5",
                "last_token_usage": {"input_tokens": input, "cached_input_tokens": 1, "output_tokens": 2, "total_tokens": input + 2},
            },
        },
    })
    .to_string()
        + "\n"
}

fn rollout() -> String {
    [
        json!({"timestamp":"2026-01-02T00:00:00Z","type":"session_meta","payload":{"id":"thread","base_instructions":{"text":"i".repeat(20_000)},"source":"cli"}}).to_string(),
        json!({"timestamp":"2026-01-02T00:00:00Z","type":"turn_context","payload":{"model":"gpt-5.1","user_instructions":"say \"type\":\"token_count\""}}).to_string(),
        json!({"timestamp":"2026-01-02T00:00:00Z","type":"response_item","payload":{"type":"message","content":"c".repeat(5_000)}}).to_string(),
        service_tier_line("2026-01-02T00:00:01Z", "priority"),
        json!({"timestamp":"2026-01-02T00:00:02Z","type":"token_usage_record","payload":{"response_id":"r1","model":"gpt-5","usage":{"input_tokens":9,"output_tokens":1,"total_tokens":10}}}).to_string(),
        json!({"timestamp":"2026-01-02T00:00:03Z","type":"compacted","payload":{"compaction_response_id":"r1","replacement_history":[{"type":"message","content":"h".repeat(9_000)}]}}).to_string(),
        json!({"created_at":"2026-01-02T00:00:04Z","result":{"model":"o4","usage":{"prompt_tokens":4,"completion_tokens":5}},"output":"o"}).to_string(),
        String::new(),
    ]
    .join("\n")
        + &usage_line(5, 10)
}

fn read(path: &Path, cache: Option<&UnitCache>) -> (String, Vec<String>) {
    let diagnostics = Diagnostics::new("codex");
    let mut events = Vec::new();
    visit_codex_session_file_unless_fork(
        path.parent().unwrap(),
        path,
        |event| events.push(event),
        Reading {
            diagnostics: &diagnostics,
            cache,
        },
    );
    (
        format!("{events:#?}"),
        diagnostics.warnings(&SharedArgs::default()),
    )
}

fn assert_matches_plain_read(path: &Path) {
    let cache = UnitCache::open("codex").unwrap();
    let plain = read(path, None);
    assert_eq!(read(path, Some(&cache)), plain);
}

fn with_cache_dir<T>(fixture: &Fixture, run: impl FnOnce() -> T) -> T {
    Environment::with_vars([
        ("CCUSAGE_USAGE_CACHE", Some("1".into())),
        ("XDG_CACHE_HOME", Some(fixture.path("cache").into())),
    ])
    .run(run)
}

fn append(path: &Path, text: &str) {
    let contents = fs::read_to_string(path).unwrap() + text;
    fs::write(path, contents).unwrap();
}

#[test]
fn cached_rollouts_read_like_plain_ones_while_they_grow() {
    let fixture = Fixture::new();
    with_cache_dir(&fixture, || {
        let path = fixture.write_file(ROLLOUT, rollout());
        assert!(read(&path, None).0.matches("CodexTokenUsageEvent").count() >= 3);
        assert_matches_plain_read(&path);
        assert_matches_plain_read(&path);
        append(&path, &usage_line(6, 20));
        assert_matches_plain_read(&path);
        assert_matches_plain_read(&path);

        let last = usage_line(7, 30);
        append(&path, &last[..last.len() / 2]);
        assert_matches_plain_read(&path);
        assert_matches_plain_read(&path);
        append(&path, &last[last.len() / 2..]);
        assert_matches_plain_read(&path);
        append(
            &path,
            &(usage_line(8, 40)
                + "{\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\" bad}\n"),
        );
        assert_matches_plain_read(&path);
        append(&path, &usage_line(9, 50));
        assert_matches_plain_read(&path);

        fs::write(&path, usage_line(1, 5)).unwrap();
        assert_matches_plain_read(&path);
    });
}

#[test]
fn a_cached_rollout_keeps_only_what_the_parser_uses() {
    let fixture = Fixture::new();
    with_cache_dir(&fixture, || {
        let path = fixture.write_file(ROLLOUT, rollout());
        assert_matches_plain_read(&path);
        let unit = UnitCache::open("codex").unwrap().get_file(&path).unwrap();
        assert!(unit.len() < 2_000, "{}", unit.len());
    });
}

#[test]
fn a_compressed_rollout_is_cached_until_it_is_replaced() {
    let fixture = Fixture::new();
    with_cache_dir(&fixture, || {
        let path = fixture.write_file("2026/01/02/rollout.jsonl.zst", "");
        for contents in [rollout(), rollout() + usage_line(6, 20).trim_end()] {
            fs::write(
                &path,
                zstd::stream::encode_all(contents.as_bytes(), 0).unwrap(),
            )
            .unwrap();
            assert_matches_plain_read(&path);
            assert_matches_plain_read(&path);
        }
    });
}

#[test]
fn keeps_unusual_json_readable() {
    let short = |line: &str| {
        keep(0, line.as_bytes()).map(|line| String::from_utf8(line.into_owned()).unwrap())
    };
    assert_eq!(
        short("{ \"drop\" : [1, {\"a\":\"]}\"}] , \"type\" : \"x\\\"y\" , \"n\":1.5e3,\"payload\":{ \"z\":null } }\n").unwrap(),
        "{\"type\":\"x\\\"y\",\"payload\":{}}\n"
    );
    for verbatim in [
        "",
        "\n",
        "[]",
        "{\"type\":",
        "{\"\\u0074ype\":\"event_msg\",\"x\":1}",
    ] {
        assert!(
            matches!(keep(0, verbatim.as_bytes()), Some(Cow::Borrowed(_))),
            "{verbatim}"
        );
    }
    assert!(keep(1, br#"{"type":"response_item"}"#).is_none());
}

#[test]
fn every_member_the_parser_decodes_is_kept() {
    let types = include_str!("../../types.rs");
    let mut names = 0;
    for line in types
        .lines()
        .filter(|line| line.contains("=> ") && line.contains(" = \""))
    {
        let name = line.split('"').nth(1).unwrap().as_bytes();
        names += 1;
        assert!(
            MEMBERS.contains(&name) || WHOLE_MEMBERS.contains(&name),
            "{line}"
        );
    }
    assert!(names > 30, "{names}");
}
