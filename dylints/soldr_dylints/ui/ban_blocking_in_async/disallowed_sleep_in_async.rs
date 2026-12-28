// edition:2021

use std::time::Duration;

async fn bad_sleep_in_async() {
    std::thread::sleep(Duration::from_millis(1));
}

fn main() {
    let _ = bad_sleep_in_async();
}
