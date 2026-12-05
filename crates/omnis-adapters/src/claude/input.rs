//! Bounded transcript reads for Claude's conversation and progress records.

use std::{
    collections::VecDeque,
    fs::File,
    io::{self, BufRead, BufReader, Read, Seek, SeekFrom},
    path::Path,
};

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use omnis_ir::{EventKind, ReplayPolicy};
use serde::{Deserialize, de::IgnoredAny};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{ClaudeTranscript, EventBuilder, REQUEST_BLOB, copies};
use crate::support::{
    MAX_COLLECTED_TRANSCRIPT_FILE_SIZE, MAX_PREVIEW_TAIL_SIZE, MAX_PROVIDER_RECORDS,
    MAX_STREAMED_TRANSCRIPT_FILE_SIZE, MAX_STREAMED_TRANSCRIPT_LINE_SIZE, TranscriptReadLimit,
};

const PREVIEW_RECORDS: usize = 1_024;
const MAX_PREVIEW_GAP_BYTES: u64 = MAX_PREVIEW_TAIL_SIZE;
const MAX_PREVIEW_GAP_RECORDS: usize = 65_536;
// Progress records can connect a reply to its parent. Only their UUID links need storage.
const MAX_PROGRESS_LINKS: usize = 1_000_000;

#[derive(Default)]
pub(super) struct InputCoverage {
    oversized: usize,
    malformed: usize,
    incomplete_tail: bool,
    pub(super) sampled: bool,
}

impl InputCoverage {
    pub(super) fn skipped_records(&self) -> bool {
        self.oversized != 0 || self.malformed != 0
    }

    pub(super) fn report(self, builder: &mut EventBuilder, timestamp: Option<DateTime<Utc>>) {
        builder.push_oversized_record_notice(self.oversized, timestamp);
        if self.malformed > 0 {
            builder.push(
                EventKind::ProviderEvent,
                json!({"omitted_events": self.malformed, "incomplete_final_record": self.incomplete_tail}),
                timestamp,
                ReplayPolicy::HistoricalOnly,
                Some("omnisession.malformed_jsonl".to_owned()),
                None,
            );
        }
        if self.sampled {
            builder.push(
                EventKind::ProviderEvent,
                json!({"native_history_unverified": true, "reason": "Claude preview sampled the transcript head and tail"}),
                timestamp,
                ReplayPolicy::HistoricalOnly,
                Some("omnisession.preview_limit".to_owned()),
                None,
            );
        }
    }

    // A byte window that ends inside a record cannot determine whether that record is malformed.
    fn scan(
        &mut self,
        reader: impl Read,
        length: u64,
        ends_at_eof: bool,
        collection_limit: u64,
        mut visit: impl FnMut(Scanned) -> Result<bool>,
    ) -> Result<u64> {
        let mut reader = BufReader::with_capacity(64 * 1024, reader.take(length));
        let mut remaining = length;
        let mut budget = collection_limit;
        let mut line = Vec::new();
        loop {
            line.clear();
            let mut bytes = reader
                .by_ref()
                .take(MAX_STREAMED_TRANSCRIPT_LINE_SIZE + 1)
                .read_until(b'\n', &mut line)? as u64;
            if bytes == 0 {
                break;
            }
            let oversized = bytes > MAX_STREAMED_TRANSCRIPT_LINE_SIZE;
            let mut terminated = line.ends_with(b"\n");
            let mut bridge = None;
            if oversized {
                let mut rest = RestOfLine {
                    reader: &mut reader,
                    read: 0,
                    terminated,
                };
                bridge = serde_json::from_reader::<_, OversizedRecord>(BufReader::new(
                    line.as_slice().chain(&mut rest).take(budget),
                ))
                .ok()
                .and_then(OversizedRecord::into_link);
                io::copy(&mut rest, &mut io::sink())?;
                bytes += rest.read;
                terminated = rest.terminated;
            }
            remaining -= bytes;
            let clipped = remaining == 0 && !ends_at_eof && !terminated;
            if clipped {
                return Ok(length - bytes);
            }
            let scanned = if oversized {
                self.oversized += 1;
                bridge.map(Scanned::Link)
            } else {
                match serde_json::from_slice::<Value>(&line) {
                    // These cached request bodies can contain another copy of a turn.
                    Ok(record) if record["type"] == REQUEST_BLOB => Some(Scanned::RequestBlob),
                    Ok(record) => Some(Scanned::Record(record)),
                    Err(error) => {
                        if !line.iter().all(u8::is_ascii_whitespace) {
                            self.malformed += 1;
                            self.incomplete_tail |= error.is_eof() && !terminated;
                        }
                        None
                    }
                }
            };
            if length > collection_limit {
                let charged = match &scanned {
                    Some(Scanned::RequestBlob) => 0,
                    Some(Scanned::Record(row)) => bytes - discarded_bytes(row),
                    _ => bytes,
                };
                budget = budget.checked_sub(charged)
                    .ok_or(TranscriptReadLimit("Claude transcript exceeds the collection limit"))
                    .with_context(|| format!("more than {collection_limit} bytes remain after excluding cached requests and unused tool and progress text"))?;
            }
            if let Some(scanned) = scanned
                && !visit(scanned)?
            {
                return Ok(length - remaining);
            }
        }
        if remaining > 0 {
            bail!("Claude transcript became shorter during the read");
        }
        Ok(length)
    }
}

// These fields enter the record digest but never the conversation. Discount only
// decoded string bytes so JSON escapes and structure cannot inflate the discount.
fn discarded_bytes(row: &Value) -> u64 {
    fn string_bytes(value: &Value) -> u64 {
        match value {
            Value::String(text) => text.len() as u64,
            Value::Array(items) => items.iter().map(string_bytes).sum(),
            Value::Object(fields) => fields.values().map(string_bytes).sum(),
            _ => 0,
        }
    }

    match row["type"].as_str() {
        Some("user") => string_bytes(&row["toolUseResult"]),
        Some("progress") => string_bytes(&row["data"]),
        _ => 0,
    }
}

enum Scanned {
    Record(Value),
    RequestBlob,
    /// The links of a record that exceeds the line limit.
    Link(Value),
}

/// Reads to the end of the current line and leaves the next line in `reader`.
struct RestOfLine<'a, R> {
    reader: &'a mut R,
    read: u64,
    terminated: bool,
}

impl<R: BufRead> Read for RestOfLine<'_, R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.terminated {
            return Ok(0);
        }
        let available = self.reader.fill_buf()?;
        let available = &available[..available.len().min(buffer.len())];
        let end = memchr::memchr(b'\n', available).map_or(available.len(), |end| end + 1);
        buffer[..end].copy_from_slice(&available[..end]);
        self.terminated = available[..end].ends_with(b"\n");
        self.reader.consume(end);
        self.read += end as u64;
        Ok(end)
    }
}

/// The fields that connect a record to its conversation. The rest of the record is not stored.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OversizedRecord {
    #[serde(rename = "type")]
    kind: String,
    uuid: Uuid,
    // An absent field does not name a parent, so the record cannot be a link.
    #[serde(deserialize_with = "Option::deserialize")]
    parent_uuid: Option<Uuid>,
    #[serde(default, deserialize_with = "present_bool")]
    is_sidechain: Option<bool>,
    team_name: Option<IgnoredAny>,
    timestamp: Option<Value>,
}

impl OversizedRecord {
    /// A record without content that keeps its children connected to its parent.
    fn into_link(self) -> Option<Value> {
        if self.kind == REQUEST_BLOB || self.is_sidechain == Some(true) || self.team_name.is_some()
        {
            return None;
        }
        let transcript = super::is_transcript_record(&json!({"type": self.kind}));
        let mut link = json!({
            "type": if transcript { "system" } else { "progress" },
            "uuid": self.uuid,
            "parentUuid": self.parent_uuid,
        });
        if let Some(timestamp) = self.timestamp {
            link["timestamp"] = timestamp;
        }
        Some(link)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GapRecord<'a> {
    #[serde(rename = "type")]
    kind: Option<&'a str>,
    subtype: Option<&'a str>,
    role: Option<&'a str>,
    #[serde(borrow)]
    message: Option<GapMessage<'a>>,
    #[serde(default, deserialize_with = "present_bool")]
    is_sidechain: Option<bool>,
    team_name: Option<&'a str>,
    timestamp: Option<Value>,
    #[serde(default)]
    is_compact_summary: bool,
    #[serde(default)]
    is_meta: bool,
    uuid: Option<&'a str>,
    #[serde(borrow, default)]
    parent_uuid: GapParent<'a>,
}

fn present_bool<'de, D: serde::Deserializer<'de>>(value: D) -> Result<Option<bool>, D::Error> {
    bool::deserialize(value).map(Some)
}

#[derive(Default, Deserialize)]
#[serde(from = "Option<&'a str>", bound(deserialize = "'de: 'a"))]
enum GapParent<'a> {
    #[default]
    Missing,
    Explicit(Option<&'a str>),
}

impl<'a> From<Option<&'a str>> for GapParent<'a> {
    fn from(parent: Option<&'a str>) -> Self {
        Self::Explicit(parent)
    }
}

#[derive(Deserialize)]
struct GapMessage<'a> {
    role: Option<&'a str>,
}

// A short gap can contain transparent links. A turn or boundary ends the scan.
fn read_gap_links(
    file: &mut File,
    start: u64,
    end: u64,
    observe: &mut impl FnMut(Observation<'_>),
) -> Result<bool> {
    let mut remaining = end - start;
    if remaining > MAX_PREVIEW_GAP_BYTES {
        return Ok(false);
    }
    file.seek(SeekFrom::Start(start))?;
    let mut reader = BufReader::new(file.take(remaining));
    let mut line = Vec::new();
    for _ in 0..MAX_PREVIEW_GAP_RECORDS {
        if remaining == 0 {
            return Ok(true);
        }
        line.clear();
        let read = reader.read_until(b'\n', &mut line)? as u64;
        if read == 0 {
            bail!("Claude transcript became shorter during the read");
        }
        remaining -= read;
        let Ok(record) = serde_json::from_slice::<GapRecord>(&line) else {
            if line.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            return Ok(false);
        };
        let cached = record.kind == Some(REQUEST_BLOB);
        if cached || record.is_sidechain == Some(true) || record.team_name.is_some() {
            continue;
        }
        let role = record
            .message
            .and_then(|m| m.role)
            .or(record.role)
            .or(record.kind);
        if record.kind != Some("progress")
            && ((!record.is_meta
                && (matches!(record.kind, Some("user" | "assistant"))
                    || matches!(role, Some("user" | "assistant"))))
                || record.is_compact_summary
                || (record.kind == Some("system") && record.subtype == Some("compact_boundary")))
        {
            return Ok(false);
        }
        if record.uuid.is_some()
            || matches!(record.kind, Some("attachment" | "system"))
            || record.is_meta
        {
            let parent = match record.parent_uuid {
                GapParent::Explicit(parent) => parent,
                GapParent::Missing
                    if (record.is_meta && record.uuid.is_none())
                        || record.kind == Some("progress")
                        || (record.kind == Some("system")
                            && record.subtype == Some("turn_duration")) =>
                {
                    None
                }
                GapParent::Missing => return Ok(false),
            };
            if parent.is_some_and(|id| Uuid::try_parse(id).is_err()) {
                return Ok(false);
            }
            let mut row = json!({
                "type": record.kind,
                "subtype": record.subtype,
                "uuid": record.uuid,
            });
            if matches!(record.parent_uuid, GapParent::Explicit(_)) {
                row["parentUuid"] = json!(parent);
            }
            if record.is_meta {
                row["isMeta"] = Value::Bool(true);
                row["role"] = json!(role);
            }
            if let Some(timestamp) = record.timestamp {
                row["timestamp"] = timestamp;
            }
            if let Some(side) = record.is_sidechain {
                row["isSidechain"] = Value::Bool(side);
            }
            // A copied link must match its complete original record.
            let definition: Option<Value> = if record.is_meta
                || super::RecordCopies::compares_link(record.kind.or(role), &row)
            {
                serde_json::from_slice(&line).ok()
            } else {
                None
            };
            if record.kind == Some("attachment")
                && let Some(kind) = definition
                    .as_ref()
                    .and_then(|raw| raw["attachment"]["type"].as_str())
            {
                row["attachment"] = json!({ "type": kind });
            }
            observe(Observation::Link {
                row: &row,
                definition: definition.as_ref(),
            });
        }
    }
    Ok(remaining == 0)
}

#[derive(Clone, Copy)]
enum Observation<'a> {
    Record(&'a Value),
    Link {
        row: &'a Value,
        definition: Option<&'a Value>,
    },
    Tail(bool),
}

impl Observation<'_> {
    fn apply_from(self, start: usize, position: &mut usize, transcript: &mut ClaudeTranscript) {
        match self {
            Self::Record(row) => {
                let before = *position < start;
                *position += 1;
                if before && copies::identified(row).is_some() {
                    return;
                }
            }
            // Links inside the sampled gap do not count as conversation positions.
            Self::Link { .. } if start > 0 && *position <= start => return,
            _ => {}
        }
        self.apply(transcript);
    }

    fn apply(self, transcript: &mut ClaudeTranscript) {
        match self {
            Self::Record(row) => transcript.observe(row),
            Self::Link { row, definition } => transcript.observe_definition(row, definition),
            Self::Tail(connected) => {
                if !connected {
                    transcript.compactions.pending = None;
                    transcript.compactions.absent_anchors.clear();
                    transcript.compactions.absent_summary_nodes.clear();
                }
                transcript.branch.start_sampled_tail(connected);
            }
        }
    }
}

// A restored file can contain the entire native JSONL stream twice. Check the
// line boundary before reading the two byte ranges on the same open file.
fn repeated_half(file: &mut File, length: u64) -> Result<Option<u64>> {
    if length < MAX_PREVIEW_TAIL_SIZE || !length.is_multiple_of(2) {
        return Ok(None);
    }
    let half = length / 2;
    let mut newline = [0];
    file.seek(SeekFrom::Start(half - 1))?;
    file.read_exact(&mut newline)?;
    if newline[0] != b'\n' {
        return Ok(None);
    }
    let mut first = [0; 8192];
    let mut second = [0; 8192];
    let mut offset = 0;
    while offset < half {
        let count = usize::try_from((half - offset).min(first.len() as u64))?;
        file.seek(SeekFrom::Start(offset))?;
        file.read_exact(&mut first[..count])?;
        file.seek(SeekFrom::Start(half + offset))?;
        file.read_exact(&mut second[..count])?;
        if first[..count] != second[..count] {
            return Ok(None);
        }
        offset += count as u64;
    }
    Ok(Some(half))
}

fn unchanged(file: &File, before: &std::fs::Metadata) -> Result<()> {
    let after = file.metadata()?;
    if after.len() != before.len() || after.modified()? != before.modified()? {
        bail!("Claude transcript changed while verifying a restored copy");
    }
    Ok(())
}

pub(super) fn read(path: &Path, preview: bool) -> Result<(ClaudeTranscript, InputCoverage)> {
    let mut file = File::open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        bail!("Claude transcript is not a regular file");
    }
    let length = metadata.len();
    if !preview && length > MAX_STREAMED_TRANSCRIPT_FILE_SIZE {
        return Err(TranscriptReadLimit(
            "Claude transcript exceeds the streaming limit",
        ))
        .with_context(|| {
            format!(
                "file size is {length} bytes, maximum is {MAX_STREAMED_TRANSCRIPT_FILE_SIZE} bytes"
            )
        });
    }
    let mut transcript = ClaudeTranscript::default();
    if (!preview || length <= MAX_PREVIEW_TAIL_SIZE * 2)
        && let Some(half) = repeated_half(&mut file, length)?
    {
        let mut known = true;
        let coverage = visit(&mut file, half, false, 2, |observation| {
            if let Observation::Record(row) = observation {
                known &= copies::has_known_links(row, &transcript.records);
            }
            observation.apply(&mut transcript);
        })?;
        if known
            && !transcript.records.is_empty()
            && transcript.duplicate_records.is_empty()
            && coverage.malformed == 0
            && coverage.oversized == 0
            && transcript
                .compactions
                .by_summary
                .values()
                .all(|summary| summary.error.is_none())
        {
            unchanged(&file, &metadata)?;
            return Ok((transcript, coverage));
        }
        transcript = ClaudeTranscript::default();
    }
    let mut probe = copies::Probe::default();
    let coverage = visit(&mut file, length, preview, 1, |observation| {
        if let Observation::Record(row) = observation {
            probe.observe(row, &transcript.records);
        }
        observation.apply(&mut transcript);
    })?;
    let Some(proposed) = probe.proposed_start() else {
        return Ok((transcript, coverage));
    };
    // Verify the entire copy while reducing it. A conflicting definition or a
    // different restore boundary needs one further bounded pass on the same file.
    let mut index = copies::Occurrences::new(&mut transcript);
    transcript = ClaudeTranscript::default();
    let mut position = 0;
    visit(&mut file, length, preview, 1, |observation| {
        match observation {
            Observation::Record(row) => index.observe(row),
            Observation::Tail(_) => index.start_tail(),
            Observation::Link { .. } => {}
        }
        observation.apply_from(proposed, &mut position, &mut transcript);
    })?;
    let start = index.restart().unwrap_or_default();
    if start != proposed {
        transcript = ClaudeTranscript::default();
        position = 0;
        visit(&mut file, length, preview, 1, |observation| {
            observation.apply_from(start, &mut position, &mut transcript);
        })?;
    }
    unchanged(&file, &metadata)?;
    Ok((transcript, coverage))
}

fn visit(
    file: &mut File,
    length: u64,
    preview: bool,
    physical_copies: usize,
    mut observe: impl FnMut(Observation<'_>),
) -> Result<InputCoverage> {
    file.rewind()?;
    let mut coverage = InputCoverage::default();
    let limit = MAX_COLLECTED_TRANSCRIPT_FILE_SIZE;
    if preview && length > MAX_PREVIEW_TAIL_SIZE * 2 {
        coverage.sampled = true;
        let mut messages = 0;
        let head_end =
            coverage.scan(&mut *file, MAX_PREVIEW_TAIL_SIZE, false, limit, |scanned| {
                // A window is smaller than the line limit, so it cannot hold an oversized record.
                if let Scanned::Record(record) = scanned {
                    observe(Observation::Record(&record));
                    messages += usize::from(record["type"] != "progress");
                }
                Ok(messages < PREVIEW_RECORDS)
            })?;

        // Start one byte early so a record exactly on the window boundary survives.
        let start = length - MAX_PREVIEW_TAIL_SIZE - 1;
        file.seek(SeekFrom::Start(start))?;
        let mut reader = BufReader::new((&mut *file).take(length - start));
        let skipped = reader.skip_until(b'\n')? as u64;
        let mut tail = VecDeque::new();
        let mut tail_messages = 0;
        let mut tail_trimmed = false;
        coverage.scan(reader, length - start - skipped, true, limit, |scanned| {
            let Scanned::Record(record) = scanned else {
                return Ok(true);
            };
            tail_messages += usize::from(record["type"] != "progress");
            tail.push_back(record);
            while tail_messages > PREVIEW_RECORDS {
                tail_trimmed = true;
                let removed = tail.pop_front().expect("nonempty Claude preview tail");
                tail_messages -= usize::from(removed["type"] != "progress");
            }
            Ok(true)
        })?;
        let connected =
            !tail_trimmed && read_gap_links(file, head_end, start + skipped, &mut observe)?;
        observe(Observation::Tail(connected));
        for record in tail {
            observe(Observation::Record(&record));
        }
    } else {
        let mut records = 0;
        let mut progress_links = 0;
        coverage.scan(file, length, true, limit, |scanned| {
            match &scanned {
                Scanned::Record(record) if record["type"] == "progress" => {
                    progress_links += physical_copies * usize::from(record["uuid"].is_string());
                    if progress_links > MAX_PROGRESS_LINKS {
                        bail!(TranscriptReadLimit(
                            "Claude progress links exceed safe record limit"
                        ));
                    }
                }
                Scanned::Record(_) | Scanned::RequestBlob => {
                    records += physical_copies;
                    if records > MAX_PROVIDER_RECORDS {
                        bail!(TranscriptReadLimit(
                            "Claude transcript exceeds safe record limit"
                        ));
                    }
                }
                Scanned::Link(row) => {
                    observe(Observation::Link {
                        row,
                        definition: None,
                    });
                }
            }
            if let Scanned::Record(record) = scanned {
                observe(Observation::Record(&record));
            }
            Ok(true)
        })?;
    }
    Ok(coverage)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collection_limit_still_counts_the_tool_result_in_the_message() {
        let output = "x".repeat(1024);
        let result = json!({
            "type": "user",
            "message": {"content": [{"type": "tool_result", "content": output}]},
            "toolUseResult": {"stdout": output}
        });
        let progress = json!({"type": "progress", "data": {"text": output}});
        let copy = json!({"type": "api-request-blob", "message": result["message"]});
        let records = format!("{progress}\n{result}\n");
        let limit = (records.len() - 2 * output.len()) as u64;
        let input = format!("{copy}\n{records}");
        let read = |limit| {
            let mut transcript = ClaudeTranscript::default();
            InputCoverage::default().scan(
                input.as_bytes(),
                input.len() as u64,
                true,
                limit,
                |row| {
                    if let Scanned::Record(record) = row {
                        transcript.observe(&record);
                    }
                    Ok(true)
                },
            )?;
            Ok::<_, anyhow::Error>(transcript.events)
        };
        let events = read(limit).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, EventKind::ToolCompleted);
        assert_eq!(events[0].payload["content"], output);
        assert!(read(limit - 1).is_err_and(|error| error.is::<TranscriptReadLimit>()));
    }
}
