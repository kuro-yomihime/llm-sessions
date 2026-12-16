//! Format 0 is a serialized `CortexStep`. Decode only public message fields;
//! never fall back to dumping a payload (includes context, config and reasoning).
use rusqlite::Connection;
use serde_json::json;

use crate::model::{Block, Role, Transcript, Turn};
use crate::source::push_unknown;

pub(super) fn read(conn: &Connection, transcript: &mut Transcript) -> rusqlite::Result<()> {
    let mut statement =
        conn.prepare("SELECT idx,step_type,step_format,step_payload FROM steps ORDER BY idx")?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let kind: i64 = row.get(1)?;
        let format: i64 = row.get(2)?;
        let payload = row.get_ref(3)?.as_blob().ok();
        if format == 0
            && let Some(turn) = payload.and_then(|data| decode(kind, data))
        {
            if !turn.is_empty() {
                transcript.push(turn);
            }
        } else {
            push_unknown(
                transcript,
                json!({"idx":row.get::<_,i64>(0)?,"step_type":kind,"step_format":format}),
            );
        }
    }
    Ok(())
}

fn decode(kind: i64, data: &[u8]) -> Option<Turn> {
    let (role, tag) = match kind {
        14 => (Role::User, 19),
        15 => (Role::Assistant, 20),
        132 => (Role::Tool, 140),
        _ => return None,
    };
    let mut turn = Turn::new(role);
    let mut text = None;
    let mut modified = None;
    let mut message = field(data, tag)?;
    while !message.is_empty() {
        let (number, value) = next(&mut message)?;
        match (kind, number) {
            (14, 2) | (15, 1) => text = std::str::from_utf8(value).ok(),
            (15, 8) => modified = std::str::from_utf8(value).ok(),
            (132, 2) => text = std::str::from_utf8(field(value, 1)?).ok(),
            (15, 7) => {
                let name = std::str::from_utf8(field(value, 2)?).ok()?.to_owned();
                let args = std::str::from_utf8(field(value, 3).unwrap_or_default()).ok()?;
                let input = serde_json::from_str(args).unwrap_or_else(|_| json!(args));
                turn.blocks.push(Block::ToolCall { name, input });
            }
            _ => {}
        }
    }
    if let Some(text) = modified.filter(|s| !s.is_empty()).or(text) {
        turn.blocks.insert(0, Block::text(text));
    }
    Some(turn)
}

fn field(mut data: &[u8], tag: u64) -> Option<&[u8]> {
    while !data.is_empty() {
        let (number, value) = next(&mut data)?;
        if number == tag {
            return Some(value);
        }
    }
    None
}

// Only length-delimited fields are returned. Skip fixed and varint fields
// without allocating or descending into arbitrary nested messages.
fn next<'a>(data: &mut &'a [u8]) -> Option<(u64, &'a [u8])> {
    let key = varint(data)?;
    if key >> 3 == 0 {
        return None;
    }
    match key & 7 {
        0 => {
            varint(data)?;
        }
        1 => {
            data.split_off(..8)?;
        }
        2 => {
            let len = usize::try_from(varint(data)?).ok()?;
            return Some((key >> 3, data.split_off(..len)?));
        }
        5 => {
            data.split_off(..4)?;
        }
        _ => return None,
    }
    Some((0, &[]))
}

fn varint(data: &mut &[u8]) -> Option<u64> {
    let mut n = 0;
    for shift in (0..64).step_by(7) {
        let byte = *data.split_off_first()?;
        if shift == 63 && byte > 1 {
            return None;
        }
        n |= u64::from(byte & 127) << shift;
        if byte < 128 {
            return Some(n);
        }
    }
    None
}
