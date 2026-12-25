//! Named moments between two steps, so a test can act there (soldr#5310).

#[cfg(not(test))]
pub(crate) fn reached(_name: &str) {}

#[cfg(test)]
pub(crate) use armed::{arm, reached, with};

#[cfg(test)]
mod armed {
    use std::cell::RefCell;

    type Hook = Box<dyn FnMut(&str)>;

    thread_local!(static HOOK: RefCell<Option<Hook>> = const { RefCell::new(None) });

    pub(crate) fn reached(name: &str) {
        HOOK.with(|hook| {
            if let Some(hook) = hook.borrow_mut().as_mut() {
                hook(name);
            }
        });
    }

    /// Disarms the hook, and so drops what it holds, when it goes out of scope.
    pub(crate) struct Armed;

    impl Drop for Armed {
        fn drop(&mut self) {
            HOOK.with(|slot| *slot.borrow_mut() = None);
        }
    }

    /// Let `hook` see each point this thread passes.
    pub(crate) fn arm(hook: impl FnMut(&str) + 'static) -> Armed {
        HOOK.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
        Armed
    }

    /// Run `body` with `hook` armed.
    pub(crate) fn with<R>(hook: impl FnMut(&str) + 'static, body: impl FnOnce() -> R) -> R {
        let _armed = arm(hook);
        body()
    }
}
