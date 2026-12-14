//! A run's progress outside the window: on the taskbar button on Windows and
//! on the Dock icon on macOS, and a request for attention when a run ends
//! while the window is in the background.

use std::cell::Cell;
use std::rc::Rc;

use slint::winit_030::winit::event::WindowEvent;
use slint::winit_030::winit::window::UserAttentionType;
use slint::winit_030::{EventResult, WinitWindowAccessor};

use crate::Phase;
use crate::platform;
use crate::task::Task;

/// What the taskbar button or the Dock icon shows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Indicator {
    /// No run, or one that stopped: nothing on the icon.
    #[default]
    None,
    /// Checking the archive, before there is a percent to show.
    Busy,
    /// Writing or testing, at this whole percent.
    Normal(u8),
    /// Pausing or waiting for free space, at this whole percent.
    Paused(u8),
    /// The run failed or ran out of space: red on Windows, until the person
    /// looks at the window.
    Failed,
}

impl Indicator {
    pub fn of(task: &Task) -> Self {
        let percent = percent(task.view.fraction);
        match task.view.phase {
            Phase::Checking => Self::Busy,
            Phase::Verifying | Phase::Working => Self::Normal(percent),
            Phase::Pausing | Phase::WaitingSpace => Self::Paused(percent),
            // Something the person has to deal with, shown even while they
            // look at another window.
            Phase::Failed | Phase::NoSpace => Self::Failed,
            // Paused by the person, done or nothing running: a bar left on
            // the icon would read as still working.
            Phase::Idle | Phase::Paused | Phase::Done => Self::None,
        }
    }
}

/// Whole percent, rounded down so 100 means finished.
fn percent(fraction: f32) -> u8 {
    if fraction.is_nan() {
        return 0;
    }
    (fraction.clamp(0.0, 1.0) * 100.0).floor() as u8
}

/// One window's indicator. The runner refreshes ten times a second; the
/// system is told only when the indicator changes, which for a long run is
/// once per percent.
#[derive(Default)]
pub struct Progress {
    shown: Cell<Indicator>,
    /// The person has seen the failure, by having the window in front, so
    /// it is no longer shown on the icon until the next run.
    seen: Cell<bool>,
}

impl Progress {
    /// Shows `task` on `window`'s icon, and clears a failure from it once
    /// the window is focused.
    pub fn install(window: &slint::Window) -> Rc<Self> {
        let progress = Rc::new(Self::default());
        let weak = Rc::downgrade(&progress);
        window.on_winit_window_event(move |window, event| {
            if let WindowEvent::Focused(true) = event
                && let Some(p) = weak.upgrade()
                && let Some(next) = p.focused()
            {
                platform::show_progress(window, next);
            }
            EventResult::Propagate
        });
        progress
    }

    pub fn show(&self, window: &slint::Window, task: &Task) {
        let wanted = Indicator::of(task);
        let focused = wanted == Indicator::Failed
            && window.with_winit_window(|w| w.has_focus()) == Some(true);
        if let Some(next) = self.next(wanted, focused) {
            platform::show_progress(window, next);
        }
    }

    /// The indicator to hand to the system for `wanted`, if it differs from
    /// the last. A failure the person has seen, or sees now because the
    /// window is `focused`, is not shown.
    fn next(&self, wanted: Indicator, focused: bool) -> Option<Indicator> {
        let wanted = if wanted == Indicator::Failed {
            if focused {
                self.seen.set(true);
            }
            if self.seen.get() {
                Indicator::None
            } else {
                Indicator::Failed
            }
        } else {
            self.seen.set(false);
            wanted
        };
        self.change(wanted)
    }

    /// What to show once the window is focused: nothing, where a failure
    /// was shown.
    fn focused(&self) -> Option<Indicator> {
        if self.shown.get() != Indicator::Failed {
            return None;
        }
        self.seen.set(true);
        self.change(Indicator::None)
    }

    /// The indicator to hand to the system, if it differs from the last.
    fn change(&self, next: Indicator) -> Option<Indicator> {
        (self.shown.replace(next) != next).then_some(next)
    }
}

/// Bounces the Dock icon, flashes the taskbar button or marks the window
/// urgent, once, if the person is looking at something else.
pub fn ask_attention(window: &slint::Window) {
    window.with_winit_window(|w| {
        if !w.has_focus() {
            w.request_user_attention(Some(UserAttentionType::Informational));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(phase: Phase, fraction: f32) -> Task {
        let mut t = Task::test("a.zip");
        t.view.phase = phase;
        t.view.fraction = fraction;
        t
    }

    #[test]
    fn the_percent_is_whole_and_rounded_down() {
        assert_eq!(percent(0.0), 0);
        assert_eq!(percent(0.4567), 45);
        assert_eq!(percent(0.999), 99);
        assert_eq!(percent(1.0), 100);
        assert_eq!(percent(1.5), 100);
        assert_eq!(percent(-0.1), 0);
        assert_eq!(percent(f32::NAN), 0);
    }

    #[test]
    fn each_phase_maps_to_its_indicator() {
        assert_eq!(Indicator::of(&task(Phase::Checking, 0.3)), Indicator::Busy);
        assert_eq!(
            Indicator::of(&task(Phase::Verifying, 0.3)),
            Indicator::Normal(30)
        );
        assert_eq!(
            Indicator::of(&task(Phase::Working, 0.45)),
            Indicator::Normal(45)
        );
        assert_eq!(
            Indicator::of(&task(Phase::Pausing, 0.45)),
            Indicator::Paused(45)
        );
        assert_eq!(
            Indicator::of(&task(Phase::WaitingSpace, 0.45)),
            Indicator::Paused(45)
        );
    }

    #[test]
    fn a_run_that_stops_clears_the_icon() {
        for phase in [Phase::Idle, Phase::Paused, Phase::Done] {
            assert_eq!(
                Indicator::of(&task(phase, 0.45)),
                Indicator::None,
                "{phase:?}"
            );
        }
    }

    #[test]
    fn a_failed_run_shows_as_failed() {
        for phase in [Phase::Failed, Phase::NoSpace] {
            assert_eq!(
                Indicator::of(&task(phase, 0.45)),
                Indicator::Failed,
                "{phase:?}"
            );
        }
    }

    /// Red stays until the window is focused, and the next run starts clean.
    #[test]
    fn a_failure_shows_until_the_window_is_focused() {
        let p = Progress::default();
        assert_eq!(
            p.next(Indicator::Normal(40), false),
            Some(Indicator::Normal(40))
        );
        assert_eq!(p.next(Indicator::Failed, false), Some(Indicator::Failed));
        assert_eq!(p.next(Indicator::Failed, false), None);
        assert_eq!(p.focused(), Some(Indicator::None));
        assert_eq!(p.focused(), None);
        // Refreshes of the same failed run keep it cleared.
        assert_eq!(p.next(Indicator::Failed, false), None);
        // A new run that fails again shows red again.
        assert_eq!(p.next(Indicator::Busy, false), Some(Indicator::Busy));
        assert_eq!(p.next(Indicator::Failed, false), Some(Indicator::Failed));
        // Focus with nothing failed changes nothing.
        let q = Progress::default();
        assert_eq!(
            q.next(Indicator::Normal(3), false),
            Some(Indicator::Normal(3))
        );
        assert_eq!(q.focused(), None);
    }

    /// A run that fails while the person is looking at it is seen already.
    #[test]
    fn a_failure_in_the_focused_window_is_not_shown() {
        let p = Progress::default();
        assert_eq!(
            p.next(Indicator::Normal(40), true),
            Some(Indicator::Normal(40))
        );
        assert_eq!(p.next(Indicator::Failed, true), Some(Indicator::None));
        assert_eq!(p.next(Indicator::Failed, false), None);
    }

    #[test]
    fn the_system_hears_only_of_changes() {
        let p = Progress::default();
        assert_eq!(p.change(Indicator::Busy), Some(Indicator::Busy));
        assert_eq!(p.change(Indicator::Normal(4)), Some(Indicator::Normal(4)));
        assert_eq!(p.change(Indicator::Normal(4)), None);
        assert_eq!(p.change(Indicator::Normal(5)), Some(Indicator::Normal(5)));
        assert_eq!(p.change(Indicator::Paused(5)), Some(Indicator::Paused(5)));
        assert_eq!(p.change(Indicator::None), Some(Indicator::None));
        assert_eq!(p.change(Indicator::None), None);
    }

    #[test]
    fn ticks_within_one_percent_tell_the_system_once() {
        let p = Progress::default();
        let told = (0..1000)
            .map(|i| task(Phase::Working, i as f32 / 1000.0))
            .filter(|t| p.change(Indicator::of(t)).is_some())
            .count();
        assert_eq!(told, 100);
    }
}
