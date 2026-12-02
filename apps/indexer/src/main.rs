//! `groveshell-indexer`: the elevated half of GroveShell's file search.
//!
//! A Windows service that can do one thing: read NTFS volumes' file
//! tables and change journals, and stream them to GroveShell's own
//! search process. It runs as LocalSystem because raw volume access needs
//! it; everything else about search runs unelevated in `groveshell-search`.
//!
//! `groveshell-indexer --dump <letter>` (from an elevated terminal) prints
//! a volume's entry count and then its live changes, for checking the
//! volume code by hand.

#[cfg(windows)]
mod usn;
#[cfg(windows)]
mod volume;
#[cfg(windows)]
mod pipe;
#[cfg(windows)]
mod service;

#[cfg(windows)]
fn dump(letter: &str) {
    let mount = format!("{}:\\", letter.trim_end_matches([':', '\\']).to_uppercase());
    let Some(info) = volume::ntfs_volumes().into_iter().find(|v| v.mounts.iter().any(|m| m.eq_ignore_ascii_case(&mount))) else {
        println!("no fixed NTFS volume mounted at {mount} (are you elevated?)");
        return;
    };
    println!("{} root={} journal={} next_usn={}", info.volume_guid, info.root_frn, info.journal_id, info.next_usn);
    let started = std::time::Instant::now();
    let mut count = 0usize;
    match volume::enumerate(&info.volume_guid, |batch| count += batch.len()) {
        Ok((journal, next)) => {
            println!("{count} entries in {:?}; tailing from {next} (Ctrl+C to stop)", started.elapsed());
            let result = volume::tail(&info.volume_guid, journal, next, |records, _| {
                for r in records {
                    println!("{r:?}");
                }
                true
            });
            println!("tail ended: {result:?}");
        }
        Err(e) => println!("enumeration failed: {e}"),
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    #[cfg(windows)]
    {
        if args.get(1).map(String::as_str) == Some("--dump") {
            dump(args.get(2).map(String::as_str).unwrap_or("C"));
            return;
        }
        let _log = groveshell_common::logging::init("indexer");
        if let Err(e) = service::run() {
            tracing::info!(error = %e, "not started by the service control manager");
            println!("groveshell-indexer runs as the GroveShellIndexer service ({e}); use --dump <letter> to test by hand");
        }
    }
    let _ = args;
}
