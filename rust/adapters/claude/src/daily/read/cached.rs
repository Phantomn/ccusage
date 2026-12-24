use std::{borrow::Cow, path::Path, sync::Arc};

use ccusage_adapter_common::unit_cache::{
    Decoder, FileVersion, UnitCache, put_bytes, put_number, seal, unseal,
};
use ccusage_core::{
    CacheCreationRaw, Diagnostics, Skip, SkipKind, Speed, TokenUsageRaw, fast::FxHashMap,
};

use super::{Admitted, scan_records};
use crate::{
    TimestampMs,
    advisor::{AdvisorUsage, AdvisorUsages},
    daily::record::ClaudeUsageRecord,
    dedupe::{DedupKey, Request},
};

// NOTE(2026-12-24): Bump this whenever the parser would read the same bytes differently, or cached files keep the old result.
const FORMAT: u64 = 1;

pub(super) type Build<'b, E> = dyn FnMut(DedupKey, Admitted<'_>, &[u8], &mut Vec<E>) + 'b;

pub(super) fn read<E>(
    path: &Path,
    path_session: &Arc<str>,
    cache: &UnitCache,
    diagnostics: &Diagnostics,
    build: &mut Build<'_, E>,
) -> Vec<E> {
    let mut entries = Vec::new();
    let Some(version) = FileVersion::of(path) else {
        scan_records(
            path,
            path_session,
            0,
            diagnostics,
            |key, admitted, line, _| {
                build(key, admitted, line, &mut entries);
            },
        );
        return entries;
    };
    let unit = cache.get_file(path);
    if let Some(unsealed) = unit
        .as_deref()
        .and_then(|unit| unseal(unit, FORMAT, path, version))
        && let Some(stored) = Stored::open(unsealed.body, path_session)
    {
        if unsealed.unchanged {
            let replayed = stored.replay(path_session, |key, admitted, line, _| {
                build(key, admitted, line, &mut entries);
            });
            if let Some(ending) = replayed
                && (ending.unterminated_from.is_some() || unsealed.end == version.len())
            {
                ending.report(path, diagnostics);
                return entries;
            }
            entries.clear();
        }
        if stored.resumable {
            let mut encoder = Encoder::default();
            let replayed = stored.replay(path_session, |key, admitted, line, terminated| {
                if terminated {
                    encoder.push(&key, &admitted, line);
                    build(key, admitted, line, &mut entries);
                }
            });
            if let Some(mut ending) = replayed {
                ending.drop_unterminated();
                let local = diagnostics.isolated();
                let unit = scan_into(
                    path,
                    path_session,
                    unsealed.end,
                    version,
                    &local,
                    encoder,
                    &ending.skips,
                    build,
                    &mut entries,
                );
                // NOTE(2026-12-24): Lines are numbered from the resumed offset, so a new skip needs the full read to name its line.
                if let Some(unit) = unit
                    && local.is_empty()
                {
                    ending.report(path, diagnostics);
                    cache.put_file(path, unit);
                    return entries;
                }
            }
        }
        // NOTE(2026-12-24): A failed replay or resume may have built some records. The full read below builds them all again.
        entries.clear();
    }
    let local = diagnostics.isolated();
    if let Some(unit) = scan_into(
        path,
        path_session,
        0,
        version,
        &local,
        Encoder::default(),
        &[],
        build,
        &mut entries,
    ) {
        cache.put_file(path, unit);
    }
    diagnostics.merge(&local);
    entries
}

/// Reads from `offset` and returns the unit to store, unless the diagnostics are more than a unit can hold.
#[expect(clippy::too_many_arguments, reason = "the read state of one file")]
fn scan_into<E>(
    path: &Path,
    path_session: &Arc<str>,
    offset: u64,
    version: FileVersion,
    diagnostics: &Diagnostics,
    mut encoder: Encoder,
    earlier_skips: &[(u32, SkipKind, String)],
    build: &mut Build<'_, E>,
    entries: &mut Vec<E>,
) -> Option<Vec<u8>> {
    let scan = scan_records(
        path,
        path_session,
        offset,
        diagnostics,
        |key, admitted, line, terminated| {
            if !terminated {
                encoder.start_unterminated();
            }
            encoder.push(&key, &admitted, line);
            build(key, admitted, line, entries);
        },
    );
    let mut skips = earlier_skips.to_vec();
    let (last, terminated): (Vec<_>, Vec<_>) = diagnostics
        .record_skips()?
        .into_iter()
        .partition(|(line, ..)| Some(*line) == scan.unterminated_line);
    skips.extend(terminated);
    let ending = Ending {
        unterminated_from: scan.unterminated_line.map(|_| skips.len()),
        skips: skips.into_iter().chain(last).collect(),
    };
    let end = offset + scan.terminated_bytes;
    seal(
        FORMAT,
        path,
        version,
        end,
        &encoder.finish(path_session, scan.resumable, &ending),
    )
}

#[derive(Default)]
struct Encoder {
    body: Vec<u8>,
    strings: FxHashMap<Box<str>, u64>,
    records: u64,
    timestamp: i64,
    /// Where the records of an unterminated last line start, and how many come before.
    unterminated: Option<(usize, u64)>,
}

/// What a unit holds after its records. Most files need none of it.
#[derive(Default)]
struct Ending {
    // NOTE(2026-12-24): The writer may still complete an unterminated last line. Its records and skips count while the file is unchanged, and a resumed read parses the line again.
    /// Index of the first skip in an unterminated last line, if the file ends in one.
    unterminated_from: Option<usize>,
    skips: Vec<(u32, SkipKind, String)>,
}

impl Ending {
    fn drop_unterminated(&mut self) {
        if let Some(from) = self.unterminated_from.take() {
            self.skips.truncate(from);
        }
    }

    fn report(&self, path: &Path, diagnostics: &Diagnostics) {
        for (line, kind, detail) in &self.skips {
            diagnostics.record(Skip::record(path, *line, *kind, detail));
        }
    }

    fn take(decoder: &mut Decoder<'_>) -> Option<Self> {
        let mut skips = Vec::new();
        for _ in 0..decoder.number()? {
            skips.push((
                u32::try_from(decoder.number()?).ok()?,
                SkipKind::from_code(decoder.number()?)?,
                decoder.str()?.to_owned(),
            ));
        }
        Some(Self {
            unterminated_from: None,
            skips,
        })
    }
}

const SPEED: u64 = 1;
const FAST: u64 = 1 << 1;
const SPLIT: u64 = 1 << 2;

const COST: u64 = 1;
const RESPONSE: u64 = 1 << 1;
const LINE: u64 = 1 << 2;
const SIDECHAIN_SHIFT: u32 = 3;
const API_ERROR_SHIFT: u32 = 5;

fn put_usage(out: &mut Vec<u8>, usage: &TokenUsageRaw) {
    let mut flags = 0;
    if let Some(speed) = usage.speed {
        flags |= SPEED;
        if matches!(speed, Speed::Fast) {
            flags |= FAST;
        }
    }
    if usage.cache_creation.is_some() {
        flags |= SPLIT;
    }
    put_number(out, flags);
    put_number(out, usage.input_tokens);
    put_number(out, usage.output_tokens);
    put_number(out, usage.cache_creation_input_tokens);
    put_number(out, usage.cache_read_input_tokens);
    if let Some(split) = usage.cache_creation {
        let one_hour = split.one_hour_tokens();
        put_number(out, usage.cache_creation_token_count() - one_hour);
        put_number(out, one_hour);
    }
}

fn option_bits(value: Option<bool>) -> u64 {
    value.map_or(0, |value| 1 + u64::from(value))
}

impl Encoder {
    fn text(&mut self, value: Option<&str>) {
        let Some(value) = value else {
            return put_number(&mut self.body, 0);
        };
        if let Some(index) = self.strings.get(value) {
            return put_number(&mut self.body, index + 2);
        }
        self.strings.insert(value.into(), self.strings.len() as u64);
        put_number(&mut self.body, 1);
        put_bytes(&mut self.body, value.as_bytes());
    }

    fn push(&mut self, key: &DedupKey, admitted: &Admitted<'_>, line: &[u8]) {
        let record = &admitted.record;
        // NOTE(2026-12-24): Only API error records read their line again, for the usage limit reset time.
        let line = (record.is_api_error_message == Some(true)).then_some(line);
        let response = key.request.response();
        let mut flags = option_bits(record.is_sidechain) << SIDECHAIN_SHIFT
            | option_bits(record.is_api_error_message) << API_ERROR_SHIFT;
        if record.cost_usd.is_some() {
            flags |= COST;
        }
        if response.is_some() {
            flags |= RESPONSE;
        }
        if line.is_some() {
            flags |= LINE;
        }
        put_number(&mut self.body, flags);
        let timestamp = key.timestamp.as_millis();
        let delta = timestamp.wrapping_sub(self.timestamp);
        self.timestamp = timestamp;
        put_number(
            &mut self.body,
            ((delta << 1) ^ (delta >> 63)).cast_unsigned(),
        );
        put_bytes(&mut self.body, record.timestamp.as_bytes());
        self.text(record.version.as_deref());
        self.text(record.session_id.as_deref());
        self.text(key.message_id.as_deref());
        self.text(key.request.id());
        self.text(record.message.model.as_deref());
        put_usage(&mut self.body, &record.message.usage.usage);
        if let Some(cost) = record.cost_usd {
            self.body.extend_from_slice(&cost.to_le_bytes());
        }
        if let Some(response) = response {
            self.body.extend_from_slice(&response.get().to_le_bytes());
        }
        if let Some(line) = line {
            put_bytes(&mut self.body, line);
        }
        put_number(&mut self.body, admitted.advisors.usages.len() as u64);
        for advisor in &admitted.advisors.usages {
            self.text(Some(&advisor.model));
            put_usage(&mut self.body, &advisor.usage);
        }
        self.records += 1;
    }

    fn start_unterminated(&mut self) {
        if self.unterminated.is_none() {
            self.unterminated = Some((self.body.len(), self.records));
        }
    }

    fn finish(self, path_session: &str, resumable: bool, ending: &Ending) -> Vec<u8> {
        let (at, terminated) = self.unterminated.unwrap_or((self.body.len(), self.records));
        let mut body = Vec::with_capacity(self.body.len() + 64);
        put_bytes(&mut body, path_session.as_bytes());
        put_number(&mut body, u64::from(resumable));
        put_number(&mut body, terminated);
        body.extend_from_slice(&self.body[..at]);
        if ending.unterminated_from.is_none() && ending.skips.is_empty() {
            return body;
        }
        put_number(
            &mut body,
            ending.unterminated_from.map_or(0, |from| from as u64 + 1),
        );
        put_number(&mut body, self.records - terminated);
        body.extend_from_slice(&self.body[at..]);
        put_number(&mut body, ending.skips.len() as u64);
        for (line, kind, detail) in &ending.skips {
            put_number(&mut body, u64::from(*line));
            put_number(&mut body, kind.code());
            put_bytes(&mut body, detail.as_bytes());
        }
        body
    }
}

fn take_text<'a>(decoder: &mut Decoder<'a>, strings: &mut Vec<&'a str>) -> Option<Option<&'a str>> {
    match decoder.number()? {
        0 => Some(None),
        1 => {
            let text = decoder.str()?;
            strings.push(text);
            Some(Some(text))
        }
        index => strings
            .get(usize::try_from(index - 2).ok()?)
            .map(|text| Some(*text)),
    }
}

fn take_usage(decoder: &mut Decoder<'_>) -> Option<TokenUsageRaw> {
    let flags = decoder.number()?;
    Some(TokenUsageRaw {
        input_tokens: decoder.number()?,
        output_tokens: decoder.number()?,
        cache_creation_input_tokens: decoder.number()?,
        cache_read_input_tokens: decoder.number()?,
        speed: (flags & SPEED != 0).then_some(if flags & FAST != 0 {
            Speed::Fast
        } else {
            Speed::Standard
        }),
        cache_creation: if flags & SPLIT != 0 {
            Some(CacheCreationRaw::from_splits(
                decoder.number()?,
                decoder.number()?,
            ))
        } else {
            None
        },
    })
}

fn bits_option(bits: u64) -> Option<bool> {
    match bits & 3 {
        0 => None,
        value => Some(value == 2),
    }
}

struct Stored<'a> {
    resumable: bool,
    records: u64,
    body: &'a [u8],
}

impl<'a> Stored<'a> {
    fn open(body: &'a [u8], path_session: &str) -> Option<Self> {
        let mut decoder = Decoder(body);
        if decoder.bytes()? != path_session.as_bytes() {
            return None;
        }
        Some(Self {
            resumable: decoder.number()? == 1,
            records: decoder.number()?,
            body: decoder.0,
        })
    }

    /// Visits every record with whether its line was terminated, and returns what follows them.
    fn replay(
        &self,
        path_session: &Arc<str>,
        mut visit: impl FnMut(DedupKey, Admitted<'_>, &[u8], bool),
    ) -> Option<Ending> {
        let mut records = Records {
            decoder: Decoder(self.body),
            strings: Vec::new(),
            path_session,
            session: Arc::clone(path_session),
            timestamp: 0,
        };
        for _ in 0..self.records {
            let (key, admitted, line) = records.next()?;
            visit(key, admitted, line, true);
        }
        if records.decoder.0.is_empty() {
            return Some(Ending::default());
        }
        let unterminated = usize::try_from(records.decoder.number()?).ok()?;
        for _ in 0..records.decoder.number()? {
            let (key, admitted, line) = records.next()?;
            visit(key, admitted, line, false);
        }
        let mut ending = Ending::take(&mut records.decoder)?;
        ending.unterminated_from = unterminated.checked_sub(1);
        records.decoder.0.is_empty().then_some(ending)
    }
}

struct Records<'a, 's> {
    decoder: Decoder<'a>,
    strings: Vec<&'a str>,
    path_session: &'s Arc<str>,
    session: Arc<str>,
    timestamp: i64,
}

impl<'a> Records<'a, '_> {
    fn next(&mut self) -> Option<(DedupKey, Admitted<'a>, &'a [u8])> {
        let flags = self.decoder.number()?;
        let delta = self.decoder.number()?;
        self.timestamp = self
            .timestamp
            .wrapping_add((delta >> 1).cast_signed() ^ -(delta & 1).cast_signed());
        let timestamp_text = self.decoder.str()?;
        let version = take_text(&mut self.decoder, &mut self.strings)?;
        let recorded_session = take_text(&mut self.decoder, &mut self.strings)?;
        let message_id = take_text(&mut self.decoder, &mut self.strings)?;
        let request_id = take_text(&mut self.decoder, &mut self.strings)?;
        let model = take_text(&mut self.decoder, &mut self.strings)?;
        let usage = take_usage(&mut self.decoder)?;
        let cost = if flags & COST != 0 {
            Some(f64::from_le_bytes(self.decoder.word()?))
        } else {
            None
        };
        let response = if flags & RESPONSE != 0 {
            std::num::NonZeroU64::new(u64::from_le_bytes(self.decoder.word()?))
        } else {
            None
        };
        let line = if flags & LINE != 0 {
            self.decoder.bytes()?
        } else {
            &[]
        };
        let mut advisors = AdvisorUsages::default();
        for _ in 0..self.decoder.number()? {
            advisors.usages.push(AdvisorUsage {
                model: take_text(&mut self.decoder, &mut self.strings)??.to_owned(),
                usage: take_usage(&mut self.decoder)?,
            });
        }
        let session_id = match recorded_session {
            Some(recorded) => {
                if self.session.as_ref() != recorded {
                    self.session = Arc::from(recorded);
                }
                Arc::clone(&self.session)
            }
            None => Arc::clone(self.path_session),
        };
        let timestamp = TimestampMs::from_millis(self.timestamp);
        let key = DedupKey {
            timestamp,
            session_id,
            message_id: message_id.map(Box::from),
            request: Request::new(request_id.map(str::to_owned), response),
        };
        let admitted = Admitted {
            record: ClaudeUsageRecord::restored(
                Cow::Borrowed(timestamp_text),
                usage,
                model.map(str::to_owned),
                version.map(Cow::Borrowed),
                recorded_session.map(Cow::Borrowed),
                cost,
                bits_option(flags >> SIDECHAIN_SHIFT),
                bits_option(flags >> API_ERROR_SHIFT),
            ),
            timestamp,
            advisors,
        };
        Some((key, admitted, line))
    }
}

#[cfg(test)]
mod tests;
