use std::borrow::Cow;

use ccusage_adapter_common::{json::JsonText, jsonl::Skim};

use super::{SESSION_META_MARKER, codex_line_usage_kind, skip_json_whitespace};
use crate::types::CodexLogEntry;

// NOTE(2026-12-24): Bump `format` whenever the parser starts to use another line or member, or cached rollouts keep lacking it.
pub(crate) const ROLLOUT_SKIM: Skim = Skim { format: 1, keep };

/// Members the rollout parser decodes, at any depth.
const MEMBERS: [&[u8]; 21] = [
    b"type",
    b"timestamp",
    b"created_at",
    b"createdAt",
    b"payload",
    b"data",
    b"result",
    b"response",
    b"model",
    b"model_name",
    b"metadata",
    b"info",
    b"response_id",
    b"thread_id",
    b"compaction_response_id",
    b"thread_settings",
    b"service_tier",
    b"id",
    b"forked_from_id",
    b"source",
    b"subagent",
];

/// Members kept with everything below them.
const WHOLE_MEMBERS: [&[u8]; 7] = [
    b"usage",
    b"last_token_usage",
    b"total_token_usage",
    b"thread_token_usage",
    b"history_base",
    b"thread_spawn",
    b"parent_thread_id",
];

fn keep(index: usize, line: &[u8]) -> Option<Cow<'_, [u8]>> {
    if index > 0 && !SESSION_META_MARKER.matches(line) && codex_line_usage_kind(line).is_none() {
        return None;
    }
    // NOTE(2026-12-24): A line that does not decode is reported with a column, so keep its bytes.
    if JsonText::new(line).parse::<CodexLogEntry<'_>>().is_err() {
        return Some(Cow::Borrowed(line));
    }
    let mut short = Vec::with_capacity(line.len().min(1024));
    let start = skip_json_whitespace(line, 0);
    match keep_members(line, start, &mut short) {
        Some(end) => {
            short.extend_from_slice(&line[end..]);
            Some(Cow::Owned(short))
        }
        None => Some(Cow::Borrowed(line)),
    }
}

/// Copies the object at `at` without the members the parser ignores and returns where it ends.
///
/// The line is known to be valid JSON. Returns `None` when a key is spelled with escapes, which only a full decode can compare.
fn keep_members(line: &[u8], at: usize, short: &mut Vec<u8>) -> Option<usize> {
    if line.get(at) != Some(&b'{') {
        let end = value_end(line, at)?;
        short.extend_from_slice(&line[at..end]);
        return Some(end);
    }
    short.push(b'{');
    let mut first = true;
    let mut at = skip_json_whitespace(line, at + 1);
    while *line.get(at)? != b'}' {
        let key_end = value_end(line, at)?;
        let key = line.get(at + 1..key_end - 1)?;
        if key.contains(&b'\\') {
            return None;
        }
        let colon = skip_json_whitespace(line, key_end);
        let value = skip_json_whitespace(line, colon + 1);
        let whole = WHOLE_MEMBERS.contains(&key);
        let end = if whole || MEMBERS.contains(&key) {
            if !std::mem::take(&mut first) {
                short.push(b',');
            }
            short.extend_from_slice(&line[at..key_end]);
            short.push(b':');
            if whole {
                let end = value_end(line, value)?;
                short.extend_from_slice(&line[value..end]);
                end
            } else {
                keep_members(line, value, short)?
            }
        } else {
            value_end(line, value)?
        };
        at = skip_json_whitespace(line, end);
        if line.get(at) == Some(&b',') {
            at = skip_json_whitespace(line, at + 1);
        }
    }
    short.push(b'}');
    Some(at + 1)
}

fn value_end(line: &[u8], start: usize) -> Option<usize> {
    let mut at = start;
    let mut depth = 0_usize;
    loop {
        match line.get(at)? {
            b'"' => at = string_end(line, at)?,
            b'{' | b'[' => {
                depth += 1;
                at += 1;
            }
            b'}' | b']' => {
                depth = depth.checked_sub(1)?;
                at += 1;
            }
            _ if depth > 0 => {
                at += 1;
                continue;
            }
            _ => {
                while line.get(at).is_some_and(|byte| {
                    !matches!(byte, b',' | b'}' | b']' | b' ' | b'\n' | b'\r' | b'\t')
                }) {
                    at += 1;
                }
            }
        }
        if depth == 0 {
            return Some(at);
        }
    }
}

fn string_end(line: &[u8], quote: usize) -> Option<usize> {
    let mut at = quote + 1;
    loop {
        at += memchr::memchr2(b'"', b'\\', line.get(at..)?)?;
        if line[at] == b'"' {
            return Some(at + 1);
        }
        at += 2;
    }
}

#[cfg(test)]
mod tests;
