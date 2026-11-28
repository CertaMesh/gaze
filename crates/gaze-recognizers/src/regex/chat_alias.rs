use std::{borrow::Cow, cell::OnceCell, ops::Range};

type Strings = Vec<(Range<usize>, usize)>;

fn decode(mut raw: Cow<'_, str>, depth: usize) -> Option<Cow<'_, str>> {
    for _ in 0..depth {
        if !raw.contains(['\\', '"']) {
            break;
        }
        raw = Cow::Owned(serde_json::from_str(&format!("\"{raw}\"")).ok()?);
    }
    Some(raw)
}

// Project decoded leaf boundaries back to source bytes, including \u escapes
// that spell the quotes of an inner object. No source-wide offset array is needed.
fn strings(text: &str, depth: usize) -> Strings {
    let mut out = Vec::new();
    if !text.contains("<@") || depth > 8 {
        return out;
    }
    if !text.trim_start().starts_with(['{', '[', '"']) {
        out.push((0..text.len(), depth));
        return out;
    }
    let mut cursor = 0;
    while let Some(next) = text[cursor..].find('"') {
        let quote = cursor + next;
        let mut token = serde_json::Deserializer::from_str(&text[quote..]).into_iter::<String>();
        let Some(Ok(decoded)) = token.next() else {
            break;
        };
        cursor = quote + token.byte_offset();
        let mut chars = decoded.char_indices().peekable();
        let mut source = quote + 1;
        let mut project = |position| {
            while let Some((_, ch)) = chars.next_if(|(i, _)| *i < position) {
                source += match &text.as_bytes()[source..] {
                    [b'\\', b'u', ..] if ch.len_utf8() == 4 => 12,
                    [b'\\', b'u', ..] => 6,
                    [b'\\', ..] => 2,
                    _ => ch.len_utf8(),
                };
            }
            source
        };
        for (leaf, encoding) in strings(&decoded, depth + 1) {
            out.push((project(leaf.start)..project(leaf.end), encoding));
        }
    }
    out
}

pub(super) fn accepts(input: &str, span: &Range<usize>, cache: &OnceCell<Strings>) -> bool {
    let Some((_, alias)) = input[span.clone()].split_once('|') else {
        return true;
    };
    if !alias.contains(['"', '\\']) {
        return alias.chars().count() <= 80;
    }
    let ranges = cache.get_or_init(|| strings(input, 0));
    let index = ranges.partition_point(|(r, _)| r.end <= span.start);
    ranges.get(index).is_some_and(|(r, depth)| {
        r.start <= span.start
            && span.end <= r.end
            && decode(Cow::Borrowed(alias), *depth).is_some_and(|text| {
                !text.contains(['<', '>', '|', '\r', '\n']) && text.chars().count() <= 80
            })
    })
}
