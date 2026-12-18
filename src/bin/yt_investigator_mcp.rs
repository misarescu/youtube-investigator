use youtube_investigator::config::Settings;
use youtube_investigator::ingestion::Investigator;
use youtube_investigator::mcp::serve_stdio;

fn main() {
    youtube_investigator::report_panics_by_location();
    let res = Settings::from_env()
        // The stdio caller runs on this machine, so it may be given paths.
        .map(|settings| Settings { local_paths: true, ..settings })
        .and_then(Investigator::new)
        .and_then(|app| serve_stdio(&app));
    if let Err(err) = res {
        eprintln!("ERROR yt-investigator-mcp {err}");
        std::process::exit(2);
    }
}
