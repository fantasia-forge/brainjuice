fn main() {
    if let Err(err) = brainjuice::cli::run() {
        eprintln!("Error: {err}");
        std::process::exit(1);
    }
}
