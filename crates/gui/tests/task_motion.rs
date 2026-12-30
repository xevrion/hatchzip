//! Run the actual task meter on a simulated 100 ms progress clock.
use std::time::Duration;

use hatchzip_gui::{Phase, TaskView, TaskWindow, Theme};
use i_slint_backend_testing::{
    ElementQuery, TestingBackend, TestingBackendOptions, mock_elapsed_time,
};
use slint::{ComponentHandle, LogicalSize};

#[test]
fn meter_only_eases_visible_jumps_and_settles_before_the_next_tick() {
    slint::platform::set_platform(Box::new(TestingBackend::new(TestingBackendOptions {
        mock_time: true,
        threading: false,
        renderer_name: Some("software".into()),
    })))
    .unwrap();
    let ui = TaskWindow::new().unwrap();
    let theme = ui.global::<Theme>();
    theme.set_system_reduce_motion(false);
    ui.window().set_size(LogicalSize::new(480., 400.));
    ui.show().unwrap();

    let frame = |ms| {
        mock_elapsed_time(Duration::from_millis(ms));
        ui.window().take_snapshot().unwrap();
        let width = |id| {
            ElementQuery::from_root(&ui)
                .match_id(id)
                .find_first()
                .unwrap()
                .size()
                .width
        };
        width("Allocation::extracted") / width("Allocation::root")
    };
    let update = |output| {
        ui.set_task(TaskView {
            phase: Phase::Working,
            original: "10 GB".into(),
            output_share: output,
            archive_share: 0.8 - output,
            ..Default::default()
        });
        frame(0);
    };

    update(0.2);
    frame(500);
    update(0.201);
    let check = |actual: f32, expected: f32| {
        assert!((actual - expected).abs() < 0.0001, "{actual} != {expected}");
    };
    check(frame(20), 0.201);
    frame(80);
    update(0.4);
    let midway = frame(20);
    assert!(midway > 0.201 && midway < 0.4, "{midway}");
    check(frame(75), 0.4);

    theme.set_user_reduce_motion(true);
    update(0.5);
    check(frame(20), 0.5);
    theme.set_system_reduce_motion(true);
    theme.set_user_reduce_motion(false);
    update(0.6);
    check(frame(20), 0.6);
}
