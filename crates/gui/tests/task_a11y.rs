//! The task window's status lines carry their own text as their accessible
//! label, so a screen reader reads the current phase: which archive of
//! several, what is left queued, the space check, and why there is no room.

use hatchzip_gui::{Phase, PlanView, TaskView, TaskWindow};
use i_slint_backend_testing::{
    AccessibleRole, ElementHandle, TestingBackend, TestingBackendOptions,
};
use slint::ComponentHandle;

fn read_as_text(w: &TaskWindow, label: &str) {
    let found = ElementHandle::find_by_accessible_label(w, label)
        .next()
        .unwrap_or_else(|| panic!("nothing is labelled {label:?}"));
    assert_eq!(
        found.accessible_role(),
        Some(AccessibleRole::Text),
        "{label}"
    );
}

#[test]
fn status_lines_have_labels() {
    slint::platform::set_platform(Box::new(TestingBackend::new(TestingBackendOptions {
        mock_time: false,
        threading: false,
        renderer_name: Some("software".into()),
    })))
    .unwrap();

    let w = TaskWindow::new().unwrap();
    // The notice below is a translated message; read it in English.
    slint::select_bundled_translation("en").unwrap();
    w.show().unwrap();

    let base = TaskView {
        heading: "Extracting a.zip".into(),
        step: "Archive 2 of 3".into(),
        rest: "Not started: b.zip, c.zip.".into(),
        space: "Required: 3.5 MB. Available: 7.7 GB.".into(),
        ..Default::default()
    };
    w.set_task(TaskView {
        phase: Phase::Working,
        ..base.clone()
    });
    read_as_text(&w, "Archive 2 of 3");
    read_as_text(&w, "Not started: b.zip, c.zip.");
    read_as_text(&w, "Required: 3.5 MB. Available: 7.7 GB.");

    w.set_plan(PlanView {
        ready: true,
        free: "21.3 GB".into(),
        needed: "30.4 GB".into(),
        keep: "2.0 GB".into(),
        short: "11.1 GB".into(),
        ..Default::default()
    });
    w.set_task(TaskView {
        phase: Phase::NoSpace,
        ..base
    });
    read_as_text(
        &w,
        "Available: 21.3 GB. Required: 30.4 GB, plus 2.0 GB reserved.",
    );

    w.hide().unwrap();
}
