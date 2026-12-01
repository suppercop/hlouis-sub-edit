//! Proportional karaoke `\k` / `\kf` / `\ko` / `\K` syllable duration scaling exact in
//! centiseconds, plus atomic single-undo-step "Use timing" command builders.

use ass_core::{AssEvent, AssTime, EditCommand, EventTimeChange};
use ass_tools::karaoke::rebuild_karaoke_line_into;
use ass_tools::parse_karaoke_syllables;

/// Returns `true` if `text` contains at least one ASS karaoke tag (`\k`, `\kf`, `\ko`, `\K`).
#[must_use]
pub fn has_karaoke_tags(text: &str) -> bool {
    parse_karaoke_syllables(text)
        .iter()
        .any(|s| s.kind.is_some())
}

/// Scales all karaoke syllable durations proportionally so their sum equals `new_duration_cs`
/// **exactly in centiseconds** using the Largest Remainder (Hamilton) method.
///
/// Returns `None` if `text` contains no karaoke tags (caller should perform plain start/end copy).
#[must_use]
pub fn scale_karaoke_to_duration(text: &str, new_duration_cs: u32) -> Option<String> {
    let mut syllables = parse_karaoke_syllables(text);
    let tagged_indices: Vec<usize> = syllables
        .iter()
        .enumerate()
        .filter_map(|(i, s)| s.kind.is_some().then_some(i))
        .collect();
    if tagged_indices.is_empty() {
        return None;
    }

    let old_sum: u64 = tagged_indices
        .iter()
        .map(|&i| u64::from(syllables[i].duration_cs))
        .sum();

    if let Some(nz_sum) = std::num::NonZeroU64::new(old_sum) {
        let denom = nz_sum.get();
        let target = u64::from(new_duration_cs);
        let mut floors = Vec::with_capacity(tagged_indices.len());
        let mut remainders = Vec::with_capacity(tagged_indices.len());
        let mut floor_sum = 0u64;

        for &idx in &tagged_indices {
            let num = u64::from(syllables[idx].duration_cs).saturating_mul(target);
            let q = num / denom;
            let r = num % denom;
            floor_sum = floor_sum.saturating_add(q);
            floors.push(u32::try_from(q).unwrap_or(u32::MAX));
            remainders.push((r, idx));
        }

        let leftover = usize::try_from(target.saturating_sub(floor_sum)).unwrap_or(0);
        let mut order: Vec<usize> = (0..tagged_indices.len()).collect();
        order.sort_by(|&a, &b| {
            remainders[b]
                .0
                .cmp(&remainders[a].0)
                .then_with(|| remainders[a].1.cmp(&remainders[b].1))
        });
        for &pos in order.iter().take(leftover) {
            floors[pos] = floors[pos].saturating_add(1);
        }

        for (pos, &idx) in tagged_indices.iter().enumerate() {
            syllables[idx].set_duration_cs(floors[pos]);
        }
    } else {
        let k = u64::try_from(tagged_indices.len()).unwrap_or(1);
        let base = u32::try_from(u64::from(new_duration_cs) / k).unwrap_or(0);
        let rem = usize::try_from(u64::from(new_duration_cs) % k).unwrap_or(0);
        for (rank, &idx) in tagged_indices.iter().enumerate() {
            let extra = u32::from(rank < rem);
            syllables[idx].set_duration_cs(base.saturating_add(extra));
        }
    }

    let mut out = String::with_capacity(text.len() + 16);
    rebuild_karaoke_line_into(&syllables, &mut out);
    Some(out)
}

/// Builds a single atomic [`EditCommand`] (one undo step) that applies `(new_start, new_end)`
/// to `event` at `row`, proportionally scaling `\k` syllable durations when present.
#[must_use]
pub fn build_use_timing_command(
    row: usize,
    event: &AssEvent,
    new_start: AssTime,
    new_end: AssTime,
) -> EditCommand {
    let clamped_end = if new_end.as_cs() < new_start.as_cs() {
        new_start
    } else {
        new_end
    };
    let time_cmd = EditCommand::ModifyEventTimes(vec![EventTimeChange {
        index: row,
        before_start: event.start(),
        before_end: event.end(),
        after_start: new_start,
        after_end: clamped_end,
    }]);

    let new_dur_cs = clamped_end.as_cs().saturating_sub(new_start.as_cs());
    if let Some(scaled_text) = scale_karaoke_to_duration(event.text(), new_dur_cs)
        && scaled_text != event.text()
    {
        EditCommand::Batch(vec![
            time_cmd,
            EditCommand::ModifyEventText {
                index: row,
                before: event.text().to_owned(),
                after: scaled_text,
            },
        ])
    } else {
        time_cmd
    }
}
