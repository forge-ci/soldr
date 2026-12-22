mod terminate {
    pub fn signal_pid(_pid: u32, _force: bool) {}
    pub fn terminate_pid(_pid: u32) {}
}

fn main() {
    terminate::signal_pid(12345, false);
    terminate::terminate_pid(12345);
}
