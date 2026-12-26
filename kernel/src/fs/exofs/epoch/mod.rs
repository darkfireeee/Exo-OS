//! Epoch module — ExoFS epoch journal management (wiring facade, EPOCH-01).

pub mod epoch_barriers;
pub mod epoch_checksum;
pub mod epoch_commit;
pub mod epoch_commit_lock;
pub mod epoch_record;
pub mod epoch_root;
pub mod epoch_root_chain;
pub mod epoch_stats;
