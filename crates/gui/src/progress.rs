//! A run's progress outside the window: on the taskbar button on Windows and
//! on the Dock icon on macOS, and a request for attention when a run ends
//! while the window is in the background.

use std::cell::Cell;

use slint::winit_030::WinitWindowAccessor;
use slint::winit_030::winit::window::UserAttentionType;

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
}

impl Indicator {
    pub fn of(task: &Task) -> Self {
        let percent = percent(task.view.fraction);
        match task.view.phase {
            Phase::Checking => Self::Busy,
            Phase::Verifying | Phase::Working => Self::Normal(percent),
            Phase::Pausing | Phase::WaitingSpace => Self::Paused(percent),
            // Paused, failed, out of space or done: the run is over, and a
            // bar left on the icon would read as still working.
            _ => Self::None,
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
}

impl Progress {
    pub fn show(&self, window: &slint::Window, task: &Task) {
        if let Some(next) = self.change(Indicator::of(task)) {
            platform::show_progress(window, next);
        }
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
        for phase in [Phase::Paused, Phase::Failed, Phase::NoSpace, Phase::Done] {
            assert_eq!(
                Indicator::of(&task(phase, 0.45)),
                Indicator::None,
                "{phase:?}"
            );
        }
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
