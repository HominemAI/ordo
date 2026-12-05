//! Source scans that need no database: each module reads the workspace's
//! source and refuses a pattern. One program, so they link once.
//!
//! Each module was its own test program until 2026-12-04 (owner ruling:
//! group the small ones). A test is named `<module>::<test>`.

mod auth_store_failure_scan;
mod blob_error_text_scan;
mod custody_error_text_scan;
mod db_error_text_scan;
mod edge_scan;
mod mail_error_text_scan;
mod provider_client_scan;
mod stored_bytes_scan;
