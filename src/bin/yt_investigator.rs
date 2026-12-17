fn main() {
    youtube_investigator::report_panics_by_location();
    let code = youtube_investigator::cli::run_cli();
    std::process::exit(code);
}
