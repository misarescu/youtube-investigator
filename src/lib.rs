pub mod analysis;
pub mod api;
pub mod cli;
pub mod config;
pub mod coordination;
mod datetime;
pub mod db;
pub mod error;
pub mod events;
pub mod evidence;
pub mod findings;
pub mod http;
pub mod imports;
pub mod ingestion;
pub mod investigations;
pub mod jobs;
pub mod maintenance;
pub mod mcp;
pub mod media;
pub mod mismatches;
pub mod models;
pub mod monitor;
pub mod notes;
pub mod operations;
pub mod parsers;
pub mod providers;
pub mod remote;
pub mod reports;
pub mod results;
pub mod search;
pub mod semantic;
pub mod sources;
pub mod speakers;
mod storage;
pub mod timeline;
pub mod visual;
pub mod workflow;

/// Report a defect by its location only.
///
/// The default message can quote the value being handled, such as transcript or
/// request text, and logs must not hold either.
pub fn report_panics_by_location() {
    std::panic::set_hook(Box::new(|info| match info.location() {
        Some(at) => eprintln!("ERROR internal defect at {}:{}", at.file(), at.line()),
        None => eprintln!("ERROR internal defect"),
    }));
}
