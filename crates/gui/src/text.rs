//! Turning numbers into the short phrases the windows show. Kept apart from
//! the UI wiring so it can be tested without a window.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use hatchzip_core::engine::damaged_path;
use hatchzip_core::human;
use hatchzip_core::journal::{Damage, DamagedEntry};
use hatchzip_core::session::SpacePlan;
use slint::SharedString;

use crate::task::Task;
use crate::{Messages, PlanView, TaskView};

/// What a long open says while it reads through the archive. Rounded down,
/// so it never claims 100% before the read is done.
pub fn reading_text(fraction: f64) -> String {
    format!("Reading archive… {}%", (fraction * 100.0).floor() as u32)
}

/// `3412` as `3,412`.
pub fn count(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// Why a restore left replaced files where they are, and where that is.
pub fn set_aside(n: usize, output: &Path) -> String {
    let (files, them) = if n == 1 {
        (
            "1 replaced file remains".to_string(),
            "the file extracted at its path is",
        )
    } else {
        (
            format!("{} replaced files remain", count(n)),
            "the files extracted at their paths are",
        )
    };
    format!(
        "{files} in {}, since {them} no longer in the archive.",
        hatchzip_core::replace::folder(output).display()
    )
}

/// What else a restore says after its result, in English: the files it
/// left as they are, then why replaced files stay aside, if any do.
pub fn restore_left(r: &crate::task::RestoreResult) -> Vec<String> {
    let mut said = Vec::new();
    let list = |paths: &[PathBuf]| files_list(paths, &r.output);
    match r.changed.len() {
        0 => {}
        1 => said.push(format!(
            "1 file that changed after the run was left as it is: {}.",
            list(&r.changed)
        )),
        n => said.push(format!(
            "{} files that changed after the run were left as they are: {}.",
            count(n),
            list(&r.changed)
        )),
    }
    match r.unchecked.len() {
        0 => {}
        1 => said.push(format!(
            "1 file could not be checked against the archive, so it was left as it is: {}.",
            list(&r.unchecked)
        )),
        n => said.push(format!(
            "{} files could not be checked against the archive, so they were left as they \
             are: {}.",
            count(n),
            list(&r.unchecked)
        )),
    }
    if r.set_aside > 0 {
        let left = !r.changed.is_empty() || !r.unchecked.is_empty();
        said.push(match (r.kept || left, r.kept) {
            (false, _) => set_aside(r.set_aside, &r.output),
            (true, kept) => set_aside_left(r.set_aside, &r.output, kept),
        });
    }
    said
}

/// The first few of `paths`, under `output`, for a sentence that already
/// says how many there are.
pub fn files_list(paths: &[PathBuf], output: &Path) -> String {
    const SHOWN: usize = 5;
    let mut list: Vec<String> = paths
        .iter()
        .take(SHOWN)
        .map(|p| output.join(p).display().to_string())
        .collect();
    if paths.len() > SHOWN {
        list.push("...".to_string());
    }
    list.join(", ")
}

/// [`set_aside`] where some of those paths hold files restore left as they
/// are; for a kept archive, only those.
fn set_aside_left(n: usize, output: &Path, kept: bool) -> String {
    let aside = hatchzip_core::replace::folder(output);
    match (n, kept) {
        (1, true) => format!(
            "1 replaced file remains in {}, since the file at its path was left as it is.",
            aside.display()
        ),
        (n, true) => format!(
            "{} replaced files remain in {}, since the files at their paths were left as they \
             are.",
            count(n),
            aside.display()
        ),
        (1, false) => format!(
            "1 replaced file remains in {}, since the file at its path was left as it is or is \
             no longer in the archive.",
            aside.display()
        ),
        (n, false) => format!(
            "{} replaced files remain in {}, since the files at their paths were left as they \
             are or are no longer in the archive.",
            count(n),
            aside.display()
        ),
    }
}

/// A time remaining, rounded to the unit that matters.
pub fn duration(d: Duration) -> String {
    let s = d.as_secs();
    let unit = |n: u64, one: &str, many: &str| format!("{n} {}", if n == 1 { one } else { many });
    match s {
        0..=4 => "less than 5 seconds".to_string(),
        5..=59 => unit(s, "second", "seconds"),
        60..=3599 => unit(s.div_ceil(60), "minute", "minutes"),
        _ => format!(
            "{} {}",
            unit(s / 3600, "hour", "hours"),
            unit((s % 3600) / 60, "minute", "minutes")
        ),
    }
}

/// The "keep free" box takes gigabytes, like `2` or `0.5`.
pub fn parse_gb(text: &str) -> Option<u64> {
    let text = text.trim().replace(',', ".");
    if text.is_empty() {
        return Some(0);
    }
    let gb: f64 = text.parse().ok()?;
    // Under a million gigabytes: more is a typo, and would overflow.
    (0.0..1e6).contains(&gb).then_some((gb * 1e9) as u64)
}

pub fn gb_text(bytes: u64) -> String {
    let gb = bytes as f64 / 1e9;
    if gb.fract() == 0.0 {
        format!("{gb:.0}")
    } else {
        format!("{gb}")
    }
}

pub fn plan_view(plan: &SpacePlan) -> PlanView {
    let used = plan.needed.saturating_add(plan.keep_free);
    // Nothing of a kept archive is counted on, so nothing is said about it.
    let held = |bytes: u64| {
        if bytes > 0 && !plan.keep_archive {
            human(bytes).into()
        } else {
            SharedString::new()
        }
    };
    PlanView {
        ready: true,
        free: human(plan.free).into(),
        freed: human(plan.freed).into(),
        output: Default::default(),
        limit: Default::default(),
        // A half-extracted run continues the way it started.
        normal: if !plan.keep_archive && !plan.either {
            "-".into()
        } else {
            human(plan.normal_needs).into()
        },
        in_place: if plan.keep_archive && !plan.either {
            "-".into()
        } else {
            human(plan.in_place_needs).into()
        },
        keep_archive: plan.keep_archive,
        needed: human(plan.needed).into(),
        keep: human(plan.keep_free).into(),
        after: if plan.fits {
            human(plan.free_after).into()
        } else {
            "-".into()
        },
        left: human(plan.free_after).into(),
        fits: plan.fits,
        short: if plan.fits {
            String::new()
        } else {
            human(plan.shortfall())
        }
        .into(),
        refusal: "".into(),
        // Whichever way was not chosen, when it would change the answer or
        // offers more. Only a fresh archive can still choose.
        note_in_place: if plan.either && plan.keep_archive && !plan.fits && plan.in_place_fits() {
            human(plan.in_place_needs)
        } else {
            String::new()
        }
        .into(),
        note_keep: plan.either && !plan.keep_archive && plan.fits && plan.normal_fits(),
        note_solid: !plan.fits && plan.solid_block_bound,
        note_other_drive: !plan.reclaims && !plan.keep_archive,
        note_kept_whole: plan.archive_kept_whole,
        note_shared: held(plan.shared - plan.snapshot),
        note_snapshot: held(plan.snapshot),
        note_shared_bound: plan.shared_bound,
        note_file: plan
            .file_bound
            .filter(|_| !plan.fits)
            .map_or_else(String::new, |f| human(f.size))
            .into(),
        note_file_parts: plan
            .file_bound
            .map_or(0, |f| i32::try_from(f.parts).unwrap_or(i32::MAX)),
        note_file_whole: plan.file_bound.is_some_and(|f| f.whole),
        meter: if plan.free == 0 {
            1.0
        } else {
            (used as f64 / plan.free as f64).min(1.0) as f32
        },
    }
}

/// The first letter in upper case and nothing else touched. `sentence`
/// also adds a final stop, which is wrong for text that already ends in one.
pub fn capitalise(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// Speed over the last few seconds, so one slow batch flush doesn't make
/// the estimate jump around.
pub struct Rate {
    samples: VecDeque<(Instant, u64)>,
    window: Duration,
}

impl Default for Rate {
    fn default() -> Self {
        Self {
            samples: VecDeque::new(),
            window: Duration::from_secs(5),
        }
    }
}

impl Rate {
    pub fn clear(&mut self) {
        self.samples.clear();
    }

    pub fn add(&mut self, at: Instant, done: u64) {
        while let Some(&(t, _)) = self.samples.front() {
            if at.duration_since(t) > self.window && self.samples.len() > 1 {
                self.samples.pop_front();
            } else {
                break;
            }
        }
        self.samples.push_back((at, done));
    }

    /// Bytes per second, once there is a second of history.
    pub fn per_second(&self) -> Option<f64> {
        let (&(t0, b0), &(t1, b1)) = (self.samples.front()?, self.samples.back()?);
        let secs = t1.duration_since(t0).as_secs_f64();
        (secs >= 1.0).then(|| b1.saturating_sub(b0) as f64 / secs)
    }

    /// "120.5 MB/s, about 3 minutes remaining"
    pub fn describe(&self, left: u64) -> String {
        match self.per_second() {
            Some(r) if r >= 1.0 => format!(
                "{}/s, about {} remaining",
                human(r as u64),
                duration(Duration::from_secs_f64(left as f64 / r))
            ),
            Some(_) => "Waiting for disk".to_string(),
            None => String::new(),
        }
    }
}

/// Converts a count to Slint's `int`, saturating like the rest.
pub(crate) fn plural_count(n: usize) -> i32 {
    i32::try_from(n).unwrap_or(i32::MAX)
}

/// One line of the list of damaged entries, in the window's language.
fn damaged_line(d: &DamagedEntry, messages: &Messages) -> String {
    let kind = match d.why {
        Damage::AfterDamage => 1,
        _ if d.saved == 0 => 0,
        Damage::Checksum => 2,
        Damage::Decode if d.saved == d.size => 4,
        Damage::Decode => 3,
    };
    messages
        .invoke_damaged_line(
            d.path.display().to_string().into(),
            kind,
            human(d.saved).into(),
            human(d.size).into(),
            damaged_path(&d.path).display().to_string().into(),
        )
        .into()
}

/// The task view with every message in the window's language. The engine's
/// text stays English; everything the app builds itself comes from `@tr`.
pub(crate) fn localize(task: &Task, messages: &Messages) -> TaskView {
    let mut view = task.view.clone();
    view.saved = if task.thanks {
        human(task.freed).into()
    } else {
        Default::default()
    };
    view.inside = if task.nested.is_empty() {
        Default::default()
    } else if task.keeps_archive() {
        messages.invoke_inside_count(
            plural_count(task.nested.len()),
            count(task.nested.len()).into(),
        )
    } else {
        messages.invoke_inside_count_remove(
            plural_count(task.nested.len()),
            count(task.nested.len()).into(),
        )
    };
    view.space = task
        .space
        .as_ref()
        .map_or_else(Default::default, |(needed, free)| {
            messages.invoke_task_space(needed.clone().into(), free.clone().into())
        });
    view.heading = messages.invoke_task_heading(
        view.phase,
        view.is_test,
        task.is_restoring(),
        task.name().into(),
    );
    view.busy = messages.invoke_checking_space();
    view.detail = if task.is_restoring() {
        messages.invoke_restore_detail()
    } else if view.is_test {
        messages.invoke_test_detail()
    } else if let Some(path) = &task.output {
        messages.invoke_task_destination(path.display().to_string().into())
    } else {
        Default::default()
    };
    if view.recovering {
        crate::recovery::localize(&mut view, task, messages);
        return view;
    }
    if task.waiting_for_disk() && !view.rate.is_empty() {
        view.rate = messages.invoke_waiting_disk();
    }
    match view.phase {
        crate::Phase::Pausing => view.message = messages.invoke_pausing_message(),
        crate::Phase::Verifying if !view.is_test => {
            view.message = messages.invoke_verifying_message()
        }
        crate::Phase::Working if task.checked_first => {
            view.message = messages.invoke_extracting_after_check()
        }
        crate::Phase::Paused => view.message = messages.invoke_paused_message(),
        crate::Phase::WaitingSpace => {
            view.message = messages.invoke_waiting_space(human(task.space_missing).into());
        }
        // The pane showed the plan from before the run; a stop for space
        // needs the amount the run found.
        crate::Phase::NoSpace => {
            view.message = messages.invoke_task_no_space(task.plan.short.clone());
        }
        crate::Phase::Done if !view.is_test && !task.is_restoring() => {
            view.message = if task.extracts_selection() {
                messages.invoke_extracted_selected()
            } else if task.keeps_archive() {
                messages.invoke_extracted_kept()
            } else {
                messages.invoke_extracted_removed()
            };
            if let Some(warning) = &task.warning {
                view.warning = warning.as_str().into();
            }
        }
        _ => {}
    }
    if !task.damaged.is_empty() && view.phase == crate::Phase::Done {
        view.message = messages.invoke_damaged_done();
        view.damaged_summary = messages.invoke_damaged_count(
            plural_count(task.damaged.len()),
            count(task.damaged.len()).into(),
        );
        view.damaged_list = task
            .damaged
            .iter()
            .map(|d| damaged_line(d, messages))
            .collect::<Vec<_>>()
            .join("\n")
            .into();
        if let Some(list) = &task.damaged_list {
            view.damaged_where =
                messages.invoke_damaged_list_saved(list.display().to_string().into());
        }
    }
    if task.nested_partial && !task.nested.is_empty() {
        view.message = messages.invoke_joined(view.message, messages.invoke_inside_partial());
    }
    if task.cancelled {
        let cancelled = if view.is_test {
            messages.invoke_test_cancelled()
        } else {
            messages.invoke_extraction_cancelled()
        };
        // A prompt closed on a resume leaves a journal, so the hint that the
        // run can go on still applies.
        view.message = if task.resumable_failure.is_some() {
            messages.invoke_joined(cancelled, messages.invoke_task_resumable_error())
        } else {
            cancelled
        };
    } else if let Some(reason) = &task.resumable_failure {
        view.message = messages.invoke_task_resumable_error();
        view.reason = reason.as_str().into();
    }
    if let Some(problem) = &task.merge_problem {
        use hatchzip_core::session::MergeProblem;
        let path = |p: &Path| p.display().to_string().into();
        let reason = match problem {
            MergeProblem::Missing(p) => messages.invoke_merge_missing(path(p)),
            MergeProblem::Changed { archive, record } => {
                messages.invoke_merge_changed(path(archive), path(record))
            }
            MergeProblem::Damaged { archive, record } => {
                messages.invoke_merge_damaged(path(archive), path(record))
            }
        };
        if task.resumable_failure.is_some() {
            view.reason = reason;
        } else {
            view.message = reason;
        }
    }
    if task.appeared {
        view.message = messages.invoke_files_appeared();
    }
    if view.recoverable {
        view.damaged_note = messages.invoke_recover_note();
    }
    if view.damaged_offer {
        view.damaged_confirm = !task.keeps_archive();
        view.damaged_note = messages.invoke_damaged_offer(task.keeps_archive());
        if let Some(part) = &task.damaged_part {
            let part = messages.invoke_damaged_part(part.as_str().into());
            view.damaged_note = messages.invoke_joined(part, view.damaged_note.clone());
        }
    }
    if let Some(r) = &task.restore_result {
        let held = messages.invoke_restore_held(plural_count(r.entries), count(r.entries).into());
        let output = r.output.display().to_string().into();
        let mut message = messages.invoke_restore_result(r.kept, r.nothing_extracted, held, output);
        let n = |paths: &[PathBuf]| (plural_count(paths.len()), count(paths.len()).into());
        if !r.changed.is_empty() {
            let (k, number) = n(&r.changed);
            let list = files_list(&r.changed, &r.output).into();
            let more = messages.invoke_restore_changed(k, number, list);
            message = messages.invoke_joined(message, more);
        }
        if !r.unchecked.is_empty() {
            let (k, number) = n(&r.unchecked);
            let list = files_list(&r.unchecked, &r.output).into();
            let more = messages.invoke_restore_unchecked(k, number, list);
            message = messages.invoke_joined(message, more);
        }
        if r.set_aside > 0 {
            let aside = hatchzip_core::replace::folder(&r.output)
                .display()
                .to_string()
                .into();
            let left = !r.changed.is_empty() || !r.unchecked.is_empty();
            let (k, number) = (plural_count(r.set_aside), count(r.set_aside).into());
            let more = match r.kept || left {
                false => messages.invoke_restore_aside(k, number, aside),
                true => messages.invoke_restore_aside_left(r.kept, k, number, aside),
            };
            message = messages.invoke_joined(message, more);
        }
        view.message = message;
    }
    if let Some(entries) = task.tested_entries {
        view.message =
            messages.invoke_task_test_result(plural_count(entries), count(entries).into());
    }
    if let Some(percent) = task.reading_percent {
        view.busy = messages.invoke_reading_archive(percent);
    }
    if !view.amounts.is_empty()
        && let Some((done, total)) = task.progress_bytes
    {
        view.amounts = messages.invoke_task_amounts(human(done).into(), human(total).into());
    }
    if !view.archive_left.is_empty()
        && let Some(left) = task.remaining_archive_bytes
    {
        view.archive_left = messages.invoke_task_archive_left(human(left).into());
    }
    if task.original > 0
        && !task.keeps_archive()
        && !task.is_restoring()
        && let Some(left) = task.remaining_archive_bytes
        && let Some((done, _)) = task.progress_bytes
    {
        view.original = human(task.original).into();
        view.released = human(task.original.saturating_sub(left)).into();
        view.written = human(done).into();
        view.remaining = human(left).into();
        if let Some(free) = task.available {
            view.available = human(free).into();
        }
        // A different drive or a split set cannot share a disk scale.
        // On a roomy drive the archive would disappear into a subpixel.
        let combined = task
            .available
            .filter(|&free| task.combine_space && free <= task.original.saturating_mul(4));
        let scale = (done as f64 + left as f64 + combined.unwrap_or(0) as f64).max(1.0);
        view.output_share = (done as f64 / scale) as f32;
        view.archive_share = (left as f64 / scale) as f32;
        view.combined = combined.is_some();
    }
    if task.extracted() && task.freed > 0 && task.warning.is_none() && task.damaged.is_empty() {
        view.completed_space = human(task.freed).into();
    }
    if !view.rate.is_empty()
        && let Some((speed, seconds)) = task.rate_estimate
    {
        let duration = match seconds {
            0..=4 => messages.invoke_time_short().to_string(),
            5..=59 => messages
                .invoke_time_seconds(
                    i32::try_from(seconds).unwrap_or(i32::MAX),
                    seconds.to_string().into(),
                )
                .to_string(),
            60..=3599 => {
                let minutes = seconds.div_ceil(60);
                messages
                    .invoke_time_minutes(
                        i32::try_from(minutes).unwrap_or(i32::MAX),
                        minutes.to_string().into(),
                    )
                    .to_string()
            }
            _ => {
                let hours = seconds / 3600;
                let minutes = (seconds % 3600) / 60;
                messages
                    .invoke_joined(
                        messages.invoke_time_hours(
                            i32::try_from(hours).unwrap_or(i32::MAX),
                            hours.to_string().into(),
                        ),
                        messages.invoke_time_minutes(
                            i32::try_from(minutes).unwrap_or(i32::MAX),
                            minutes.to_string().into(),
                        ),
                    )
                    .to_string()
            }
        };
        view.rate = messages.invoke_task_rate(human(speed).into(), duration.into());
    }
    if view.phase == crate::Phase::Working {
        use hatchzip_core::engine::Activity;
        view.activity = match task.activity {
            Activity::CheckingStream => messages.invoke_activity_check(),
            Activity::Preparing => messages.invoke_activity_prepare(),
            Activity::DecodingAndWriting => messages.invoke_activity_decode(),
            Activity::Flushing => messages.invoke_activity_flush(),
            Activity::CheckingFiles => messages.invoke_activity_files(),
            Activity::RollingBack => messages.invoke_activity_rollback(),
            Activity::ReadingBack => messages.invoke_activity_read_back(),
            Activity::SavingProgress => messages.invoke_activity_save(),
            Activity::FreeingSpace => messages.invoke_activity_free(),
            Activity::MakingLinks => messages.invoke_activity_links(),
            Activity::SettingFolders => messages.invoke_activity_folders(),
            Activity::Finishing => messages.invoke_activity_finish(),
        };
        // A byte-based estimate cannot time the work after the last byte.
        if task.waiting_for_disk()
            || task
                .progress_bytes
                .is_some_and(|(done, total)| done >= total)
        {
            view.rate = Default::default();
        }
    }
    view.step = match &task.queue {
        crate::task::Queue::Single => SharedString::new(),
        crate::task::Queue::Of { at, of } => {
            messages.invoke_queue_of(plural_count(*at), plural_count(*of))
        }
        crate::task::Queue::All { of } => messages.invoke_queue_all(plural_count(*of)),
        crate::task::Queue::Ended { done, of, .. } => {
            messages.invoke_queue_ended(plural_count(*done), plural_count(*of))
        }
        crate::task::Queue::Waiting { at, of, left, .. } => {
            messages.invoke_queue_waiting(plural_count(*at), plural_count(*of), plural_count(*left))
        }
    };
    view.rest = match &task.queue {
        crate::task::Queue::Ended { stopped, .. } => {
            messages.invoke_queue_stopped(stopped.join(", ").into())
        }
        crate::task::Queue::Waiting { rest, .. } if !rest.is_empty() => {
            messages.invoke_queue_rest(rest.join(", ").into())
        }
        _ => SharedString::new(),
    };
    view
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_group_thousands() {
        assert_eq!(count(0), "0");
        assert_eq!(count(999), "999");
        assert_eq!(count(1000), "1,000");
        assert_eq!(count(3_412_001), "3,412,001");
    }

    #[test]
    fn durations_round_like_people_do() {
        assert_eq!(duration(Duration::from_secs(2)), "less than 5 seconds");
        assert_eq!(duration(Duration::from_secs(42)), "42 seconds");
        assert_eq!(duration(Duration::from_secs(60)), "1 minute");
        assert_eq!(duration(Duration::from_secs(61)), "2 minutes");
        assert_eq!(
            duration(Duration::from_secs(3 * 3600 + 125)),
            "3 hours 2 minutes"
        );
        assert_eq!(duration(Duration::from_secs(3600 + 60)), "1 hour 1 minute");
    }

    #[test]
    fn capitalise_leaves_the_stop_alone() {
        assert_eq!(
            capitalise("this archive is solid: x"),
            "This archive is solid: x"
        );
        assert_eq!(capitalise(""), "");
        assert_eq!(capitalise("Élan"), "Élan");
    }

    #[test]
    fn keep_free_takes_gigabytes() {
        assert_eq!(parse_gb("2"), Some(2_000_000_000));
        assert_eq!(parse_gb(" 0.5 "), Some(500_000_000));
        assert_eq!(parse_gb("1,5"), Some(1_500_000_000));
        assert_eq!(parse_gb(""), Some(0));
        assert_eq!(parse_gb("-1"), None);
        assert_eq!(parse_gb("two"), None);
        assert_eq!(gb_text(2_000_000_000), "2");
        assert_eq!(gb_text(500_000_000), "0.5");
    }

    #[test]
    fn rate_needs_a_second_of_history() {
        let mut rate = Rate::default();
        let t = Instant::now();
        rate.add(t, 0);
        rate.add(t + Duration::from_millis(500), 50_000_000);
        assert_eq!(rate.per_second(), None);
        assert_eq!(rate.describe(1), "");
        rate.add(t + Duration::from_secs(2), 200_000_000);
        assert_eq!(rate.per_second(), Some(100_000_000.0));
        assert_eq!(
            rate.describe(6_000_000_000),
            "100.0 MB/s, about 1 minute remaining"
        );
    }

    #[test]
    fn rate_forgets_old_samples() {
        let mut rate = Rate::default();
        let t = Instant::now();
        rate.add(t, 0);
        // A burst long ago, then a steady 10 MB/s.
        rate.add(t + Duration::from_secs(1), 1_000_000_000);
        for i in 2..=20u64 {
            rate.add(
                t + Duration::from_secs(i),
                1_000_000_000 + (i - 1) * 10_000_000,
            );
        }
        let r = rate.per_second().unwrap();
        assert!((r - 10_000_000.0).abs() < 1.0, "{r}");
    }

    fn plan(free: u64, needed: u64, keep: u64) -> SpacePlan {
        SpacePlan {
            free,
            needed,
            keep_free: keep,
            fits: free >= needed + keep,
            freed: 0,
            free_after: free.saturating_sub(needed),
            keep_archive: false,
            normal_needs: needed * 2,
            in_place_needs: needed,
            either: true,
            reclaims: true,
            solid_block_bound: false,
            archive_kept_whole: false,
            file_bound: None,
            in_place_estimated: false,
            shared: 0,
            snapshot: 0,
            shared_bound: false,
        }
    }

    /// The same disk and archive, planned with the archive kept.
    fn kept(mut p: SpacePlan) -> SpacePlan {
        p.keep_archive = true;
        p.needed = p.normal_needs;
        p.fits = p.free >= p.needed + p.keep_free;
        p
    }

    #[test]
    fn the_other_way_is_mentioned_when_it_matters() {
        // Room for 4 GB: in place needs 3 GB, keeping needs 6 GB.
        let tight = plan(6_000_000_000, 3_000_000_000, 2_000_000_000);
        let v = plan_view(&kept(tight));
        assert!(!v.fits && v.keep_archive);
        assert_eq!(v.short, "2.0 GB");
        assert_eq!(v.needed, "6.0 GB");
        assert_eq!(v.normal, "6.0 GB");
        assert_eq!(v.in_place, "3.0 GB");
        assert_eq!(v.note_in_place, "3.0 GB");
        // In place fits and says nothing about keeping, which doesn't.
        let v = plan_view(&plan(6_000_000_000, 3_000_000_000, 2_000_000_000));
        assert!(v.fits && !v.keep_archive);
        assert!(v.note_in_place.is_empty() && !v.note_keep);

        let roomy = plan(20_000_000_000, 3_000_000_000, 2_000_000_000);
        assert!(plan_view(&roomy).note_keep);
        assert!(!plan_view(&kept(roomy)).note_keep);

        // Half extracted, a run goes on the way it started.
        let mut resumed = kept(plan(1_000_000_000, 3_000_000_000, 0));
        resumed.either = false;
        let v = plan_view(&resumed);
        assert_eq!(v.in_place, "-");
        assert!(v.note_in_place.is_empty());
        let mut resumed = plan(1_000_000_000, 300_000_000, 0);
        resumed.either = false;
        assert_eq!(plan_view(&resumed).normal, "-");
    }

    /// The list of damaged entries picks the reason from what the engine
    /// recorded, and the offer asks first only when the archive's data is
    /// being removed. The one test in this crate that needs a window
    /// platform, so it installs the testing one.
    #[test]
    fn damaged_entries_are_listed_with_their_reason() {
        use crate::work::{Failure, Update, Written};
        use crate::{Phase, TaskWindow};
        use i_slint_backend_testing::{TestingBackend, TestingBackendOptions};
        use slint::ComponentHandle;

        slint::platform::set_platform(Box::new(TestingBackend::new(TestingBackendOptions {
            mock_time: false,
            threading: true,
            renderer_name: Some("software".into()),
        })))
        .unwrap();
        let ui = TaskWindow::new().unwrap();
        let messages = ui.global::<Messages>();
        let entry = |path: &str, size: u64, saved: u64, why: Damage| DamagedEntry {
            path: path.into(),
            size,
            saved,
            why,
            reread_from: 0,
            parts: Vec::new(),
        };
        let damaged = vec![
            entry("a.bin", 2_000, 0, Damage::Decode),
            entry("b.bin", 2_000, 0, Damage::Checksum),
            entry("c.bin", 2_000, 1_000, Damage::Decode),
            entry("d.bin", 2_000, 2_000, Damage::Decode),
            entry("e.bin", 2_000, 2_000, Damage::Checksum),
            entry("f.bin", 2_000, 0, Damage::AfterDamage),
        ];
        let mut task = Task::extract("game.zip", Some(Path::new("/out")), true);
        task.apply(Update::Extracted {
            output: "/out".into(),
            keep: true,
            selected: false,
            warning: None,
            nested: Vec::new(),
            nested_partial: false,
            freed: 0,
            written: Written::default(),
            damaged,
            list: Some("/out/hatchzip-damaged-entries.txt".into()),
        });
        let view = localize(&task, &messages);
        assert_eq!(view.phase, Phase::Done);
        assert_eq!(view.message, messages.invoke_damaged_done());
        assert_eq!(
            view.damaged_summary,
            messages.invoke_damaged_count(6, "6".into())
        );
        assert_eq!(
            view.damaged_where,
            messages.invoke_damaged_list_saved("/out/hatchzip-damaged-entries.txt".into())
        );
        let line = |path: &str, kind: i32, saved: &str, size: &str| {
            messages.invoke_damaged_line(
                path.into(),
                kind,
                saved.into(),
                size.into(),
                format!("{path}.damaged").into(),
            )
        };
        let expected = [
            line("a.bin", 0, "0 B", "2.0 KB"),
            line("b.bin", 0, "0 B", "2.0 KB"),
            line("c.bin", 3, "1.0 KB", "2.0 KB"),
            line("d.bin", 4, "2.0 KB", "2.0 KB"),
            line("e.bin", 2, "2.0 KB", "2.0 KB"),
            line("f.bin", 1, "0 B", "2.0 KB"),
        ]
        .map(|l| l.to_string())
        .join("\n");
        assert_eq!(view.damaged_list, expected);
        let lines: Vec<_> = expected.lines().collect();
        assert!(lines[0].contains("nothing could be decoded"), "{expected}");
        assert!(lines[1].contains("nothing could be decoded"), "{expected}");
        assert!(lines[2].contains("1.0 KB of 2.0 KB"), "{expected}");
        assert!(lines[3].contains("did not decode cleanly"), "{expected}");
        assert!(lines[4].contains("checksum"), "{expected}");
        assert!(lines[5].contains("follows a damaged entry"), "{expected}");

        // A run with none shows none of it.
        let mut task = Task::extract("game.zip", Some(Path::new("/out")), true);
        task.apply(Update::Extracted {
            output: "/out".into(),
            keep: true,
            selected: false,
            warning: None,
            nested: Vec::new(),
            nested_partial: false,
            freed: 0,
            written: Written::default(),
            damaged: Vec::new(),
            list: None,
        });
        let view = localize(&task, &messages);
        assert!(view.damaged_list.is_empty() && view.damaged_summary.is_empty());

        for resumable in [false, true] {
            let mut task = Task::extract("b.zip", Some(Path::new("/out")), false);
            task.apply(Update::Failed(Failure {
                message: String::new(),
                resumable,
                cancelled: false,
                appeared: false,
                damaged: false,
                recoverable: false,
                merge_problem: Some(hatchzip_core::session::MergeProblem::Changed {
                    archive: "c.zip".into(),
                    record: "record.json".into(),
                }),
                damaged_part: None,
            }));
            let view = localize(&task, &messages);
            let reason = if resumable { view.reason } else { view.message };
            assert_eq!(
                reason,
                messages.invoke_merge_changed("c.zip".into(), "record.json".into())
            );
        }

        // Going past damage asks first when the archive's data is removed.
        for keep in [true, false] {
            let mut task = Task::extract("game.zip", Some(Path::new("/out")), keep);
            task.apply(Update::Failed(Failure {
                message: "damaged".into(),
                resumable: true,
                cancelled: false,
                appeared: false,
                damaged: true,
                recoverable: false,
                merge_problem: None,
                damaged_part: None,
            }));
            let view = localize(&task, &messages);
            assert!(view.damaged_offer);
            assert_eq!(view.damaged_confirm, !keep);
            assert_eq!(view.damaged_note, messages.invoke_damaged_offer(keep));
        }

        // In a split set the part that holds the damage comes first.
        let mut task = Task::extract("game.7z.001", Some(Path::new("/out")), false);
        task.apply(Update::Failed(Failure {
            message: "damaged".into(),
            resumable: true,
            cancelled: false,
            appeared: false,
            damaged: true,
            recoverable: false,
            merge_problem: None,
            damaged_part: Some("game.7z.007".into()),
        }));
        let view = localize(&task, &messages);
        let part = messages.invoke_damaged_part("game.7z.007".into());
        assert_eq!(
            view.damaged_note,
            messages.invoke_joined(part, messages.invoke_damaged_offer(false))
        );
    }

    #[test]
    fn plans_read_plainly() {
        let fits = plan_view(&plan(10_000_000_000, 3_000_000_000, 2_000_000_000));
        assert!(fits.fits);
        assert!(fits.short.is_empty() && fits.refusal.is_empty());
        assert_eq!(fits.needed, "3.0 GB");
        assert_eq!(fits.in_place, "3.0 GB");
        assert_eq!(fits.normal, "6.0 GB");
        assert!(fits.note_keep);
        assert!((fits.meter - 0.5).abs() < 1e-6);

        let mut tight = plan(4_000_000_000, 3_000_000_000, 2_000_000_000);
        tight.solid_block_bound = true;
        tight.reclaims = false;
        let v = plan_view(&tight);
        assert!(!v.fits);
        assert_eq!(v.short, "1.0 GB");
        assert_eq!(v.after, "-");
        assert!(v.note_solid);
        assert!(v.note_other_drive);
        assert_eq!(v.meter, 1.0);
        assert!(v.note_shared.is_empty() && !v.note_shared_bound);
    }

    #[test]
    fn a_plan_names_the_data_a_copy_shares() {
        let mut p = plan(4_000_000_000, 3_000_000_000, 2_000_000_000);
        p.shared = 1_500_000_000;
        p.shared_bound = true;
        let v = plan_view(&p);
        assert_eq!(v.note_shared, "1.5 GB");
        assert!(v.note_shared_bound && v.note_snapshot.is_empty());
        // What only a snapshot holds has a note of its own.
        p.snapshot = 500_000_000;
        let v = plan_view(&p);
        assert_eq!(v.note_shared, "1.0 GB");
        assert_eq!(v.note_snapshot, "500.0 MB");
        // A kept archive is not counted on, so there is nothing to say.
        p.shared_bound = false;
        let v = plan_view(&kept(p));
        assert!(v.note_shared.is_empty() && v.note_snapshot.is_empty());
    }
}
