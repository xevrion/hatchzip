//! The About window's repository link, reached the way a keyboard or a
//! screen reader reaches it: Tab moves to it, Enter and Space open it, and
//! the default action opens it too. The logo is left out of the tree.

use std::cell::Cell;
use std::rc::Rc;

use hatchzip_gui::AboutWindow;
use i_slint_backend_testing::{
    AccessibleRole, ElementHandle, TestingBackend, TestingBackendOptions,
};
use slint::ComponentHandle;
use slint::platform::{Key, WindowEvent};

const LINK: &str = "github.com/xevrion/hatchzip";

fn press(w: &AboutWindow, key: impl Into<slint::SharedString>) {
    let text = key.into();
    w.window()
        .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    w.window().dispatch_event(WindowEvent::KeyReleased { text });
}

#[test]
fn link_opens_from_the_keyboard() {
    slint::platform::set_platform(Box::new(TestingBackend::new(TestingBackendOptions {
        mock_time: false,
        threading: false,
        renderer_name: Some("software".into()),
    })))
    .unwrap();

    let w = AboutWindow::new().unwrap();
    let opened = Rc::new(Cell::new(0));
    let o = opened.clone();
    w.on_open_link(move || o.set(o.get() + 1));
    w.show().unwrap();

    let link = ElementHandle::find_by_accessible_label(&w, LINK)
        .next()
        .expect("the link has an accessible label");
    assert_eq!(link.accessible_role(), Some(AccessibleRole::Button));

    // The link is the first thing in the window that takes focus.
    press(&w, Key::Tab);
    press(&w, Key::Return);
    assert_eq!(opened.get(), 1, "Enter opens the link");
    press(&w, " ");
    assert_eq!(opened.get(), 2, "Space opens the link");

    link.invoke_accessible_default_action();
    assert_eq!(opened.get(), 3, "the default action opens the link");

    // The logo is decorative: the name beside it already says HatchZip.
    // AboutSlint draws its own logo; ours is the 48 px one.
    let logo = ElementHandle::find_by_element_type_name(&w, "Image")
        .find(|i| i.size().width == 48.0)
        .expect("the logo is in the window");
    assert_eq!(logo.accessible_role(), Some(AccessibleRole::None));
    w.hide().unwrap();
}
