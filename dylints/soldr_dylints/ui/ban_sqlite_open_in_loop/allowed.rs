// aux-build:rusqlite.rs

extern crate rusqlite;

fn hoisted(keys: &[u32]) {
    let handle = rusqlite::open_handle("state.sqlite3").unwrap();
    for key in keys {
        rusqlite::evict_in(&handle, *key);
    }
}

fn single_call() {
    rusqlite::evict("state.sqlite3", 1);
    let _ = rusqlite::Connection::open("state.sqlite3");
}

fn transfer_is_not_an_open(mut handle: rusqlite::Handle) {
    for _ in 0..2 {
        let _ = handle.take();
    }
}

fn non_iterator_closure_runs_once() {
    let run = |f: &dyn Fn()| f();
    run(&|| {
        let _ = rusqlite::open_handle("state.sqlite3");
    });
}

struct LazyOwner {
    handle: Option<rusqlite::Handle>,
}

impl LazyOwner {
    fn write(&mut self, key: u32) {
        if self.handle.is_none() {
            self.handle = rusqlite::open_handle("state.sqlite3").ok();
        }
        if let Some(handle) = &self.handle {
            rusqlite::evict_in(handle, key);
        }
    }
}

fn lazy_owner_reuses_its_handle(keys: &[u32]) {
    let mut owner = LazyOwner { handle: None };
    for key in keys {
        owner.write(*key);
    }
}

fn unrelated_in_sibling_is_not_an_open(dirs: &[&str]) {
    for dir in dirs {
        rusqlite::scan(dir);
    }
}

fn main() {
    unrelated_in_sibling_is_not_an_open(&["a"]);
    lazy_owner_reuses_its_handle(&[1]);
    hoisted(&[1]);
    single_call();
    transfer_is_not_an_open(rusqlite::open_handle("state.sqlite3").unwrap());
    non_iterator_closure_runs_once();
}
