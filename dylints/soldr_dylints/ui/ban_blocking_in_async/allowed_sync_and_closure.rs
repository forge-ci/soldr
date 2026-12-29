// edition:2021

use std::time::Duration;

fn sync_sleep_ok() {
    std::thread::sleep(Duration::from_millis(1));
}

async fn closure_for_spawn_blocking_ok() {
    let _closure = || {
        std::thread::sleep(Duration::from_millis(1));
    };
}

fn main() {
    sync_sleep_ok();
    let _ = closure_for_spawn_blocking_ok();
}
