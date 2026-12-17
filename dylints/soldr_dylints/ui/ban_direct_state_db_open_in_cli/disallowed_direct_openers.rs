// aux-build:mock_state_db.rs

extern crate mock_state_db;

fn main() {
    mock_state_db::state_store::open_builds_db("builds.sqlite3");
    mock_state_db::TargetRegistry::open("targets.sqlite3");
    mock_state_db::TargetInventory::open("targets.sqlite3");
    mock_state_db::daemon::db::get_build("builds.sqlite3", 1);
}
