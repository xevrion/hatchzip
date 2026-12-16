//! The password prompt. The engine asks from a worker thread, in the middle
//! of opening an archive; the question crosses to the UI thread, and the
//! worker waits on a channel until the person answers or gives up.
//!
//! Passwords live in memory for this process only, unless the person turned
//! on saved passwords in Settings: then the saved ones are tried first,
//! quietly, and one typed with "Remember this password" ticked is added to
//! the list once it has opened the archive. The list itself is only ever in
//! the system's password store; see `hatchzip_core::saved`.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Sender, channel};

use hatchzip_core::saved::SavedPasswords;

/// The Settings switch, read by worker threads as they open archives.
static TRY_SAVED: AtomicBool = AtomicBool::new(false);

/// Called whenever the setting is read or changed.
pub fn set_try_saved(on: bool) {
    TRY_SAVED.store(on, Ordering::Relaxed);
}

pub fn try_saved() -> bool {
    TRY_SAVED.load(Ordering::Relaxed)
}

/// What the person typed, and whether they asked for it to be remembered.
pub struct Answer {
    pub password: String,
    pub remember: bool,
}

pub struct Question {
    pub name: String,
    /// The last password didn't open it.
    pub wrong: bool,
    reply: Sender<Option<Answer>>,
}

impl Question {
    pub fn answer(self, answer: Option<Answer>) {
        let _ = self.reply.send(answer);
    }
}

type Host = Box<dyn Fn(Question)>;

thread_local! {
    // Whichever window is open shows the prompt. Without one, the question
    // is dropped, which the worker reads as giving up.
    static HOST: RefCell<Option<Host>> = const { RefCell::new(None) };
}

/// Called on the UI thread by the window that will show the prompt.
pub fn set_host(show: impl Fn(Question) + 'static) {
    HOST.with(|h| *h.borrow_mut() = Some(Box::new(show)));
}

/// Asks on the UI thread and waits for the answer. For worker threads only:
/// called on the UI thread it would wait forever.
fn ask_person(name: &str, wrong: bool) -> Option<Answer> {
    let (reply, answer) = channel();
    let question = Question {
        name: name.to_string(),
        wrong,
        reply,
    };
    slint::invoke_from_event_loop(move || {
        HOST.with(|h| {
            if let Some(show) = &*h.borrow() {
                show(question);
            }
        })
    })
    .ok()?;
    answer.recv().ok().flatten()
}

/// Where the saved passwords come from: the system's store, or a list
/// given by a test.
enum Source {
    System,
    #[cfg(test)]
    Given(Vec<String>),
}

/// Answers the engine's requests for a password during one run, which may
/// open several archives: saved passwords first, then the person. Lives on
/// the worker thread.
pub struct Asker {
    name: String,
    source: Source,
    /// The saved passwords not tried yet on the archive being opened, read
    /// from the store on the first request.
    saved: Option<std::vec::IntoIter<String>>,
    /// The last password given out was a saved one, so a "wrong" that
    /// follows is not the person's to hear about.
    last_saved: bool,
    /// Typed with "Remember this password", waiting to be proven.
    remember: Option<String>,
    #[cfg(test)]
    person: Option<Box<dyn FnMut(bool) -> Option<Answer>>>,
}

impl Asker {
    pub fn new(name: &str) -> Self {
        Self {
            name: name.to_string(),
            source: Source::System,
            saved: None,
            last_saved: false,
            remember: None,
            #[cfg(test)]
            person: None,
        }
    }

    /// The engine's `ask`: `wrong` is whether the last password failed.
    pub fn ask(&mut self, wrong: bool) -> Option<String> {
        // Asked without a wrong guess, the engine has started on another
        // archive of the run, which gets the whole list again. Not right
        // after a saved one, though: a caller that never says "wrong",
        // such as a restore that asks again for a password it did not
        // need, would get the first one again and again.
        if !wrong && !self.last_saved {
            self.saved = None;
        }
        let saved = self
            .saved
            .get_or_insert_with(|| load(&self.source).into_iter());
        if let Some(p) = saved.next() {
            self.last_saved = true;
            return Some(p);
        }
        let wrong = wrong && !std::mem::take(&mut self.last_saved);
        let answer = self.person(wrong)?;
        self.remember = answer.remember.then(|| answer.password.clone());
        Some(answer.password)
    }

    fn person(&mut self, wrong: bool) -> Option<Answer> {
        #[cfg(test)]
        if let Some(person) = &mut self.person {
            return person(wrong);
        }
        ask_person(&self.name, wrong)
    }

    /// `password` opened an archive. One the person asked to remember is
    /// saved now that it is proven, and the next archive of the run starts
    /// the saved list from the top.
    pub fn proven(&mut self, password: &str) {
        self.saved = None;
        self.last_saved = false;
        if self.remember.as_deref() == Some(password) {
            self.remember = None;
            if let Ok(list) = SavedPasswords::system() {
                // Failing to save only means it is asked for next time.
                let _ = list.add(password);
            }
        }
    }
}

fn load(source: &Source) -> Vec<String> {
    match source {
        // A store that can't be read is the same as an empty list here:
        // the person is asked, as without the setting. Settings, Passwords
        // says what is wrong with it.
        Source::System if try_saved() => SavedPasswords::system()
            .and_then(|s| s.load())
            .unwrap_or_default(),
        Source::System => Vec::new(),
        #[cfg(test)]
        Source::Given(list) => list.clone(),
    }
}

/// The window side: holds the open question until the person answers.
#[derive(Default)]
pub struct Pending(RefCell<Option<Question>>);

impl Pending {
    /// Takes a new question. One that was still open is given up on; the
    /// engine never asks two at once, so that only happens on a stale one.
    pub fn put(&self, q: Question) {
        if let Some(old) = self.0.replace(Some(q)) {
            old.answer(None);
        }
    }

    pub fn answer(&self, answer: Option<Answer>) {
        if let Some(q) = self.0.take() {
            q.answer(answer);
        }
    }
}

/// Shows questions in a window with the `password-*` properties and
/// callbacks that host a `PasswordPrompt`. A macro because the main and task
/// windows are different generated types with the same members.
macro_rules! host_in {
    ($ui:expr) => {{
        let pending = std::rc::Rc::new($crate::password::Pending::default());
        let (p, weak) = (pending.clone(), $ui.as_weak());
        $crate::password::set_host(move |q| {
            if let Some(ui) = weak.upgrade() {
                ui.set_password_name(q.name.as_str().into());
                ui.set_password_wrong(q.wrong);
                ui.set_password_can_remember($crate::password::try_saved());
                ui.set_password_shown(true);
                p.put(q);
            }
        });
        let (p, weak) = (pending.clone(), $ui.as_weak());
        $ui.on_password_ok(move |text, remember| {
            if let Some(ui) = weak.upgrade() {
                ui.set_password_shown(false);
            }
            p.answer(Some($crate::password::Answer {
                password: text.to_string(),
                remember,
            }));
        });
        let (p, weak) = (pending, $ui.as_weak());
        $ui.on_password_cancel(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_password_shown(false);
            }
            p.answer(None);
        });
    }};
}
pub(crate) use host_in;

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell as Cell;
    use std::rc::Rc;

    /// An asker with `saved` as the list and a person who answers from
    /// `typed`, recording whether each question said the last was wrong.
    fn asker(saved: &[&str], typed: &[&str]) -> (Asker, Rc<Cell<Vec<bool>>>) {
        let asked = Rc::new(Cell::new(Vec::new()));
        let mut typed: Vec<String> = typed.iter().rev().map(|s| s.to_string()).collect();
        let record = asked.clone();
        let mut a = Asker::new("game.zip");
        a.source = Source::Given(saved.iter().map(|s| s.to_string()).collect());
        a.person = Some(Box::new(move |wrong| {
            record.borrow_mut().push(wrong);
            typed.pop().map(|password| Answer {
                password,
                remember: false,
            })
        }));
        (a, asked)
    }

    #[test]
    fn saved_passwords_come_before_the_person_who_never_hears_they_failed() {
        let (mut a, asked) = asker(&["one", "two"], &["typed", "again"]);
        assert_eq!(a.ask(false).as_deref(), Some("one"));
        assert_eq!(a.ask(true).as_deref(), Some("two"));
        assert!(asked.borrow().is_empty(), "asked before the list ran out");
        assert_eq!(a.ask(true).as_deref(), Some("typed"));
        // The guesses were the list's, not the person's.
        assert_eq!(*asked.borrow(), [false]);
        // The person's own wrong guess is theirs to hear about.
        assert_eq!(a.ask(true).as_deref(), Some("again"));
        assert_eq!(*asked.borrow(), [false, true]);
        assert_eq!(a.ask(true), None);
    }

    #[test]
    fn each_archive_of_a_run_gets_the_whole_list() {
        let (mut a, asked) = asker(&["one", "two"], &[]);
        assert_eq!(a.ask(false).as_deref(), Some("one"));
        assert_eq!(a.ask(true).as_deref(), Some("two"));
        a.proven("two");
        // The next archive was given "two" and it failed.
        assert_eq!(a.ask(true).as_deref(), Some("one"));
        assert_eq!(a.ask(true).as_deref(), Some("two"));
        assert_eq!(a.ask(true), None);
        // One that needs a password and was given none starts over too.
        assert_eq!(a.ask(false).as_deref(), Some("one"));
        assert_eq!(*asked.borrow(), [false]);
    }

    /// A caller that asks without "wrong" after every attempt still moves
    /// through the list and on to the person, instead of going round.
    #[test]
    fn asking_again_without_wrong_does_not_loop() {
        let (mut a, asked) = asker(&["one", "two"], &[]);
        assert_eq!(a.ask(false).as_deref(), Some("one"));
        assert_eq!(a.ask(false).as_deref(), Some("two"));
        assert_eq!(a.ask(false), None);
        assert_eq!(*asked.borrow(), [false]);
    }

    #[test]
    fn without_the_setting_only_the_person_is_asked() {
        set_try_saved(false);
        assert!(load(&Source::System).is_empty());
    }
}
