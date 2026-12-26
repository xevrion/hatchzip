//! The Settings window driven by the keyboard alone: Escape, the arrows in
//! the sidebar, Tab and Shift+Tab through every control, and Enter on a
//! focused button.
use std::cell::Cell;
use std::rc::Rc;

use hatchzip_gui::SettingsWindow;
use i_slint_backend_testing::{ElementHandle, TestingBackend, TestingBackendOptions};
use i_slint_core::accessibility::AccessibleStringProperty;
use i_slint_core::item_tree::ParentItemTraversalMode;
use i_slint_core::window::WindowInner;
use slint::platform::{Key, WindowEvent};
use slint::{ComponentHandle, SharedString};

fn press(w: &SettingsWindow, key: impl Into<SharedString>) {
    let text = key.into();
    w.window()
        .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    w.window().dispatch_event(WindowEvent::KeyReleased { text });
}

fn shift_tab(w: &SettingsWindow) {
    let shift: SharedString = Key::Shift.into();
    w.window().dispatch_event(WindowEvent::KeyPressed {
        text: shift.clone(),
    });
    press(w, Key::Backtab);
    w.window()
        .dispatch_event(WindowEvent::KeyReleased { text: shift });
}

/// What has the keyboard: the sidebar, or the accessible name of the
/// control the focused item belongs to.
fn focused(w: &SettingsWindow) -> String {
    let inner = WindowInner::from_pub(w.window());
    let mut item = inner.focus_item.borrow().upgrade();
    while let Some(i) = item {
        let ids = (0..i.element_count().unwrap_or(0))
            .filter_map(|n| i.element_type_names_and_ids(n))
            .flatten()
            .map(|(_, id)| id)
            .collect::<Vec<_>>();
        if ids.iter().any(|id| id.ends_with("::sidebar")) {
            return "sidebar".into();
        }
        if i.is_accessible()
            && let Some(label) = i.accessible_string_property(AccessibleStringProperty::Label)
            && !label.is_empty()
        {
            return label.into();
        }
        item = i.parent_item(ParentItemTraversalMode::StopAtPopups);
    }
    "nothing".into()
}

/// Every stop Tab makes from the sidebar until it comes back there.
fn tab_cycle(w: &SettingsWindow, back: bool) -> Vec<String> {
    assert_eq!(focused(w), "sidebar");
    let mut stops = Vec::new();
    for _ in 0..20 {
        if back {
            shift_tab(w);
        } else {
            press(w, Key::Tab);
        }
        let now = focused(w);
        if now == "sidebar" {
            return stops;
        }
        stops.push(now);
    }
    panic!("Tab never came back to the sidebar: {stops:?}");
}

#[test]
fn the_keyboard_reaches_everything() {
    slint::platform::set_platform(Box::new(TestingBackend::new(TestingBackendOptions {
        mock_time: false,
        threading: true,
        renderer_name: Some("software".into()),
    })))
    .unwrap();
    // Translations are registered with the first window made.
    let w = SettingsWindow::new().unwrap();
    slint::select_bundled_translation("en").unwrap();
    w.set_language_names(slint::ModelRc::from(
        [SharedString::from("Use the system language")].as_slice(),
    ));
    w.set_settings_path("/tmp/settings.json".into());
    w.set_shell_menu_available(true);
    let closed = Rc::new(Cell::new(0));
    let resets = Rc::new(Cell::new(0));
    let shown = Rc::new(Cell::new(0));
    w.on_close_requested({
        let closed = closed.clone();
        move || closed.set(closed.get() + 1)
    });
    w.on_reset({
        let resets = resets.clone();
        move || resets.set(resets.get() + 1)
    });
    w.on_show_settings_file({
        let shown = shown.clone();
        move || shown.set(shown.get() + 1)
    });
    w.show().unwrap();
    assert_eq!(
        focused(&w),
        "sidebar",
        "the sidebar has the keyboard on open"
    );

    // Up and Down walk the sections and stop at the ends.
    for (key, want) in [
        (Key::DownArrow, 1),
        (Key::DownArrow, 2),
        (Key::DownArrow, 3),
        (Key::DownArrow, 4),
        (Key::DownArrow, 4),
        (Key::UpArrow, 3),
        (Key::UpArrow, 2),
        (Key::UpArrow, 1),
        (Key::UpArrow, 0),
        (Key::UpArrow, 0),
    ] {
        press(&w, key);
        assert_eq!(w.get_section(), want);
    }
    // At minimum size, navigation stays above the form on the Mac and
    // beside it elsewhere. Both layouts must leave room for all sections.
    w.window().set_size(slint::LogicalSize::new(600., 420.));
    let theme = w.global::<hatchzip_gui::Theme>();
    for macos in [false, true] {
        theme.set_macos(macos);
        w.window().take_snapshot().unwrap();
        let section = |label| {
            ElementHandle::find_by_accessible_label(&w, label)
                .find(|item| {
                    item.accessible_role()
                        == Some(i_slint_backend_testing::AccessibleRole::ListItem)
                })
                .unwrap()
        };
        let first = section("General");
        let last = section("Advanced");
        let start = first.absolute_position();
        let end = last.absolute_position();
        assert!(first.size().width > 80. && last.size().width > 80.);
        assert!(end.x + last.size().width <= 600.);
        assert!(end.y + last.size().height <= 420.);
        if macos {
            assert!(end.x > start.x && end.y == start.y);
        } else {
            assert!(end.y > start.y && end.x == start.x);
        }
    }

    // The Mac toolbar also follows the visual direction of the tabs.
    for rtl in [false, true] {
        theme.set_rtl(rtl);
        press(&w, if rtl { Key::LeftArrow } else { Key::RightArrow });
        assert_eq!(w.get_section(), 1);
        press(&w, if rtl { Key::RightArrow } else { Key::LeftArrow });
        assert_eq!(w.get_section(), 0);
    }
    theme.set_rtl(false);
    theme.set_macos(false);

    // Without the right-click menu, Integration is skipped both ways.
    w.set_shell_menu_available(false);
    press(&w, Key::DownArrow);
    press(&w, Key::DownArrow);
    assert_eq!(w.get_section(), 3);
    press(&w, Key::UpArrow);
    assert_eq!(w.get_section(), 1);
    w.set_shell_menu_available(true);

    // Tab and Shift+Tab reach every control of every section, in order,
    // and wrap back to the sidebar. The window is made here without the
    // main window, so its file manager is the default, Explorer.
    let sections: [&[&str]; 5] = [
        &[
            "Language",
            "Appearance",
            "Reduce motion",
            "After extracting",
            "Remember recent extractions on this device",
            "Close the progress window when extraction completes",
            "Ask for support after a large extraction",
            "Show what's new after an update",
            "Remind me when this version is old",
        ],
        &[
            "Remove the archive during extraction",
            "Verify archive before extracting",
            "Reserved space",
            "Default destination",
            "When a file already exists",
        ],
        &["Show in the Explorer context menu"],
        // Saved passwords off: only the switch.
        &["Try saved passwords"],
        &["Show in Explorer", "Reset all settings…"],
    ];
    for (section, want) in sections.iter().enumerate() {
        w.set_section(section as i32);
        assert_eq!(tab_cycle(&w, false), *want, "Tab in section {section}");
        let mut back = want.to_vec();
        back.reverse();
        assert_eq!(tab_cycle(&w, true), back, "Shift+Tab in section {section}");
    }
    // The caption and the focused control must explain the same consequences
    // without a pointer, including when a different conflict policy is chosen.
    // The testing backend only returns items inside the viewport.
    w.window().set_size(slint::LogicalSize::new(820., 920.));
    let caption = |label: &str, expected: &str| {
        w.window().take_snapshot().unwrap();
        let control = ElementHandle::find_by_accessible_label(&w, label)
            .next()
            .unwrap_or_else(|| panic!("missing {label}"));
        assert_eq!(control.accessible_description().unwrap(), expected);
        assert!(
            ElementHandle::find_by_accessible_label(&w, expected)
                .next()
                .is_some()
        );
    };
    w.set_section(0);
    caption(
        "After extracting",
        "The result is shown in the window and nothing else is opened.",
    );
    caption(
        "Remind me when this version is old",
        "One line on the start screen once this version is 60 days old, at most once every 14 days. The app does not check online.",
    );
    w.set_section(1);
    caption(
        "Default destination",
        "Each archive is extracted into a folder named after it, next to the archive.",
    );
    w.set_existing_index(1);
    caption(
        "When a file already exists",
        "Existing files are replaced. The old copies are kept until the extraction completes, then deleted.",
    );
    w.set_existing_index(2);
    caption(
        "When a file already exists",
        "Existing files are kept, and the archive's copies of them are not.",
    );
    w.set_existing_index(0);
    w.window().set_size(slint::LogicalSize::new(600., 420.));

    // With a default folder, Browse… is a stop of its own.
    w.set_section(1);
    w.set_destination_index(1);
    let stops = tab_cycle(&w, false);
    assert_eq!(stops[4], "Browse…", "{stops:?}");
    assert_eq!(stops.len(), 6);
    w.set_destination_index(0);

    // Escape closes the window from every stop, not only the sidebar.
    for (section, want) in sections.iter().enumerate() {
        w.set_section(section as i32);
        for stop in 0..=want.len() {
            for _ in 0..stop {
                press(&w, Key::Tab);
            }
            let at = focused(&w);
            let before = closed.get();
            press(&w, Key::Escape);
            assert_eq!(closed.get(), before + 1, "Escape on {at}");
            // Back to the sidebar for the next stop.
            for _ in stop..=want.len() {
                press(&w, Key::Tab);
            }
            assert_eq!(focused(&w), "sidebar");
        }
    }

    // Saved passwords on: the field, its buttons, which wait for a
    // password, and Remove all.
    w.set_section(3);
    w.set_saved_passwords(true);
    assert_eq!(
        tab_cycle(&w, false),
        [
            "Try saved passwords",
            "Password",
            "Remove all saved passwords"
        ]
    );
    w.set_saved_passwords(false);

    // Enter on a focused button presses it.
    w.set_section(4);
    press(&w, Key::Tab);
    assert_eq!(focused(&w), "Show in Explorer");
    press(&w, Key::Return);
    assert_eq!(shown.get(), 1);

    // Enter on Reset all settings… asks first, with Cancel focused.
    press(&w, Key::Tab);
    assert_eq!(focused(&w), "Reset all settings…");
    press(&w, Key::Return);
    assert_eq!(focused(&w), "Cancel", "the safe answer has the keyboard");
    // Tab and Shift+Tab stay on the two answers.
    for want in ["Reset", "Cancel", "Reset"] {
        press(&w, Key::Tab);
        assert_eq!(focused(&w), want);
    }
    for want in ["Cancel", "Reset", "Cancel"] {
        shift_tab(&w);
        assert_eq!(focused(&w), want);
    }
    // Escape cancels the question: nothing is reset and the window stays.
    let before = closed.get();
    press(&w, Key::Escape);
    assert_eq!(resets.get(), 0);
    assert_eq!(closed.get(), before);
    assert_eq!(focused(&w), "sidebar");
    // So does Enter on Cancel.
    press(&w, Key::Tab);
    press(&w, Key::Tab);
    press(&w, Key::Return);
    assert_eq!(focused(&w), "Cancel");
    press(&w, Key::Return);
    assert_eq!(resets.get(), 0);
    assert_eq!(focused(&w), "sidebar");
    // Enter on Reset resets.
    press(&w, Key::Tab);
    press(&w, Key::Tab);
    press(&w, Key::Return);
    press(&w, Key::Tab);
    assert_eq!(focused(&w), "Reset");
    press(&w, Key::Return);
    assert_eq!(resets.get(), 1);
    assert_eq!(closed.get(), before);
    assert_eq!(focused(&w), "sidebar");
    // And Escape there closes the window again.
    press(&w, Key::Escape);
    assert_eq!(closed.get(), before + 1);
}
