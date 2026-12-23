//! Owner declarations index original UTF-8 bytes, never detector output.
use super::*;
use std::borrow::Cow;
use std::ops::Range;

pub(super) const MAX_BYTES: usize = 2 * 1024 * 1024;
type Piece = (Range<usize>, PiiClass);

#[derive(Default)]
pub(super) struct Staging {
    pub(super) parts: BTreeMap<String, Vec<Piece>>,
    pub(super) expected: Vec<String>,
    pub(super) bytes: usize,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Group {
    class: String,
    join: String,
    pieces: Vec<Reference>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reference {
    block_id: String,
    start: usize,
    end: usize,
}

pub(super) fn prepare(
    r: &Object,
    blocks: &[RawBlock],
    tx: &gaze::SessionTransaction<'_>,
    available: usize,
) -> Result<Staging> {
    let raw = r.0.get("private_parts").ok_or(Failure::ProtocolInvalid)?;
    if raw.get().len() > 1024 * 1024
        || blocks.iter().map(|b| b.text.len()).sum::<usize>() > MAX_BYTES
    {
        return Err(Failure::CacheCapacity);
    }
    // Reserve for decoded groups, their pieces and the two temporary/indexed
    // representations before parsing. Each reference has at least three JSON
    // fields. Charge spare Vec slots and a full tree node per block ID.
    let parse_bytes = raw
        .get()
        .len()
        .saturating_mul(32)
        .saturating_add(blocks.len().saturating_mul(1024));
    if parse_bytes > available {
        return Err(Failure::CacheCapacity);
    }
    let parts = inventory(raw, blocks)?;
    let mut bytes = parts
        .iter()
        .map(|(id, pieces)| 1024 + id.capacity() + pieces.capacity() * size_of::<Piece>())
        .sum::<usize>()
        + blocks.len() * size_of::<String>();
    if bytes > available {
        return Err(Failure::CacheCapacity);
    }
    let mut expected = Vec::with_capacity(blocks.len());
    let mut remaining = MAX_BYTES;
    let mut largest = 0;
    for block in blocks {
        // Hold every expected string and room for one restored comparison at
        // validation. The bounded restore sizes its allocation before writing.
        let room = available - bytes;
        let limit = remaining.min(room.saturating_sub(largest)).min(room / 2);
        let text = tx
            .restore_strict_text_bounded(&block.text, limit)
            .map_err(|err| match err {
                gaze::BoundedRestoreError::CapExceeded => Failure::CacheCapacity,
                _ => Failure::RestoreFailed,
            })?;
        remaining -= text.len();
        bytes += text.capacity();
        largest = largest.max(text.capacity());
        if bytes.saturating_add(largest) > available {
            return Err(Failure::CacheCapacity);
        }
        expected.push(text);
    }
    Ok(Staging {
        parts,
        expected,
        bytes: bytes + largest,
    })
}

fn inventory(raw: &RawValue, blocks: &[RawBlock]) -> Result<BTreeMap<String, Vec<Piece>>> {
    let groups: Vec<Group> =
        serde_json::from_str(raw.get()).map_err(|_| Failure::ProtocolInvalid)?;
    if groups.len() > 16 {
        return Err(Failure::CacheCapacity);
    }
    let index: BTreeMap<_, _> = blocks
        .iter()
        .map(|b| (b.id.as_str(), b.text.as_str()))
        .collect();
    let mut result: BTreeMap<String, Vec<Piece>> = BTreeMap::new();
    for group in groups {
        let class = PiiClass::from_canonical_str(&group.class)
            .filter(|c| {
                !matches!(c, PiiClass::Custom(_) | PiiClass::Ambiguous(_))
                    && c.to_canonical_str() == group.class
            })
            .ok_or(Failure::ProtocolInvalid)?;
        if group.pieces.len() > 256 {
            return Err(Failure::CacheCapacity);
        }
        if group.pieces.is_empty() || !matches!(group.join.as_str(), "concat" | "space" | "newline")
        {
            return Err(Failure::ProtocolInvalid);
        }
        let mut size = 0;
        for p in group.pieces {
            let span = p.start..p.end;
            let value = index
                .get(p.block_id.as_str())
                .and_then(|s| s.get(span.clone()))
                .ok_or(Failure::ProtocolInvalid)?;
            size += value.len();
            if size > 65536 {
                return Err(Failure::CacheCapacity);
            }
            if !value.is_empty() {
                result
                    .entry(p.block_id)
                    .or_default()
                    .push((span, class.clone()));
            }
        }
    }
    for pieces in result.values_mut() {
        pieces.sort_by_key(|(span, _)| span.start);
        if pieces.windows(2).any(|w| w[0].0.end > w[1].0.start) {
            return Err(Failure::ProtocolInvalid);
        }
    }
    Ok(result)
}

/// Merge declarations into the primary pass's original-coordinate ledger. An
/// ambiguous partial overlap refuses rather than clipping a detector finding.
pub(super) fn protect(
    pieces: &[Piece],
    block: &RawBlock,
    result: &mut BlockResult,
    tx: &mut gaze::SessionTransaction<'_>,
    audit: &DeferredRedactions<'_>,
    available: usize,
    manifest_limit: usize,
) -> Result<()> {
    let count = result.manifest.len() + pieces.len();
    let room = available
        .checked_sub(count * size_of::<EmittedTokenSpan>())
        .ok_or(Failure::CacheCapacity)?;
    let unchanged = result
        .clean_text
        .len()
        .saturating_sub(pieces.iter().map(|(r, _)| r.len()).sum());
    if unchanged > room {
        return Err(Failure::CacheCapacity);
    }
    let initial_manifest = tx.manifest_allocation_bytes();
    let initial_audit = audit.bytes().map_err(|_| Failure::Pipeline)?;
    let mut active_manifest_limit = manifest_limit;
    let mut cursor = 0;
    let mut clean_cursor = 0;
    let mut text = LimitedWriter {
        bytes: Vec::with_capacity(unchanged),
        limit: room,
    };
    let mut spans = Vec::with_capacity(count);
    let mut declarations = pieces.iter().peekable();
    let mut existing = std::mem::take(&mut result.manifest).into_iter().peekable();
    while declarations.peek().is_some() || existing.peek().is_some() {
        let (mut span, token, prior) = if let Some(s) = existing.peek().filter(|s| {
            declarations
                .peek()
                .is_none_or(|(r, _)| s.raw_span.start <= r.start)
        }) {
            let range = s.raw_span.clone();
            while let Some((r, _)) = declarations.peek().filter(|(r, _)| r.start < range.end) {
                if r.end > range.end {
                    return Err(Failure::ProtocolInvalid);
                }
                declarations.next();
            }
            let token = result
                .clean_text
                .get(s.clean_span.clone())
                .filter(|t| tx.contains_token(t))
                .ok_or(Failure::RestoreFailed)?;
            (
                existing.next().expect("peeked span"),
                Cow::Borrowed(token),
                true,
            )
        } else {
            let (r, class) = declarations.next().ok_or(Failure::ProtocolInvalid)?;
            if existing.peek().is_some_and(|s| s.raw_span.start < r.end) {
                return Err(Failure::ProtocolInvalid);
            }
            let value = &block.text[r.clone()];
            let token = if tx.contains_token(value) {
                Cow::Borrowed(value)
            } else {
                let free = text
                    .limit
                    .checked_sub(text.bytes.capacity())
                    .ok_or(Failure::CacheCapacity)?;
                let limit =
                    manifest_limit.min(tx.manifest_allocation_bytes().saturating_add(free / 2));
                if active_manifest_limit != limit {
                    tx.set_manifest_byte_limit(limit)
                        .map_err(|_| Failure::CacheCapacity)?;
                    active_manifest_limit = limit;
                }
                let token = tx.tokenize(class, value).map_err(|err| match err {
                    gaze::Error::SessionCapacity => Failure::CacheCapacity,
                    _ => Failure::Pipeline,
                })?;
                let entry = RedactionEntry::new(
                    "daemon.private_parts",
                    class.clone(),
                    Action::Tokenize,
                    None,
                    DocumentKind::Text,
                    false,
                    ConflictTier::None,
                    chrono::Utc::now().timestamp_millis(),
                    Some(tx.audit_session_id().to_owned()),
                )
                .with_protection_outcome(gaze_types::ProtectionOutcome::Protected);
                let manifest_growth = tx
                    .manifest_allocation_bytes()
                    .saturating_sub(initial_manifest)
                    .saturating_mul(2);
                let after_manifest = room
                    .checked_sub(manifest_growth)
                    .ok_or(Failure::CacheCapacity)?;
                let audit_room = after_manifest
                    .checked_sub(text.bytes.capacity())
                    .ok_or(Failure::CacheCapacity)?;
                let audit_bytes = audit
                    .stage_with_limit(entry, initial_audit.saturating_add(audit_room))
                    .map_err(|_| {
                        if audit.capacity_exceeded() {
                            Failure::CacheCapacity
                        } else {
                            Failure::Pipeline
                        }
                    })?;
                text.limit = after_manifest
                    .checked_sub(audit_bytes.saturating_sub(initial_audit))
                    .ok_or(Failure::CacheCapacity)?;
                Cow::Owned(token)
            };
            (
                EmittedTokenSpan::new(0..0, r.clone(), class.clone()),
                token,
                false,
            )
        };
        let range = span.raw_span.clone();
        let gap = block
            .text
            .get(cursor..range.start)
            .ok_or(Failure::RestoreFailed)?;
        if !result
            .clean_text
            .get(clean_cursor..)
            .is_some_and(|s| s.starts_with(gap))
        {
            return Err(Failure::RestoreFailed);
        }
        text.write_all(gap.as_bytes())
            .map_err(|_| Failure::CacheCapacity)?;
        clean_cursor += gap.len();
        let start = text.bytes.len();
        text.write_all(token.as_bytes())
            .map_err(|_| Failure::CacheCapacity)?;
        if prior {
            if span.clean_span.start != clean_cursor {
                return Err(Failure::RestoreFailed);
            }
            clean_cursor = span.clean_span.end;
        } else {
            let value = &block.text[range.clone()];
            if !result
                .clean_text
                .get(clean_cursor..)
                .is_some_and(|s| s.starts_with(value))
            {
                return Err(Failure::RestoreFailed);
            }
            clean_cursor += value.len();
        }
        span.clean_span = start..text.bytes.len();
        spans.push(span);
        cursor = range.end;
    }
    if result.clean_text.get(clean_cursor..) != block.text.get(cursor..) {
        return Err(Failure::RestoreFailed);
    }
    text.write_all(&block.text.as_bytes()[cursor..])
        .map_err(|_| Failure::CacheCapacity)?;
    result.clean_text = String::from_utf8(text.bytes).map_err(|_| Failure::Pipeline)?;
    result.manifest = spans;
    if active_manifest_limit != manifest_limit {
        tx.set_manifest_byte_limit(manifest_limit)
            .map_err(|_| Failure::CacheCapacity)?;
    }
    Ok(())
}
