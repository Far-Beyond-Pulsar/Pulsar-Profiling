//! SQLite database storage for profiling events
//! Saves profiling sessions to .pulsar/profiling/flamegraph/ in the project directory

use rusqlite::Connection;
use std::path::{Path, PathBuf};

use crate::boundary::api;
use crate::events::ProfileEvent;

pulsar_boundary::boundary! {
    /// The implementation's functions of this module.
    pub struct DatabaseApi via (api().database);
    free {
        /// Create the profiling database directory if it doesn't exist
        pub fn ensure_profiling_dir(project_path: &str) -> std::io::Result<PathBuf>;
        /// Generate a database filename with timestamp
        /// Format: "flamegraph_YYYY-MM-DD_HH-MM-SS.db"
        pub fn generate_db_filename() -> String;
        /// Create a new profiling database and initialize schema
        pub fn create_database(db_path: &Path) -> rusqlite::Result<Connection>;
        /// Save events to database
        pub fn save_events(conn: &Connection, events: &[ProfileEvent]) -> rusqlite::Result<()>;
        /// Load all events from database
        pub fn load_events(conn: &Connection) -> rusqlite::Result<Vec<ProfileEvent>>;
        /// List all profiling databases in the project
        pub fn list_profiling_sessions(project_path: &str) -> std::io::Result<Vec<PathBuf>>;
    }
}
