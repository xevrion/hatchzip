//! The native window manager enforces Slint's minimum size. The headless
//! backend accepts any size, so apply the same constraints before drawing.
use hatchzip_gui::{Messages, Phase, TaskView, TaskWindow, Theme, locale};
use i_slint_backend_testing::{
    AccessibleRole, ElementQuery, TestingBackend, TestingBackendOptions,
};
use i_slint_core::{item_tree::ItemTreeRc, layout::Orientation, window::WindowInner};
use slint::{ComponentHandle, LogicalSize};

fn resize(ui: &TaskWindow, minimum: bool) {
    let window = ui.window();
    let tree = WindowInner::from_pub(window).component();
    let component = ItemTreeRc::borrow_pin(&tree);
    let measure = |axis| {
        let info = component.as_ref().layout_info(axis);
        if minimum {
            info.min
        } else {
            info.preferred_bounded()
        }
    };
    // Width determines the height of wrapped text and button rows.
    let width = measure(Orientation::Horizontal).ceil();
    window.set_size(LogicalSize::new(width, 320.));
    // Instantiate the new state and lay out its text at this width.
    window.take_snapshot().unwrap();
    let height = measure(Orientation::Vertical).ceil();
    window.set_size(LogicalSize::new(width, height));
    window.take_snapshot().unwrap();
}

#[test]
fn task_actions_fit_in_every_language() {
    slint::platform::set_platform(Box::new(TestingBackend::new(TestingBackendOptions {
        mock_time: false,
        threading: false,
        renderer_name: Some("software".into()),
    })))
    .unwrap();
    let ui = TaskWindow::new().unwrap();
    ui.show().unwrap();
    let mut clipped = Vec::new();
    for &(lang, _) in locale::NAMES {
        locale::select(Some(lang));
        locale::style(ui.global::<Theme>());
        let m = ui.global::<Messages>();
        let running = TaskView {
            phase: Phase::Working,
            heading: m.invoke_task_heading(Phase::Working, false, false, "Photos.zip".into()),
            detail: m.invoke_task_destination("/home/sam/Photos".into()),
            space: m.invoke_task_space("2 GB".into(), "8 GB".into()),
            amounts: m.invoke_task_amounts("4 GB".into(), "10 GB".into()),
            rate: m.invoke_task_rate("12 MB".into(), m.invoke_time_minutes(8, "8".into())),
            fraction: 0.4,
            written: "4 GB".into(),
            remaining: "6 GB".into(),
            released: "3 GB".into(),
            original: "9 GB".into(),
            available: "7 GB".into(),
            ..Default::default()
        };
        let paused = TaskView {
            phase: Phase::Paused,
            can_give_back: true,
            rate: "".into(),
            heading: m.invoke_task_heading(Phase::Paused, false, false, "Photos.zip".into()),
            message: m.invoke_paused_message(),
            ..running.clone()
        };
        let queue = TaskView {
            step: m.invoke_queue_of(2, 3),
            ..running.clone()
        };
        let stopped = TaskView {
            step: m.invoke_queue_waiting(2, 3, 1),
            rest: m.invoke_queue_rest("Videos.zip".into()),
            ..paused.clone()
        };
        let done = TaskView {
            phase: Phase::Done,
            can_open_folder: true,
            heading: m.invoke_task_heading(Phase::Done, false, false, "Photos.zip".into()),
            completed_space: "9 GB".into(),
            message: m.invoke_extracted_removed(),
            ..running.clone()
        };
        for (name, task, expected) in [
            ("running", running, 1),
            ("paused", paused, 3),
            ("queue", queue, 1),
            ("stopped", stopped, 3),
            ("finished", done, 2),
        ] {
            ui.set_task(task);
            for minimum in [false, true] {
                resize(&ui, minimum);
                let size = ui.window().size().to_logical(ui.window().scale_factor());
                let mut count = 0;
                for button in ElementQuery::from_root(&ui)
                    .match_accessible_role(AccessibleRole::Button)
                    .find_all()
                {
                    count += 1;
                    let p = button.absolute_position();
                    let s = button.size();
                    if s.width <= 0.
                        || s.height <= 0.
                        || p.x < 0.
                        || p.y < 0.
                        || p.x + s.width > size.width + 0.5
                        || p.y + s.height > size.height + 0.5
                    {
                        clipped.push(format!(
                            "{lang} {name} {:?} at {p:?} {s:?} in {size:?}",
                            button.accessible_label()
                        ));
                    }
                }
                assert_eq!(count, expected, "{lang} {name}");
            }
        }
    }
    assert!(
        clipped.is_empty(),
        "{} clipped buttons:\n{}",
        clipped.len(),
        clipped.join("\n")
    );
}
