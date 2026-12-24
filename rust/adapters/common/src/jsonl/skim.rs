use std::{borrow::Cow, fs, ops::ControlFlow, path::Path};

use ccusage_core::Diagnostics;

use super::{Line, Opened, ReadPolicy, read};
use crate::{
    UnitError,
    json::JsonText,
    unit_cache::{Decoder, FileVersion, UnitCache, put_bytes, put_number, seal, unseal},
    units::FileStamp,
};

/// Returns the line, or a shorter one the parser reads the same way, or `None` for a line it ignores. Takes the line's index.
pub type Keep = for<'l> fn(usize, &'l [u8]) -> Option<Cow<'l, [u8]>>;

type IndexedLine<'a> = (usize, &'a [u8]);

/// Which lines of a file its parser needs, and how little of each.
pub struct Skim {
    /// Identifies this selection. Change it whenever `keep` selects or shortens differently.
    pub format: u64,
    pub keep: Keep,
}

#[derive(Default)]
struct Kept {
    lines: Vec<u8>,
    last_index: usize,
}

impl Kept {
    fn push(&mut self, index: usize, line: &[u8]) {
        put_number(&mut self.lines, (index - self.last_index) as u64);
        put_bytes(&mut self.lines, line);
        self.last_index = index;
    }

    fn body(&self, line_count: usize) -> Vec<u8> {
        let mut body = Vec::with_capacity(self.lines.len() + 16);
        put_number(&mut body, line_count as u64);
        body.extend_from_slice(&self.lines);
        body
    }
}

fn stored_lines(body: &[u8]) -> Option<(usize, Vec<IndexedLine<'_>>)> {
    let mut decoder = Decoder(body);
    let line_count = usize::try_from(decoder.number()?).ok()?;
    let mut lines = Vec::new();
    let mut index = 0;
    while !decoder.0.is_empty() {
        index += usize::try_from(decoder.number()?).ok()?;
        lines.push((index, decoder.bytes()?));
    }
    Some((line_count, lines))
}

/// Reads like [`read`], but takes the lines it already skimmed from `cache` and reads only what the file gained since.
///
/// `visit` must ignore every line that `skim` drops.
pub fn read_skimmed<B>(
    path: &Path,
    cache: Option<&UnitCache>,
    skim: &Skim,
    diagnostics: Option<&Diagnostics>,
    policy: ReadPolicy,
    mut visit: impl FnMut(Line<'_>, &Path, Option<&Diagnostics>) -> ControlFlow<B>,
) -> Result<Option<B>, UnitError> {
    let (Some(cache), Some(version)) = (cache, FileVersion::of(path)) else {
        return read(path, diagnostics, policy, visit);
    };
    let mut kept = Kept::default();
    let mut end = 0;
    let mut line_count = 0;
    let unit = cache.get_file(path);
    if let Some(unsealed) = unit
        .as_deref()
        .and_then(|unit| unseal(unit, skim.format, path, version))
        && (unsealed.unchanged || !policy.compressed)
        && let Some((stored_count, lines)) = stored_lines(unsealed.body)
        && let Ok(metadata) = fs::metadata(path)
    {
        let opened = Opened {
            path: Cow::Borrowed(path),
            stamp: FileStamp::of(&metadata),
        };
        for (index, raw) in lines {
            let json = JsonText::new(raw.strip_suffix(b"\n").unwrap_or(raw));
            let line = Line {
                index,
                raw,
                json: &json,
                opened: &opened,
            };
            if let ControlFlow::Break(value) = visit(line, path, diagnostics) {
                return Ok(Some(value));
            }
            kept.push(index, raw);
        }
        end = unsealed.end;
        line_count = stored_count;
        if end == version.len() {
            return Ok(None);
        }
    }

    let local = diagnostics.map_or_else(|| Diagnostics::new("skim"), Diagnostics::isolated);
    let found = read(
        path,
        Some(&local),
        ReadPolicy {
            offset: end,
            skipped_lines: line_count,
            ..policy
        },
        |line, opened_path, local| {
            // NOTE(2026-12-24): The writer may still complete an unterminated last line of a plain file, so read it again next time. A compressed file only ever changes as a whole.
            if policy.compressed || !line.unterminated() {
                if let Some(short) = (skim.keep)(line.index, line.raw) {
                    kept.push(line.index, &short);
                }
                end += line.raw.len() as u64;
                line_count = line.index + 1;
            }
            visit(line, opened_path, local)
        },
    );
    if matches!(found, Ok(None)) && local.is_empty() {
        let end = if policy.compressed {
            version.len()
        } else {
            end
        };
        if let Some(unit) = seal(skim.format, path, version, end, &kept.body(line_count)) {
            cache.put_file(path, unit);
        }
    }
    if let Some(diagnostics) = diagnostics {
        diagnostics.merge(&local);
    }
    found
}
