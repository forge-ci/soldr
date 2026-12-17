// aux-build:mock_state_db.rs

extern crate mock_state_db;

fn main() {
    mock_state_db::daemon::offline_state_db::get_build(
        mock_state_db::daemon::offline_state_db::Proof,
        "builds.sqlite3",
        1,
    );
}
