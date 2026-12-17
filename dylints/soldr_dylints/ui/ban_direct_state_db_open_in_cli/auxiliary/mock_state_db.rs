pub mod state_store {
    pub fn open_builds_db(_path: &str) {}
    pub fn open_events_db(_path: &str) {}
    pub fn open_targets_db(_path: &str) {}
}

pub struct TargetRegistry;
impl TargetRegistry {
    pub fn open(_path: &str) {}
}

pub struct TargetInventory;
impl TargetInventory {
    pub fn open(_path: &str) {}
}

pub mod daemon {
    pub mod db {
        pub fn get_build(_path: &str, _id: u64) {}
    }
    pub mod offline_state_db {
        pub struct Proof;
        pub fn get_build(_proof: Proof, _path: &str, _id: u64) {}
    }
}
