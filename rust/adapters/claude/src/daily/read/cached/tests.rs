use std::{fmt::Write, fs, path::Path};

use ccusage_adapter_common::unit_cache::{Decoder, FileVersion, Reading, UnitCache, seal, unseal};
use ccusage_core::{Diagnostics, cli::SharedArgs, cost::PriceTable};
use ccusage_test_support::{Environment, Fixture};
use jiff::tz::TimeZone as JiffTimeZone;

use super::FORMAT;

const SESSION: &str = "projects/app/session-a.jsonl";

fn line(id: u32, output: u64, extra: &str) -> String {
    format!(
        r#"{{"timestamp":"2026-01-02T03:04:{:02}.000Z","sessionId":"session-a","version":"2.1.0","requestId":"req-{id}","isSidechain":false,{extra}"message":{{"id":"msg-{id}","model":"claude-opus-5","usage":{{"input_tokens":{id},"output_tokens":{output},"cache_creation_input_tokens":7,"cache_read_input_tokens":300,"speed":"fast","cache_creation":{{"ephemeral_5m_input_tokens":3,"ephemeral_1h_input_tokens":4}}}}}}}}"#,
        id % 60
    ) + "\n"
}

fn transcript(ids: std::ops::Range<u32>) -> String {
    ids.fold(String::new(), |mut text, id| {
        text.push_str(&line(id, 10, ""));
        writeln!(
            text,
            r#"{{"type":"user","uuid":"u-{id}","message":{{"content":"hello"}}}}"#
        )
        .unwrap();
        text
    })
}

fn read(path: &Path, cache: Option<&UnitCache>) -> (String, Vec<String>) {
    let diagnostics = Diagnostics::new("claude");
    let entries = crate::load::read_usage_file_with_diagnostics(
        path,
        crate::paths::fixture_projects_root(path).as_deref(),
        &JiffTimeZone::UTC,
        PriceTable::Display,
        Reading {
            diagnostics: &diagnostics,
            cache,
        },
    );
    (
        format!("{entries:#?}"),
        diagnostics.warnings(&SharedArgs::default()),
    )
}

fn with_cache_dir<T>(fixture: &Fixture, run: impl FnOnce() -> T) -> T {
    Environment::with_vars([
        ("CCUSAGE_USAGE_CACHE", Some("1".into())),
        ("XDG_CACHE_HOME", Some(fixture.path("cache").into())),
    ])
    .run(run)
}

/// Reads through a cache opened anew, as the next run would, and checks it against a plain read.
fn assert_matches_plain_read(path: &Path) {
    let cache = UnitCache::open("claude").unwrap();
    assert_eq!(read(path, Some(&cache)), read(path, None));
}

fn is_current(path: &Path) -> bool {
    let cache = UnitCache::open("claude").unwrap();
    let version = FileVersion::of(path).unwrap();
    cache.get_file(path).is_some_and(|unit| {
        unseal(&unit, FORMAT, path, version).is_some_and(|unsealed| unsealed.unchanged)
    })
}

fn append(path: &Path, text: &str) {
    let mut contents = fs::read_to_string(path).unwrap();
    contents.push_str(text);
    // Keeps the inode, as an appending writer does.
    fs::write(path, contents).unwrap();
}

#[test]
fn cached_reads_match_plain_reads_while_a_transcript_grows() {
    let fixture = Fixture::new();
    with_cache_dir(&fixture, || {
        let path = fixture.write_file(SESSION, transcript(0..40));
        assert_matches_plain_read(&path);
        assert!(is_current(&path));
        assert_matches_plain_read(&path);

        append(&path, &transcript(40..45));
        assert!(!is_current(&path));
        assert_matches_plain_read(&path);
        assert!(is_current(&path));
        assert_matches_plain_read(&path);
    });
}

#[test]
fn an_append_is_read_without_reading_the_earlier_lines_again() {
    let fixture = Fixture::new();
    with_cache_dir(&fixture, || {
        let path = fixture.write_file(SESSION, transcript(0..60));
        assert_matches_plain_read(&path);
        let before = read(&path, None).0;

        let edited = fs::read_to_string(&path).unwrap().replacen(
            r#""output_tokens":10"#,
            r#""output_tokens":99"#,
            1,
        );
        fs::write(&path, edited + &line(60, 11, "")).unwrap();

        let cache = UnitCache::open("claude").unwrap();
        let resumed = read(&path, Some(&cache)).0;
        assert!(!before.contains("output_tokens: 99"));
        assert!(!resumed.contains("output_tokens: 99"));
        assert!(resumed.contains("output_tokens: 11"));
    });
}

#[test]
fn an_unterminated_last_line_is_counted_once_when_it_completes() {
    let fixture = Fixture::new();
    with_cache_dir(&fixture, || {
        let last = line(5, 50, "");
        let path = fixture.write_file(SESSION, transcript(0..5) + last.trim_end());
        assert_matches_plain_read(&path);
        assert_matches_plain_read(&path);

        append(&path, "\n");
        assert_matches_plain_read(&path);
        append(&path, &transcript(6..8));
        assert_matches_plain_read(&path);
    });
}

#[test]
fn rewritten_truncated_and_replaced_transcripts_are_read_again() {
    let fixture = Fixture::new();
    with_cache_dir(&fixture, || {
        let path = fixture.write_file(SESSION, transcript(0..10));
        assert_matches_plain_read(&path);

        fs::write(&path, transcript(20..40)).unwrap();
        assert_matches_plain_read(&path);

        fs::write(&path, transcript(20..23)).unwrap();
        assert_matches_plain_read(&path);

        let replacement = fixture.write_file("replacement", transcript(20..30));
        fs::rename(replacement, &path).unwrap();
        assert_matches_plain_read(&path);

        fs::write(&path, "").unwrap();
        assert_matches_plain_read(&path);
        append(&path, &transcript(1..3));
        assert_matches_plain_read(&path);
    });
}

#[test]
fn responses_without_request_ids_join_across_an_append() {
    let fixture = Fixture::new();
    let block = |uuid: &str, parent: &str, second: u32| {
        format!(
            r#"{{"parentUuid":"{parent}","uuid":"{uuid}","type":"assistant","timestamp":"2026-01-02T03:04:{second:02}.000Z","sessionId":"session-a","message":{{"id":"msg-1","model":"claude-opus-5","content":[{{"type":"text","text":"x"}}],"usage":{{"input_tokens":5,"output_tokens":6}}}}}}"#
        ) + "\n"
    };
    with_cache_dir(&fixture, || {
        let path = fixture.write_file(SESSION, block("a", "root", 1));
        assert_matches_plain_read(&path);
        assert_matches_plain_read(&path);
        append(&path, &block("b", "a", 2));
        assert_matches_plain_read(&path);
        assert_matches_plain_read(&path);
    });
}

#[test]
fn optional_fields_advisors_and_api_errors_survive_the_cache() {
    let fixture = Fixture::new();
    let advisor = r#"{"timestamp":"2026-01-02T03:04:05+09:00","costUSD":0.125,"message":{"id":"msg-a","model":"claude-opus-5","usage":{"input_tokens":1,"output_tokens":2,"iterations":[{"type":"message","model":null,"input_tokens":1,"output_tokens":2},{"type":"advisor_message","model":"claude-sonnet-5","input_tokens":30,"output_tokens":40}]}}}"#;
    let error = r#"{"timestamp":"2026-01-02T03:04:06Z","isApiErrorMessage":true,"requestId":"r","message":{"id":"msg-e","model":"<synthetic>","content":[{"type":"text","text":"Claude AI usage limit reached|1767330000"}],"usage":{"input_tokens":0,"output_tokens":0}}}"#;
    with_cache_dir(&fixture, || {
        let path = fixture.write_file(SESSION, format!("{advisor}\n{error}\n"));
        let plain = read(&path, None).0;
        assert!(plain.contains("msg-a:advisor:0"));
        assert!(!plain.contains("usage_limit_reset_time: Some") || plain.contains("1767330000"));
        assert_matches_plain_read(&path);
        assert!(is_current(&path));
        assert_matches_plain_read(&path);
    });
}

#[test]
fn a_transcript_with_a_malformed_record_warns_on_every_read() {
    let fixture = Fixture::new();
    with_cache_dir(&fixture, || {
        let path = fixture.write_file(
            SESSION,
            transcript(0..3) + r#"{"timestamp":"2026-01-02T03:04:05Z","message":{"usage":{"input_tokens":"bad"}}}"# + "\n",
        );
        assert!(!read(&path, None).1.is_empty());
        assert_matches_plain_read(&path);
        assert_matches_plain_read(&path);

        let path = fixture.write_file("projects/app/session-b.jsonl", transcript(0..3));
        assert_matches_plain_read(&path);
        append(
            &path,
            &(r#"{"timestamp":"2026-01-02T03:04:05Z","message":{"usage":{"input_tokens":"bad"}}}"#
                .to_owned()
                + "\n"),
        );
        assert_matches_plain_read(&path);
        assert_matches_plain_read(&path);
    });
}

#[test]
fn damaged_units_and_databases_fall_back_to_the_transcript() {
    let fixture = Fixture::new();
    with_cache_dir(&fixture, || {
        let path = fixture.write_file(SESSION, transcript(0..10));
        assert_matches_plain_read(&path);
        let unit = UnitCache::open("claude").unwrap().get_file(&path).unwrap();
        for cut in [0, 1, unit.len() / 2, unit.len() - 1] {
            UnitCache::open("claude")
                .unwrap()
                .put_file(&path, unit[..cut].to_vec());
            assert_matches_plain_read(&path);
        }
        let version = FileVersion::of(&path).unwrap();
        for index in (0..unit.len()).step_by(37) {
            let mut damaged = unit.clone();
            damaged[index] ^= 0x55;
            assert!(unseal(&damaged, FORMAT, &path, version).is_none());
        }
        drop(fs::remove_dir_all(fixture.path("cache/ccusage")));
        fixture.write_file(
            "cache/ccusage/claude-usage.db",
            "not a database".repeat(100),
        );
        assert!(UnitCache::open("claude").is_none());
    });
}

#[test]
fn the_cache_stays_off_unless_enabled() {
    let fixture = Fixture::new();
    Environment::with_vars([
        ("CCUSAGE_USAGE_CACHE", None),
        ("XDG_CACHE_HOME", Some(fixture.path("cache").into())),
    ])
    .run(|| assert!(UnitCache::open("claude").is_none()));
    assert!(!fixture.path("cache").exists());
}

const MALFORMED: &str =
    "{\"timestamp\":\"2026-01-02T03:04:05Z\",\"message\":{\"usage\":{\"input_tokens\":\"bad\"}}}\n";

/// Reads after the contents changed behind the cache's back, so only a read that skips the file still matches.
fn assert_served_from_the_cache(path: &Path) {
    let expected = read(path, None);
    let contents = fs::read(path).unwrap();
    let modified = fs::metadata(path).unwrap().modified().unwrap();
    let cache = UnitCache::open("claude").unwrap();
    let unit = cache.get_file(path).unwrap();
    fs::write(path, " ".repeat(contents.len())).unwrap();
    fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(modified)
        .unwrap();
    let version = FileVersion::of(path).unwrap();
    let old = unseal_any(&unit);
    cache.put_file(path, seal(FORMAT, path, version, old.0, &old.1).unwrap());
    drop(cache);
    let cache = UnitCache::open("claude").unwrap();
    assert_eq!(read(path, Some(&cache)), expected);
    fs::write(path, contents).unwrap();
}

/// Returns the covered length and body of a unit without checking the file.
fn unseal_any(unit: &[u8]) -> (u64, Vec<u8>) {
    let mut decoder = Decoder(&unit[..unit.len() - 8]);
    decoder.number().unwrap();
    decoder.bytes().unwrap();
    for _ in 0..5 {
        decoder.number().unwrap();
    }
    let end = decoder.number().unwrap();
    decoder.number().unwrap();
    (end, decoder.0.to_vec())
}

#[test]
fn unchanged_transcripts_with_warnings_or_an_unterminated_line_are_not_read_again() {
    let fixture = Fixture::new();
    let truncated = r#"{"timestamp":"2026-01-02T03:04:09Z","message":{"usage":{"inp"#;
    let last = line(9, 90, "");
    with_cache_dir(&fixture, || {
        for (index, contents) in [
            transcript(0..5),
            transcript(0..3) + MALFORMED + &transcript(3..5),
            transcript(0..5) + last.trim_end(),
            transcript(0..5) + truncated,
            MALFORMED.to_owned() + &transcript(0..5) + truncated,
            transcript(0..5) + r#"{"type":"user"}"#,
        ]
        .into_iter()
        .enumerate()
        {
            let path = fixture.write_file(format!("projects/app/session-{index}.jsonl"), contents);
            assert_matches_plain_read(&path);
            assert_served_from_the_cache(&path);
        }
    });
}

#[test]
fn warnings_and_unterminated_lines_stay_right_while_a_transcript_grows() {
    let fixture = Fixture::new();
    let last = line(9, 90, "");
    let (start, rest) = last.split_at(last.len() / 2);
    with_cache_dir(&fixture, || {
        let path = fixture.write_file(SESSION, MALFORMED.to_owned() + &transcript(0..3));
        assert_matches_plain_read(&path);
        for more in [
            transcript(3..5),
            start.to_owned(),
            rest.to_owned(),
            MALFORMED.to_owned(),
            line(10, 100, "").trim_end().to_owned(),
            "\n".to_owned(),
            transcript(11..12),
        ] {
            append(&path, &more);
            assert_matches_plain_read(&path);
            assert_matches_plain_read(&path);
        }
    });
}
