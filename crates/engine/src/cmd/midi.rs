//! MIDI note editing (MIDI Editor, pencil on MIDI tracks).

use super::*;
use crate::cmd;
use serde_json::json;
use soundcraft_midi::{Note, Sequence};
use soundcraft_model::{Clip, ClipContent, ClipId};
use soundcraft_time::TICKS_PER_QUARTER;

pub fn specs() -> Vec<CommandSpec> {
    vec![
        cmd!(query "midi.notes", "List MIDI Notes", [], None, "{clip}", always, notes),
        cmd!(
            "midi.new_clip",
            "New MIDI Clip",
            ["Clip"],
            None,
            "{track, start?, end?|length?} (default: the edit selection, or 1 bar)",
            has_tracks,
            new_clip
        ),
        cmd!("midi.note_add", "Add Note", [], None, "{clip, pitch, start_ticks, length_ticks?: 480, velocity?: 100, channel?: 0}", always, note_add),
        cmd!("midi.note_edit", "Edit Note", [], None, "{clip, index, pitch?, start_ticks?, length_ticks?, velocity?}", always, note_edit),
        cmd!("midi.note_delete", "Delete Notes", [], None, "{clip, indices: [n]}", always, note_delete),
        cmd!("midi.notes_move", "Move Notes", [], None, "{clip, indices: [n], ticks?: 0, semitones?: 0, copy?: false}", always, notes_move),
        cmd!("midi.notes_trim", "Trim Notes", [], None, "{clip, indices: [n], ticks: delta, edge: start|end}", always, notes_trim),
    ]
}

fn seq_mut<'a>(e: &'a mut Engine, id: ClipId, cmd: &str) -> Result<&'a mut Sequence> {
    match e.session_mut().find_clip_mut(id).map(|c| &mut c.content) {
        Some(ClipContent::Midi { sequence }) => Ok(sequence),
        Some(_) => Err(bad(cmd, "not a MIDI clip")),
        None => Err(bad(cmd, "no such clip")),
    }
}

fn notes(e: &mut Engine, p: &Value) -> Result<Value> {
    let id = clip_id(p, "midi.notes")?;
    match e.session().find_clip(id).map(|(_, c)| &c.content) {
        Some(ClipContent::Midi { sequence }) => Ok(json!({"notes": sequence.notes})),
        _ => Err(bad("midi.notes", "not a MIDI clip")),
    }
}

fn new_clip(e: &mut Engine, p: &Value) -> Result<Value> {
    let t = tracks_required(e, "midi.new_clip", p)?.first().copied().ok_or_else(|| bad("midi.new_clip", "no track"))?;
    if !e.session().track(t).is_some_and(|x| x.kind.is_midi()) {
        return Err(bad("midi.new_clip", "not a MIDI or instrument track"));
    }
    let mut r = range_param(e, "midi.new_clip", p)?;
    if r.is_empty() {
        let s = e.session();
        let bar = soundcraft_time::GridValue::Note { value: soundcraft_time::NoteValue::Bar, dotted: false, triplet: false };
        let start = bar.line_at_or_before(r.start, s.sample_rate, &s.tempo, s.frame_rate);
        r = soundcraft_time::Range::new(start, bar.next_line(start, s.sample_rate, &s.tempo, s.frame_rate));
    }
    let s = e.session_mut();
    let id = s.new_clip_id();
    let name = s.track(t).map(|x| x.name.clone()).unwrap_or_default();
    crate::edit::place_clip(s, t, Clip::midi(id, name, r.start, r.len(), Sequence::default()));
    Ok(json!({"clip": id, "start": r.start, "end": r.end}))
}

fn note_add(e: &mut Engine, p: &Value) -> Result<Value> {
    let id = clip_id(p, "midi.note_add")?;
    let n = Note {
        pitch: i64_or(p, "pitch", 60).clamp(0, 127) as u8,
        velocity: i64_or(p, "velocity", 100).clamp(1, 127) as u8,
        release_velocity: 64,
        channel: i64_or(p, "channel", 0).clamp(0, 15) as u8,
        start: i64_or(p, "start_ticks", 0).max(0),
        length: i64_or(p, "length_ticks", TICKS_PER_QUARTER / 2).max(1),
    };
    let seq = seq_mut(e, id, "midi.note_add")?;
    seq.notes.push(n);
    seq.sort();
    let index = seq.notes.iter().position(|x| *x == n).unwrap_or(0);
    Ok(json!({"index": index, "notes": seq.notes.len()}))
}

fn note_edit(e: &mut Engine, p: &Value) -> Result<Value> {
    let id = clip_id(p, "midi.note_edit")?;
    let idx = p.get("index").and_then(Value::as_u64).and_then(|value| usize::try_from(value).ok()).ok_or_else(|| bad("midi.note_edit", "valid `index` required"))?;
    let seq = seq_mut(e, id, "midi.note_edit")?;
    let n = seq.notes.get_mut(idx).ok_or_else(|| bad("midi.note_edit", "index out of range"))?;
    if let Some(v) = p.get("pitch").and_then(Value::as_i64) {
        n.pitch = v.clamp(0, 127) as u8;
    }
    if let Some(v) = p.get("start_ticks").and_then(Value::as_i64) {
        n.start = v.max(0);
    }
    if let Some(v) = p.get("length_ticks").and_then(Value::as_i64) {
        n.length = v.max(1);
    }
    if let Some(v) = p.get("velocity").and_then(Value::as_i64) {
        n.velocity = v.clamp(1, 127) as u8;
    }
    let edited = *n;
    let selection = sort_selection(seq, &std::collections::HashSet::from([idx]));
    Ok(json!({"note": edited, "index": selection.first()}))
}

pub(super) fn sort_selection(seq: &mut Sequence, selected: &std::collections::HashSet<usize>) -> Vec<usize> {
    let mut order: Vec<_> = seq.notes.iter().enumerate().map(|(index, note)| (index, *note)).collect();
    order.sort_by_key(|(_, note)| (note.start, note.pitch, note.channel, note.length, note.velocity));
    let indices = order.iter().enumerate().filter_map(|(index, (original, _))| selected.contains(original).then_some(index)).collect();
    seq.notes = order.into_iter().map(|(_, note)| note).collect();
    seq.ctrls.sort_by_key(|event| event.tick);
    indices
}

fn indices(p: &Value) -> Vec<usize> {
    p.get("indices").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_u64).filter_map(|value| usize::try_from(value).ok()).collect()).unwrap_or_default()
}

fn note_delete(e: &mut Engine, p: &Value) -> Result<Value> {
    let id = clip_id(p, "midi.note_delete")?;
    let idx = indices(p);
    let seq = seq_mut(e, id, "midi.note_delete")?;
    let before = seq.notes.len();
    let mut i = 0;
    seq.notes.retain(|_| {
        let keep = !idx.contains(&i);
        i += 1;
        keep
    });
    Ok(json!({"deleted": before - seq.notes.len()}))
}

fn notes_move(e: &mut Engine, p: &Value) -> Result<Value> {
    let id = clip_id(p, "midi.notes_move")?;
    let idx: std::collections::HashSet<_> = indices(p).into_iter().collect();
    let dt = i64_or(p, "ticks", 0);
    let ds = i64_or(p, "semitones", 0);
    let copy = bool_or(p, "copy", false);
    let seq = seq_mut(e, id, "midi.notes_move")?;
    let mut selected = seq.notes.iter().enumerate().filter(|(i, _)| idx.contains(i)).map(|(_, n)| n);
    let Some(first) = selected.next() else { return Ok(json!({"moved": 0, "indices": []})); };
    let (min_start, max_start, min_pitch, max_pitch) = selected.fold((first.start, first.start, first.pitch, first.pitch), |(lo, hi, low, high), n| (lo.min(n.start), hi.max(n.start), low.min(n.pitch), high.max(n.pitch)));
    let dt = dt.clamp(min_start.max(0).saturating_neg(), i64::MAX.saturating_sub(max_start));
    let ds = ds.clamp(-i64::from(min_pitch), 127 - i64::from(max_pitch));
    let mut targets = idx;
    if copy {
        if dt == 0 && ds == 0 { return Ok(json!({"moved": 0, "indices": targets.iter().copied().collect::<Vec<_>>() })); }
        let start = seq.notes.len();
        let copies: Vec<_> = seq.notes.iter().copied().enumerate().filter_map(|(i, note)| targets.contains(&i).then_some(note)).collect();
        seq.notes.extend(copies);
        targets = (start..seq.notes.len()).collect();
    }
    for (i, n) in seq.notes.iter_mut().enumerate() {
        if targets.contains(&i) {
            n.start = n.start.saturating_add(dt).max(0);
            n.pitch = i64::from(n.pitch).saturating_add(ds).clamp(0, 127) as u8;
        }
    }
    let selection = sort_selection(seq, &targets);
    Ok(json!({"moved": selection.len(), "indices": selection}))
}

fn notes_trim(e: &mut Engine, p: &Value) -> Result<Value> {
    let id = clip_id(p, "midi.notes_trim")?;
    let idx: std::collections::HashSet<_> = indices(p).into_iter().collect();
    let ticks = i64_or(p, "ticks", 0);
    let start = match str_param(p, "edge") { Some("start") => true, Some("end") => false, _ => return Err(bad("midi.notes_trim", "edge must be start or end")) };
    let seq = seq_mut(e, id, "midi.notes_trim")?;
    if idx.iter().any(|i| *i >= seq.notes.len()) { return Err(bad("midi.notes_trim", "note index out of range")); }
    for (i, note) in seq.notes.iter_mut().enumerate() {
        if !idx.contains(&i) { continue; }
        if start {
            let delta = ticks.clamp(-note.start.max(0), note.length.max(1) - 1);
            note.start = note.start.saturating_add(delta);
            note.length = note.length.saturating_sub(delta).max(1);
        } else {
            note.length = note.length.saturating_add(ticks).max(1);
        }
    }
    let selected = sort_selection(seq, &idx);
    Ok(json!({"notes": selected.len(), "indices": selected}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use soundcraft_model::{ChannelFormat, TrackKind};

    #[test]
    fn create_clip_add_edit_move_delete() {
        let mut e = Engine::default();
        let t = e.session_mut().add_track(TrackKind::Instrument, ChannelFormat::Stereo, Some("Keys"));
        let r = e.execute("midi.new_clip", &json!({"track": t.0})).unwrap();
        let clip = r["clip"].as_u64().unwrap();
        e.execute("midi.note_add", &json!({"clip": clip, "pitch": 60, "start_ticks": 0})).unwrap();
        e.execute("midi.note_add", &json!({"clip": clip, "pitch": 64, "start_ticks": 480})).unwrap();
        e.execute("midi.note_edit", &json!({"clip": clip, "index": 0, "velocity": 30})).unwrap();
        e.execute("midi.notes_move", &json!({"clip": clip, "indices": [1], "semitones": 3})).unwrap();
        let n = e.execute("midi.notes", &json!({"clip": clip})).unwrap();
        assert_eq!(n["notes"][0]["velocity"], 30);
        assert_eq!(n["notes"][1]["pitch"], 67);
        e.execute("midi.note_delete", &json!({"clip": clip, "indices": [0]})).unwrap();
        assert_eq!(e.execute("midi.notes", &json!({"clip": clip})).unwrap()["notes"].as_array().map(Vec::len), Some(1));
        assert!(e.execute("midi.note_edit", &json!({"clip": clip, "index": 99})).is_err());
    }

    #[test]
    fn copy_transpose_and_edge_trim_preserve_original_notes() {
        let mut e = Engine::default();
        let t = e.session_mut().add_track(TrackKind::Instrument, ChannelFormat::Stereo, Some("Keys"));
        let clip = e.execute("midi.new_clip", &json!({"track": t.0})).unwrap()["clip"].clone();
        e.execute("midi.note_add", &json!({"clip": clip, "pitch": 60, "start_ticks": 120, "length_ticks": 240})).unwrap();
        let copy = e.execute("midi.notes_move", &json!({"clip": clip, "indices": [0], "semitones": 12, "copy": true})).unwrap();
        assert_eq!(copy["indices"], json!([1]));
        e.execute("midi.notes_trim", &json!({"clip": clip, "indices": copy["indices"], "edge": "start", "ticks": 60})).unwrap();
        let notes = e.execute("midi.notes", &json!({"clip": clip})).unwrap()["notes"].clone();
        assert_eq!(notes[0]["pitch"], 60);
        assert_eq!(notes[0]["start"], 120);
        assert_eq!(notes[1]["pitch"], 72);
        assert_eq!(notes[1]["start"], 180);
        assert_eq!(notes[1]["length"], 180);
    }

    #[test]
    fn moving_notes_preserves_intervals_at_timeline_and_pitch_limits() {
        let mut e = Engine::default();
        let t = e.session_mut().add_track(TrackKind::Instrument, ChannelFormat::Stereo, Some("Keys"));
        let clip = e.execute("midi.new_clip", &json!({"track": t.0})).unwrap()["clip"].clone();
        e.execute("midi.note_add", &json!({"clip": clip, "pitch": 2, "start_ticks": 120})).unwrap();
        e.execute("midi.note_add", &json!({"clip": clip, "pitch": 9, "start_ticks": 360})).unwrap();
        e.execute("midi.notes_move", &json!({"clip": clip, "indices": [0, 1], "ticks": -480, "semitones": -12})).unwrap();
        let notes = e.execute("midi.notes", &json!({"clip": clip})).unwrap();
        assert_eq!(notes["notes"][0]["start"], 0);
        assert_eq!(notes["notes"][1]["start"], 240);
        assert_eq!(notes["notes"][0]["pitch"], 0);
        assert_eq!(notes["notes"][1]["pitch"], 7);
    }

    #[test]
    fn moving_notes_returns_their_indices_after_sorting() {
        let mut e = Engine::default();
        let t = e.session_mut().add_track(TrackKind::Instrument, ChannelFormat::Stereo, Some("Keys"));
        let clip = e.execute("midi.new_clip", &json!({"track": t.0})).unwrap()["clip"].clone();
        for start in [0, 480, 960] {
            e.execute("midi.note_add", &json!({"clip": clip, "start_ticks": start, "pitch": 60})).unwrap();
        }
        let result = e.execute("midi.notes_move", &json!({"clip": clip, "indices": [0, 0, 99], "ticks": 720})).unwrap();
        assert_eq!(result["indices"], json!([1]));
        assert_eq!(result["moved"], 1);
        let result = e.execute("midi.notes_move", &json!({"clip": clip, "indices": result["indices"], "ticks": 480})).unwrap();
        assert_eq!(result["indices"], json!([2]));
        let notes = e.execute("midi.notes", &json!({"clip": clip})).unwrap();
        assert_eq!(notes["notes"][2]["start"], 1200);
    }

    #[test]
    fn extreme_note_moves_saturate_without_losing_the_edit() {
        let mut e = Engine::default();
        let t = e.session_mut().add_track(TrackKind::Instrument, ChannelFormat::Stereo, Some("Keys"));
        let clip = e.execute("midi.new_clip", &json!({"track": t.0})).unwrap()["clip"].clone();
        e.execute("midi.note_add", &json!({"clip": clip, "start_ticks": 480, "pitch": 60})).unwrap();
        e.execute("midi.notes_move", &json!({"clip": clip, "indices": [0], "ticks": i64::MAX, "semitones": i64::MAX})).unwrap();
        let notes = e.execute("midi.notes", &json!({"clip": clip})).unwrap();
        assert_eq!(notes["notes"][0]["start"], i64::MAX);
        assert_eq!(notes["notes"][0]["pitch"], 127);
        e.execute("edit.undo", &json!({})).unwrap();
        let notes = e.execute("midi.notes", &json!({"clip": clip})).unwrap();
        assert_eq!(notes["notes"][0]["start"], 480);
        assert_eq!(notes["notes"][0]["pitch"], 60);
    }

    #[test]
    fn rejects_audio_tracks() {
        let mut e = Engine::default();
        let t = e.session_mut().add_track(TrackKind::Audio, ChannelFormat::Mono, None);
        assert!(e.execute("midi.new_clip", &json!({"track": t.0})).is_err());
    }
}
