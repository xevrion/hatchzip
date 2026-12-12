//! Escape closes the About window the way it closes Settings: straight
//! after opening, and with the repository link focused, which Tab still
//! reaches first.
use std::cell::Cell;
use std::rc::Rc;

use hatchzip_gui::backend::Drops;
use hatchzip_gui::main_window;
use hatchzip_gui::settings::Settings;
use hatchzip_gui::{AboutWindow, MainWindow};
use i_slint_backend_testing::{TestingBackend, TestingBackendOptions};
use i_slint_core::accessibility::AccessibleStringProperty;
use i_slint_core::item_tree::ParentItemTraversalMode;
use i_slint_core::window::WindowInner;
use slint::ComponentHandle;
use slint::platform::{Key, WindowEvent};

const LINK: &str = "github.com/xevrion/hatchzip";

fn press(w: &AboutWindow, key: impl Into<slint::SharedString>) {
    let text = key.into();
    w.window()
        .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    w.window().dispatch_event(WindowEvent::KeyReleased { text });
}

/// Whether the focused item is the link, or inside it.
fn link_has_focus(w: &AboutWindow) -> bool {
    let inner = WindowInner::from_pub(w.window());
    let mut item = inner.focus_item.borrow().upgrade();
    while let Some(i) = item {
        if i.is_accessible()
            && i.accessible_string_property(AccessibleStringProperty::Label)
                .is_some_and(|l| l == LINK)
        {
            return true;
        }
        item = i.parent_item(ParentItemTraversalMode::StopAtPopups);
    }
    false
}

#[test]
fn escape_closes_about() {
    slint::platform::set_platform(Box::new(TestingBackend::new(TestingBackendOptions {
        mock_time: false,
        threading: false,
        renderer_name: Some("software".into()),
    })))
    .unwrap();
    drop(MainWindow::new().unwrap());
    slint::select_bundled_translation("en").unwrap();

    let drops = Drops::default();
    let ui = main_window::build(None, &drops, Settings::default(), None).unwrap();

    // Escape straight after opening, before anything has been tabbed to.
    ui.invoke_about();
    let about = main_window::about_window().expect("About opens");
    assert!(about.window().is_visible());
    press(&about, Key::Escape);
    assert!(!about.window().is_visible(), "Escape closes About");

    // Opened again, Tab still lands on the link, and Enter still opens it.
    ui.invoke_about();
    let about = main_window::about_window().unwrap();
    assert!(about.window().is_visible());
    let opened = Rc::new(Cell::new(0));
    let o = opened.clone();
    about.on_open_link(move || o.set(o.get() + 1));
    press(&about, Key::Tab);
    assert!(link_has_focus(&about), "Tab reaches the link");
    press(&about, Key::Return);
    assert_eq!(opened.get(), 1, "Enter opens the link");

    // Escape with the link focused closes the window, and opens nothing.
    press(&about, Key::Escape);
    assert!(
        !about.window().is_visible(),
        "Escape closes About from the link"
    );
    assert_eq!(opened.get(), 1);

    ui.hide().unwrap();
}
